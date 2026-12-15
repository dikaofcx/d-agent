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
fn jsonl_reports_a_config_failure_in_stream() {
    let home = TempDir::new().unwrap();
    cli(&home)
        .args([
            "--provider",
            "ollama",
            "run",
            "--session",
            "ses_missing",
            "--jsonl",
            "hi",
        ])
        .assert()
        .code(1)
        .stdout(predicate::str::contains(r#""event":"error"#))
        .stdout(predicate::str::contains(r#""kind":"config"#))
        .stdout(predicate::str::contains(r#""event":"run.end"#));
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
        .stdout(predicate::str::contains("skills    8 installed"))
        .stdout(predicate::str::contains("mcp       0 server(s) configured"))
        .stdout(predicate::str::contains("platform  "))
        .stdout(predicate::str::contains("All checks passed"));
}

#[test]
fn completion_scripts_list_subcommands() {
    let home = TempDir::new().unwrap();
    for (shell, marker) in [
        ("bash", "complete -F _d_agent"),
        ("zsh", "#compdef d-agent"),
        ("fish", "complete -c d-agent"),
        ("powershell", "Register-ArgumentCompleter"),
    ] {
        cli(&home)
            .args(["completion", shell])
            .assert()
            .success()
            .stdout(predicate::str::contains(marker))
            .stdout(predicate::str::contains("sessions"));
    }
    cli(&home)
        .args(["completion", "tcsh"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("unsupported shell"));
}

#[test]
fn sessions_gc_dry_run_reports_json_and_keeps_sessions() {
    let home = TempDir::new().unwrap();
    cli(&home)
        .args(["sessions", "gc", "--dry-run", "--json"])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"sessions\": 0"))
        .stdout(predicate::str::contains("\"dry_run\": true"));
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
        .stdout(predicate::str::contains("session_search"))
        .stdout(predicate::str::contains("git_diff"));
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

#[test]
fn sessions_export_rejects_unknown_session() {
    let home = TempDir::new().unwrap();
    cli(&home)
        .args(["sessions", "export", "ses_missing"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("not found"));
    cli(&home)
        .args(["sessions", "export", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("--format"))
        .stdout(predicate::str::contains("--out"));
    cli(&home)
        .args(["sessions", "fork", "ses_missing"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("not found"));
}

#[test]
fn json_config_is_canonical() {
    let home = TempDir::new().unwrap();
    let output = cli(&home)
        .args(["config", "path"])
        .assert()
        .success()
        .get_output()
        .clone();
    let path = String::from_utf8(output.stdout).unwrap();
    assert!(path.trim().ends_with("dagent.json"));
    let text = std::fs::read_to_string(path.trim()).unwrap();
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["agent"]["name"], "D Agent");
    assert!(value["providers"]["openai"]["base_url"].is_string());
    assert!(!home.path().join("config.toml").exists());
}

#[test]
fn provider_add_list_and_remove() {
    let home = TempDir::new().unwrap();
    cli(&home)
        .args([
            "provider",
            "add",
            "acme",
            "--kind",
            "anthropic",
            "--base-url",
            "https://gateway.example.com",
            "--model",
            "claude-sonnet-4-5",
            "--api-key-env",
            "ACME_API_KEY",
            "--header",
            "X-Org: demo",
            "--set-default",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("Added provider 'acme'"))
        .stdout(predicate::str::contains(
            "Active model: acme/claude-sonnet-4-5",
        ));
    cli(&home)
        .args(["config", "get", "providers.acme.kind"])
        .assert()
        .success()
        .stdout(predicate::str::contains("anthropic"));
    cli(&home)
        .args(["config", "get", "providers.acme.headers.X-Org"])
        .assert()
        .success()
        .stdout(predicate::str::contains("demo"));
    cli(&home)
        .args(["provider", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("acme"))
        .stdout(predicate::str::contains("MISSING"));
    cli(&home)
        .args(["provider", "remove", "acme", "--yes"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "cannot remove the active provider",
        ));
    cli(&home)
        .args(["model", "openai/gpt-4o-mini"])
        .assert()
        .success();
    cli(&home)
        .args(["provider", "remove", "acme", "--yes"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Removed provider 'acme'"));
}

#[test]
fn tui_requires_an_interactive_terminal() {
    let home = TempDir::new().unwrap();
    cli(&home)
        .arg("tui")
        .assert()
        .failure()
        .stderr(predicate::str::contains("requires an interactive terminal"));
}

#[test]
fn gateway_help_documents_transport_options() {
    let home = TempDir::new().unwrap();
    cli(&home)
        .args(["gateway", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("token-env"))
        .stdout(predicate::str::contains("cors"))
        .stdout(predicate::str::contains("live-stream"))
        .stdout(predicate::str::contains("ephemeral port"));
}

#[test]
fn cron_add_list_pause_and_remove() {
    let home = TempDir::new().unwrap();
    cli(&home)
        .args([
            "cron",
            "add",
            "nightly",
            "--prompt",
            "run the tests",
            "--at",
            "02:30",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("Added cron job 'nightly'"));
    assert!(home.path().join("cron.json").exists());
    cli(&home)
        .args(["cron", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("nightly"))
        .stdout(predicate::str::contains("daily at 02:30"))
        .stdout(predicate::str::contains("enabled"));
    cli(&home)
        .args(["cron", "disable", "nightly"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Paused cron job 'nightly'"));
    cli(&home)
        .args(["cron", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("paused"));
    cli(&home)
        .args(["cron", "tick"])
        .assert()
        .success()
        .stdout(predicate::str::contains("No cron jobs are due"));
    cli(&home)
        .args(["cron", "remove", "nightly"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Removed cron job 'nightly'"));
    cli(&home)
        .args(["cron", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("No cron jobs yet"));
}

#[test]
fn cron_rejects_a_bad_schedule() {
    let home = TempDir::new().unwrap();
    cli(&home)
        .args(["cron", "add", "bad", "--prompt", "x", "--at", "25:99"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("HH:MM"));
    cli(&home)
        .args(["cron", "add", "bad", "--prompt", "x", "--every", "0"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("at least 1 second"));
}

#[test]
fn report_writes_a_self_contained_dashboard() {
    let home = TempDir::new().unwrap();
    let out = home.path().join("report.html");
    cli(&home)
        .args(["report", "--out", out.to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("Report written to"));
    let html = std::fs::read_to_string(&out).unwrap();
    assert!(html.starts_with("<!DOCTYPE html>"));
    assert!(html.contains("D Agent"));
    assert!(html.contains("Learning journal"));
    assert!(html.contains("Totals"));
    cli(&home)
        .args(["report", "--json"])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"sessions\""));
}

#[test]
fn mcp_list_without_servers_explains_how_to_add_one() {
    let home = TempDir::new().unwrap();
    cli(&home)
        .args(["mcp", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("No MCP servers configured"))
        .stdout(predicate::str::contains("mcp"));
    cli(&home)
        .args(["mcp", "test"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("no MCP servers configured"));
}

#[test]
fn memory_consolidate_dry_run_then_apply() {
    let home = TempDir::new().unwrap();
    cli(&home)
        .args(["memory", "add", "Cargo test is offline"])
        .assert()
        .success();
    cli(&home)
        .args(["memory", "add", "cargo   test is offline."])
        .assert()
        .success();
    cli(&home)
        .args(["memory", "consolidate"])
        .assert()
        .success()
        .stdout(predicate::str::contains("duplicate"))
        .stdout(predicate::str::contains(
            "exact duplicate(s) can be removed",
        ));
    cli(&home)
        .args(["memory", "consolidate", "--apply"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "removed 1 duplicate entry from memory",
        ));
    cli(&home)
        .args(["memory", "show"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Cargo test is offline"));
}

#[test]
fn listing_commands_support_json() {
    let home = TempDir::new().unwrap();
    let output = cli(&home)
        .args(["sessions", "list", "--json"])
        .assert()
        .success()
        .get_output()
        .clone();
    let sessions: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(sessions.as_array().unwrap().is_empty());

    let output = cli(&home)
        .args(["skills", "list", "--json"])
        .assert()
        .success()
        .get_output()
        .clone();
    let skills: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(skills
        .as_array()
        .unwrap()
        .iter()
        .any(|skill| skill["name"] == "d-agent-help"));
    assert!(skills[0]["source"].is_string());

    cli(&home)
        .args([
            "cron",
            "add",
            "nightly",
            "--prompt",
            "run the tests",
            "--every",
            "3600",
        ])
        .assert()
        .success();
    let output = cli(&home)
        .args(["cron", "list", "--json"])
        .assert()
        .success()
        .get_output()
        .clone();
    let jobs: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(jobs[0]["name"], "nightly");
    assert_eq!(jobs[0]["schedule"]["kind"], "every");
    assert!(jobs[0]["next_run"].is_string());

    let output = cli(&home)
        .args(["journey", "--json"])
        .assert()
        .success()
        .get_output()
        .clone();
    let events: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(events.as_array().is_some());

    let output = cli(&home)
        .args(["insights", "--json"])
        .assert()
        .success()
        .get_output()
        .clone();
    let insights: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(insights["sessions"], 0);
    assert!(insights["review_prompt_tokens"].is_u64());

    let output = cli(&home)
        .args(["--provider", "ollama", "doctor", "--json"])
        .assert()
        .success()
        .get_output()
        .clone();
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["failures"], 0);
    let checks = report["checks"].as_array().unwrap();
    assert!(checks.iter().any(|check| check["check"] == "database"));
    assert!(checks.iter().any(|check| check["check"] == "skills"));
    assert!(checks
        .iter()
        .any(|check| check["check"] == "provider:ollama"));
}

#[test]
fn config_show_redacts_literal_keys_and_auth_headers() {
    let home = TempDir::new().unwrap();
    cli(&home)
        .args([
            "config",
            "set",
            "providers.openai.api_key",
            r#""literal-secret-value""#,
        ])
        .assert()
        .success();
    cli(&home)
        .args([
            "config",
            "set",
            "providers.openai.headers.Authorization",
            r#""Bearer header-secret-value""#,
        ])
        .assert()
        .success();
    cli(&home)
        .arg("config")
        .arg("show")
        .assert()
        .success()
        .stdout(predicate::str::contains("literal-secret-value").not())
        .stdout(predicate::str::contains("header-secret-value").not())
        .stdout(predicate::str::contains("<redacted>"));
}

#[test]
fn personality_set_list_show_and_unset_roundtrip() {
    let home = TempDir::new().unwrap();
    cli(&home)
        .args(["personality", "set", "brief", "--text", "Be brief."])
        .assert()
        .success()
        .stdout(predicate::str::contains("and selected."));
    cli(&home)
        .args(["personality", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("brief (active)"));
    cli(&home)
        .args(["personality", "show", "brief"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Be brief."));
    cli(&home)
        .args(["config", "get", "agent.personality"])
        .assert()
        .success()
        .stdout(predicate::str::contains("brief"));
    cli(&home).args(["personality", "unset"]).assert().success();
    cli(&home)
        .args(["personality", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("active: (none"));
}

#[test]
fn setup_flags_write_provider_and_model() {
    let home = TempDir::new().unwrap();
    let mut cmd = cli(&home);
    cmd.env("MY_TEST_KEY", "present");
    cmd.args([
        "setup",
        "--provider",
        "openrouter",
        "--model",
        "meta/muse-ember-1.1:free",
        "--key-env",
        "MY_TEST_KEY",
    ])
    .assert()
    .success()
    .stdout(predicate::str::contains("Setup saved"))
    .stdout(predicate::str::contains("API key env MY_TEST_KEY: set"));
    cli(&home)
        .args(["model"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "openrouter/meta/muse-ember-1.1:free",
        ));
}

#[test]
fn import_agent_dry_run_writes_nothing_then_apply_copies() {
    let home = TempDir::new().unwrap();
    let source = home.path().join("openclaw-src");
    std::fs::create_dir_all(source.join("skills/demo")).unwrap();
    std::fs::write(source.join("SOUL.md"), "Imported soul.").unwrap();
    std::fs::write(source.join("skills/demo/SKILL.md"), "# Demo skill\n").unwrap();
    cli(&home)
        .args([
            "import-agent",
            "openclaw",
            "--source-dir",
            source.to_str().unwrap(),
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("dry run"));
    assert!(!home.path().join("SOUL.md").exists());
    cli(&home)
        .args([
            "import-agent",
            "openclaw",
            "--source-dir",
            source.to_str().unwrap(),
            "--apply",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("applied: soul"));
    let soul = std::fs::read_to_string(home.path().join("SOUL.md")).unwrap();
    assert!(soul.contains("Imported soul."));
    assert!(home
        .path()
        .join("skills/imports/openclaw/demo/SKILL.md")
        .exists());
}

#[test]
fn skills_install_from_local_file_and_directory() {
    let home = TempDir::new().unwrap();
    let work = home.path().join("src");
    std::fs::create_dir_all(work.join("cool-skill")).unwrap();
    std::fs::write(work.join("cool-skill/SKILL.md"), "# Cool\n\nBe cool.\n").unwrap();
    cli(&home)
        .args([
            "skills",
            "install",
            work.join("cool-skill").to_str().unwrap(),
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("Installed skill 'cool-skill'"));
    cli(&home)
        .args(["skills", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("cool-skill"));
    std::fs::write(work.join("loose.md"), "# Loose\n\nLoose body.\n").unwrap();
    cli(&home)
        .args(["skills", "install", work.join("loose.md").to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("Installed skill 'loose'"));
}

#[test]
fn docs_search_and_list_work_offline() {
    let home = TempDir::new().unwrap();
    cli(&home)
        .args(["docs", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("docs/CONFIG.md"));
    cli(&home)
        .args(["docs", "search", "approval", "audit"])
        .assert()
        .success()
        .stdout(predicate::str::contains("approvals.jsonl"));
    cli(&home)
        .args(["docs", "search", "--json", "telegram"])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"file\""));
}

#[test]
fn symbols_cli_lists_definitions_with_json_and_filter() {
    let home = TempDir::new().unwrap();
    let work = home.path().join("proj");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(
        work.join("lib.rs"),
        "pub fn build_index() {}\npub struct Widget;\nfn helper() {}\n",
    )
    .unwrap();
    cli(&home)
        .args(["symbols", "--root", work.to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("build_index"))
        .stdout(predicate::str::contains("Widget"));
    cli(&home)
        .args([
            "symbols",
            "build",
            "--root",
            work.to_str().unwrap(),
            "--json",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"name\": \"build_index\""));
    cli(&home)
        .args(["symbols", "nomatchxyz", "--root", work.to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("No symbols matching"));
}
