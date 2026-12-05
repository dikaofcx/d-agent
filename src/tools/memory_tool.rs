use super::{lock, object_schema, Tool, ToolContext, ToolResult};
use crate::memory::{MemoryOp, MemoryTarget};
use crate::message::ToolSchema;
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde_json::{json, Value};

pub struct MemoryTool;

#[async_trait]
impl Tool for MemoryTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema::new(
            "memory",
            "Save durable facts across sessions. Two stores: target='memory' for environment facts \
             and standing operational conventions; target='user' for who the user is, their \
             preferences and expectations. Batch related changes atomically. Entries are declarative \
             facts, not instructions. MEMORY.md is 2200 chars, USER.md is 1375 chars; when full, \
             consolidate in the same batch. The running prompt keeps its frozen snapshot; writes \
             apply to future sessions.",
            object_schema(
                json!({
                    "target": {
                        "type": "string",
                        "enum": ["memory", "user"],
                        "description": "Which store to modify."
                    },
                    "operations": {
                        "type": "array",
                        "description": "One or more operations. Applied atomically: if any fails, none are saved.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "action": {"type": "string", "enum": ["add", "patch", "remove"]},
                                "content": {"type": "string", "description": "New entry text for add; replacement span for patch."},
                                "old_text": {"type": "string", "description": "Unique substring identifying the entry for patch/remove."}
                            },
                            "required": ["action"],
                            "additionalProperties": false
                        }
                    }
                }),
                &["target", "operations"],
            ),
        )
    }

    fn toolset(&self) -> &'static str {
        "memory"
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> ToolResult {
        match self.run(args, ctx).await {
            Ok(result) => result,
            Err(err) => ToolResult::error(format!("{err:#}")),
        }
    }
}

impl MemoryTool {
    async fn run(&self, args: Value, ctx: &ToolContext) -> Result<ToolResult> {
        let target_raw = args
            .get("target")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("target is required ('memory' or 'user')"))?;
        let target = MemoryTarget::parse(target_raw)
            .ok_or_else(|| anyhow!("unknown target '{target_raw}'"))?;
        let ops_value = args
            .get("operations")
            .cloned()
            .or_else(|| args.get("operation").cloned())
            .ok_or_else(|| anyhow!("operations must be an array of objects"))?;
        let raw_ops: Vec<Value> = if let Some(items) = ops_value.as_array() {
            items.clone()
        } else if ops_value.is_object() {
            vec![ops_value]
        } else {
            return Err(anyhow!(
                "operations must be an array (a single change is a list of one)"
            ));
        };
        if raw_ops.is_empty() {
            return Err(anyhow!("operations must not be empty"));
        }
        let mut ops: Vec<MemoryOp> = Vec::with_capacity(raw_ops.len());
        for (idx, value) in raw_ops.iter().enumerate() {
            let mut op: MemoryOp = serde_json::from_value(value.clone())
                .map_err(|e| anyhow!("operation {}: {e}", idx + 1))?;
            op.action = op.action.trim().to_ascii_lowercase();
            ops.push(op);
        }

        if ctx.cfg.memory.write_approval && !ctx.autonomous {
            let preview = ops
                .iter()
                .map(|op| {
                    let text = op
                        .content
                        .as_deref()
                        .or(op.old_text.as_deref())
                        .unwrap_or("");
                    format!("{}: {}", op.action, crate::util::truncate_chars(text, 80))
                })
                .collect::<Vec<_>>()
                .join("\n  ");
            if !ctx.approve(&format!(
                "Save {} change(s) to {} memory?\n  {preview}\n[y/N] ",
                ops.len(),
                target.as_str()
            )) {
                return Ok(ToolResult::error(
                    "memory write rejected by approval policy",
                ));
            }
        }

        let old_entries = lock(&ctx.memory)
            .all_entries()
            .into_iter()
            .filter(|(t, _)| *t == target)
            .map(|(_, e)| e)
            .collect::<Vec<_>>();
        let apply = lock(&ctx.memory).apply_batch(target, &ops);

        if apply.success && apply.changed {
            for op in &ops {
                let action = op.action.as_str();
                if action == "add" {
                    let content = op.content.as_deref().unwrap_or("").trim();
                    if old_entries.iter().any(|e| e == content) {
                        continue;
                    }
                }
                let kind = format!(
                    "memory_{}",
                    if action == "patch" { "patch" } else { action }
                );
                let summary = match action {
                    "add" => format!(
                        "added to {}: {}",
                        target.as_str(),
                        crate::util::truncate_chars(op.content.as_deref().unwrap_or(""), 120)
                    ),
                    "patch" => format!(
                        "patched {} entry: {}",
                        target.as_str(),
                        crate::util::truncate_chars(op.old_text.as_deref().unwrap_or(""), 80)
                    ),
                    "remove" => format!(
                        "removed {} entry: {}",
                        target.as_str(),
                        crate::util::truncate_chars(op.old_text.as_deref().unwrap_or(""), 80)
                    ),
                    other => format!("{} on {}", other, target.as_str()),
                };
                let detail = serde_json::to_string(&json!({
                    "target": target.as_str(),
                    "operation": op,
                }))
                .unwrap_or_default();
                ctx.record_learning_event(&kind, &summary, Some(&detail));
            }
        }

        let payload = json!({
            "success": apply.success,
            "changed": apply.changed,
            "message": apply.message,
            "target": target.as_str(),
            "usage": apply.usage,
            "current_entries": apply.current_entries,
            "note": "The running system prompt keeps the previous memory snapshot; this change is \
                     loaded by the next session."
        });
        let output = serde_json::to_string_pretty(&payload)
            .unwrap_or_else(|_| format!("{{\"success\":{}}}", apply.success));
        Ok(ToolResult {
            output,
            is_error: !apply.success,
        })
    }
}
