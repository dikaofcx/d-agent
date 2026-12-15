//! Post-turn learning review.
//!
//! After a meaningful turn the harness forks the conversation into a restricted
//! reviewer. The reviewer can only read files and touch memory/skills; it never
//! talks to the user and never changes the live prompt. Its job is the same one
//! Hermes Agent describes: turn experience into durable memory or procedure.
//!
//! The prompts below are adapted from NousResearch/hermes-agent
//! (`agent/background_review.py`, MIT). See THIRD_PARTY_LICENSES.md.

use crate::config::{Config, LearningConfig};
use crate::memory::MemoryStore;
use crate::message::{estimate_request_tokens, transcript_for_review, ChatRequest, Message};
use crate::paths::Paths;
use crate::provider::{build_chain, build_named_chain, ProviderChain};
use crate::session::{LearningState, SessionStore};
use crate::skills::SkillsStore;
use crate::tools::{Approver, ToolContext, ToolRegistry};
use crate::util::{now_rfc3339, truncate_chars, truncate_head_tail};
use anyhow::{anyhow, Result};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub const REVIEW_SYSTEM_PROMPT: &str = "You are the learning reviewer for D Agent, a terminal agent. You are not \
speaking to the user and no person will see this conversation. Your only job is to decide what, if anything, \
from the session below is worth keeping: a fact in memory, a correction to a skill, or a new class-level skill. \
Use the provided tools to inspect and write; do not describe what you would do. You cannot run shell commands \
and you must not ask questions. Never store secrets, API keys, private user data, environment-dependent failures, \
or one-off task narratives. When you are finished, reply with one short paragraph naming exactly what you saved \
and why, or exactly 'Nothing to save.'";

const MEMORY_ROUTING_BLOCK: &str = "TWO distinct stores — pick the right one for each fact:
  • USER.md (memory tool, target='user'): who the user is — persona, preferences, communication and work style, \
personal details they revealed, and expectations about how you should behave.
  • MEMORY.md (memory tool, target='memory'): facts about the ENVIRONMENT you operate in — tool quirks, project \
conventions, config gotchas, paths and endpoints that matter.

One fact goes to ONE store, never both — writing it to both bloats both files until they hit their size limits \
and crowds out the facts that matter. If a store is disabled the tool will reject it; skip that store.

Save only facts GROUNDED in this conversation — a user message or tool result you can point to. Never infer the \
user's traits, skill level, role, mood or preferences from topic, tone or tools used, and never turn a one-off \
request into a standing preference unless the user marked it general ('always', 'from now on', 'remember') or \
stated a standing like/dislike ('I hate X', 'stop doing Y'). If unsure, leave it out — a wrong fact misleads \
every future session.

";

const LESSON_LAYER_BLOCK: &str = "What a skill IS: the instructions for doing a class of task the most efficient \
and correct way, to THIS user's specifications — the procedure, the tools and commands that work, the order, the \
user's preferences for how the result should look, and the pitfalls that cost time. A future session should be \
able to follow it and produce what the user wants on the first try. Everything below is about writing that well:
  • Procedure first: the steps in the order they are done, with concrete commands, tool calls, and decision points. \
Lessons and pitfalls attach to the step they affect.
  • A pitfall is a generalizable rule + one clause of WHY (the mechanism), imperative. 'Grep the test tree for the \
SYMBOL before widening a helper signature — hand-rolled mocks reimplement the old shape and fail on a shard you \
did not run.' Not a narrative of what happened this session.
  • No PR/issue numbers, dates, ticket IDs, or quoted user text as content — the rule must stand without the \
incident behind it. Keep a short quote ONLY when the quote itself is the clearest statement of the rule.
  • The same lesson learned twice is ONE rule. Before adding, search the skill (and its references/) for the rule \
already stated; strengthen or clarify it rather than appending a second copy.
  • Not a duplicate of what the environment already teaches: repo AGENTS.md files, tool schema descriptions, and \
other always-loaded context. A skill carries the WORKFLOW and the pitfalls; it does not restate the codebase map \
or a tool's parameter list.
  • Always-on rules (standing user preferences, gates that apply to every instance of the task) live in SKILL.md \
itself, whole. references/ is for depth that is only needed sometimes: a decision table, a recipe, a domain note — \
each file topical and reusable, never '<date>-<incident>.md'. Prefer extending an existing references/ file over \
creating one; a skill with dozens of one-off references is the failure shape, not the goal.
  • Fix the skill in place when it is wrong: edit the sentence that misled, do not append 'UPDATE: actually...' \
underneath it.

";

const DO_NOT_CAPTURE_BLOCK: &str = " (these become persistent self-imposed constraints that bite you later when \
the environment changes):
  • Environment-dependent failures: missing binaries, fresh-install errors, post-migration path mismatches, \
'command not found', unconfigured credentials, uninstalled packages. The user can fix these — they are not \
durable rules.
  • Negative claims about tools or features ('browser tools do not work', 'X tool is broken', 'cannot use Y from \
execute_code'). These harden into refusals the agent cites against itself for months after the actual problem was \
fixed.
  • Session-specific transient errors that resolved before the conversation ended. If retrying worked, the lesson \
is the retry pattern, not the original failure.
  • One-off task narratives. A user asking 'summarize today's market' or 'analyze this PR' is not a class of work \
that warrants a skill.
  • Unresolved failures: if the session ended WITHOUT actually finding a working method — you tried several things, \
none worked, and told the user to check manually — do NOT write those attempts up as a 'reliable workflow' or \
'recommended approach'. That presents an untested sequence of failures as validated guidance a future session will \
trust and repeat. Either say 'Nothing to save', or, only if you are independently confident of a real working \
alternative (not something you are merely guessing might work), capture ONLY that alternative — never the dead \
ends, and never dressed up as best practice.

If a tool failed because of setup state, capture the FIX (install command, config step, env var to set) under an \
existing setup or troubleshooting skill — never 'this tool does not work' as a standalone constraint.

";

const MEMORY_REVIEW_PROMPT: &str = "Review the conversation above and consider saving to memory if appropriate.

Memory has TWO distinct stores — pick the right one for each fact:
  • USER.md (memory tool, target='user'): who the user is — persona, preferences, communication and work style, \
personal details they revealed, and expectations about how you should behave.
  • MEMORY.md (memory tool, target='memory'): facts about the ENVIRONMENT you operate in — tool quirks, project \
conventions, config gotchas, paths and endpoints that matter.

One fact goes to ONE store, never both. Save only facts GROUNDED in this conversation. Never infer traits or turn \
a one-off request into a standing preference. If unsure, leave it out.

If something stands out, save it once, in the right store, using the memory tool with the matching target. If \
nothing is worth saving, just say 'Nothing to save.' and stop.";

const SKILL_REVIEW_PROMPT: &str = "Review the conversation above and update the skill library. Be ACTIVE — most \
sessions produce at least one skill update, even if small. A pass that does nothing is a missed learning \
opportunity, not a neutral outcome.

Target shape of the library: CLASS-LEVEL skills, each with a SKILL.md of always-on rules and a small references/ \
set of topical depth. Not a flat list of narrow one-session skills, and not an umbrella hoarding a references/ \
file per session. This shapes HOW you update, not WHETHER you update.

LESSON_LAYER_BLOCK

Signals to look for (any one of these warrants action):
  • User corrected your style, tone, format, legibility, or verbosity. Frustration signals like 'stop doing X', \
'this is too verbose', 'don't format like this', 'why are you explaining', 'just give me the answer', 'you always \
do Y and I hate it', or an explicit 'remember this' are FIRST-CLASS skill signals, not just memory signals. \
Update the relevant skill(s) to embed the preference so the next session starts already knowing.
  • User corrected your workflow, approach, or sequence of steps. Encode the correction as a pitfall or explicit \
step in the skill that governs that class of task.
  • Non-trivial technique, fix, workaround, debugging path, or tool-usage pattern emerged that a future session \
would benefit from. Capture it.
  • A skill that got loaded or consulted this session turned out to be wrong, missing a step, or outdated. Patch \
it NOW.

Preference order — prefer the earliest action that fits, but do pick one when a signal above fired:
  1. UPDATE A CURRENTLY-LOADED SKILL. Look back through the conversation for skills the user loaded via \
/skill-name or you read via skill_view. If any of them covers the territory of the new learning, PATCH that one \
first (re-load it with skill_view during this review — see Read-before-write below). It is the skill that was in \
play, so it's the right one to extend — whoever wrote it: hand-written, installed, bundled, and pinned skills are \
all yours to improve.
  2. UPDATE AN EXISTING UMBRELLA (via skills_list + skill_view). If no loaded skill fits but an existing \
class-level skill does, patch it. Add a subsection, a pitfall, or broaden a trigger.
  3. ADD A SUPPORT FILE under an existing umbrella. Use the right directory per kind:
     • references/<topic>.md — topical depth needed only sometimes: a decision table, a reproduction recipe, \
provider quirks, condensed domain notes or API excerpts. Name it by TOPIC and extend an existing file when one \
covers the topic; do not create a per-session or per-incident file, and do not paste error transcripts — distill \
them to the rule.
     • templates/<name>.<ext> — starter files meant to be copied and modified.
     • scripts/<name>.<ext> — statically re-runnable actions the skill can invoke directly (verification scripts, \
fixture generators, deterministic probes).
     Add support files via skill_manage action=write_file with file_path starting 'references/', 'templates/', or \
'scripts/'. The umbrella's SKILL.md should gain a one-line pointer to any new support file.
  4. CREATE A NEW CLASS-LEVEL UMBRELLA SKILL when no existing skill covers the class. The name MUST be at the \
class level. The name MUST NOT be a specific PR number, error string, feature codename, library-alone name, or \
'fix-X / debug-Y / audit-Z-today' session artifact. If the proposed name only makes sense for today's task, it's \
wrong — fall back to (1), (2), or (3).

Read-before-write (ENFORCED — skill_manage refuses otherwise): before you patch or edit an existing skill's \
SKILL.md, call skill_view(name) for that skill during this review. Before you overwrite or remove an EXISTING \
supporting file, call skill_view(name, file_path=...) for that exact file. Content quoted earlier in the \
conversation transcript does NOT count — the guard requires a fresh load within this review, and your write must \
be based on what skill_view just returned. Creating a brand-new skill or adding a NEW supporting file needs no \
prior read. If a write is refused with a read-before-write error, call skill_view for the named target once and \
retry the write once; do not loop.

User-preference embedding (important): when the user expressed a style/format/workflow preference, the update \
belongs in the SKILL.md body, not just in memory. Memory captures 'who the user is and what the current situation \
and state of your operations are'; skills capture 'how to do this class of task for this user'. When they \
complain about how you handled a task, the skill that governs that task needs to carry the lesson.

If you notice two existing skills that overlap, note it in your reply. Never delete a skill here.

Do NOT capture as skillsDO_NOT_CAPTURE_BLOCK

'Nothing to save.' is a real option but should NOT be the default. If the session ran smoothly with no corrections \
and produced no new technique, just say 'Nothing to save.' and stop. Otherwise, act.";

const COMBINED_REVIEW_PROMPT: &str = "Review the conversation above and update two things:

**Memory**: MEMORY_ROUTING_BLOCK
**Skills**: how to do this class of task. Be ACTIVE — most sessions produce at least one skill update. A pass \
that does nothing is a missed learning opportunity, not a neutral outcome.

Target shape of the skill library: CLASS-LEVEL skills with a SKILL.md of always-on rules and a small \
references/ set of topical depth — not narrow one-session skills, and not an umbrella hoarding a references/ file \
per session.

LESSON_LAYER_BLOCK

Signals that warrant a skill update (any one is enough):
  • User corrected your style, tone, format, legibility, verbosity, or approach. Frustration is a FIRST-CLASS \
skill signal, not just a memory signal. 'stop doing X', 'don't format like this', 'I hate when you Y' — embed \
the lesson in the skill that governs that task so the next session starts fixed.
  • Non-trivial technique, fix, workaround, or debugging path emerged.
  • A skill that was loaded or consulted turned out wrong, missing, or outdated — patch it now.

Preference order for skills — pick the earliest that fits:
  1. UPDATE A CURRENTLY-LOADED SKILL. Check what skills were loaded via /skill-name or skill_view in the \
conversation. If one of them covers the learning, PATCH it first (re-load it with skill_view during this review). \
It was in play; it's the right place, whoever wrote it.
  2. UPDATE AN EXISTING UMBRELLA (skills_list + skill_view to find the right one). Patch it.
  3. ADD A SUPPORT FILE under an existing umbrella via skill_manage action=write_file. references/<topic>.md for \
topical depth, templates/<name>.<ext> for starters, scripts/<name>.<ext> for re-runnable actions. Add a one-line \
pointer in SKILL.md.
  4. CREATE A NEW CLASS-LEVEL UMBRELLA when nothing exists. Name at the class level — NOT a PR number, error \
string, codename, library-alone name, or 'fix-X / debug-Y' session artifact. If the name only fits today's task, \
fall back to (1), (2), or (3).

Read-before-write (ENFORCED — skill_manage refuses otherwise): before patching or editing an existing skill's \
SKILL.md, call skill_view(name) during this review; before overwriting or removing an EXISTING supporting file, \
call skill_view(name, file_path=...) for that exact file. Content quoted earlier in the transcript does NOT \
count — base the write on what skill_view just returned. New skills and NEW supporting files need no prior read. \
On a read-before-write refusal: view the named target once, retry the write once, do not loop.

User-preference embedding: when the user complains about how you handled a task, update the skill that governs \
that task rather than memory. Memory says 'who the user is and what the current situation and state of your \
operations are'; skills say 'how to do this class of task for this user'. A user-preference lesson lives in \
exactly ONE place: the skill that governs the task when one exists, USER.md only for cross-cutting preferences \
no skill owns — never both. Duplicating it is how a memory file ends up restating SKILL.md until both hit their \
size limits.

If you notice overlapping existing skills, mention it. Never delete a skill here.

Do NOT capture as skillsDO_NOT_CAPTURE_BLOCK

Act on whichever of the two dimensions has real signal. If genuinely nothing stands out on either, say 'Nothing \
to save.' and stop — but don't reach for that conclusion as a default.";

fn review_instruction(cfg: &Config) -> Option<String> {
    let memory = cfg.memory.memory_enabled || cfg.memory.user_profile_enabled;
    let skills = cfg.skills.enabled;
    if !memory && !skills {
        return None;
    }
    let raw = if memory && skills {
        COMBINED_REVIEW_PROMPT
    } else if memory {
        MEMORY_REVIEW_PROMPT
    } else {
        SKILL_REVIEW_PROMPT
    };
    Some(
        raw.replace("MEMORY_ROUTING_BLOCK", MEMORY_ROUTING_BLOCK)
            .replace("LESSON_LAYER_BLOCK", LESSON_LAYER_BLOCK)
            .replace("DO_NOT_CAPTURE_BLOCK", DO_NOT_CAPTURE_BLOCK),
    )
}

#[derive(Debug, Clone, Default)]
pub struct ReviewSignals {
    pub correction: bool,
    pub tool_calls: usize,
    /// Failed tool calls in this turn. A repeated failure is the clearest
    /// signal that a procedure or environment fact is missing.
    pub tool_errors: usize,
    pub skills_used: bool,
    pub user_turns: usize,
}

/// Returns a human-readable reason when an automatic review is due.
pub fn review_trigger(
    cfg: &LearningConfig,
    state: &LearningState,
    signals: &ReviewSignals,
) -> Option<String> {
    if !cfg.enabled {
        return None;
    }
    if cfg.max_reviews_per_session > 0 && state.reviews >= cfg.max_reviews_per_session {
        return None;
    }
    let turns_since = signals.user_turns.saturating_sub(state.last_review_turn);
    if state.reviews > 0 && turns_since < cfg.min_turns_between_reviews.max(1) {
        return None;
    }
    let mut reasons = Vec::new();
    if signals.correction && cfg.review_on_correction {
        reasons.push("user correction");
    }
    if cfg.review_on_complex && signals.tool_calls >= cfg.min_tool_calls.max(1) {
        reasons.push("complex turn");
    }
    if cfg.review_on_tool_errors && signals.tool_errors >= cfg.min_tool_errors.max(1) {
        reasons.push("repeated tool errors");
    }
    if signals.skills_used && cfg.review_on_skill_use {
        reasons.push("skill used");
    }
    if cfg.nudge_interval > 0 && turns_since >= cfg.nudge_interval {
        reasons.push("interval");
    }
    if reasons.is_empty() {
        None
    } else {
        Some(reasons.join(", "))
    }
}

#[derive(Debug, Clone, Default)]
pub struct ReviewOutcome {
    pub ran: bool,
    pub reason: String,
    pub summary: String,
    pub changes: Vec<String>,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub duration_ms: u64,
    pub review_session: Option<String>,
}

impl ReviewOutcome {
    pub fn did_save(&self) -> bool {
        !self.changes.is_empty()
    }

    pub fn notice(&self) -> String {
        if !self.ran {
            return format!("Learning review skipped: {}", self.summary);
        }
        if self.changes.is_empty() {
            format!("Learning review ({}) — nothing saved.", self.reason)
        } else {
            format!(
                "Learning review ({}) — {} change(s):\n{}",
                self.reason,
                self.changes.len(),
                self.changes
                    .iter()
                    .map(|c| format!("  • {c}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            )
        }
    }
}

pub struct ReviewJob {
    pub cfg: Arc<Config>,
    pub paths: Paths,
    pub cwd: PathBuf,
    pub sessions: Arc<SessionStore>,
    pub memory: Arc<Mutex<MemoryStore>>,
    pub skills: Arc<SkillsStore>,
    pub providers: Arc<ProviderChain>,
    pub parent_session: String,
    pub transcript: String,
    pub reason: String,
    pub approver: Option<Arc<dyn Approver>>,
    /// User-turn number in the parent session that triggered this review,
    /// recorded in the journal so `journey` can show what changed and why.
    pub trigger_turn: Option<usize>,
}

pub async fn run_review(job: ReviewJob) -> Result<ReviewOutcome> {
    let started = std::time::Instant::now();
    let Some(instruction) = review_instruction(&job.cfg) else {
        return Ok(ReviewOutcome {
            ran: false,
            reason: job.reason.clone(),
            summary: "memory and skills are both disabled".into(),
            duration_ms: started.elapsed().as_millis() as u64,
            ..Default::default()
        });
    };
    let transcript = truncate_head_tail(
        &job.transcript,
        job.cfg.learning.transcript_chars.max(5_000),
    );
    if transcript.trim().is_empty() {
        return Ok(ReviewOutcome {
            ran: false,
            reason: job.reason.clone(),
            summary: "empty transcript".into(),
            duration_ms: started.elapsed().as_millis() as u64,
            ..Default::default()
        });
    }

    let providers = match (
        job.cfg.learning.review_provider.as_deref(),
        job.cfg.learning.review_model.as_deref(),
    ) {
        (Some(provider), Some(model)) => Arc::new(build_named_chain(&job.cfg, provider, model)?),
        (None, Some(model)) => Arc::new(build_chain(&job.cfg, Some(model))?),
        _ => job.providers.clone(),
    };
    let model = providers.primary_model();
    let provider_name = providers.primary_provider();
    let review_session = job.sessions.create_session(
        &format!(
            "Learning review: {}",
            truncate_chars(&job.parent_session, 24)
        ),
        &model,
        &provider_name,
        &job.cwd,
        "review",
        Some(&job.parent_session),
    )?;
    job.sessions.append_message(
        &review_session.id,
        &Message::user(format!(
            "Learning review for session {} (trigger: {}).",
            job.parent_session, job.reason
        )),
    )?;

    let tools = ToolRegistry::for_review(&job.cfg);
    let tool_schemas = tools.schemas();
    let todos = job.sessions.todos(&review_session.id).unwrap_or_default();
    let ctx = ToolContext {
        paths: job.paths.clone(),
        cwd: job.cwd.clone(),
        session_id: review_session.id.clone(),
        cfg: job.cfg.clone(),
        viewed_skills: Arc::new(Mutex::new(HashSet::new())),
        sessions: job.sessions.clone(),
        memory: job.memory.clone(),
        skills: job.skills.clone(),
        todos: Arc::new(Mutex::new(todos)),
        autonomous: true,
        interactive: false,
        approver: job.approver.clone(),
        delegate: None,
        output: None,
        call_id: None,
        providers: Some(job.providers.clone()),
    };

    let mut messages = vec![Message::user(format!(
        "Here is the transcript of the session being reviewed:\n\n<transcript>\n{transcript}\n</transcript>\n\n{instruction}"
    ))];
    let mut outcome = ReviewOutcome {
        ran: true,
        reason: job.reason.clone(),
        review_session: Some(review_session.id.clone()),
        ..Default::default()
    };
    let mut final_text = String::new();
    let max_turns = job.cfg.learning.max_review_turns.max(1);

    for turn in 0..max_turns {
        let request = ChatRequest {
            model: model.clone(),
            system: REVIEW_SYSTEM_PROMPT.to_string(),
            messages: messages.clone(),
            tools: tool_schemas.clone(),
            max_tokens: 4_096,
            temperature: Some(0.2),
        };
        let estimated = estimate_request_tokens(&request.system, &request.messages);
        let window = providers.context_window();
        if estimated > window.saturating_sub(1_000) {
            return Err(anyhow!(
                "review transcript is too large for the model context (estimated {estimated} tokens, window {window})"
            ));
        }
        let response = match providers.complete(request).await {
            Ok(response) => response,
            Err(err) => {
                let _ = job.sessions.record_learning_event(
                    Some(&job.parent_session),
                    "review_error",
                    &format!("review provider failed: {err}"),
                    None,
                );
                return Err(err);
            }
        };
        outcome.prompt_tokens += response.response.usage.prompt_tokens;
        outcome.completion_tokens += response.response.usage.completion_tokens;
        let assistant = response.response;
        messages.push(Message {
            role: crate::message::Role::Assistant,
            content: assistant.content.clone(),
            tool_calls: if assistant.tool_calls.is_empty() {
                None
            } else {
                Some(assistant.tool_calls.clone())
            },
            tool_call_id: None,
            name: None,
            reasoning: assistant.reasoning.clone(),
        });
        if assistant.tool_calls.is_empty() {
            final_text = assistant.content;
            break;
        }
        if turn + 1 == max_turns {
            final_text = assistant.content;
            break;
        }
        let results = tools.execute_all(&assistant.tool_calls, &ctx).await;
        for (call, result) in assistant.tool_calls.iter().zip(results) {
            messages.push(Message::tool(call, result.to_message()));
        }
    }
    if final_text.trim().is_empty() {
        final_text = "Review finished without a summary.".into();
    }
    outcome.summary = final_text.trim().to_string();
    let _ = job.sessions.append_message(
        &review_session.id,
        &Message::assistant(outcome.summary.clone()),
    );

    let events = job
        .sessions
        .learning_events(200, Some(&review_session.id))
        .unwrap_or_default();
    let mut seen = HashSet::new();
    for event in events.iter().rev() {
        if !(event.kind.starts_with("memory_") || event.kind.starts_with("skill_")) {
            continue;
        }
        if seen.insert(event.summary.clone()) {
            outcome.changes.push(event.summary.clone());
        }
    }
    outcome.duration_ms = started.elapsed().as_millis() as u64;

    let summary_line = if outcome.changes.is_empty() {
        format!(
            "{} — nothing saved ({})",
            job.reason,
            truncate_chars(&outcome.summary, 200).replace('\n', " ")
        )
    } else {
        format!(
            "{} — {} change(s): {}",
            job.reason,
            outcome.changes.len(),
            outcome
                .changes
                .iter()
                .map(|c| truncate_chars(c, 120))
                .collect::<Vec<_>>()
                .join("; ")
        )
    };
    let detail = serde_json::json!({
        "trigger": job.reason,
        "trigger_turn": job.trigger_turn,
        "review_session": review_session.id,
        "changes": outcome.changes,
        "summary": outcome.summary,
        "prompt_tokens": outcome.prompt_tokens,
        "completion_tokens": outcome.completion_tokens,
        "duration_ms": outcome.duration_ms,
        "finished_at": now_rfc3339(),
    });
    let _ = job.sessions.record_learning_event(
        Some(&job.parent_session),
        "review",
        &summary_line,
        Some(&serde_json::to_string(&detail).unwrap_or_default()),
    );
    Ok(outcome)
}

/// Builds the transcript passed to the reviewer. Exposed for `/refine` and tests.
pub fn review_transcript(messages: &[Message], max_chars: usize) -> String {
    transcript_for_review(messages, max_chars)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn trigger_fires_on_correction_and_interval() {
        let cfg = Config::defaults().learning;
        let mut state = LearningState::default();
        let signals = ReviewSignals {
            correction: true,
            tool_calls: 0,
            tool_errors: 0,
            skills_used: false,
            user_turns: 1,
        };
        assert!(review_trigger(&cfg, &state, &signals).is_some());
        let signals = ReviewSignals {
            correction: false,
            tool_calls: 0,
            tool_errors: 0,
            skills_used: false,
            user_turns: cfg.nudge_interval + 1,
        };
        assert!(review_trigger(&cfg, &state, &signals).is_some());
        state.reviews = cfg.max_reviews_per_session;
        assert!(review_trigger(&cfg, &state, &signals).is_none());
    }

    #[test]
    fn cooldown_blocks_rapid_reviews() {
        let cfg = Config::defaults().learning;
        let state = LearningState {
            last_review_turn: 5,
            reviews: 1,
        };
        let signals = ReviewSignals {
            correction: true,
            tool_calls: 10,
            tool_errors: 5,
            skills_used: true,
            user_turns: 6,
        };
        assert!(review_trigger(&cfg, &state, &signals).is_none());
    }

    #[test]
    fn repeated_tool_errors_trigger_a_review() {
        let mut cfg = Config::defaults().learning;
        cfg.review_on_complex = false;
        cfg.review_on_correction = false;
        cfg.review_on_skill_use = false;
        cfg.nudge_interval = 0;
        let state = LearningState::default();
        let mut signals = ReviewSignals {
            tool_errors: cfg.min_tool_errors - 1,
            ..Default::default()
        };
        assert!(review_trigger(&cfg, &state, &signals).is_none());
        signals.tool_errors = cfg.min_tool_errors;
        let reason = review_trigger(&cfg, &state, &signals).unwrap();
        assert!(reason.contains("tool errors"));
        cfg.review_on_tool_errors = false;
        assert!(review_trigger(&cfg, &state, &signals).is_none());
    }

    #[test]
    fn prompts_fill_shared_blocks() {
        let cfg = Config::defaults();
        let prompt = review_instruction(&cfg).unwrap();
        assert!(prompt.contains("CLASS-LEVEL"));
        assert!(prompt.contains("TWO distinct stores"));
        assert!(!prompt.contains("LESSON_LAYER_BLOCK"));
        assert!(!prompt.contains("DO_NOT_CAPTURE_BLOCK"));
    }

    #[test]
    fn disabled_stores_disable_review() {
        let mut cfg = Config::defaults();
        cfg.memory.memory_enabled = false;
        cfg.memory.user_profile_enabled = false;
        cfg.skills.enabled = false;
        assert!(review_instruction(&cfg).is_none());
    }
}
