use super::{object_schema, resolve_path, Tool, ToolContext, ToolResult};
use crate::config::ApprovalMode;
use crate::message::ToolSchema;
use crate::util::{atomic_write, truncate_head_tail};
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::fs;

const MAX_READ_BYTES: u64 = 4 * 1024 * 1024;

pub struct ReadFileTool;
pub struct WriteFileTool;
pub struct PatchTool;

fn is_probably_binary(bytes: &[u8]) -> bool {
    let sample = &bytes[..bytes.len().min(8_192)];
    sample.contains(&0)
}

fn numbered_lines(content: &str, offset: usize, limit: usize) -> (String, usize, usize) {
    let all: Vec<&str> = content.lines().collect();
    let total = all.len();
    let start = offset.saturating_sub(1).min(total);
    let end = (start + limit).min(total);
    let width = end.max(1).to_string().len();
    let mut out = String::new();
    for (idx, line) in all[start..end].iter().enumerate() {
        out.push_str(&format!(
            "{:>width$}\t{}\n",
            start + idx + 1,
            line,
            width = width
        ));
    }
    (out, start + 1, end)
}

#[async_trait]
impl Tool for ReadFileTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema::new(
            "read_file",
            "Read a text file from the local filesystem. Returns numbered lines. Use offset/limit \
             for large files; prefer search_files to locate the relevant section first.",
            object_schema(
                json!({
                    "path": {"type": "string", "description": "File path (relative to the working directory or absolute)."},
                    "offset": {"type": "integer", "description": "1-based line to start at (default 1).", "minimum": 1},
                    "limit": {"type": "integer", "description": "Maximum lines to return (default 400, max 5000).", "minimum": 1},
                    "max_chars": {"type": "integer", "description": "Optional character cap for the returned slice.", "minimum": 200}
                }),
                &["path"],
            ),
        )
    }

    fn toolset(&self) -> &'static str {
        "files"
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> ToolResult {
        match self.read(&args, ctx) {
            Ok(out) => ToolResult::ok(out),
            Err(err) => ToolResult::error(format!("{err:#}")),
        }
    }
}

impl ReadFileTool {
    fn read(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let raw = args
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("path is required"))?;
        let path = resolve_path(&ctx.cwd, raw)?;
        let meta = fs::metadata(&path).with_context(|| format!("stat {}", path.display()))?;
        if meta.is_dir() {
            return Err(anyhow!(
                "{} is a directory — use search_files with an include pattern to list files",
                path.display()
            ));
        }
        if meta.len() > MAX_READ_BYTES {
            return Err(anyhow!(
                "{} is {} bytes; refusing to load more than {} bytes. Use search_files or a shell command.",
                path.display(),
                meta.len(),
                MAX_READ_BYTES
            ));
        }
        let bytes = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        if is_probably_binary(&bytes) {
            return Err(anyhow!(
                "{} looks like a binary file (contains NUL bytes)",
                path.display()
            ));
        }
        let content = String::from_utf8_lossy(&bytes).to_string();
        let offset = args
            .get("offset")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .max(1) as usize;
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(400)
            .clamp(1, 5_000) as usize;
        let (body, first, last) = numbered_lines(&content, offset, limit);
        let total_lines = content.lines().count();
        let mut out = format!(
            "[{} — {} bytes, {} lines]\n",
            path.display(),
            bytes.len(),
            total_lines
        );
        if body.is_empty() {
            out.push_str("(no lines in the requested range)\n");
            return Ok(out);
        }
        out.push_str(&body);
        if last < total_lines {
            out.push_str(&format!(
                "… showing lines {first}-{last} of {total_lines}; call read_file again with offset={} to continue.\n",
                last + 1
            ));
        }
        let cap = args
            .get("max_chars")
            .and_then(Value::as_u64)
            .map(|v| v as usize)
            .unwrap_or(ctx.cfg.security.max_tool_output_chars);
        Ok(truncate_head_tail(&out, cap))
    }
}

#[async_trait]
impl Tool for WriteFileTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema::new(
            "write_file",
            "Create or overwrite a text file. Parent directories are created. Use patch for \
             targeted edits to an existing file.",
            object_schema(
                json!({
                    "path": {"type": "string", "description": "File path (relative to the working directory or absolute)."},
                    "content": {"type": "string", "description": "Full file content to write."}
                }),
                &["path", "content"],
            ),
        )
    }

    fn toolset(&self) -> &'static str {
        "files"
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> ToolResult {
        match self.write(&args, ctx) {
            Ok(out) => ToolResult::ok(out),
            Err(err) => ToolResult::error(format!("{err:#}")),
        }
    }
}

impl WriteFileTool {
    fn write(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let raw = args
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("path is required"))?;
        let content = args
            .get("content")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("content is required"))?;
        let path = resolve_path(&ctx.cwd, raw)?;
        if ctx.approval_mode() == ApprovalMode::All
            && !ctx.approve(&format!(
                "Write {} ({} bytes)?",
                path.display(),
                content.len()
            ))
        {
            return Err(anyhow!("write rejected by approval policy"));
        }
        let existed = path.exists();
        atomic_write(&path, content)?;
        Ok(format!(
            "{} {} ({} bytes)",
            if existed { "Overwrote" } else { "Created" },
            path.display(),
            content.len()
        ))
    }
}

#[async_trait]
impl Tool for PatchTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema::new(
            "patch",
            "Replace an exact text span in a file. By default old_string must appear exactly once. \
             Use replace_all=true to change every occurrence. Read the file first and copy the \
             exact text; failed patches show the closest context.",
            object_schema(
                json!({
                    "path": {"type": "string", "description": "File to edit."},
                    "old_string": {"type": "string", "description": "Exact text to replace (must be non-empty)."},
                    "new_string": {"type": "string", "description": "Replacement text. Empty deletes the span."},
                    "replace_all": {"type": "boolean", "description": "Replace every occurrence (default false)."},
                }),
                &["path", "old_string", "new_string"],
            ),
        )
    }

    fn toolset(&self) -> &'static str {
        "files"
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> ToolResult {
        match self.patch(&args, ctx) {
            Ok(out) => ToolResult::ok(out),
            Err(err) => ToolResult::error(format!("{err:#}")),
        }
    }
}

impl PatchTool {
    fn patch(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let raw = args
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("path is required"))?;
        let old = args
            .get("old_string")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("old_string is required"))?;
        let new = args
            .get("new_string")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("new_string is required"))?;
        if old.is_empty() {
            return Err(anyhow!("old_string must not be empty"));
        }
        let replace_all = args
            .get("replace_all")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let path = resolve_path(&ctx.cwd, raw)?;
        if ctx.approval_mode() == ApprovalMode::All
            && !ctx.approve(&format!("Patch {}?", path.display()))
        {
            return Err(anyhow!("patch rejected by approval policy"));
        }
        let content =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let count = content.matches(old).count();
        if count == 0 {
            return Err(anyhow!(
                "old_string not found in {}. Read the file and retry with exact text.",
                path.display()
            ));
        }
        if count > 1 && !replace_all {
            return Err(anyhow!(
                "old_string occurs {count} times in {} — include more surrounding context or set replace_all=true",
                path.display()
            ));
        }
        let updated = if replace_all {
            content.replace(old, new)
        } else {
            content.replacen(old, new, 1)
        };
        atomic_write(&path, &updated)?;
        Ok(format!(
            "Patched {} ({} replacement{})",
            path.display(),
            if replace_all { count } else { 1 },
            if replace_all && count != 1 { "s" } else { "" }
        ))
    }
}
