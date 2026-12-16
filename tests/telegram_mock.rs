//! End-to-end Telegram channel test against a fake Bot API server.
//!
//! Spawns the real `d-agent channels telegram` binary with
//! `D_AGENT_TELEGRAM_API` pointed at a local axum server, feeds one
//! update, and asserts the fake server saw: setMyCommands registration,
//! a typing action, and a final `sendMessage` with `parse_mode: HTML`
//! and rendered markup (typing + Markdown rendering proven together).

use axum::{extract::State, routing::get, Json, Router};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

type Shared = (Arc<Mutex<Seen>>, Arc<Mutex<Vec<Value>>>);

#[derive(Default, Debug)]
struct Seen {
    commands: Option<Value>,
    typing: usize,
    messages: Vec<Value>,
    edits: usize,
}

async fn get_updates(
    State((seen, updates)): State<Shared>,
    axum::extract::Path(rest): axum::extract::Path<String>,
) -> Json<Value> {
    let method = rest.rsplit('/').next().unwrap_or("");
    if method == "getUpdates" {
        let mut pending = updates.lock().await;
        let batch = if pending.is_empty() {
            Vec::new()
        } else {
            vec![pending.remove(0)]
        };
        return Json(json!({"ok": true, "result": batch}));
    }
    let _ = seen;
    Json(json!({"ok": true, "result": true}))
}

async fn handler(
    State((seen, updates)): State<Shared>,
    axum::extract::Path(rest): axum::extract::Path<String>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let method = rest.rsplit('/').next().unwrap_or("").to_string();
    let mut seen = seen.lock().await;
    match method.as_str() {
        "setMyCommands" => {
            seen.commands = Some(body.clone());
            Json(json!({"ok": true, "result": true}))
        }
        "sendChatAction" => {
            if body["action"] == "typing" {
                seen.typing += 1;
            }
            Json(json!({"ok": true, "result": true}))
        }
        "sendMessage" => {
            seen.messages.push(body.clone());
            Json(json!({"ok": true, "result": {"message_id": 1001 + seen.messages.len()}}))
        }
        "editMessageText" => {
            seen.edits += 1;
            Json(json!({"ok": true, "result": true}))
        }
        "deleteMessage" | "setMessageReaction" => Json(json!({"ok": true, "result": true})),
        "getUpdates" => {
            let mut pending = updates.lock().await;
            let batch = if pending.is_empty() {
                Vec::new()
            } else {
                vec![pending.remove(0)]
            };
            Json(json!({"ok": true, "result": batch}))
        }
        _ => Json(json!({"ok": true, "result": true})),
    }
}

fn d_agent_binary() -> std::path::PathBuf {
    if let Ok(path) = std::env::var("CARGO_BIN_EXE_d-agent") {
        return std::path::PathBuf::from(path);
    }
    // Fallback when tests are built outside cargo's env: derive from the
    // test executable (target/<profile>/deps/<test> -> target/<profile>/d-agent).
    let exe = std::env::current_exe().expect("test executable path");
    let deps = exe.parent().expect("test executable directory");
    let profile_dir = deps.parent().expect("target profile directory");
    profile_dir.join("d-agent")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn telegram_channel_registers_typing_and_html_replies() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let updates = Arc::new(Mutex::new(Vec::new()));
    let state = (seen.clone(), updates.clone());
    let app = Router::new()
        .route("/{*rest}", get(get_updates).post(handler))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    {
        let mut queue = updates.lock().await;
        queue.push(json!({
            "update_id": 1,
            "message": {
                "message_id": 7,
                "date": 1,
                "chat": {"id": 424242, "type": "private"},
                "from": {"id": 424242, "is_bot": false, "first_name": "Test"},
                "text": "/status"
            }
        }));
    }

    let home = tempfile::TempDir::new().unwrap();
    let mut child = std::process::Command::new(d_agent_binary())
        .env("D_AGENT_HOME", home.path())
        .env("D_AGENT_LEARNING", "0")
        .env("NO_COLOR", "1")
        .env("TELEGRAM_BOT_TOKEN", "TEST:TOKEN")
        .env("D_AGENT_TELEGRAM_API", format!("http://{addr}"))
        .env_remove("OPENAI_API_KEY")
        .env_remove("D_AGENT_PROVIDER")
        .env_remove("D_AGENT_MODEL")
        .args(["--provider", "ollama", "channels", "telegram"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();

    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let mut ok = false;
    while std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let snapshot = seen.lock().await;
        if snapshot.commands.is_some() && !snapshot.messages.is_empty() {
            ok = true;
            break;
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    server.abort();

    let snapshot = seen.lock().await;
    assert!(
        ok,
        "channel never registered commands and replied: {snapshot:?}"
    );
    assert!(snapshot.commands.is_some(), "setMyCommands not called");
    let commands = snapshot.commands.as_ref().unwrap();
    let names: Vec<&str> = commands["commands"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["command"].as_str())
        .collect();
    assert!(names.contains(&"start"), "{names:?}");
    assert!(names.contains(&"status"), "{names:?}");
    assert!(
        snapshot.typing > 0,
        "typing indicator was never sent: {snapshot:?}"
    );
    let reply = snapshot.messages.last().unwrap();
    assert_eq!(reply["parse_mode"], "HTML", "{reply}");
    let text = reply["text"].as_str().unwrap_or("");
    assert!(text.contains("Session"), "{text}");
    assert!(text.contains("Model:"), "{text}");
}
