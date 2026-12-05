use assert_cmd::Command;
use predicates::prelude::*;
use tempfile::TempDir;

fn cli(home: &TempDir) -> Command {
    let mut cmd = Command::cargo_bin("d-agent").unwrap();
    cmd.env("D_AGENT_HOME", home.path())
        .env("NO_COLOR", "1")
        .env_remove("D_AGENT_PROVIDER")
        .env_remove("D_AGENT_MODEL")
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env("D_AGENT_LEARNING", "0");
    cmd
}

#[test]
fn version_and_help_work() {
    let home = TempDir::new().unwrap();
    cli(&home)
        .arg("--version")
        .assert()
        .success()
        .stdout(predicate::str::contains("d-agent"));
    cli(&home)
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("learns from every session"))
        .stdout(predicate::str::contains("sessions"))
        .stdout(predicate::str::contains("insights"));
}

#[test]
fn offline_doctor_checks_use_local_provider() {
    let home = TempDir::new().unwrap();
    cli(&home)
        .args(["--provider", "ollama", "doctor"])
        .assert()
        .success()
        .stdout(predicate::str::contains("FTS5 enabled"))
        .stdout(predicate::str::contains("skills    6 installed"))
        .stdout(predicate::str::contains("All checks passed"));
}

#[test]
fn memory_cli_roundtrip_persists_to_disk() {
    let home = TempDir::new().unwrap();
    cli(&home)
        .args(["memory", "add", "Workspace", "uses", "pnpm"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Saved to memory"));
    cli(&home)
        .args([
            "memory", "add", "--user", "User", "prefers", "short", "answers",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("Saved to user"));
    cli(&home)
        .arg("memory")
        .arg("show")
        .assert()
        .success()
        .stdout(predicate::str::contains("Workspace uses pnpm"))
        .stdout(predicate::str::contains("User prefers short answers"));
    assert!(home.path().join("memories/MEMORY.md").exists());
    assert!(home.path().join("memories/USER.md").exists());
}

#[test]
fn skills_are_seeded_and_viewable() {
    let home = TempDir::new().unwrap();
    cli(&home)
        .args(["skills", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("d-agent-help"))
        .stdout(predicate::str::contains("systematic-debugging"));
    cli(&home)
        .args(["skills", "view", "d-agent-help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("SKILL.md"))
        .stdout(predicate::str::contains("D Agent"))
        .stdout(predicate::str::contains("When to Use"))
        .stdout(predicate::str::contains("skill_view"));
}

#[test]
fn config_roundtrip_and_tools_listing() {
    let home = TempDir::new().unwrap();
    cli(&home)
        .args(["config", "set", "ui.show_tool_args", "true"])
        .assert()
        .success()
        .stdout(predicate::str::contains("ui.show_tool_args = true"));
    cli(&home)
        .args(["config", "get", "ui.show_tool_args"])
        .assert()
        .success()
        .stdout(predicate::str::contains("true"));
    cli(&home)
        .arg("tools")
        .assert()
        .success()
        .stdout(predicate::str::contains("read_file"))
        .stdout(predicate::str::contains("memory"))
        .stdout(predicate::str::contains("skill_manage"))
        .stdout(predicate::str::contains("session_search"));
}

#[test]
fn empty_history_commands_succeed() {
    let home = TempDir::new().unwrap();
    cli(&home)
        .args(["sessions", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("No sessions yet"));
    cli(&home)
        .arg("journey")
        .assert()
        .success()
        .stdout(predicate::str::contains("No learning events yet"));
    cli(&home)
        .arg("insights")
        .assert()
        .success()
        .stdout(predicate::str::contains("learning reviews"));
}
