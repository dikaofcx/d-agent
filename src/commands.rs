//! Custom slash commands: markdown prompt templates stored in
//! `<home>/commands/<name>.md` and `<project>/.d-agent/commands/<name>.md`.
//!
//! A command file may start with a tiny frontmatter block:
//!
//! ```text
//! ---
//! description: review the diff against main
//! ---
//! Review the current diff for correctness and test coverage.
//! Focus on: {{args}}
//! ```
//!
//! `{{args}}` is replaced with everything the user typed after the command
//! name. Without a placeholder, trailing arguments are appended as a final
//! paragraph. Commands never execute anything by themselves — expansion only
//! produces a prompt that goes through the normal, approved tool loop.

use crate::paths::Paths;
use anyhow::Result;
use std::path::PathBuf;

pub const ARGS_PLACEHOLDER: &str = "{{args}}";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomCommand {
    pub name: String,
    pub description: Option<String>,
    pub body: String,
    pub source: PathBuf,
}

impl CustomCommand {
    /// Expand the template for an invocation. Returns the prompt to send.
    pub fn expand(&self, args: &str) -> String {
        let args = args.trim();
        if self.body.contains(ARGS_PLACEHOLDER) {
            return self.body.replace(ARGS_PLACEHOLDER, args);
        }
        if args.is_empty() {
            return self.body.clone();
        }
        format!("{}\n\n{args}", self.body.trim_end())
    }
}

/// Project-level directory for command files, if a project is in use.
fn project_commands_dir() -> Option<PathBuf> {
    let cwd = std::env::current_dir().ok()?;
    let dir = cwd.join(".d-agent/commands");
    dir.is_dir().then_some(dir)
}

/// Collect every available command. A project command overrides a user
/// command with the same name.
pub fn discover(paths: &Paths) -> Vec<CustomCommand> {
    let mut dirs = Vec::new();
    if let Some(project) = project_commands_dir() {
        dirs.push(project);
    }
    let home = paths.commands_dir();
    if !dirs.contains(&home) {
        dirs.push(home);
    }
    discover_in(&dirs)
}

pub fn discover_in(dirs: &[PathBuf]) -> Vec<CustomCommand> {
    let mut commands: Vec<CustomCommand> = Vec::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("md") {
                continue;
            }
            let Some(name) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if !valid_name(name) {
                continue;
            }
            let Ok(raw) = std::fs::read_to_string(&path) else {
                continue;
            };
            let (description, body) = parse_frontmatter(&raw);
            if commands.iter().any(|c| c.name == name) {
                continue; // first writer wins: earlier dirs take precedence
            }
            commands.push(CustomCommand {
                name: name.to_string(),
                description,
                body,
                source: path,
            });
        }
    }
    commands.sort_by(|a, b| a.name.cmp(&b.name));
    commands
}

pub fn find(paths: &Paths, name: &str) -> Option<CustomCommand> {
    let name = name.trim().trim_start_matches('/').to_ascii_lowercase();
    discover(paths).into_iter().find(|c| c.name == name)
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Split an optional `---` frontmatter block. Only `description:` is read;
/// everything else in the block is ignored. Malformed frontmatter is treated
/// as body text.
fn parse_frontmatter(raw: &str) -> (Option<String>, String) {
    let trimmed = raw.trim_start();
    if !trimmed.starts_with("---") {
        return (None, raw.trim().to_string());
    }
    let Some(rest) = trimmed.strip_prefix("---") else {
        return (None, raw.trim().to_string());
    };
    let Some(end) = rest.find("\n---") else {
        return (None, raw.trim().to_string());
    };
    let block = &rest[..end];
    let body = rest[end + 4..].trim().to_string();
    let description = block
        .lines()
        .find_map(|line| line.strip_prefix("description:"))
        .map(|d| d.trim().trim_matches('"').trim_matches('\'').to_string())
        .filter(|d| !d.is_empty());
    (description, body)
}

/// Resolve a user prompt that may itself be `/command args …`.
pub fn resolve_prompt(paths: &Paths, prompt: &str) -> Result<String> {
    let trimmed = prompt.trim();
    if !trimmed.starts_with('/') {
        return Ok(prompt.to_string());
    }
    let (name, args) = trimmed
        .split_once(char::is_whitespace)
        .unwrap_or((trimmed, ""));
    match find(paths, name) {
        Some(cmd) => Ok(cmd.expand(args)),
        None => Ok(prompt.to_string()), // unknown slashes fall through to the model
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;

    fn write(dir: &Path, name: &str, content: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join(format!("{name}.md")), content).unwrap();
    }

    #[test]
    fn discovers_and_sorts_commands() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("commands");
        write(
            &dir,
            "review",
            "---\ndescription: review the diff\n---\nReview {{args}} carefully.",
        );
        write(&dir, "triage", "Find the root cause of {{args}}.");
        let paths = crate::paths::Paths::discover(Some(home.path().to_path_buf()), None).unwrap();
        let commands = discover(&paths);
        let names: Vec<_> = commands.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["review", "triage"]);
        assert_eq!(commands[0].description.as_deref(), Some("review the diff"));
        assert!(commands[1].description.is_none());
    }

    #[test]
    fn expand_replaces_args_and_appends_without_placeholder() {
        let cmd = CustomCommand {
            name: "review".into(),
            description: None,
            body: "Check {{args}} for regressions.".into(),
            source: PathBuf::from("review.md"),
        };
        assert_eq!(
            cmd.expand("the auth module"),
            "Check the auth module for regressions."
        );
        assert_eq!(cmd.expand("  "), "Check  for regressions.");

        let plain = CustomCommand {
            name: "triage".into(),
            description: None,
            body: "Find the root cause.".into(),
            source: PathBuf::from("triage.md"),
        };
        assert_eq!(plain.expand(""), "Find the root cause.");
        assert_eq!(
            plain.expand(" flaky test "),
            "Find the root cause.\n\nflaky test"
        );
    }

    #[test]
    fn malformed_frontmatter_stays_body() {
        let (description, body) = parse_frontmatter("---\nnot closed ever");
        assert!(description.is_none());
        assert!(body.starts_with("---"));
    }

    #[test]
    fn project_commands_override_home_commands() {
        // discover() lists the project dir first and the first definition of a
        // name wins, so a project command overrides its user-level counterpart.
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        write(&home.path().join("commands"), "fix", "HOME fix {{args}}");
        write(
            &project.path().join(".d-agent/commands"),
            "fix",
            "PROJECT fix {{args}}",
        );
        let dirs = vec![
            project.path().join(".d-agent/commands"),
            home.path().join("commands"),
        ];
        let commands = discover_in(&dirs);
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].body, "PROJECT fix {{args}}");
    }

    #[test]
    fn invalid_names_are_skipped() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("commands");
        write(&dir, "bad name", "x");
        write(&dir, "../escape", "x");
        write(&dir, "ok_name", "hello");
        write(&dir, "notes.txt", "ignored extension");
        let paths = crate::paths::Paths::discover(Some(home.path().to_path_buf()), None).unwrap();
        let names: Vec<_> = discover(&paths).iter().map(|c| c.name.clone()).collect();
        assert_eq!(names, ["ok_name"]);
    }

    #[test]
    fn resolve_prompt_expands_slash_invocations() {
        let home = tempfile::tempdir().unwrap();
        write(
            &home.path().join("commands"),
            "ship",
            "---\ndescription: t\n---\nShip it: {{args}}",
        );
        let paths = crate::paths::Paths::discover(Some(home.path().to_path_buf()), None).unwrap();
        let expanded = resolve_prompt(&paths, "/ship the release notes").unwrap();
        assert_eq!(expanded, "Ship it: the release notes");
        // Unknown slash and plain prompts pass through untouched.
        assert_eq!(resolve_prompt(&paths, "/nope args").unwrap(), "/nope args");
        assert_eq!(resolve_prompt(&paths, "plain text").unwrap(), "plain text");
    }
}
