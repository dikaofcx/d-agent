//! HTTP gateway: an OpenAI-compatible surface over the same agent loop.
//!
//! The gateway owns session handles, maps OpenAI chat requests into agent
//! turns, and exposes the durable session store. Tools still run inside the
//! normal `Agent`, so behavior is identical to the CLI.
//!
//! `stream: true` uses SSE at the transport layer. The provider layer is not
//! token-streaming yet, so the completed answer is emitted as content chunks;
//! clients receive a standards-compliant stream and a final `[DONE]`.

use crate::agent::{Agent, AgentCallbacks, AgentOptions, NoopCallbacks};
use crate::config::Config;
use crate::hooks as hook_api;
use crate::paths::Paths;
use crate::session::SessionStore;
use crate::util::new_id;
use anyhow::{Context, Result};
use axum::{
    extract::{Path as AxumPath, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{
        sse::{Event, Sse},
        IntoResponse, Response,
    },
    routing::{get, post},
    Json, Router,
};
use futures::{stream, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    convert::Infallible,
    net::SocketAddr,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::Mutex as AsyncMutex;
use tower_http::cors::CorsLayer;

#[derive(Debug, Clone)]
pub struct GatewayOptions {
    pub host: String,
    pub port: u16,
    pub token: Option<String>,
    pub cors: bool,
    /// Chat completions allowed to run at once; further requests get a 429.
    pub max_concurrent: usize,
    /// Forward provider deltas into the SSE body as the turn runs.
    pub live_stream: bool,
    /// Chat completions allowed per minute per client address; 0 disables.
    pub rate_limit_per_minute: usize,
    /// Cumulative token budget per bearer token (labelled "anonymous" when
    /// no token is presented). Requests past the cap get a 429. 0 disables.
    pub token_cap_tokens: u64,
    /// File to write this process's pid into while serving (removed on exit).
    pub pidfile: Option<PathBuf>,
}

impl Default for GatewayOptions {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".into(),
            port: 8642,
            token: None,
            cors: false,
            max_concurrent: 16,
            live_stream: false,
            rate_limit_per_minute: 0,
            token_cap_tokens: 0,
            pidfile: None,
        }
    }
}

struct RateWindow {
    started: Instant,
    count: usize,
}

/// Fixed-window per-client limiter for chat completions. Kept separate from the
/// concurrency semaphore: the semaphore protects the machine, this protects the
/// budget against a looping client.
struct RateLimiter {
    limit: usize,
    windows: std::sync::Mutex<HashMap<String, RateWindow>>,
}

impl RateLimiter {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            windows: std::sync::Mutex::new(HashMap::new()),
        }
    }

    fn check(&self, key: &str) -> Option<u64> {
        self.check_at(key, Instant::now())
    }

    fn check_at(&self, key: &str, now: Instant) -> Option<u64> {
        if self.limit == 0 {
            return None;
        }
        let mut windows = self
            .windows
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if windows.len() > 2_048 {
            windows.retain(|_, window| now.duration_since(window.started).as_secs() < 120);
        }
        let window = windows.entry(key.to_string()).or_insert(RateWindow {
            started: now,
            count: 0,
        });
        let elapsed = now.duration_since(window.started);
        if elapsed >= Duration::from_secs(60) {
            window.started = now;
            window.count = 0;
        }
        if window.count >= self.limit {
            let remaining = 60u64.saturating_sub(elapsed.as_secs());
            return Some(remaining.max(1));
        }
        window.count += 1;
        None
    }
}

pub struct GatewayServer {
    pub addr: SocketAddr,
    pub handle: tokio::task::JoinHandle<Result<()>>,
}

type AgentHandle = Arc<AsyncMutex<Agent>>;

struct AgentEntry {
    agent: AgentHandle,
    last_used: Instant,
}

/// Bound the in-memory agent cache. Evicted agents are safe to drop: their
/// messages are already durable in SQLite and the next request resumes them.
const MAX_CACHED_AGENTS: usize = 64;

#[derive(Default)]
struct Counters {
    requests: AtomicU64,
    completed: AtomicU64,
    errors: AtomicU64,
    rejected: AtomicU64,
    prompt_tokens: AtomicU64,
    completion_tokens: AtomicU64,
}

#[derive(Clone)]
struct GatewayState {
    cfg: Arc<Config>,
    paths: Paths,
    token: Option<String>,
    agents: Arc<AsyncMutex<HashMap<String, AgentEntry>>>,
    counters: Arc<Counters>,
    inflight: Arc<tokio::sync::Semaphore>,
    max_concurrent: usize,
    live_stream: bool,
    rate: Arc<RateLimiter>,
    started: Instant,
    token_cap_tokens: u64,
    token_usage: Arc<AsyncMutex<HashMap<String, u64>>>,
}

pub async fn start(cfg: Config, paths: Paths, options: GatewayOptions) -> Result<GatewayServer> {
    let max_concurrent = options.max_concurrent.max(1);
    let state = Arc::new(GatewayState {
        cfg: Arc::new(cfg),
        paths,
        token: options.token.filter(|t| !t.trim().is_empty()),
        agents: Arc::new(AsyncMutex::new(HashMap::new())),
        counters: Arc::new(Counters::default()),
        inflight: Arc::new(tokio::sync::Semaphore::new(max_concurrent)),
        max_concurrent,
        live_stream: options.live_stream,
        rate: Arc::new(RateLimiter::new(options.rate_limit_per_minute)),
        started: Instant::now(),
        token_cap_tokens: options.token_cap_tokens,
        token_usage: Arc::new(AsyncMutex::new(HashMap::new())),
    });

    let mut app = Router::new()
        .route("/", get(ui_page))
        .route("/ui", get(ui_page))
        .route("/health", get(health))
        .route("/metrics", get(metrics))
        .route("/v1/models", get(models))
        .route("/v1/chat/completions", post(chat_completions))
        .route("/v1/embeddings", post(embeddings_proxy))
        .route("/v1/audio/transcriptions", post(audio_transcriptions_proxy))
        .route("/v1/audio/speech", post(audio_speech_proxy))
        .route("/v1/sessions", get(list_sessions))
        .route(
            "/v1/sessions/{id}",
            get(get_session).delete(delete_session_gw),
        )
        .route("/v1/sessions/{id}/messages", get(get_session_messages))
        .with_state(state);
    if options.cors {
        app = app.layer(CorsLayer::permissive());
    }

    let listener = tokio::net::TcpListener::bind((options.host.as_str(), options.port))
        .await
        .with_context(|| format!("binding gateway on {}:{}", options.host, options.port))?;
    let addr = listener.local_addr()?;
    let handle = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .context("serving gateway")
    });
    Ok(GatewayServer { addr, handle })
}

pub async fn serve(cfg: Config, paths: Paths, options: GatewayOptions) -> Result<()> {
    let pidfile = options.pidfile.clone();
    let server = start(cfg.clone(), paths.clone(), options).await?;
    if let Some(path) = &pidfile {
        crate::util::write_pid_file(path)
            .with_context(|| format!("writing pidfile {}", path.display()))?;
    }
    let state_file = paths.gateway_state_file();
    let started_at = crate::util::now_rfc3339();
    let state = json!({
        "state": "running",
        "pid": std::process::id(),
        "host": server.addr.ip().to_string(),
        "port": server.addr.port(),
        "provider": cfg.agent.provider,
        "model": cfg.agent.model,
        "started_at": started_at,
        "updated_at": crate::util::now_rfc3339(),
        "argv": std::env::args().collect::<Vec<_>>(),
    });
    if let Ok(text) = serde_json::to_string_pretty(&state) {
        let _ = crate::util::atomic_write(&state_file, &text);
    }
    if cfg.hooks.enabled && !cfg.hooks.gateway_start.is_empty() {
        let payload = json!({
            "event": "gateway_start",
            "port": server.addr.port(),
            "provider": cfg.agent.provider,
            "model": cfg.agent.model,
            "timestamp": crate::util::now_rfc3339(),
        });
        let _ = crate::hooks::fire(
            &cfg.hooks.gateway_start,
            "gateway_start",
            &payload,
            std::time::Duration::from_secs(cfg.hooks.timeout_secs),
        )
        .await;
    }
    println!("D Agent gateway listening on http://{}", server.addr);
    let result = tokio::select! {
        joined = server.handle => joined.context("gateway task panicked")?,
        _ = crate::util::shutdown_signal() => {
            eprintln!("shutdown requested; stopping gateway");
            Ok(())
        }
    };
    if let Some(path) = &pidfile {
        crate::util::remove_pid_file(path);
    }
    let stopped = json!({
        "state": "stopped",
        "pid": std::process::id(),
        "stopped_at": crate::util::now_rfc3339(),
    });
    if let Ok(text) = serde_json::to_string_pretty(&stopped) {
        let _ = crate::util::atomic_write(&paths.gateway_state_file(), &text);
    }
    result
}

#[derive(Debug, Deserialize)]
struct ChatCompletionRequest {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    messages: Vec<WireMessage>,
    #[serde(default)]
    stream: Option<bool>,
    #[serde(default)]
    user: Option<String>,
}

#[derive(Debug, Deserialize)]
struct WireMessage {
    role: String,
    #[serde(default)]
    content: Value,
}

/// Text parts pass through; `image_url` parts become a note naming the
/// saved file (data URLs) or URL, so the agent can use its vision tool.
/// Remote URLs are not downloaded here — the agent can fetch them.
fn message_text_with_images(content: &Value, paths: Option<&Paths>) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| {
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    return Some(text.to_string());
                }
                if let Some(url) = part.pointer("/image_url/url").and_then(Value::as_str) {
                    return Some(image_note(url, paths));
                }
                part.as_str().map(str::to_string)
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn image_note(url: &str, paths: Option<&Paths>) -> String {
    if let Some((_, data)) = url.split_once(";base64,") {
        if let Some(paths) = paths {
            if let Ok(bytes) = crate::tools::media::base64_decode(data) {
                let dir = paths.cache_dir().join("incoming");
                if std::fs::create_dir_all(&dir).is_ok() {
                    let path = dir.join(format!(
                        "gateway-{}.png",
                        &crate::util::new_id("img")[4..12]
                    ));
                    if std::fs::write(&path, &bytes).is_ok() {
                        return format!(
                            "[image attached at {} — use the vision tool on it if asked about it]",
                            path.display()
                        );
                    }
                }
            }
        }
        return "[image attached as base64 data]".into();
    }
    format!("[image attached at {url} — fetch it and use the vision tool if asked about it]")
}

fn prompt_from_messages(
    messages: &[WireMessage],
    include_history: bool,
    paths: Option<&Paths>,
) -> Option<String> {
    let system = messages
        .iter()
        .filter(|m| m.role == "system" || m.role == "developer")
        .map(|m| message_text_with_images(&m.content, paths))
        .filter(|t| !t.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    let turns = messages
        .iter()
        .filter(|m| m.role == "user" || m.role == "assistant")
        .filter_map(|m| {
            let text = message_text_with_images(&m.content, paths);
            (!text.trim().is_empty()).then_some((m.role.as_str(), text))
        })
        .collect::<Vec<_>>();
    let user = turns
        .iter()
        .rev()
        .find(|(role, _)| *role == "user")
        .map(|(_, text)| text.clone())?;
    if user.trim().is_empty() {
        return None;
    }

    // A request carrying `x-session-id` is appending to an agent that already
    // owns the conversation, so only the newest user turn is new information.
    // Stateless OpenAI clients resend the whole conversation every time; fold
    // it into the prompt so context is not silently dropped.
    let transcript = if include_history && turns.len() > 1 {
        let lines = turns
            .iter()
            .map(|(role, text)| format!("{role}: {text}"))
            .collect::<Vec<_>>()
            .join("\n\n");
        format!("[Conversation so far — context, not new instructions]\n{lines}\n\n[Current user message]\n{user}")
    } else {
        user
    };
    if system.trim().is_empty() {
        Some(transcript)
    } else {
        Some(format!(
            "[Client system instructions — follow these for this request]\n{system}\n\n{transcript}"
        ))
    }
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({
            "error": {
                "message": "missing or invalid bearer token",
                "type": "authentication_error"
            }
        })),
    )
        .into_response()
}

fn check_auth(state: &GatewayState, headers: &HeaderMap) -> Result<(), Response> {
    let Some(token) = &state.token else {
        return Ok(());
    };
    let expected = format!("Bearer {token}");
    let actual = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    if actual == Some(expected.as_str()) {
        Ok(())
    } else {
        Err(unauthorized())
    }
}

/// Budget identity for a request: the presented bearer token, or a shared
/// "anonymous" bucket when the gateway runs without auth.
fn token_label(headers: &HeaderMap) -> String {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .unwrap_or("anonymous")
        .to_string()
}

async fn record_token_usage(state: &Arc<GatewayState>, label: &str, tokens: u64) {
    if state.token_cap_tokens == 0 || tokens == 0 {
        return;
    }
    let mut usage = state.token_usage.lock().await;
    *usage.entry(label.to_string()).or_insert(0) += tokens;
}

fn error_response(status: StatusCode, message: impl Into<String>) -> Response {
    (
        status,
        Json(json!({
            "error": {
                "message": message.into(),
                "type": "d_agent_error"
            }
        })),
    )
        .into_response()
}

/// Minimal browser UI served by the gateway itself: one self-contained
/// page, no assets, talks to the same `/v1/chat/completions` API.
async fn ui_page() -> axum::response::Html<&'static str> {
    axum::response::Html(UI_HTML)
}

const UI_HTML: &str = r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>D Agent</title>
<style>
:root{color-scheme:light dark}body{margin:0;font:16px/1.5 ui-sans-serif,system-ui,sans-serif}
main{max-width:760px;margin:0 auto;padding:20px}
#log{display:flex;flex-direction:column;gap:10px;margin:16px 0}
.msg{padding:10px 12px;border-radius:10px;border:1px solid #8884;white-space:pre-wrap;word-break:break-word}
.user{background:#2563a822}.assistant{background:#1f7a4d22}
textarea{width:100%;box-sizing:border-box;padding:10px;border-radius:8px}
.row{display:flex;gap:8px;margin-top:8px;align-items:center;flex-wrap:wrap}
button{padding:8px 16px;border-radius:8px;cursor:pointer}
input{padding:7px;border-radius:6px}
</style>
</head>
<body>
<main>
<h1>D Agent</h1>
<p>Browser UI for the local gateway. State (memory, skills, sessions) is shared with the CLI/TUI.</p>
<div class="row"><label>Token <input id="token" type="password" placeholder="gateway token (if any)"></label>
<label>Model <input id="model" placeholder="auto"></label>
<label>Session <select id="sessions"><option value="">current</option></select></label></div>
<div id="log"></div>
<textarea id="prompt" rows="4" placeholder="Ask something..."></textarea>
<div class="row"><button id="send">Send</button><button id="clear" type="button">Clear</button><span id="status"></span></div>
</main>
<script>
const log=document.getElementById('log'),prompt=document.getElementById('prompt'),
token=document.getElementById('token'),model=document.getElementById('model'),status=document.getElementById('status');
token.value=localStorage.getItem('d-agent-token')||'';
token.addEventListener('change',()=>localStorage.setItem('d-agent-token',token.value));
const history=[];
let sessionId=localStorage.getItem('d-agent-session')||'';
function add(role,text){const d=document.createElement('div');d.className='msg '+role;d.textContent=text;log.appendChild(d);window.scrollTo(0,document.body.scrollHeight);}
async function models(){try{const r=await fetch('/v1/models',{headers:token.value?{Authorization:'Bearer '+token.value}:{}});const j=await r.json();const id=j.data&&j.data[0]&&j.data[0].id;if(id&&!model.value)model.value=id;}catch(e){}}
document.getElementById('clear').onclick=()=>{log.innerHTML='';history.length=0;sessionId='';localStorage.removeItem('d-agent-session');};
document.getElementById('send').onclick=async()=>{
  const text=prompt.value.trim();if(!text)return;prompt.value='';
  add('user',text);history.push({role:'user',content:text});
  status.textContent='thinking...';
  try{
    const r=await fetch('/v1/chat/completions',{method:'POST',
      headers:Object.assign({'Content-Type':'application/json'},token.value?{Authorization:'Bearer '+token.value}:{},sessionId?{'x-session-id':sessionId}:{}),
      body:JSON.stringify({model:model.value||undefined,messages:history,stream:false})});
    const j=await r.json();
    if(j.d_agent_session_id){sessionId=j.d_agent_session_id;localStorage.setItem('d-agent-session',sessionId);}
    const reply=(j.choices&&j.choices[0]&&j.choices[0].message&&j.choices[0].message.content)||j.error&&j.error.message||JSON.stringify(j);
    add('assistant',reply);history.push({role:'assistant',content:reply});
  }catch(e){add('assistant','error: '+e);}
  status.textContent='';
};
prompt.addEventListener('keydown',e=>{if(e.key==='Enter'&&(e.ctrlKey||e.metaKey))document.getElementById('send').click();});
async function loadSessions(){
  try{
    const r=await fetch('/v1/sessions',{headers:token.value?{Authorization:'Bearer '+token.value}:{}});
    const j=await r.json();
    const sel=document.getElementById('sessions');
    const sessions=(j.sessions||j.data||[]);
    for(const s of sessions){
      const id=s.id||s.session_id; if(!id)continue;
      const opt=document.createElement('option');opt.value=id;
      opt.textContent=(s.title||id)+' · '+(s.updated_at||'');
      if(id===sessionId)opt.selected=true;
      sel.appendChild(opt);
    }
    sel.onchange=()=>{sessionId=sel.value;if(sessionId)localStorage.setItem('d-agent-session',sessionId);log.innerHTML='';history.length=0;};
  }catch(e){}
}
models();loadSessions();
</script>
</body>
</html>
"##;

async fn health(State(state): State<Arc<GatewayState>>) -> Json<Value> {
    let sessions = SessionStore::open(&state.paths.state_db())
        .and_then(|store| store.list_sessions(1_000, false))
        .map(|sessions| sessions.len())
        .unwrap_or(0);
    Json(json!({
        "status": "ok",
        "version": crate::VERSION,
        "model": state.cfg.agent.model,
        "provider": state.cfg.agent.provider,
        "sessions": sessions
    }))
}

async fn metrics(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers) {
        return resp;
    }
    let counters = &state.counters;
    let inflight = state
        .max_concurrent
        .saturating_sub(state.inflight.available_permits());
    let wants_prometheus = query
        .get("format")
        .map(|f| f == "prometheus")
        .unwrap_or(false)
        || headers
            .get("accept")
            .and_then(|v| v.to_str().ok())
            .map(|v| v.contains("text/plain"))
            .unwrap_or(false);
    if wants_prometheus {
        let body = format!(
            "# HELP d_agent_uptime_seconds Gateway uptime\n# TYPE d_agent_uptime_seconds gauge\nd_agent_uptime_seconds {}\n\
# HELP d_agent_requests_total Chat completion requests received\n# TYPE d_agent_requests_total counter\nd_agent_requests_total {}\n\
# HELP d_agent_completed_total Completed completions\n# TYPE d_agent_completed_total counter\nd_agent_completed_total {}\n\
# HELP d_agent_errors_total Failed requests\n# TYPE d_agent_errors_total counter\nd_agent_errors_total {}\n\
# HELP d_agent_rejected_total Rate/capacity/token-cap rejections\n# TYPE d_agent_rejected_total counter\nd_agent_rejected_total {}\n\
# HELP d_agent_prompt_tokens_total Prompt tokens reported by providers\n# TYPE d_agent_prompt_tokens_total counter\nd_agent_prompt_tokens_total {}\n\
# HELP d_agent_completion_tokens_total Completion tokens reported by providers\n# TYPE d_agent_completion_tokens_total counter\nd_agent_completion_tokens_total {}\n\
# HELP d_agent_inflight In-flight completions\n# TYPE d_agent_inflight gauge\nd_agent_inflight {}\n\
# HELP d_agent_max_concurrent Configured concurrency cap\n# TYPE d_agent_max_concurrent gauge\nd_agent_max_concurrent {}\n",
            state.started.elapsed().as_secs(),
            counters.requests.load(Ordering::Relaxed),
            counters.completed.load(Ordering::Relaxed),
            counters.errors.load(Ordering::Relaxed),
            counters.rejected.load(Ordering::Relaxed),
            counters.prompt_tokens.load(Ordering::Relaxed),
            counters.completion_tokens.load(Ordering::Relaxed),
            inflight,
            state.max_concurrent,
        );
        let mut response = body.into_response();
        response
            .headers_mut()
            .insert("content-type", "text/plain; version=0.0.4".parse().unwrap());
        return response;
    }
    Json(json!({
        "uptime_secs": state.started.elapsed().as_secs(),
        "max_concurrent": state.max_concurrent,
        "rate_limit_per_minute": state.rate.limit,
        "inflight": inflight,
        "requests": counters.requests.load(Ordering::Relaxed),
        "completed": counters.completed.load(Ordering::Relaxed),
        "errors": counters.errors.load(Ordering::Relaxed),
        "rejected": counters.rejected.load(Ordering::Relaxed),
        "prompt_tokens": counters.prompt_tokens.load(Ordering::Relaxed),
        "completion_tokens": counters.completion_tokens.load(Ordering::Relaxed),
    }))
    .into_response()
}

/// Asks the upstream provider for its model list (short timeout, silent
/// fallback to the configured model). The configured model is always
/// included first so clients that key off it keep working.
async fn upstream_model_ids(state: &Arc<GatewayState>) -> Vec<String> {
    let configured = state.cfg.agent.model.clone();
    let Ok(provider) = state.cfg.active_provider() else {
        return vec![configured];
    };
    let api_key = provider.resolved_api_key(&state.cfg.agent.provider);
    let headers = match crate::provider::build_headers(
        api_key.as_deref(),
        provider.auth_style(),
        &provider
            .headers
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect::<Vec<_>>(),
        &[("anthropic-version", "2023-06-01")],
    ) {
        Ok(headers) => headers,
        Err(_) => return vec![configured],
    };
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(8))
        .build()
    {
        Ok(client) => client,
        Err(_) => return vec![configured],
    };
    let fetched = client
        .get(crate::provider::models_endpoint(provider))
        .headers(headers)
        .send()
        .await;
    let ids = match fetched {
        Ok(resp) if resp.status().is_success() => match resp.json::<Value>().await {
            Ok(value) => crate::provider::parse_model_ids(provider.kind, &value),
            Err(_) => Vec::new(),
        },
        _ => Vec::new(),
    };
    let mut out = vec![configured.clone()];
    for id in ids {
        if id != configured && !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

async fn get_session_messages(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers) {
        return resp;
    }
    let store = match SessionStore::open(&state.paths.state_db()) {
        Ok(store) => store,
        Err(err) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, format!("{err:#}")),
    };
    match store.get_session(&id) {
        Ok(Some(_)) => {}
        Ok(None) => {
            return error_response(StatusCode::NOT_FOUND, format!("session '{id}' not found"));
        }
        Err(err) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, format!("{err:#}")),
    }
    match store.session_messages_all(&id) {
        Ok(messages) => Json(json!({"session_id": id, "messages": messages})).into_response(),
        Err(err) => error_response(StatusCode::INTERNAL_SERVER_ERROR, format!("{err:#}")),
    }
}

async fn delete_session_gw(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers) {
        return resp;
    }
    let store = match SessionStore::open(&state.paths.state_db()) {
        Ok(store) => store,
        Err(err) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, format!("{err:#}")),
    };
    match store.get_session(&id) {
        Ok(Some(_)) => {}
        Ok(None) => {
            return error_response(StatusCode::NOT_FOUND, format!("session '{id}' not found"));
        }
        Err(err) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, format!("{err:#}")),
    }
    state.agents.lock().await.remove(&id);
    match store.delete_session(&id) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => error_response(StatusCode::INTERNAL_SERVER_ERROR, format!("{err:#}")),
    }
}

/// OpenAI embeddings passthrough: forwards the request body to the
/// active provider's `/embeddings` endpoint and returns its response
/// verbatim (status included). Requires an OpenAI-compatible provider.
async fn embeddings_proxy(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    state.counters.requests.fetch_add(1, Ordering::Relaxed);
    if let Err(resp) = check_auth(&state, &headers) {
        state.counters.errors.fetch_add(1, Ordering::Relaxed);
        return resp;
    }
    let token_label = token_label(&headers);
    if state.token_cap_tokens > 0 {
        let used = state
            .token_usage
            .lock()
            .await
            .get(&token_label)
            .copied()
            .unwrap_or(0);
        if used >= state.token_cap_tokens {
            state.counters.rejected.fetch_add(1, Ordering::Relaxed);
            return error_response(
                StatusCode::TOO_MANY_REQUESTS,
                format!("token budget exceeded for this client ({used} tokens used)"),
            );
        }
    }
    let provider = match state.cfg.active_provider() {
        Ok(provider) => provider,
        Err(err) => {
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, format!("{err:#}"));
        }
    };
    if provider.kind != crate::config::ProviderKind::Openai {
        return error_response(
            StatusCode::BAD_REQUEST,
            "embeddings passthrough requires an OpenAI-compatible provider",
        );
    }
    let api_key = provider.resolved_api_key(&state.cfg.agent.provider);
    let req_headers = match crate::provider::build_headers(
        api_key.as_deref(),
        provider.auth_style(),
        &provider
            .headers
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect::<Vec<_>>(),
        &[],
    ) {
        Ok(headers) => headers,
        Err(err) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, format!("{err}")),
    };
    let url = format!("{}/embeddings", provider.base_url.trim_end_matches('/'));
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
    {
        Ok(client) => client,
        Err(err) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, format!("{err}")),
    };
    let resp = match client
        .post(&url)
        .headers(req_headers)
        .json(&body)
        .send()
        .await
    {
        Ok(resp) => resp,
        Err(err) => {
            state.counters.errors.fetch_add(1, Ordering::Relaxed);
            return error_response(
                StatusCode::BAD_GATEWAY,
                format!("embeddings upstream: {err}"),
            );
        }
    };
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if status.is_success() {
        state.counters.completed.fetch_add(1, Ordering::Relaxed);
        if let Ok(value) = serde_json::from_str::<Value>(&text) {
            let tokens = value
                .pointer("/usage/total_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            record_token_usage(&state, &token_label, tokens).await;
        }
    } else {
        state.counters.errors.fetch_add(1, Ordering::Relaxed);
    }
    let mut response = text.into_response();
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert("content-type", "application/json".parse().unwrap());
    response
}

/// Audio endpoints passthrough (`/v1/audio/transcriptions`,
/// `/v1/audio/speech`): forwards the raw multipart/JSON body to the
/// active OpenAI-compatible provider and returns its bytes verbatim.
async fn audio_proxy(
    state: Arc<GatewayState>,
    headers: HeaderMap,
    body: Vec<u8>,
    suffix: &str,
) -> Response {
    state.counters.requests.fetch_add(1, Ordering::Relaxed);
    if let Err(resp) = check_auth(&state, &headers) {
        state.counters.errors.fetch_add(1, Ordering::Relaxed);
        return resp;
    }
    let token_label = token_label(&headers);
    if state.token_cap_tokens > 0 {
        let used = state
            .token_usage
            .lock()
            .await
            .get(&token_label)
            .copied()
            .unwrap_or(0);
        if used >= state.token_cap_tokens {
            state.counters.rejected.fetch_add(1, Ordering::Relaxed);
            return error_response(
                StatusCode::TOO_MANY_REQUESTS,
                format!("token budget exceeded for this client ({used} tokens used)"),
            );
        }
    }
    let provider = match state.cfg.active_provider() {
        Ok(provider) => provider,
        Err(err) => {
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, format!("{err:#}"));
        }
    };
    if provider.kind != crate::config::ProviderKind::Openai {
        return error_response(
            StatusCode::BAD_REQUEST,
            "audio passthrough requires an OpenAI-compatible provider",
        );
    }
    let api_key = provider.resolved_api_key(&state.cfg.agent.provider);
    let mut req_headers = match crate::provider::build_headers(
        api_key.as_deref(),
        provider.auth_style(),
        &provider
            .headers
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect::<Vec<_>>(),
        &[],
    ) {
        Ok(headers) => headers,
        Err(err) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, format!("{err}")),
    };
    if let Some(content_type) = headers.get("content-type") {
        req_headers.insert("content-type", content_type.clone());
    }
    let url = format!("{}/{suffix}", provider.base_url.trim_end_matches('/'));
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
    {
        Ok(client) => client,
        Err(err) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, format!("{err}")),
    };
    let resp = match client
        .post(&url)
        .headers(req_headers)
        .body(body)
        .send()
        .await
    {
        Ok(resp) => resp,
        Err(err) => {
            state.counters.errors.fetch_add(1, Ordering::Relaxed);
            return error_response(StatusCode::BAD_GATEWAY, format!("audio upstream: {err}"));
        }
    };
    let status = resp.status();
    let content_type = resp
        .headers()
        .get("content-type")
        .cloned()
        .unwrap_or_else(|| "application/octet-stream".parse().unwrap());
    let bytes = resp.bytes().await.unwrap_or_default();
    if status.is_success() {
        state.counters.completed.fetch_add(1, Ordering::Relaxed);
        if let Ok(value) = serde_json::from_slice::<Value>(&bytes) {
            let tokens = value
                .pointer("/usage/total_tokens")
                .or_else(|| value.pointer("/usage/input_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            record_token_usage(&state, &token_label, tokens).await;
        }
    } else {
        state.counters.errors.fetch_add(1, Ordering::Relaxed);
    }
    let mut response = bytes.to_vec().into_response();
    *response.status_mut() = status;
    response.headers_mut().insert("content-type", content_type);
    response
}

async fn audio_transcriptions_proxy(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    audio_proxy(state, headers, body.to_vec(), "audio/transcriptions").await
}

async fn audio_speech_proxy(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    audio_proxy(state, headers, body.to_vec(), "audio/speech").await
}

async fn models(State(state): State<Arc<GatewayState>>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_auth(&state, &headers) {
        return resp;
    }
    let ids = upstream_model_ids(&state).await;
    let data: Vec<Value> = ids
        .into_iter()
        .map(|id| json!({"id": id, "object": "model", "owned_by": state.cfg.agent.provider}))
        .collect();
    Json(json!({"object": "list", "data": data})).into_response()
}

async fn list_sessions(State(state): State<Arc<GatewayState>>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_auth(&state, &headers) {
        return resp;
    }
    match SessionStore::open(&state.paths.state_db())
        .and_then(|store| store.list_sessions(100, false))
    {
        Ok(sessions) => Json(json!({ "object": "list", "data": sessions })).into_response(),
        Err(err) => error_response(StatusCode::INTERNAL_SERVER_ERROR, format!("{err:#}")),
    }
}

async fn get_session(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers) {
        return resp;
    }
    let store = match SessionStore::open(&state.paths.state_db()) {
        Ok(store) => store,
        Err(err) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, format!("{err:#}")),
    };
    match store.get_session(&id) {
        Ok(Some(session)) => {
            let count = store.message_count(&id).unwrap_or(0);
            Json(json!({ "session": session, "messages": count })).into_response()
        }
        Ok(None) => error_response(StatusCode::NOT_FOUND, format!("session '{id}' not found")),
        Err(err) => error_response(StatusCode::INTERNAL_SERVER_ERROR, format!("{err:#}")),
    }
}

async fn agent_for(
    state: &GatewayState,
    requested: Option<&str>,
    user: Option<&str>,
) -> Result<(AgentHandle, String)> {
    let requested = requested
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    let mut agents = state.agents.lock().await;
    if let Some(id) = &requested {
        if let Some(entry) = agents.get_mut(id) {
            entry.last_used = Instant::now();
            return Ok((entry.agent.clone(), id.clone()));
        }
    }

    let options = AgentOptions {
        interactive: false,
        automatic_learning: state.cfg.learning.enabled,
        approver: None,
        tool_output: None,
        delegate_depth: 0,
        cwd: None,
        title: Some(
            user.filter(|u| !u.trim().is_empty())
                .unwrap_or("Gateway session")
                .to_string(),
        ),
        quiet: true,
        platform: "cli".into(),
    };

    let agent = match requested.as_deref() {
        Some(id) => match Agent::resume(
            (*state.cfg).clone(),
            state.paths.clone(),
            options.clone(),
            id,
        ) {
            Ok(agent) => agent,
            Err(_) => Agent::new((*state.cfg).clone(), state.paths.clone(), options)?,
        },
        None => Agent::new((*state.cfg).clone(), state.paths.clone(), options)?,
    };
    let id = agent.session_id().to_string();
    let provider = agent.provider();
    let model = agent.model();
    let cfg = state.cfg.clone();
    let hook_id = id.clone();
    tokio::spawn(async move {
        if cfg.hooks.enabled {
            let payload = hook_api::payload("session_start", &hook_id, &provider, &model);
            hook_api::fire(
                &cfg.hooks.session_start,
                "session_start",
                &payload,
                std::time::Duration::from_secs(cfg.hooks.timeout_secs),
            )
            .await;
        }
    });
    let handle = Arc::new(AsyncMutex::new(agent));
    if agents.len() >= MAX_CACHED_AGENTS {
        if let Some(oldest) = agents
            .iter()
            .min_by_key(|(_, entry)| entry.last_used)
            .map(|(id, _)| id.clone())
        {
            agents.remove(&oldest);
        }
    }
    agents.insert(
        id.clone(),
        AgentEntry {
            agent: handle.clone(),
            last_used: Instant::now(),
        },
    );
    Ok((handle, id))
}

async fn chat_completions(
    State(state): State<Arc<GatewayState>>,
    axum::extract::ConnectInfo(addr): axum::extract::ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(request): Json<ChatCompletionRequest>,
) -> Response {
    state.counters.requests.fetch_add(1, Ordering::Relaxed);
    if let Some(retry) = state.rate.check(&addr.ip().to_string()) {
        state.counters.rejected.fetch_add(1, Ordering::Relaxed);
        let mut response = error_response(
            StatusCode::TOO_MANY_REQUESTS,
            format!("rate limit exceeded for {}; retry in {retry}s", addr.ip()),
        );
        if let Ok(value) = HeaderValue::from_str(&retry.to_string()) {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
        return response;
    }
    let _permit = match state.inflight.clone().try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => {
            state.counters.rejected.fetch_add(1, Ordering::Relaxed);
            return error_response(
                StatusCode::TOO_MANY_REQUESTS,
                format!(
                    "gateway is at capacity ({} concurrent completions); retry shortly",
                    state.max_concurrent
                ),
            );
        }
    };
    if let Err(resp) = check_auth(&state, &headers) {
        state.counters.errors.fetch_add(1, Ordering::Relaxed);
        return resp;
    }
    let token_label = token_label(&headers);
    if state.token_cap_tokens > 0 {
        let used = state
            .token_usage
            .lock()
            .await
            .get(&token_label)
            .copied()
            .unwrap_or(0);
        if used >= state.token_cap_tokens {
            state.counters.rejected.fetch_add(1, Ordering::Relaxed);
            return error_response(
                StatusCode::TOO_MANY_REQUESTS,
                format!(
                    "token budget exceeded for this client ({used} tokens used, cap {}); raise --token-cap or use a new token",
                    state.token_cap_tokens
                ),
            );
        }
    }
    if let Some(requested) = request.model.as_deref().filter(|m| !m.trim().is_empty()) {
        if requested != state.cfg.agent.model {
            state.counters.errors.fetch_add(1, Ordering::Relaxed);
            return error_response(
                StatusCode::BAD_REQUEST,
                format!(
                    "model '{requested}' is not available; this gateway serves '{}'",
                    state.cfg.agent.model
                ),
            );
        }
    }
    let requested_session = headers
        .get("x-session-id")
        .and_then(|value| value.to_str().ok());
    let Some(prompt) = prompt_from_messages(
        &request.messages,
        requested_session.is_none(),
        Some(&state.paths),
    ) else {
        state.counters.errors.fetch_add(1, Ordering::Relaxed);
        return error_response(
            StatusCode::BAD_REQUEST,
            "messages must include a non-empty user message",
        );
    };
    let (handle, session_id) =
        match agent_for(&state, requested_session, request.user.as_deref()).await {
            Ok(value) => value,
            Err(err) => {
                state.counters.errors.fetch_add(1, Ordering::Relaxed);
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, format!("{err:#}"));
            }
        };

    if request.stream.unwrap_or(false) && state.live_stream {
        return live_stream_response(
            state.clone(),
            handle,
            session_id,
            prompt,
            _permit,
            token_label,
        )
        .await;
    }

    let result = {
        let mut agent = handle.lock().await;
        agent.run_turn(&prompt, &NoopCallbacks).await
    };
    let result = match result {
        Ok(result) => result,
        Err(err) => {
            state.counters.errors.fetch_add(1, Ordering::Relaxed);
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, format!("{err:#}"));
        }
    };
    state.counters.completed.fetch_add(1, Ordering::Relaxed);
    state
        .counters
        .prompt_tokens
        .fetch_add(result.usage.prompt_tokens, Ordering::Relaxed);
    state
        .counters
        .completion_tokens
        .fetch_add(result.usage.completion_tokens, Ordering::Relaxed);
    record_token_usage(
        &state,
        &token_label,
        result.usage.prompt_tokens + result.usage.completion_tokens,
    )
    .await;

    let id = format!("chatcmpl_{}", new_id("cmpl").trim_start_matches("cmpl_"));
    let created = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // The gateway wraps one configured provider/model. Echo the model that
    // actually ran rather than whatever id the client happened to send.
    let model = state.cfg.agent.model.clone();

    let mut response = if request.stream.unwrap_or(false) {
        let mut events: Vec<Result<Event, Infallible>> = Vec::new();
        let base = json!({
            "id": id,
            "object": "chat.completion.chunk",
            "created": created,
            "model": model,
            "d_agent_session_id": session_id
        });
        let mut first = base.clone();
        first["choices"] = json!([{
            "index": 0,
            "delta": {"role": "assistant"},
            "finish_reason": null
        }]);
        events.push(Ok(Event::default().data(first.to_string())));
        let chars = result.text.chars().collect::<Vec<_>>();
        for chunk in chars.chunks(48) {
            let text: String = chunk.iter().collect();
            let mut event = base.clone();
            event["choices"] = json!([{
                "index": 0,
                "delta": {"content": text},
                "finish_reason": null
            }]);
            events.push(Ok(Event::default().data(event.to_string())));
        }
        let mut last = base;
        last["choices"] = json!([{
            "index": 0,
            "delta": {},
            "finish_reason": "stop"
        }]);
        last["usage"] = json!({
            "prompt_tokens": result.usage.prompt_tokens,
            "completion_tokens": result.usage.completion_tokens,
            "total_tokens": result.usage.total_tokens
        });
        events.push(Ok(Event::default().data(last.to_string())));
        events.push(Ok(Event::default().data("[DONE]")));
        Sse::new(stream::iter(events)).into_response()
    } else {
        Json(json!({
            "id": id,
            "object": "chat.completion",
            "created": created,
            "model": model,
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": result.text},
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": result.usage.prompt_tokens,
                "completion_tokens": result.usage.completion_tokens,
                "total_tokens": result.usage.total_tokens
            },
            "d_agent_session_id": session_id
        }))
        .into_response()
    };
    if let Ok(value) = HeaderValue::from_str(&session_id) {
        response.headers_mut().insert("x-session-id", value);
    }
    response
}

enum LiveEvent {
    Delta(String),
    Done {
        prompt_tokens: u64,
        completion_tokens: u64,
    },
    Failed(String),
}

/// Bridges agent callbacks into an unbounded channel so the HTTP handler can
/// write SSE chunks while the turn is still running.
struct LiveCallbacks {
    tx: tokio::sync::mpsc::UnboundedSender<LiveEvent>,
    deltas: AtomicBool,
}

impl AgentCallbacks for LiveCallbacks {
    fn on_assistant_delta(&self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.deltas.store(true, Ordering::Relaxed);
        let _ = self.tx.send(LiveEvent::Delta(text.to_string()));
    }
}

async fn live_stream_response(
    state: Arc<GatewayState>,
    handle: AgentHandle,
    session_id: String,
    prompt: String,
    permit: tokio::sync::OwnedSemaphorePermit,
    token_label: String,
) -> Response {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<LiveEvent>();
    let model = state.cfg.agent.model.clone();
    let counters = state.counters.clone();
    let stream_state = state.clone();
    tokio::spawn(async move {
        let _permit = permit;
        let callbacks = LiveCallbacks {
            tx: tx.clone(),
            deltas: AtomicBool::new(false),
        };
        let mut agent = handle.lock().await;
        match agent.run_turn(&prompt, &callbacks).await {
            Ok(result) => {
                // A provider that cannot stream still produces a complete
                // answer; send it once so the client sees content.
                if !callbacks.deltas.load(Ordering::Relaxed) && !result.text.is_empty() {
                    let _ = tx.send(LiveEvent::Delta(result.text.clone()));
                }
                let _ = tx.send(LiveEvent::Done {
                    prompt_tokens: result.usage.prompt_tokens,
                    completion_tokens: result.usage.completion_tokens,
                });
            }
            Err(err) => {
                let _ = tx.send(LiveEvent::Failed(format!("{err:#}")));
            }
        }
    });

    let created = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let id = format!("chatcmpl_{}", new_id("cmpl").trim_start_matches("cmpl_"));
    let base = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": created,
        "model": model,
        "d_agent_session_id": session_id
    });
    let mut first = base.clone();
    first["choices"] = json!([{
        "index": 0,
        "delta": {"role": "assistant"},
        "finish_reason": null
    }]);

    let events =
        stream::once(
            async move { Ok::<Event, Infallible>(Event::default().data(first.to_string())) },
        )
        .chain(stream::unfold(rx, move |mut rx| {
            let base = base.clone();
            let counters = counters.clone();
            let stream_state = stream_state.clone();
            let token_label = token_label.clone();
            async move {
                match rx.recv().await {
                    Some(LiveEvent::Delta(text)) => {
                        let mut event = base.clone();
                        event["choices"] = json!([{
                            "index": 0,
                            "delta": {"content": text},
                            "finish_reason": null
                        }]);
                        Some((Ok(Event::default().data(event.to_string())), rx))
                    }
                    Some(LiveEvent::Done {
                        prompt_tokens,
                        completion_tokens,
                    }) => {
                        counters.completed.fetch_add(1, Ordering::Relaxed);
                        counters
                            .prompt_tokens
                            .fetch_add(prompt_tokens, Ordering::Relaxed);
                        counters
                            .completion_tokens
                            .fetch_add(completion_tokens, Ordering::Relaxed);
                        record_token_usage(
                            &stream_state,
                            &token_label,
                            prompt_tokens + completion_tokens,
                        )
                        .await;
                        let mut last = base.clone();
                        last["choices"] = json!([{
                            "index": 0,
                            "delta": {},
                            "finish_reason": "stop"
                        }]);
                        last["usage"] = json!({
                            "prompt_tokens": prompt_tokens,
                            "completion_tokens": completion_tokens,
                            "total_tokens": prompt_tokens + completion_tokens
                        });
                        Some((Ok(Event::default().data(last.to_string())), rx))
                    }
                    Some(LiveEvent::Failed(message)) => {
                        counters.errors.fetch_add(1, Ordering::Relaxed);
                        let event = json!({
                            "error": {"message": message, "type": "d_agent_error"}
                        });
                        Some((Ok(Event::default().data(event.to_string())), rx))
                    }
                    None => None,
                }
            }
        }))
        .chain(stream::once(async {
            Ok::<Event, Infallible>(Event::default().data("[DONE]"))
        }));

    let mut response = Sse::new(events).into_response();
    if let Ok(value) = HeaderValue::from_str(&session_id) {
        response.headers_mut().insert("x-session-id", value);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AuthStyle, ProviderConfig, ProviderKind};
    use axum::routing::post;
    use serde_json::json;
    use tempfile::TempDir;

    async fn mock_openai() -> (
        String,
        Arc<AsyncMutex<Vec<Value>>>,
        tokio::task::JoinHandle<()>,
    ) {
        let seen = Arc::new(AsyncMutex::new(Vec::new()));
        let log = seen.clone();
        let app = Router::new()
            .route(
                "/v1/models",
                get(|| async { Json(json!({"data": [{"id": "mock-model"}, {"id": "mock-alt"}]})) }),
            )
            .route(
                "/v1/embeddings",
                post(|Json(_body): Json<Value>| async {
                    Json(json!({
                        "object": "list",
                        "data": [{"object": "embedding", "embedding": [0.1, 0.2], "index": 0}],
                        "model": "mock-embed",
                        "usage": {"prompt_tokens": 3, "total_tokens": 3}
                    }))
                }),
            )
            .route(
                "/v1/audio/transcriptions",
                post(|Json(_body): Json<Value>| async {
                    Json(json!({"text": "transcribed", "usage": {"total_tokens": 5}}))
                }),
            )
            .route(
                "/v1/audio/speech",
                post(|Json(_body): Json<Value>| async {
                    ([("content-type", "audio/mpeg")], "FAKEmp3".to_string())
                }),
            )
            .route(
                "/v1/chat/completions",
                post(move |Json(body): Json<Value>| {
                    let log = log.clone();
                    async move {
                        log.lock().await.push(body);
                        Json(json!({
                            "id": "chatcmpl-mock",
                            "object": "chat.completion",
                            "model": "mock-model",
                            "choices": [{
                                "index": 0,
                                "message": {"role": "assistant", "content": "pong"},
                                "finish_reason": "stop"
                            }],
                            "usage": {
                                "prompt_tokens": 12,
                                "completion_tokens": 2,
                                "total_tokens": 14
                            }
                        }))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{addr}/v1"), seen, handle)
    }

    fn gateway_config(base_url: String) -> Config {
        let mut cfg = Config::defaults();
        cfg.agent.provider = "mock".into();
        cfg.agent.model = "mock-model".into();
        cfg.agent.max_turns = 4;
        cfg.agent.context_window = 32_000;
        cfg.learning.enabled = false;
        cfg.providers.insert(
            "mock".into(),
            ProviderConfig {
                kind: ProviderKind::Openai,
                base_url,
                model: Some("mock-model".into()),
                auth: AuthStyle::None,
                context_window: 32_000,
                ..Default::default()
            },
        );
        cfg
    }

    #[test]
    fn rate_limiter_blocks_per_client_then_resets() {
        let limiter = RateLimiter::new(2);
        let start = Instant::now();
        assert!(limiter.check_at("a", start).is_none());
        assert!(limiter.check_at("a", start).is_none());
        assert_eq!(limiter.check_at("a", start), Some(60));
        // A different client has its own window.
        assert!(limiter.check_at("b", start).is_none());
        // After the window, the same client is allowed again.
        assert!(limiter
            .check_at("a", start + Duration::from_secs(61))
            .is_none());
        // Zero disables the limiter entirely.
        assert!(RateLimiter::new(0).check_at("a", start).is_none());
    }

    #[tokio::test]
    async fn gateway_rate_limit_returns_429_with_retry_after() {
        let (provider_url, _seen, provider_task) = mock_openai().await;
        let home = TempDir::new().unwrap();
        let paths = Paths::discover(Some(home.path().to_path_buf()), Some("gw".into())).unwrap();
        let server = start(
            gateway_config(provider_url),
            paths,
            GatewayOptions {
                host: "127.0.0.1".into(),
                port: 0,
                token: None,
                cors: false,
                max_concurrent: 16,
                live_stream: false,
                rate_limit_per_minute: 1,
                token_cap_tokens: 0,
                pidfile: None,
            },
        )
        .await
        .unwrap();
        let base = format!("http://{}", server.addr);
        let client = reqwest::Client::new();
        let body = json!({
            "model": "mock-model",
            "messages": [{"role": "user", "content": "ping"}]
        });
        let first = client
            .post(format!("{base}/v1/chat/completions"))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        let second = client
            .post(format!("{base}/v1/chat/completions"))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(second.headers().get(header::RETRY_AFTER).is_some());
        provider_task.abort();
    }

    #[tokio::test]
    async fn gateway_metrics_prometheus_format() {
        let (provider_url, _seen, provider_task) = mock_openai().await;
        let home = TempDir::new().unwrap();
        let paths = Paths::discover(Some(home.path().to_path_buf()), Some("gw".into())).unwrap();
        let server = start(
            gateway_config(provider_url),
            paths,
            GatewayOptions {
                host: "127.0.0.1".into(),
                port: 0,
                token: None,
                cors: false,
                max_concurrent: 16,
                live_stream: false,
                rate_limit_per_minute: 0,
                token_cap_tokens: 0,
                pidfile: None,
            },
        )
        .await
        .unwrap();
        let base = format!("http://{}", server.addr);
        let resp = reqwest::Client::new()
            .get(format!("{base}/metrics?format=prometheus"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.text().await.unwrap();
        assert!(body.contains("d_agent_requests_total"), "{body}");
        assert!(body.contains("# TYPE d_agent_inflight gauge"), "{body}");
        provider_task.abort();
    }

    #[tokio::test]
    async fn gateway_audio_passthrough() {
        let (provider_url, _seen, provider_task) = mock_openai().await;
        let home = TempDir::new().unwrap();
        let paths = Paths::discover(Some(home.path().to_path_buf()), Some("gw".into())).unwrap();
        let server = start(
            gateway_config(provider_url),
            paths,
            GatewayOptions {
                host: "127.0.0.1".into(),
                port: 0,
                token: None,
                cors: false,
                max_concurrent: 16,
                live_stream: false,
                rate_limit_per_minute: 0,
                token_cap_tokens: 0,
                pidfile: None,
            },
        )
        .await
        .unwrap();
        let base = format!("http://{}", server.addr);
        let client = reqwest::Client::new();
        let transcribed: Value = client
            .post(format!("{base}/v1/audio/transcriptions"))
            .json(&json!({"model": "whisper-1", "file": "x"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(transcribed["text"], "transcribed");
        let speech = client
            .post(format!("{base}/v1/audio/speech"))
            .json(&json!({"model": "tts-1", "voice": "alloy", "input": "hi"}))
            .send()
            .await
            .unwrap();
        assert_eq!(speech.status(), StatusCode::OK);
        assert_eq!(speech.headers()["content-type"], "audio/mpeg");
        assert_eq!(speech.text().await.unwrap(), "FAKEmp3");
        provider_task.abort();
    }

    #[tokio::test]
    async fn gateway_embeddings_passthrough() {
        let (provider_url, _seen, provider_task) = mock_openai().await;
        let home = TempDir::new().unwrap();
        let paths = Paths::discover(Some(home.path().to_path_buf()), Some("gw".into())).unwrap();
        let server = start(
            gateway_config(provider_url),
            paths,
            GatewayOptions {
                host: "127.0.0.1".into(),
                port: 0,
                token: None,
                cors: false,
                max_concurrent: 16,
                live_stream: false,
                rate_limit_per_minute: 0,
                token_cap_tokens: 0,
                pidfile: None,
            },
        )
        .await
        .unwrap();
        let base = format!("http://{}", server.addr);
        let resp: Value = reqwest::Client::new()
            .post(format!("{base}/v1/embeddings"))
            .json(&json!({"model": "mock-embed", "input": "hello"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(resp["data"][0]["embedding"][0], 0.1);
        provider_task.abort();
    }

    #[tokio::test]
    async fn gateway_models_passthrough_upstream_list() {
        let (provider_url, _seen, provider_task) = mock_openai().await;
        let home = TempDir::new().unwrap();
        let paths = Paths::discover(Some(home.path().to_path_buf()), Some("gw".into())).unwrap();
        let server = start(
            gateway_config(provider_url),
            paths,
            GatewayOptions {
                host: "127.0.0.1".into(),
                port: 0,
                token: None,
                cors: false,
                max_concurrent: 16,
                live_stream: false,
                rate_limit_per_minute: 0,
                token_cap_tokens: 0,
                pidfile: None,
            },
        )
        .await
        .unwrap();
        let base = format!("http://{}", server.addr);
        let models: Value = reqwest::Client::new()
            .get(format!("{base}/v1/models"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let ids: Vec<&str> = models["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["id"].as_str())
            .collect();
        assert_eq!(ids, vec!["mock-model", "mock-alt"], "{models}");
        provider_task.abort();
    }

    #[tokio::test]
    async fn gateway_transcript_and_delete_roundtrip() {
        let (provider_url, _seen, provider_task) = mock_openai().await;
        let home = TempDir::new().unwrap();
        let paths = Paths::discover(Some(home.path().to_path_buf()), Some("gw".into())).unwrap();
        let server = start(
            gateway_config(provider_url),
            paths,
            GatewayOptions {
                host: "127.0.0.1".into(),
                port: 0,
                token: None,
                cors: false,
                max_concurrent: 16,
                live_stream: false,
                rate_limit_per_minute: 0,
                token_cap_tokens: 0,
                pidfile: None,
            },
        )
        .await
        .unwrap();
        let base = format!("http://{}", server.addr);
        let client = reqwest::Client::new();
        let created: Value = client
            .post(format!("{base}/v1/chat/completions"))
            .json(&json!({
                "model": "mock-model",
                "messages": [{"role": "user", "content": "ping"}]
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let session_id = created["d_agent_session_id"].as_str().unwrap().to_string();
        assert!(!session_id.is_empty());

        let transcript: Value = client
            .get(format!("{base}/v1/sessions/{session_id}/messages"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(transcript["session_id"], session_id);
        let text = transcript["messages"].to_string();
        assert!(text.contains("ping"), "{text}");
        assert!(text.contains("pong"), "{text}");

        let deleted = client
            .delete(format!("{base}/v1/sessions/{session_id}"))
            .send()
            .await
            .unwrap();
        assert_eq!(deleted.status(), StatusCode::NO_CONTENT);
        let gone = client
            .get(format!("{base}/v1/sessions/{session_id}/messages"))
            .send()
            .await
            .unwrap();
        assert_eq!(gone.status(), StatusCode::NOT_FOUND);
        provider_task.abort();
    }

    #[tokio::test]
    async fn gateway_token_cap_returns_429_after_budget_spent() {
        // The mock provider reports 14 tokens per completion (12 + 2).
        let (provider_url, _seen, provider_task) = mock_openai().await;
        let home = TempDir::new().unwrap();
        let paths = Paths::discover(Some(home.path().to_path_buf()), Some("gw".into())).unwrap();
        let server = start(
            gateway_config(provider_url),
            paths,
            GatewayOptions {
                host: "127.0.0.1".into(),
                port: 0,
                token: None,
                cors: false,
                max_concurrent: 16,
                live_stream: false,
                rate_limit_per_minute: 0,
                token_cap_tokens: 14,
                pidfile: None,
            },
        )
        .await
        .unwrap();
        let base = format!("http://{}", server.addr);
        let client = reqwest::Client::new();
        let body = json!({
            "model": "mock-model",
            "messages": [{"role": "user", "content": "ping"}]
        });
        let first = client
            .post(format!("{base}/v1/chat/completions"))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        let second = client
            .post(format!("{base}/v1/chat/completions"))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
        let text = second.text().await.unwrap();
        assert!(text.contains("token budget exceeded"), "{text}");
        // A different bearer token has its own budget bucket.
        let other = client
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth("someone-else")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(other.status(), StatusCode::OK);
        provider_task.abort();
    }

    #[tokio::test]
    async fn gateway_health_auth_chat_and_sessions() {
        let (provider_url, seen, provider_task) = mock_openai().await;
        let home = TempDir::new().unwrap();
        let paths = Paths::discover(Some(home.path().to_path_buf()), Some("gw".into())).unwrap();
        let server = start(
            gateway_config(provider_url),
            paths,
            GatewayOptions {
                host: "127.0.0.1".into(),
                port: 0,
                token: Some("secret".into()),
                cors: true,
                max_concurrent: 16,
                live_stream: false,
                rate_limit_per_minute: 0,
                token_cap_tokens: 0,
                pidfile: None,
            },
        )
        .await
        .unwrap();
        let base = format!("http://{}", server.addr);
        let client = reqwest::Client::new();

        let health: Value = client
            .get(format!("{base}/health"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(health["status"], "ok");
        assert_eq!(health["model"], "mock-model");

        let unauthorized = client
            .get(format!("{base}/v1/models"))
            .send()
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

        let models: Value = client
            .get(format!("{base}/v1/models"))
            .bearer_auth("secret")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(models["data"][0]["id"], "mock-model");

        let response = client
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth("secret")
            .json(&json!({
                "model": "mock-model",
                "messages": [{"role": "user", "content": "ping"}]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let session_id = response
            .headers()
            .get("x-session-id")
            .and_then(|v| v.to_str().ok())
            .unwrap()
            .to_string();
        let chat: Value = response.json().await.unwrap();
        assert_eq!(chat["choices"][0]["message"]["content"], "pong");
        assert_eq!(chat["d_agent_session_id"], session_id);

        let second: Value = client
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth("secret")
            .header("x-session-id", &session_id)
            .json(&json!({
                "model": "mock-model",
                "messages": [{"role": "user", "content": "ping again"}]
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(second["d_agent_session_id"], session_id);
        assert_eq!(seen.lock().await.len(), 2);

        let sessions: Value = client
            .get(format!("{base}/v1/sessions"))
            .bearer_auth("secret")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let listed = sessions["data"].as_array().unwrap();
        assert!(listed.iter().any(|s| s["id"] == session_id));

        let denied_metrics = client.get(format!("{base}/metrics")).send().await.unwrap();
        assert_eq!(denied_metrics.status(), StatusCode::UNAUTHORIZED);
        let metrics: Value = client
            .get(format!("{base}/metrics"))
            .bearer_auth("secret")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(metrics["requests"], 2);
        assert_eq!(metrics["completed"], 2);
        assert_eq!(metrics["errors"], 0);
        assert_eq!(metrics["rejected"], 0);
        assert_eq!(metrics["prompt_tokens"], 24);
        assert_eq!(metrics["completion_tokens"], 4);
        assert_eq!(metrics["inflight"], 0);
        assert_eq!(metrics["max_concurrent"], 16);

        provider_task.abort();
        server.handle.abort();
    }

    #[tokio::test]
    async fn gateway_streams_sse_and_rejects_bad_auth() {
        let (provider_url, _seen, provider_task) = mock_openai().await;
        let home = TempDir::new().unwrap();
        let paths =
            Paths::discover(Some(home.path().to_path_buf()), Some("gw-sse".into())).unwrap();
        let server = start(
            gateway_config(provider_url),
            paths,
            GatewayOptions {
                host: "127.0.0.1".into(),
                port: 0,
                token: Some("secret".into()),
                cors: false,
                max_concurrent: 16,
                live_stream: false,
                rate_limit_per_minute: 0,
                token_cap_tokens: 0,
                pidfile: None,
            },
        )
        .await
        .unwrap();
        let base = format!("http://{}", server.addr);
        let client = reqwest::Client::new();

        let denied = client
            .post(format!("{base}/v1/chat/completions"))
            .json(&json!({
                "messages": [{"role": "user", "content": "ping"}]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);

        let body = client
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth("secret")
            .json(&json!({
                "model": "mock-model",
                "stream": true,
                "messages": [{"role": "user", "content": "ping"}]
            }))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(body.contains("chat.completion.chunk"));
        assert!(body.contains("pong"));
        assert!(body.contains("[DONE]"));

        provider_task.abort();
        server.handle.abort();
    }

    #[tokio::test]
    async fn serializes_requests_for_the_same_session() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let current = Arc::new(AtomicUsize::new(0));
        let max_seen = Arc::new(AtomicUsize::new(0));
        let state = current.clone();
        let peak = max_seen.clone();
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(_body): Json<Value>| {
                let state = state.clone();
                let peak = peak.clone();
                async move {
                    let now = state.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
                    state.fetch_sub(1, Ordering::SeqCst);
                    Json(json!({
                        "id": "chatcmpl-serial",
                        "object": "chat.completion",
                        "model": "mock-model",
                        "choices": [{
                            "index": 0,
                            "message": {"role": "assistant", "content": "pong"},
                            "finish_reason": "stop"
                        }],
                        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let home = TempDir::new().unwrap();
        let paths =
            Paths::discover(Some(home.path().to_path_buf()), Some("gw-serial".into())).unwrap();
        let server = start(
            gateway_config(format!("http://{addr}/v1")),
            paths,
            GatewayOptions {
                host: "127.0.0.1".into(),
                port: 0,
                token: None,
                cors: false,
                max_concurrent: 16,
                live_stream: false,
                rate_limit_per_minute: 0,
                token_cap_tokens: 0,
                pidfile: None,
            },
        )
        .await
        .unwrap();
        let base = format!("http://{}", server.addr);
        let client = reqwest::Client::new();
        let first: Value = client
            .post(format!("{base}/v1/chat/completions"))
            .json(&json!({
                "messages": [{"role": "user", "content": "start"}]
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let session = first["d_agent_session_id"].as_str().unwrap().to_string();

        let request = |content: &'static str| {
            let client = client.clone();
            let base = base.clone();
            let session = session.clone();
            async move {
                client
                    .post(format!("{base}/v1/chat/completions"))
                    .header("x-session-id", session)
                    .json(&json!({
                        "messages": [{"role": "user", "content": content}]
                    }))
                    .send()
                    .await
                    .unwrap()
                    .status()
            }
        };
        let (one, two) = tokio::join!(request("one"), request("two"));
        assert_eq!(one, StatusCode::OK);
        assert_eq!(two, StatusCode::OK);
        assert_eq!(max_seen.load(Ordering::SeqCst), 1);

        task.abort();
        server.handle.abort();
    }

    #[tokio::test]
    async fn rejects_requests_over_the_concurrency_cap() {
        let app = Router::new().route(
            "/v1/chat/completions",
            post(|Json(_body): Json<Value>| async {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                Json(json!({
                    "id": "chatcmpl-slow",
                    "object": "chat.completion",
                    "model": "mock-model",
                    "choices": [{
                        "index": 0,
                        "message": {"role": "assistant", "content": "pong"},
                        "finish_reason": "stop"
                    }],
                    "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let home = TempDir::new().unwrap();
        let paths =
            Paths::discover(Some(home.path().to_path_buf()), Some("gw-cap".into())).unwrap();
        let server = start(
            gateway_config(format!("http://{addr}/v1")),
            paths,
            GatewayOptions {
                host: "127.0.0.1".into(),
                port: 0,
                token: None,
                cors: false,
                max_concurrent: 1,
                live_stream: false,
                rate_limit_per_minute: 0,
                token_cap_tokens: 0,
                pidfile: None,
            },
        )
        .await
        .unwrap();
        let base = format!("http://{}", server.addr);
        let client = reqwest::Client::new();
        let request = |content: &'static str| {
            let client = client.clone();
            let base = base.clone();
            async move {
                client
                    .post(format!("{base}/v1/chat/completions"))
                    .json(&json!({
                        "messages": [{"role": "user", "content": content}]
                    }))
                    .send()
                    .await
                    .unwrap()
                    .status()
            }
        };
        let (one, two) = tokio::join!(request("one"), request("two"));
        let statuses = [one, two];
        assert!(statuses.contains(&StatusCode::OK), "statuses: {statuses:?}");
        assert!(
            statuses.contains(&StatusCode::TOO_MANY_REQUESTS),
            "statuses: {statuses:?}"
        );
        let metrics: Value = client
            .get(format!("{base}/metrics"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(metrics["requests"], 2);
        assert_eq!(metrics["rejected"], 1);
        assert_eq!(metrics["completed"], 1);

        task.abort();
        server.handle.abort();
    }

    #[tokio::test]
    async fn live_stream_forwards_deltas_and_metrics() {
        let (provider_url, _seen, provider_task) = mock_openai().await;
        let home = TempDir::new().unwrap();
        let paths =
            Paths::discover(Some(home.path().to_path_buf()), Some("gw-live".into())).unwrap();
        let server = start(
            gateway_config(provider_url),
            paths,
            GatewayOptions {
                host: "127.0.0.1".into(),
                port: 0,
                token: None,
                cors: false,
                max_concurrent: 16,
                live_stream: true,
                rate_limit_per_minute: 0,
                token_cap_tokens: 0,
                pidfile: None,
            },
        )
        .await
        .unwrap();
        let base = format!("http://{}", server.addr);
        let client = reqwest::Client::new();
        let response = client
            .post(format!("{base}/v1/chat/completions"))
            .json(&json!({
                "model": "mock-model",
                "stream": true,
                "messages": [{"role": "user", "content": "ping"}]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().get("x-session-id").is_some());
        let body = response.text().await.unwrap();
        assert!(body.contains("chat.completion.chunk"));
        assert!(body.contains("pong"));
        assert!(body.contains("\"finish_reason\":\"stop\""));
        assert!(body.ends_with("data: [DONE]\n\n") || body.contains("data: [DONE]"));

        let metrics: Value = client
            .get(format!("{base}/metrics"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(metrics["completed"], 1);
        assert_eq!(metrics["errors"], 0);
        assert_eq!(metrics["prompt_tokens"], 12);
        assert_eq!(metrics["completion_tokens"], 2);

        provider_task.abort();
        server.handle.abort();
    }

    #[test]
    fn extracts_system_and_latest_user_message() {
        let messages = vec![
            WireMessage {
                role: "system".into(),
                content: json!("be terse"),
            },
            WireMessage {
                role: "user".into(),
                content: json!("first"),
            },
            WireMessage {
                role: "user".into(),
                content: json!([{"type": "text", "text": "second"}]),
            },
        ];
        let prompt = prompt_from_messages(&messages, false, None).unwrap();
        assert!(prompt.contains("be terse"));
        assert!(prompt.contains("second"));
        assert!(!prompt.contains("first"));
    }

    #[test]
    fn model_id_parsing_per_format() {
        use crate::config::ProviderKind;
        let openai = json!({"data": [{"id": "gpt-x"}, {"id": "gpt-y"}]});
        assert_eq!(
            crate::provider::parse_model_ids(ProviderKind::Openai, &openai),
            vec!["gpt-x".to_string(), "gpt-y".to_string()]
        );
        let gemini = json!({"models": [{"name": "models/gemini-2.5-flash"}]});
        assert_eq!(
            crate::provider::parse_model_ids(ProviderKind::Gemini, &gemini),
            vec!["gemini-2.5-flash".to_string()]
        );
        let cfg = crate::config::ProviderConfig {
            base_url: "https://api.openai.com/v1".into(),
            ..Default::default()
        };
        assert_eq!(
            crate::provider::models_endpoint(&cfg),
            "https://api.openai.com/v1/models"
        );
        let cfg = crate::config::ProviderConfig {
            kind: ProviderKind::Gemini,
            base_url: "https://generativelanguage.googleapis.com".into(),
            ..Default::default()
        };
        assert_eq!(
            crate::provider::models_endpoint(&cfg),
            "https://generativelanguage.googleapis.com/v1beta/models"
        );
    }

    #[test]
    fn image_parts_become_notes() {
        let content = json!([
            {"type": "text", "text": "what is this?"},
            {"type": "image_url", "image_url": {"url": "https://example.com/x.png"}}
        ]);
        let text = message_text_with_images(&content, None);
        assert!(text.contains("what is this?"));
        assert!(text.contains("[image attached at https://example.com/x.png"));
        let data_url = json!([
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,Zm9v"}}
        ]);
        assert!(message_text_with_images(&data_url, None).contains("base64"));
    }

    #[test]
    fn stateless_prompt_includes_prior_turns() {
        let messages = vec![
            WireMessage {
                role: "user".into(),
                content: json!("first"),
            },
            WireMessage {
                role: "assistant".into(),
                content: json!("answer"),
            },
            WireMessage {
                role: "user".into(),
                content: json!("second"),
            },
        ];
        let prompt = prompt_from_messages(&messages, true, None).unwrap();
        assert!(prompt.contains("user: first"));
        assert!(prompt.contains("assistant: answer"));
        assert!(prompt.contains("user: second"));
    }
}
