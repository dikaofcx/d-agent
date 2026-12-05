---
name: skill-authoring
description: Write class-level skills with triggers, steps, and pitfalls
version: 1.0.0
metadata:
  d-agent:
    category: general
    tags: [skills, learning, documentation]
---

# Skill Authoring

## When to Use
Use when creating or patching a skill, when a workflow will be repeated, or when the learning review asks how to encode a lesson.

## Procedure
1. **Choose the class, not the incident.** A skill name describes a kind of work (`deploy-staging`, `postgres-migrations`), never a date, PR number, error string, or "fix-x-today".
2. **Check for an umbrella first.** Run `skills_list`, then `skill_view` on likely matches. Patching the skill that was in play beats creating a near-duplicate.
3. **Write the trigger.** The description must be under 60 characters and start with the situation where the skill applies. Future sessions scan descriptions, not bodies.
4. **Write the procedure in execution order.** Concrete commands and tool calls, decision points, and the expected result after each step. Attach each pitfall to the step it affects.
5. **State the why once.** A pitfall should be a general rule plus one clause explaining the mechanism. Example: "Run migrations inside a transaction — partial DDL leaves the schema version ahead of the tables."
6. **Use references for depth.** Put decision tables, long API notes, or per-provider quirks in `references/<topic>.md`, not in SKILL.md. Add one pointer line in SKILL.md.
7. **Read before patching.** `skill_view(name)` (and `skill_view(name, file_path)` for an existing support file) is required before an edit. Base the patch on the current text.
8. **Patch, do not append corrections.** Replace the sentence that was wrong. Never stack "UPDATE: actually..." paragraphs.

## Format

```markdown
---
name: lower-case-hyphen-name
description: Under 60 chars, starts with the trigger
version: 1.0.0
metadata:
  d-agent:
    category: engineering
    tags: [topic]
---

# Title

## When to Use
## Procedure
## Pitfalls
## Verification
```

## Pitfalls
- A skill full of incident narration is a log, not a procedure.
- Repeating what AGENTS.md or the tool schema already teaches wastes context.
- One references file per session causes sprawl; extend an existing topical file.
- Never write "tool X is broken" as a permanent rule. Capture the fix or setup step instead.
- Do not store secrets, tokens, or user-specific private data in a skill.

## Verification
- Load the skill fresh with `skill_view` and follow it without outside context. If a step is ambiguous, patch it now.
- Confirm the description still fits the index budget and the body stays under ~24k characters.
