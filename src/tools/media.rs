//! Media tools against the active provider's OpenAI-compatible endpoints:
//! vision chat completions, image generation, audio transcription and
//! text-to-speech. Hermes routes the same capabilities through a tool
//! gateway (Nous Portal), OpenAI, or a local OpenAI-compatible server;
//! here they reuse whatever endpoint the agent is already configured with,
//! so OpenRouter / Ollama / LM Studio / a self-hosted gateway all work.
//!
//! Binary payloads are hand-built (multipart) and base64 is encoded locally
//! to avoid pulling in extra dependencies.

use super::{object_schema, resolve_path, Tool, ToolContext, ToolResult};
use crate::config::ProviderKind;
use crate::message::ToolSchema;
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::path::Path;
use std::time::Duration;

const B64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub(crate) fn base64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            B64[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

fn mime_for(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "m4a" | "mp4" => "audio/mp4",
        "ogg" => "audio/ogg",
        "flac" => "audio/flac",
        _ => "application/octet-stream",
    }
}

pub(crate) struct MediaEndpoint {
    base_url: String,
    headers: reqwest::header::HeaderMap,
    model: String,
}

/// Resolves the active provider as an OpenAI-compatible media endpoint.
fn endpoint(ctx: &ToolContext, model_override: Option<&str>) -> Result<MediaEndpoint> {
    endpoint_for_config(&ctx.cfg, model_override)
}

/// Shared by the media tools and the messaging channels (voice notes).
pub(crate) fn endpoint_for_config(
    cfg: &crate::config::Config,
    model_override: Option<&str>,
) -> Result<MediaEndpoint> {
    let provider = cfg
        .active_provider()
        .context("no active provider configured")?;
    if provider.kind != ProviderKind::Openai {
        return Err(anyhow!(
            "media tools use OpenAI-compatible endpoints; the active provider '{}' uses the {} wire format",
            cfg.agent.provider,
            provider.kind.as_str()
        ));
    }
    let api_key = provider.resolved_api_key(&cfg.agent.provider);
    let headers = crate::provider::build_headers(
        api_key.as_deref(),
        provider.auth_style(),
        &provider
            .headers
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect::<Vec<_>>(),
        &[],
    )
    .map_err(|e| anyhow!("{e}"))?;
    Ok(MediaEndpoint {
        base_url: provider.base_url.trim_end_matches('/').to_string(),
        headers,
        model: model_override
            .map(str::to_string)
            .unwrap_or_else(|| cfg.agent.model.clone()),
    })
}

fn client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(300))
        .connect_timeout(Duration::from_secs(20))
        .user_agent(format!("d-agent/{}", crate::VERSION))
        .build()
        .map_err(|e| anyhow!("building HTTP client: {e}"))
}

async fn post_json(ep: &MediaEndpoint, suffix: &str, body: Value) -> Result<Value> {
    let url = format!("{}/{}", ep.base_url, suffix.trim_start_matches('/'));
    let resp = client()?
        .post(&url)
        .headers(ep.headers.clone())
        .json(&body)
        .send()
        .await
        .map_err(|e| anyhow!("POST {url}: {e}"))?;
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| anyhow!("reading {url} response: {e}"))?;
    if !status.is_success() {
        return Err(anyhow!(
            "{url} returned HTTP {status}: {}",
            crate::util::truncate_chars(&text, 800)
        ));
    }
    serde_json::from_str(&text).map_err(|e| anyhow!("{url} returned non-JSON ({e})"))
}

fn read_capped(path: &Path, max_bytes: u64) -> Result<Vec<u8>> {
    let meta = std::fs::metadata(path).with_context(|| format!("stat {}", path.display()))?;
    if meta.len() > max_bytes {
        return Err(anyhow!(
            "{} is {} bytes; cap is {} bytes",
            path.display(),
            meta.len(),
            max_bytes
        ));
    }
    std::fs::read(path).with_context(|| format!("reading {}", path.display()))
}

// ---------------------------------------------------------------- vision

pub struct VisionTool;

#[async_trait]
impl Tool for VisionTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema::new(
            "vision",
            "Analyze an image file with the active provider's vision model. Pass a question plus \
             a local image path; returns the model's description/answer. Use for screenshots, \
             diagrams and photos the agent cannot otherwise see.",
            object_schema(
                json!({
                    "path": {"type": "string", "description": "Local image file (png/jpg/gif/webp)."},
                    "prompt": {"type": "string", "description": "Question or instruction about the image."},
                    "model": {"type": "string", "description": "Optional vision model id (default: media.vision_model or the agent model)."}
                }),
                &["path", "prompt"],
            ),
        )
    }

    fn toolset(&self) -> &'static str {
        "media"
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> ToolResult {
        match self.run(&args, ctx).await {
            Ok(out) => ToolResult::ok(out),
            Err(err) => ToolResult::error(format!("{err:#}")),
        }
    }
}

impl VisionTool {
    async fn run(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let raw_path = args
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("path is required"))?;
        let prompt = args
            .get("prompt")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| anyhow!("prompt is required"))?;
        let path = resolve_path(&ctx.cwd, raw_path)?;
        let cap = ctx.cfg.media.max_image_mb.max(1) * 1024 * 1024;
        let bytes = read_capped(&path, cap)?;
        let model = args
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| ctx.cfg.media.vision_model.clone());
        let ep = endpoint(ctx, model.as_deref())?;
        let data_url = format!("data:{};base64,{}", mime_for(&path), base64_encode(&bytes));
        let value = post_json(
            &ep,
            "chat/completions",
            json!({
                "model": ep.model,
                "messages": [{
                    "role": "user",
                    "content": [
                        {"type": "text", "text": prompt},
                        {"type": "image_url", "image_url": {"url": data_url}}
                    ]
                }],
                "max_tokens": 1024
            }),
        )
        .await?;
        let text = value
            .pointer("/choices/0/message/content")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("vision response had no choices[0].message.content: {value}"))?;
        Ok(text.to_string())
    }
}

// ---------------------------------------------------------- image generation

pub struct GenerateImageTool;

#[async_trait]
impl Tool for GenerateImageTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema::new(
            "generate_image",
            "Generate an image from a text prompt via the active provider's images endpoint and \
             save it to a local file. Returns the saved path and size.",
            object_schema(
                json!({
                    "prompt": {"type": "string", "description": "Image prompt."},
                    "path": {"type": "string", "description": "Destination file (.png default: generated.png in cwd)."},
                    "model": {"type": "string", "description": "Optional image model id (default: media.image_model)."},
                    "size": {"type": "string", "description": "Optional size, e.g. 1024x1024."}
                }),
                &["prompt"],
            ),
        )
    }

    fn toolset(&self) -> &'static str {
        "media"
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> ToolResult {
        match self.run(&args, ctx).await {
            Ok(out) => ToolResult::ok(out),
            Err(err) => ToolResult::error(format!("{err:#}")),
        }
    }
}

impl GenerateImageTool {
    async fn run(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let prompt = args
            .get("prompt")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| anyhow!("prompt is required"))?;
        let target = match args.get("path").and_then(Value::as_str) {
            Some(p) if !p.trim().is_empty() => resolve_path(&ctx.cwd, p)?,
            _ => ctx.cwd.join("generated.png"),
        };
        if !ctx.approve(&format!(
            "Generate image '{}' -> {}?",
            crate::util::truncate_chars(prompt, 120),
            target.display()
        )) {
            return Err(anyhow!("image generation rejected by approval policy"));
        }
        let model = args
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| ctx.cfg.media.image_model.clone());
        let ep = endpoint(ctx, Some(&model))?;
        let mut body = json!({"model": model, "prompt": prompt, "n": 1});
        if let Some(size) = args.get("size").and_then(Value::as_str) {
            body["size"] = json!(size);
        }
        let value = post_json(&ep, "images/generations", body).await?;
        let written = save_first_image(&value, &target).await?;
        Ok(format!(
            "Saved generated image ({written} bytes) to {}",
            target.display()
        ))
    }
}

/// Saves `data[0]` (base64 or URL) from an OpenAI images response.
/// Returns the number of bytes written.
pub(crate) async fn save_first_image(value: &Value, target: &Path) -> Result<usize> {
    let first = value
        .pointer("/data/0")
        .ok_or_else(|| anyhow!("image response had no data[0]: {value}"))?
        .clone();
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    if let Some(b64) = first.get("b64_json").and_then(Value::as_str) {
        let bytes = base64_decode(b64)?;
        std::fs::write(target, &bytes).with_context(|| format!("writing {}", target.display()))?;
        return Ok(bytes.len());
    }
    if let Some(url) = first.get("url").and_then(Value::as_str) {
        let bytes = client()?
            .get(url)
            .send()
            .await
            .map_err(|e| anyhow!("downloading generated image: {e}"))?
            .bytes()
            .await
            .map_err(|e| anyhow!("reading generated image: {e}"))?;
        std::fs::write(target, &bytes).with_context(|| format!("writing {}", target.display()))?;
        return Ok(bytes.len());
    }
    Err(anyhow!(
        "image response contained neither b64_json nor url: {value}"
    ))
}

pub struct EditImageTool;

#[async_trait]
impl Tool for EditImageTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema::new(
            "edit_image",
            "Edit an existing image with a text instruction via the active provider's              images/edits endpoint. The source image is uploaded; the result is saved locally.",
            object_schema(
                json!({
                    "path": {"type": "string", "description": "Source image file to edit."},
                    "prompt": {"type": "string", "description": "Edit instruction, e.g. 'make the sky sunset-orange'."},
                    "out": {"type": "string", "description": "Destination file (default: <source-stem>-edited.png)."},
                    "model": {"type": "string", "description": "Optional image model id (default: media.image_model)."}
                }),
                &["path", "prompt"],
            ),
        )
    }

    fn toolset(&self) -> &'static str {
        "media"
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> ToolResult {
        match self.run(&args, ctx).await {
            Ok(out) => ToolResult::ok(out),
            Err(err) => ToolResult::error(format!("{err:#}")),
        }
    }
}

impl EditImageTool {
    async fn run(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let raw_path = args
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("path is required"))?;
        let prompt = args
            .get("prompt")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| anyhow!("prompt is required"))?;
        let source = resolve_path(&ctx.cwd, raw_path)?;
        let target = match args.get("out").and_then(Value::as_str) {
            Some(p) if !p.trim().is_empty() => resolve_path(&ctx.cwd, p)?,
            _ => {
                let stem = source
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("image");
                source.with_file_name(format!("{stem}-edited.png"))
            }
        };
        if !ctx.approve(&format!(
            "Edit image '{}' ({} -> {})?",
            crate::util::truncate_chars(prompt, 120),
            source.display(),
            target.display()
        )) {
            return Err(anyhow!("image edit rejected by approval policy"));
        }
        let bytes = read_capped(&source, 25 * 1024 * 1024)?;
        let model = args
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| ctx.cfg.media.image_model.clone());
        let ep = endpoint(ctx, Some(&model))?;
        let url = format!("{}/images/edits", ep.base_url.trim_end_matches('/'));
        let boundary = format!("dagent{}", crate::util::new_id("b"));
        let file_name = source
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("image.png");
        let mut body: Vec<u8> = Vec::new();
        for (name, value) in [("model", model.as_str()), ("prompt", prompt), ("n", "1")] {
            body.extend_from_slice(
                format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n")
                    .as_bytes(),
            );
        }
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"{file_name}\"\r\nContent-Type: {}\r\n\r\n",
                mime_for(&source)
            )
            .as_bytes(),
        );
        body.extend_from_slice(&bytes);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let resp = client()?
            .post(&url)
            .headers(ep.headers.clone())
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(body)
            .send()
            .await
            .map_err(|e| anyhow!("POST {url}: {e}"))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| anyhow!("reading {url} response: {e}"))?;
        if !status.is_success() {
            return Err(anyhow!(
                "{url} returned HTTP {status}: {}",
                crate::util::truncate_chars(&text, 800)
            ));
        }
        let value: Value =
            serde_json::from_str(&text).map_err(|e| anyhow!("{url} returned non-JSON ({e})"))?;
        let written = save_first_image(&value, &target).await?;
        Ok(format!(
            "Saved edited image ({written} bytes) to {}",
            target.display()
        ))
    }
}

pub(crate) fn base64_decode(input: &str) -> Result<Vec<u8>> {
    let mut table = [255u8; 256];
    for (i, &c) in B64.iter().enumerate() {
        table[c as usize] = i as u8;
    }
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    let mut out = Vec::with_capacity(clean.len() * 3 / 4);
    for chunk in clean.chunks(4) {
        let mut vals = [0u8; 4];
        let mut pad = 0usize;
        for (i, &c) in chunk.iter().enumerate() {
            if c == b'=' {
                pad += 1;
                vals[i] = 0;
            } else {
                let v = table[c as usize];
                if v == 255 {
                    return Err(anyhow!("invalid base64 character"));
                }
                vals[i] = v;
            }
        }
        let n = ((vals[0] as u32) << 18)
            | ((vals[1] as u32) << 12)
            | ((vals[2] as u32) << 6)
            | vals[3] as u32;
        out.push((n >> 16) as u8);
        if pad < 2 {
            out.push((n >> 8) as u8);
        }
        if pad < 1 {
            out.push(n as u8);
        }
    }
    Ok(out)
}

// ------------------------------------------------------------- transcription

pub struct TranscribeAudioTool;

#[async_trait]
impl Tool for TranscribeAudioTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema::new(
            "transcribe_audio",
            "Transcribe a local audio file to text via the active provider's audio/transcriptions \
             endpoint (Whisper-compatible). Returns the transcript.",
            object_schema(
                json!({
                    "path": {"type": "string", "description": "Local audio file (mp3/wav/m4a/ogg/flac)."},
                    "model": {"type": "string", "description": "Optional transcription model (default: media.transcription_model)."},
                    "language": {"type": "string", "description": "Optional ISO language hint, e.g. en or id."}
                }),
                &["path"],
            ),
        )
    }

    fn toolset(&self) -> &'static str {
        "media"
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> ToolResult {
        match self.run(&args, ctx).await {
            Ok(out) => ToolResult::ok(out),
            Err(err) => ToolResult::error(format!("{err:#}")),
        }
    }
}

impl TranscribeAudioTool {
    async fn run(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let raw_path = args
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("path is required"))?;
        let path = resolve_path(&ctx.cwd, raw_path)?;
        let bytes = read_capped(&path, 25 * 1024 * 1024)?;
        let model = args
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| ctx.cfg.media.transcription_model.clone());
        let ep = endpoint(ctx, Some(&model))?;
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("audio.wav")
            .to_string();
        transcribe_upload(
            &ep,
            &model,
            &file_name,
            mime_for(&path),
            &bytes,
            args.get("language").and_then(Value::as_str),
        )
        .await
    }
}

/// Multipart transcription upload shared by `transcribe_audio` and the
/// Telegram voice-note path in `channels`.
pub(crate) async fn transcribe_upload(
    ep: &MediaEndpoint,
    model: &str,
    file_name: &str,
    mime: &str,
    bytes: &[u8],
    language: Option<&str>,
) -> Result<String> {
    let url = format!("{}/audio/transcriptions", ep.base_url);
    let boundary = format!("dagent{}", crate::util::new_id("b"));
    let mut body: Vec<u8> = Vec::new();
    let mut part = |name: &str, value: &str| {
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n")
                .as_bytes(),
        );
    };
    part("model", model);
    if let Some(lang) = language {
        part("language", lang);
    }
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{file_name}\"\r\nContent-Type: {mime}\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let resp = client()?
        .post(&url)
        .headers(ep.headers.clone())
        .header(
            "content-type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(body)
        .send()
        .await
        .map_err(|e| anyhow!("POST {url}: {e}"))?;
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| anyhow!("reading {url} response: {e}"))?;
    if !status.is_success() {
        return Err(anyhow!(
            "{url} returned HTTP {status}: {}",
            crate::util::truncate_chars(&text, 800)
        ));
    }
    let value: Value =
        serde_json::from_str(&text).map_err(|e| anyhow!("{url} returned non-JSON ({e})"))?;
    value
        .get("text")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| anyhow!("transcription response had no text field: {value}"))
}

// ------------------------------------------------------------------- speech

pub struct SpeakTextTool;

#[async_trait]
impl Tool for SpeakTextTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema::new(
            "speak_text",
            "Synthesize speech from text via the active provider's audio/speech endpoint and \
             save it as an audio file.",
            object_schema(
                json!({
                    "text": {"type": "string", "description": "Text to speak."},
                    "path": {"type": "string", "description": "Destination audio file (default: speech.mp3 in cwd)."},
                    "voice": {"type": "string", "description": "Optional voice (default: media.tts_voice)."},
                    "model": {"type": "string", "description": "Optional TTS model (default: media.tts_model)."}
                }),
                &["text"],
            ),
        )
    }

    fn toolset(&self) -> &'static str {
        "media"
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> ToolResult {
        match self.run(&args, ctx).await {
            Ok(out) => ToolResult::ok(out),
            Err(err) => ToolResult::error(format!("{err:#}")),
        }
    }
}

impl SpeakTextTool {
    async fn run(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let text = args
            .get("text")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| anyhow!("text is required"))?;
        let target = match args.get("path").and_then(Value::as_str) {
            Some(p) if !p.trim().is_empty() => resolve_path(&ctx.cwd, p)?,
            _ => ctx.cwd.join("speech.mp3"),
        };
        if !ctx.approve(&format!("Synthesize speech -> {}?", target.display())) {
            return Err(anyhow!("speech synthesis rejected by approval policy"));
        }
        let model = args
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| ctx.cfg.media.tts_model.clone());
        let voice = args
            .get("voice")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| ctx.cfg.media.tts_voice.clone());
        let ep = endpoint(ctx, Some(&model))?;
        let bytes = speech_bytes(&ep, &model, &voice, text).await?;
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        std::fs::write(&target, &bytes).with_context(|| format!("writing {}", target.display()))?;
        Ok(format!(
            "Saved speech ({} bytes) to {}",
            bytes.len(),
            target.display()
        ))
    }
}

/// Synthesizes speech via the provider's audio/speech endpoint.
/// Shared by `speak_text` and Telegram voice replies.
pub(crate) async fn speech_bytes(
    ep: &MediaEndpoint,
    model: &str,
    voice: &str,
    text: &str,
) -> Result<Vec<u8>> {
    let url = format!("{}/audio/speech", ep.base_url.trim_end_matches('/'));
    let resp = client()?
        .post(&url)
        .headers(ep.headers.clone())
        .json(&json!({
            "model": model,
            "voice": voice,
            "input": text,
            "response_format": "mp3"
        }))
        .send()
        .await
        .map_err(|e| anyhow!("POST {url}: {e}"))?;
    let status = resp.status();
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| anyhow!("reading {url} response: {e}"))?;
    if !status.is_success() {
        return Err(anyhow!(
            "{url} returned HTTP {status}: {}",
            crate::util::truncate_chars(&String::from_utf8_lossy(&bytes), 800)
        ));
    }
    Ok(bytes.to_vec())
}

/// Describes raw image bytes with the configured vision model. Shared by
/// the `vision` tool path, sticker intake and channel image handling.
pub(crate) async fn describe_image_bytes(
    cfg: &crate::config::Config,
    bytes: &[u8],
    mime: &str,
    prompt: &str,
) -> Result<String> {
    let model = cfg.media.vision_model.clone();
    let ep = endpoint_for_config(cfg, model.as_deref())?;
    let data_url = format!("data:{mime};base64,{}", base64_encode(bytes));
    let value = post_json(
        &ep,
        "chat/completions",
        json!({
            "model": ep.model,
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": prompt},
                    {"type": "image_url", "image_url": {"url": data_url}}
                ]
            }],
            "max_tokens": 400
        }),
    )
    .await?;
    value
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .map(str::trim)
        .map(str::to_string)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| anyhow!("vision response had no choices[0].message.content"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_roundtrip() {
        for data in [
            b"".as_slice(),
            b"f",
            b"fo",
            b"foo",
            b"foobarbaz",
            &[0u8, 255, 128],
        ] {
            let encoded = base64_encode(data);
            assert_eq!(base64_decode(&encoded).unwrap(), data);
        }
        assert_eq!(base64_encode(b"foo"), "Zm9v");
    }

    #[test]
    fn mime_mapping() {
        assert_eq!(mime_for(Path::new("a.PNG")), "image/png");
        assert_eq!(mime_for(Path::new("a.wav")), "audio/wav");
        assert_eq!(mime_for(Path::new("a.bin")), "application/octet-stream");
    }
}
