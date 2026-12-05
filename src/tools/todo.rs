use super::{lock, object_schema, Tool, ToolContext, ToolResult};
use crate::message::ToolSchema;
use crate::session::TodoItem;
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde_json::{json, Value};

pub struct TodoTool;

#[async_trait]
impl Tool for TodoTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema::new(
            "todo",
            "Maintain the task list for this session. Use it for multi-step work so progress is \
             visible and steps are not dropped. Status: pending, in_progress, completed, cancelled. \
             By default the list replaces the previous list; set merge=true to update by id.",
            object_schema(
                json!({
                    "todos": {
                        "type": "array",
                        "description": "The task list.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": {"type": "string", "description": "Stable id; generated if omitted."},
                                "content": {"type": "string", "description": "What needs to be done."},
                                "status": {"type": "string", "enum": ["pending", "in_progress", "completed", "cancelled"]}
                            },
                            "required": ["content"],
                            "additionalProperties": false
                        }
                    },
                    "merge": {"type": "boolean", "description": "Merge by id instead of replacing (default false)."}
                }),
                &["todos"],
            ),
        )
    }

    fn toolset(&self) -> &'static str {
        "todo"
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> ToolResult {
        match self.run(args, ctx) {
            Ok(out) => out,
            Err(err) => ToolResult::error(format!("{err:#}")),
        }
    }
}

impl TodoTool {
    fn run(&self, args: Value, ctx: &ToolContext) -> Result<ToolResult> {
        let items = args
            .get("todos")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("todos must be an array"))?;
        let merge = args.get("merge").and_then(Value::as_bool).unwrap_or(false);
        let mut parsed = Vec::with_capacity(items.len());
        for (idx, item) in items.iter().enumerate() {
            let content = item
                .get("content")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .ok_or_else(|| anyhow!("todos[{}].content is required", idx))?;
            let id = item
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| (idx + 1).to_string());
            let status = item
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("pending")
                .to_string();
            if !matches!(
                status.as_str(),
                "pending" | "in_progress" | "completed" | "cancelled"
            ) {
                return Err(anyhow!(
                    "todos[{}].status must be pending, in_progress, completed or cancelled",
                    idx
                ));
            }
            parsed.push(TodoItem {
                id,
                content: content.to_string(),
                status,
            });
        }

        let final_list = if merge {
            let mut current = lock(&ctx.todos).clone();
            for item in parsed {
                if let Some(existing) = current.iter_mut().find(|t| t.id == item.id) {
                    *existing = item;
                } else {
                    current.push(item);
                }
            }
            current
        } else {
            parsed
        };
        ctx.sessions.set_todos(&ctx.session_id, &final_list)?;
        ctx.add_todo_state(final_list.clone());

        let done = final_list
            .iter()
            .filter(|t| t.status == "completed")
            .count();
        let active = final_list
            .iter()
            .filter(|t| t.status == "in_progress")
            .count();
        let mut out = format!(
            "[todos: {}/{} complete{}]\n",
            done,
            final_list.len(),
            if active > 0 {
                format!(", {active} in progress")
            } else {
                String::new()
            }
        );
        for todo in &final_list {
            let (mark, label) = match todo.status.as_str() {
                "completed" => ("[x]", "completed"),
                "in_progress" => ("[>]", "in progress"),
                "cancelled" => ("[-]", "cancelled"),
                _ => ("[ ]", "pending"),
            };
            out.push_str(&format!("{mark} {} ({} — {label})", todo.id, todo.content));
            out.push('\n');
        }
        if final_list.is_empty() {
            out.push_str("(empty task list)\n");
        }
        Ok(ToolResult::ok(out))
    }
}
