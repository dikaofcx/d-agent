use super::{object_schema, Tool, ToolContext, ToolResult};
use crate::message::ToolSchema;
use async_trait::async_trait;
use serde_json::{json, Value};

pub struct DelegateTool;

#[async_trait]
impl Tool for DelegateTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema::new(
            "delegate_task",
            "Delegate a self-contained subtask to a child agent in the same workspace. The child \
             starts with fresh context, can use the standard tools, and returns a final report. Use \
             this for independent research or exploration; do not delegate the whole user request.",
            object_schema(
                json!({
                    "goal": {"type": "string", "description": "A complete, standalone instruction for the child."},
                    "context": {"type": "string", "description": "Background the child needs: paths, constraints, what has been tried."}
                }),
                &["goal"],
            ),
        )
    }

    fn toolset(&self) -> &'static str {
        "delegate"
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> ToolResult {
        self.run(args, ctx).await
    }
}

impl DelegateTool {
    async fn run(&self, args: Value, ctx: &ToolContext) -> ToolResult {
        let goal = match args.get("goal").and_then(Value::as_str) {
            Some(goal) if !goal.trim().is_empty() => goal.trim(),
            _ => return ToolResult::error("goal is required"),
        };
        let context = args.get("context").and_then(Value::as_str);
        let Some(runner) = &ctx.delegate else {
            return ToolResult::error(
                "delegation is not available in this context (review and sub-agent sessions disable it)",
            );
        };
        match runner.run(goal, context, ctx).await {
            Ok(report) => {
                if report.trim().is_empty() {
                    ToolResult::error("child agent returned an empty report")
                } else {
                    ToolResult::ok(format!("[child agent report]\n{report}"))
                }
            }
            Err(err) => ToolResult::error(format!("delegated task failed: {err:#}")),
        }
    }
}
