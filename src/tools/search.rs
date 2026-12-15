use super::{object_schema, resolve_path, Tool, ToolContext, ToolResult};
use crate::message::ToolSchema;
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use globset::{Glob, GlobMatcher};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;

pub struct SearchFilesTool;

#[async_trait]
impl Tool for SearchFilesTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema::new(
            "search_files",
            "Search file contents with a regular expression. Respects .gitignore and skips binary \
             files. Returns path:line: text. Use this before read_file when you do not know where \
             something lives.",
            object_schema(
                json!({
                    "pattern": {"type": "string", "description": "Rust/PCRE-style regular expression."},
                    "path": {"type": "string", "description": "Directory or file to search (default: working directory)."},
                    "include": {"type": "string", "description": "Optional glob filter, e.g. '*.rs' or 'src/**/*.ts'."},
                    "case_sensitive": {"type": "boolean", "description": "Match case-sensitively (default false)."},
                    "limit": {"type": "integer", "description": "Maximum matching lines (default 100, max 1000).", "minimum": 1}
                }),
                &["pattern"],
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
        match self.search(&args, ctx) {
            Ok(out) => ToolResult::ok(out),
            Err(err) => ToolResult::error(format!("{err:#}")),
        }
    }
}

impl SearchFilesTool {
    fn search(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let pattern = args
            .get("pattern")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("pattern is required"))?;
        if pattern.is_empty() {
            return Err(anyhow!("pattern must not be empty"));
        }
        let case_sensitive = args
            .get("case_sensitive")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(100)
            .clamp(1, 1_000) as usize;
        let re = regex::RegexBuilder::new(pattern)
            .case_insensitive(!case_sensitive)
            .build()
            .map_err(|e| anyhow!("invalid regular expression: {e}"))?;
        let raw_path = args.get("path").and_then(Value::as_str).unwrap_or(".");
        let root = resolve_path(&ctx.cwd, raw_path)?;
        if !root.exists() {
            return Err(anyhow!("{} does not exist", root.display()));
        }
        let include = match args.get("include").and_then(Value::as_str) {
            Some(glob) if !glob.trim().is_empty() => Some(
                Glob::new(glob.trim())
                    .map_err(|e| anyhow!("invalid include glob: {e}"))?
                    .compile_matcher(),
            ),
            _ => None,
        };
        let display_root = if root.is_dir() {
            root.clone()
        } else {
            root.parent().unwrap_or(Path::new(".")).to_path_buf()
        };

        let mut matches = Vec::new();
        let mut searched = 0usize;
        let mut truncated = false;
        for entry in walk_files(&root) {
            let path = entry;
            let rel = path.strip_prefix(&display_root).unwrap_or(&path);
            if let Some(include) = &include {
                if !matches_include(include, rel, &path) {
                    continue;
                }
            }
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            if meta.len() > 2 * 1024 * 1024 {
                continue;
            }
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            if bytes[..bytes.len().min(4_096)].contains(&0) {
                continue;
            }
            searched += 1;
            let text = String::from_utf8_lossy(&bytes);
            for (idx, line) in text.lines().enumerate() {
                if !re.is_match(line) {
                    continue;
                }
                let trimmed = line.trim_end();
                let preview = if trimmed.chars().count() > 400 {
                    format!("{}…", trimmed.chars().take(400).collect::<String>())
                } else {
                    trimmed.to_string()
                };
                matches.push(format!("{}:{}: {}", rel.display(), idx + 1, preview));
                if matches.len() >= limit {
                    truncated = true;
                    break;
                }
            }
            if truncated {
                break;
            }
        }

        let mut out = format!(
            "[searched {searched} files for /{pattern}/ — {} match{}]\n",
            matches.len(),
            if matches.len() == 1 { "" } else { "es" }
        );
        if matches.is_empty() {
            out.push_str("No matches. Try a shorter pattern, a different path, or remove the include filter.\n");
        } else {
            out.push_str(&matches.join("\n"));
            out.push('\n');
            if truncated {
                out.push_str("… match limit reached; narrow the search or raise limit.\n");
            }
        }
        Ok(out)
    }
}

fn walk_files(root: &Path) -> Vec<std::path::PathBuf> {
    if root.is_file() {
        return vec![root.to_path_buf()];
    }
    let mut out = Vec::new();
    for entry in ignore::WalkBuilder::new(root)
        .hidden(true)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .build()
        .filter_map(|entry| entry.ok())
    {
        if entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            let name = entry.file_name().to_string_lossy();
            if matches!(name.as_ref(), ".git" | "node_modules" | "target" | "dist") {
                continue;
            }
            out.push(entry.into_path());
        }
    }
    out
}

fn matches_include(include: &GlobMatcher, rel: &Path, full: &Path) -> bool {
    let rel_str = rel.to_string_lossy().replace('\\', "/");
    let name = full.file_name().unwrap_or_default();
    include.is_match(rel) || include.is_match(rel_str.as_str()) || include.is_match(name)
}

pub struct SymbolsTool;

#[async_trait]
impl Tool for SymbolsTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema::new(
            "symbols",
            "List definitions (functions, classes, structs, traits) in a source tree, from a \
             cached regex symbol index. Faster than search_files when you need to know what is \
             defined where. Optionally filter by name substring.",
            object_schema(
                json!({
                    "query": {"type": "string", "description": "Optional name substring filter (case-insensitive)."},
                    "path": {"type": "string", "description": "Directory to index (default: working directory)."},
                    "limit": {"type": "integer", "description": "Maximum symbols to return (default 100, max 500).", "minimum": 1},
                    "refresh": {"type": "boolean", "description": "Rebuild the index instead of using the cache."}
                }),
                &[],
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
        match self.run(&args, ctx) {
            Ok(out) => ToolResult::ok(out),
            Err(err) => ToolResult::error(format!("{err:#}")),
        }
    }
}

impl SymbolsTool {
    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let query = args.get("query").and_then(Value::as_str).unwrap_or("");
        let root = match args.get("path").and_then(Value::as_str) {
            Some(raw) if !raw.trim().is_empty() => resolve_path(&ctx.cwd, raw)?,
            _ => ctx.cwd.clone(),
        };
        if !root.is_dir() {
            return Err(anyhow!("{} is not a directory", root.display()));
        }
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(100)
            .clamp(1, 500) as usize;
        let refresh = args
            .get("refresh")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let symbols = crate::symbols::scan_cached(&ctx.paths, &root, refresh)?;
        Ok(crate::symbols::render(&symbols, query, limit))
    }
}
