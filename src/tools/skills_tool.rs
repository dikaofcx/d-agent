use super::{lock, object_schema, Tool, ToolContext, ToolResult};
use crate::message::ToolSchema;
use crate::skills::ManageOutcome;
use crate::util::truncate_chars;
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::HashMap;

pub struct SkillsListTool;
pub struct SkillViewTool;
pub struct SkillManageTool;

#[async_trait]
impl Tool for SkillsListTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema::new(
            "skills_list",
            "List installed skills with their descriptions and usage statistics. Skills are \
             procedural memory loaded on demand. Filter by category or a search term.",
            object_schema(
                json!({
                    "category": {"type": "string", "description": "Only show this category."},
                    "query": {"type": "string", "description": "Only show skills whose name, description or tags contain this text."}
                }),
                &[],
            ),
        )
    }

    fn toolset(&self) -> &'static str {
        "skills"
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, _ctx: &ToolContext) -> ToolResult {
        match self.run(args, _ctx) {
            Ok(out) => out,
            Err(err) => ToolResult::error(format!("{err:#}")),
        }
    }
}

impl SkillsListTool {
    fn run(&self, args: Value, ctx: &ToolContext) -> Result<ToolResult> {
        let category = args
            .get("category")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let query = args
            .get("query")
            .and_then(Value::as_str)
            .map(|s| s.to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let stats: HashMap<String, _> = ctx
            .sessions
            .all_skill_stats()
            .unwrap_or_default()
            .into_iter()
            .map(|stat| (stat.name.clone(), stat))
            .collect();
        let mut skills = ctx.skills.list(&ctx.cwd);
        if let Some(category) = category {
            skills.retain(|s| s.category.eq_ignore_ascii_case(category));
        }
        if let Some(query) = &query {
            skills.retain(|s| {
                s.name.to_ascii_lowercase().contains(query)
                    || s.description.to_ascii_lowercase().contains(query)
                    || s.tags
                        .iter()
                        .any(|t| t.to_ascii_lowercase().contains(query))
            });
        }
        if skills.is_empty() {
            return Ok(ToolResult::ok(
                "No skills matched. Use an empty query for the full list, or create one with skill_manage.",
            ));
        }
        let mut out = format!("[{} skill(s)]\n", skills.len());
        let mut current_category = String::new();
        for skill in skills {
            if skill.category != current_category {
                current_category = skill.category.clone();
                out.push_str(&format!("\n## {current_category}\n"));
            }
            let stat = stats.get(&skill.name);
            let usage = stat
                .map(|s| format!("uses={} ok={} fail={}", s.uses, s.successes, s.failures))
                .unwrap_or_else(|| "unused".into());
            out.push_str(&format!(
                "- {} [{}] ({usage}) — {}\n",
                skill.name,
                skill.source.as_str(),
                truncate_chars(&skill.description, 160).replace('\n', " ")
            ));
            if let Some(tags) = (!skill.tags.is_empty()).then(|| skill.tags.join(", ")) {
                out.push_str(&format!("    tags: {tags}\n"));
            }
        }
        out.push_str("\nLoad a skill with skill_view(name).\n");
        Ok(ToolResult::ok(out))
    }
}

#[async_trait]
impl Tool for SkillViewTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema::new(
            "skill_view",
            "Load a skill's full SKILL.md (progressive disclosure level 1), or one support file \
             under references/, templates/, scripts/, assets/ or examples/ (level 2). Viewing a \
             skill is required before patching it in the same turn.",
            object_schema(
                json!({
                    "name": {"type": "string", "description": "Skill name, or a relative path if names are ambiguous."},
                    "file_path": {"type": "string", "description": "Optional support file path, e.g. references/api.md."}
                }),
                &["name"],
            ),
        )
    }

    fn toolset(&self) -> &'static str {
        "skills"
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> ToolResult {
        match self.run(args, ctx) {
            Ok(out) => out,
            Err(err) => ToolResult::error(format!("{err:#}")),
        }
    }
}

impl SkillViewTool {
    fn run(&self, args: Value, ctx: &ToolContext) -> Result<ToolResult> {
        let name = args
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("name is required"))?
            .trim();
        let file_path = args
            .get("file_path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let view = ctx.skills.view(name, file_path, &ctx.cwd)?;
        match file_path {
            Some(rel) => {
                let rel = rel.replace('\\', "/");
                let rel = rel.trim_start_matches("./");
                ctx.mark_viewed(&format!("{}:{}", view.meta.name, rel));
            }
            None => ctx.mark_viewed(&view.meta.name),
        }
        let _ = ctx.sessions.bump_skill_view(&view.meta.name);
        let mut out = format!(
            "[skill: {} — {} — v{} — source: {}]\nDescription: {}\nPath: {}\n",
            view.meta.name,
            view.meta.category,
            view.meta.version,
            view.meta.source.as_str(),
            view.meta.description,
            view.meta.skill_dir.display()
        );
        if !view.files.is_empty() {
            out.push_str("Support files (load with skill_view(name, file_path)):\n");
            for file in &view.files {
                out.push_str(&format!("  - {file}\n"));
            }
        }
        out.push_str("\n---\n\n");
        out.push_str(&view.content);
        Ok(ToolResult::ok(out))
    }
}

#[async_trait]
impl Tool for SkillManageTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema::new(
            "skill_manage",
            "Create or update skills. Operations are applied in order and stop at the first failure. \
             Actions: create (name + full SKILL.md content), patch/edit (read-before-write required; \
             old_string/new_string, or content to rewrite whole SKILL.md), write_file (support file \
             under references/templates/scripts/assets/examples), remove_file, delete. Prefer \
             updating a loaded skill or an existing umbrella over creating a narrow new skill. Never \
             delete a skill during a learning review.",
            object_schema(
                json!({
                    "operations": {
                        "type": "array",
                        "description": "Skill operations, applied in order.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "action": {"type": "string", "enum": ["create", "patch", "edit", "write_file", "remove_file", "delete"]},
                                "name": {"type": "string", "description": "Lowercase skill name."},
                                "content": {"type": "string", "description": "Full SKILL.md for create, or rewrite for patch."},
                                "category": {"type": "string", "description": "Optional category directory for a new skill."},
                                "old_string": {"type": "string", "description": "Exact text to replace for patch."},
                                "new_string": {"type": "string", "description": "Replacement text for patch."},
                                "replace_all": {"type": "boolean", "description": "Replace every occurrence (default false)."},
                                "file_path": {"type": "string", "description": "Relative support file path for write_file/remove_file."},
                                "file_content": {"type": "string", "description": "Support file content for write_file."}
                            },
                            "required": ["action", "name"],
                            "additionalProperties": false
                        }
                    }
                }),
                &["operations"],
            ),
        )
    }

    fn toolset(&self) -> &'static str {
        "skills"
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> ToolResult {
        match self.run(args, ctx) {
            Ok(out) => out,
            Err(err) => ToolResult::error(format!("{err:#}")),
        }
    }
}

impl SkillManageTool {
    fn run(&self, args: Value, ctx: &ToolContext) -> Result<ToolResult> {
        let operations = args
            .get("operations")
            .cloned()
            .ok_or_else(|| anyhow!("operations is required"))?;
        let ops = operations.as_array().ok_or_else(|| {
            anyhow!("operations must be an array (a single change is a list of one)")
        })?;
        if ops.is_empty() {
            return Err(anyhow!("operations must not be empty"));
        }
        if ctx.cfg.skills.write_approval && !ctx.autonomous {
            let preview = ops
                .iter()
                .map(|op| {
                    let action = op.get("action").and_then(Value::as_str).unwrap_or("?");
                    let name = op.get("name").and_then(Value::as_str).unwrap_or("?");
                    format!("{action}: {name}")
                })
                .collect::<Vec<_>>()
                .join("\n  ");
            if !ctx.approve(&format!(
                "Apply {} skill change(s)?\n  {preview}\n[y/N] ",
                ops.len()
            )) {
                return Ok(ToolResult::error(
                    "skill change rejected by approval policy",
                ));
            }
        }
        let mut viewed = lock(&ctx.viewed_skills);
        let outcome: ManageOutcome =
            ctx.skills
                .manage(&operations, &mut viewed, &ctx.cwd, ctx.autonomous);
        drop(viewed);

        for change in &outcome.changes {
            let kind = match change.kind.as_str() {
                "create" => "skill_create",
                "patch" => "skill_patch",
                "update" => "skill_update",
                "write_file" => "skill_write_file",
                "remove_file" => "skill_remove_file",
                "delete" => "skill_delete",
                other => other,
            };
            ctx.record_learning_event(
                kind,
                &format!("{}: {}", change.name, change.summary),
                Some(&serde_json::to_string(change).unwrap_or_default()),
            );
        }

        let payload = json!({
            "success": outcome.success,
            "messages": outcome.messages,
            "changes": outcome.changes,
            "warnings": outcome.warnings,
            "note": "The skills index in the running system prompt is frozen. New or changed skills \
                     can be loaded immediately with skill_view; the index refreshes in the next session."
        });
        Ok(ToolResult {
            output: serde_json::to_string_pretty(&payload).unwrap_or_else(|_| outcome.to_json()),
            is_error: !outcome.success,
        })
    }
}
