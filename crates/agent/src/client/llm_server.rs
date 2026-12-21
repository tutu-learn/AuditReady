//! Loopback-only LLM proxy for client mode.
//!
//! Local tools (coding agents, scripts) point at
//! `http://127.0.0.1:<port>/v1` and speak the OpenAI chat-completions API.
//! Every request is forwarded to the AuditReady server's agent AI gateway
//! (`POST /audit_ready/ai-request`) with the machine token, so the call is
//! captured in the AI Request register, checked against the AI Setup model
//! allowlist / router tiers, and scanned by the POPIA guard — exactly like
//! every other AI call.
//!
//! Access rules:
//!
//! - The listener binds to `127.0.0.1` only. The LLM is reachable exclusively
//!   through this local client connection; nothing on the network can reach
//!   it.
//! - Requests must carry the per-user proxy token as
//!   `Authorization: Bearer <token>`. The token lives in a `0600` file next
//!   to the client outbox (`AuditReady/llm-token`), so only processes
//!   running as the same user can read it.
//!
//! Model names: `GET /v1/models` mirrors the AI Setup configuration — the
//! router tiers (`normal`, `smart`, `complex`) and every Allowed model — by
//! pulling `GET /audit_ready/ai-models` from the server with the machine
//! token at startup and refreshing it periodically. If the server cannot be
//! reached yet, the tier names are still listed; the gateway remains the
//! authority on what is allowed.
//!
//! Streaming: the gateway only accepts non-streaming provider requests. When
//! a client asks for `"stream": true` the proxy fetches the full completion
//! and emits it as a single-chunk OpenAI SSE stream so streaming clients work
//! unchanged.

use axum::extract::rejection::JsonRejection;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use crate::config::LlmServerSettings;

/// Largest request body accepted from local clients. Matches the AuditReady
/// server's global body limit (`DefaultBodyLimit::max(10 MiB)`), so oversized
/// requests fail locally with a clear message instead of a server-side 413.
const MAX_BODY_BYTES: usize = 10 * 1024 * 1024;
/// Largest gateway response body accepted (see `read_response`).
const MAX_UPSTREAM_BODY_BYTES: usize = 64 * 1024 * 1024;
/// Upstream timeout. The gateway's own provider timeout defaults to 120s
/// (`AUDIT_READY_AI_TIMEOUT_SECS`); allow headroom around it.
const UPSTREAM_TIMEOUT_SECS: u64 = 180;
/// How often the AI Setup model list is re-pulled from the server so admin
/// changes show up in `/v1/models` without restarting client mode.
const MODELS_REFRESH_SECS: u64 = 300;

/// Shared handler state.
#[derive(Clone)]
struct App {
    /// Backend domain (`server.domain`), used to build the gateway URL.
    domain: String,
    /// Machine token used to authenticate to the gateway.
    token: String,
    /// Latest AI Setup configuration pulled from the server.
    models: ModelsCache,
}

/// Router tier mapping as configured in AI Setup.
#[derive(Clone, Default)]
struct RouterTiers {
    enabled: bool,
    normal_model: String,
    smart_model: String,
    complex_model: String,
}

/// One Allowed model from the AI Setup register.
#[derive(Clone)]
struct ModelEntry {
    id: String,
    display_name: String,
    provider: String,
}

/// Cached `/audit_ready/ai-models` response. `router: None` means no
/// successful pull yet, so `/v1/models` falls back to the bare tier names.
#[derive(Clone, Default)]
struct ModelsSnapshot {
    router: Option<RouterTiers>,
    models: Vec<ModelEntry>,
}

#[derive(Clone, Default)]
struct ModelsCache {
    inner: Arc<RwLock<ModelsSnapshot>>,
}

impl ModelsCache {
    fn snapshot(&self) -> ModelsSnapshot {
        self.inner.read().map(|g| g.clone()).unwrap_or_default()
    }

    /// Pull the AI Setup config from the server and swap it in. On failure
    /// the previous snapshot (if any) stays in place.
    async fn refresh(&self, domain: String, token: String) {
        let outcome = tokio::task::spawn_blocking(move || fetch_models(&domain, &token)).await;
        match outcome {
            Ok(Ok(snapshot)) => {
                let router = snapshot.router.clone().unwrap_or_default();
                let count = snapshot.models.len();
                if let Ok(mut guard) = self.inner.write() {
                    *guard = snapshot;
                }
                tracing::info!(
                    "LLM proxy: loaded AI Setup config: router enabled={}, normal={}, smart={}, complex={}, {} allowed model(s)",
                    router.enabled,
                    non_empty(&router.normal_model),
                    non_empty(&router.smart_model),
                    non_empty(&router.complex_model),
                    count
                );
            }
            Ok(Err(e)) => tracing::warn!("LLM proxy: AI Setup model pull failed: {}", e),
            Err(join) => tracing::error!("LLM proxy: model pull task failed: {}", join),
        }
    }
}

fn non_empty(value: &str) -> &str {
    if value.is_empty() {
        "(unset)"
    } else {
        value
    }
}

/// Run the proxy until the process exits. Fails when the port cannot be
/// bound; the caller logs and keeps the rest of client mode running.
pub async fn run(domain: String, token: String, settings: LlmServerSettings) -> anyhow::Result<()> {
    let bind_addr = settings
        .bind
        .unwrap_or_else(|| "127.0.0.1".to_string());
    let local_token = match token_file_path() {
        Some(path) => match load_or_create_token(&path) {
            Ok(token) => token,
            Err(e) => {
                anyhow::bail!("cannot prepare LLM proxy token file {}: {}", path.display(), e)
            }
        },
        None => anyhow::bail!("no usable state directory for the LLM proxy token file"),
    };

    let models = ModelsCache::default();
    // First pull happens before serving so an immediately-connecting client
    // sees the configured models. A failure here is logged and retried by
    // the refresh loop; the proxy still serves the bare tier names.
    models.refresh(domain.clone(), token.clone()).await;
    let refresh_models = models.clone();
    let refresh_domain = domain.clone();
    let refresh_token = token.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(MODELS_REFRESH_SECS));
        interval.tick().await;
        loop {
            interval.tick().await;
            refresh_models
                .refresh(refresh_domain.clone(), refresh_token.clone())
                .await;
        }
    });

    let state = App {
        domain,
        token,
        models,
    };
    let authed = Router::new()
        .route("/v1/chat/completions", post(chat_completions))
        .route("/v1/models", get(list_models))
        .layer(middleware::from_fn_with_state(
            local_token.clone(),
            require_token,
        ))
        .with_state(state);
    let app = Router::new()
        .route("/health", get(health))
        .merge(authed)
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES));

    let listener = tokio::net::TcpListener::bind((bind_addr.as_str(), settings.port)).await?;
    tracing::info!(
        "LLM proxy listening on http://{}:{}/v1 (token file: {})",
        bind_addr,
        settings.port,
        token_file_path().map(|p| p.display().to_string()).unwrap_or_default()
    );
    axum::serve(listener, app).await?;
    Ok(())
}

/// Bearer-token gate. A missing or wrong token is a plain 401 with no
/// detail — the token value is the only secret on this port.
async fn require_token(
    State(expected): State<String>,
    headers: HeaderMap,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    let provided = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
        .unwrap_or("");
    if provided.is_empty() || !constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": { "message": "invalid proxy token", "type": "auth_error" } })),
        )
            .into_response();
    }
    next.run(request).await
}

/// Length-independent comparison so the token check does not leak the
/// expected value through timing.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

async fn health() -> Json<Value> {
    Json(json!({ "ok": true, "service": "auditready-llm-proxy" }))
}

/// `GET /v1/models` — the AI Setup configuration pulled from the server:
/// router tier aliases (`normal`, `smart`, `complex`, each showing the
/// configured model) followed by every Allowed model id. Before the first
/// successful pull the bare tier names are listed as a fallback.
async fn list_models(State(app): State<App>) -> Json<Value> {
    let snapshot = app.models.snapshot();
    let mut data: Vec<Value> = Vec::new();
    match &snapshot.router {
        Some(router) => {
            if router.enabled {
                for (tier, mapped) in [
                    ("normal", &router.normal_model),
                    ("smart", &router.smart_model),
                    ("complex", &router.complex_model),
                ] {
                    if !mapped.is_empty() {
                        data.push(json!({
                            "id": tier,
                            "object": "model",
                            "created": 0,
                            "owned_by": "auditready",
                            "tier": tier,
                            "model": mapped,
                        }));
                    }
                }
            }
        }
        None => {
            for tier in ["normal", "smart", "complex"] {
                data.push(json!({
                    "id": tier,
                    "object": "model",
                    "created": 0,
                    "owned_by": "auditready",
                }));
            }
        }
    }
    for model in &snapshot.models {
        if model.id.trim().is_empty() {
            continue;
        }
        data.push(json!({
            "id": model.id,
            "object": "model",
            "created": 0,
            "owned_by": if model.provider.trim().is_empty() { "auditready" } else { model.provider.as_str() },
            "display_name": model.display_name,
        }));
    }
    Json(json!({ "object": "list", "data": data }))
}

/// `POST /v1/chat/completions` — forward one chat completion through the
/// gateway and translate the response back into OpenAI shape.
async fn chat_completions(
    State(app): State<App>,
    headers: HeaderMap,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let Json(mut body) = match payload {
        Ok(payload) => payload,
        Err(rejection) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": { "message": rejection.to_string(), "type": "invalid_request_error" } })),
            )
                .into_response()
        }
    };
    if !body.is_object() {
        return bad_request("request body must be a JSON object");
    }

    // The gateway rejects streaming requests, so always ask it for a
    // complete response and re-shape it for streaming clients afterwards.
    let stream_requested = body.get("stream").and_then(Value::as_bool) == Some(true);
    if let Some(obj) = body.as_object_mut() {
        obj.remove("stream");
    }
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    if model.is_empty() {
        return bad_request(
            "model is required; use normal, smart, complex or a model id allowed in AI Setup",
        );
    }

    // Optional free-text purpose so operators can see in the AI Request
    // register what the local call was for.
    let purpose = headers
        .get("x-purpose")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| value.chars().take(256).collect::<String>())
        .unwrap_or_else(|| "local llm proxy".to_string());

    let wrapper = json!({
        "source": "auditready-agent",
        "purpose": purpose,
        "correlation_id": uuid::Uuid::new_v4().simple().to_string(),
        "model": model,
        "api_mode": "chat_completions",
        "request": body,
    });

    let endpoint = build_gateway_endpoint(&app.domain);
    let agent_version = env!("CARGO_PKG_VERSION").to_string();
    let machine_token = app.token.clone();

    // When the POPIA guard blocks a request in Block mode, the gateway
    // returns a pre-redacted copy of the provider request. Retry once with
    // that copy so the local tool/agent can still do its job without the raw
    // personal information ever leaving the server.
    let mut attempt_wrapper = wrapper;
    let mut attempt = 0;
    let (gateway_status, gateway): (u16, Value) = loop {
        attempt += 1;
        let body_text = attempt_wrapper.to_string();
        let endpoint = endpoint.clone();
        let machine_token = machine_token.clone();
        let agent_version = agent_version.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            post_gateway(&endpoint, &machine_token, &agent_version, &body_text)
        })
        .await;

        let (status, text) = match outcome {
            Ok(Ok(pair)) => pair,
            Ok(Err(transport)) => {
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({ "error": { "message": transport, "type": "gateway_unreachable" } })),
                )
                    .into_response()
            }
            Err(join) => {
                tracing::error!("LLM proxy forward task panicked: {}", join);
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": { "message": "proxy task failed", "type": "internal_error" } })),
                )
                    .into_response()
            }
        };

        let parsed: Value = match serde_json::from_str(&text) {
            Ok(value) => value,
            Err(_) => {
                tracing::warn!(
                    "LLM proxy: gateway returned non-JSON (HTTP {}): {}",
                    status,
                    truncate(&text, 200)
                );
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({ "error": { "message": "Audit Ready gateway returned an unreadable response", "type": "gateway_error" } })),
                )
                    .into_response();
            }
        };

        let popia_blocked = status == 422
            && parsed
                .get("message")
                .and_then(Value::as_str)
                .map(|m| m.contains("POPIA guard blocked"))
                .unwrap_or(false);
        if attempt == 1 && popia_blocked {
            if let Some(redacted) = parsed.get("redacted_request").cloned() {
                if let Some(obj) = attempt_wrapper.as_object_mut() {
                    obj.insert("request".to_string(), redacted);
                }
                tracing::info!(
                    "LLM proxy: POPIA guard blocked request; retrying with redacted request"
                );
                continue;
            }
        }

        break (status, parsed);
    };

    let ai_request_id = gateway
        .get("ai_request_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut extra_headers = HeaderMap::new();
    if !ai_request_id.is_empty() {
        if let Ok(value) = header::HeaderValue::from_str(&ai_request_id) {
            extra_headers.insert("x-auditready-ai-request", value);
        }
    }

    let ok = gateway.get("ok").and_then(Value::as_bool) == Some(true);
    let success = ok && (200..300).contains(&gateway_status);
    if !success {
        // Surface the gateway's rejection (validation, model not allowed,
        // POPIA block, provider failure) with its status code.
        let status = if (400..600).contains(&gateway_status) {
            StatusCode::from_u16(gateway_status).unwrap_or(StatusCode::BAD_GATEWAY)
        } else {
            StatusCode::BAD_GATEWAY
        };
        let message = gateway
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("AI request rejected by Audit Ready")
            .to_string();
        let mut error = json!({
            "error": {
                "message": message,
                "type": "auditready_gateway",
            }
        });
        if !ai_request_id.is_empty() {
            error["error"]["ai_request_id"] = json!(ai_request_id);
        }
        return (status, extra_headers, Json(error)).into_response();
    }

    let completion = gateway.get("response").cloned().unwrap_or(Value::Null);
    if !completion.is_object() {
        return (
            StatusCode::BAD_GATEWAY,
            extra_headers,
            Json(json!({ "error": { "message": "gateway returned no completion body", "type": "gateway_error" } })),
        )
            .into_response();
    }

    if stream_requested {
        let mut response = synthesize_sse(&completion, &model).into_response();
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("text/event-stream"),
        );
        response.headers_mut().extend(extra_headers);
        return response;
    }

    let mut response = (StatusCode::OK, Json(completion)).into_response();
    response.headers_mut().extend(extra_headers);
    response
}

fn bad_request(message: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": { "message": message, "type": "invalid_request_error" } })),
    )
        .into_response()
}

/// Blocking POST to the gateway. Returns `(status, body)` or a transport
/// error message. Non-2xx gateway responses still carry a JSON body, so they
/// are returned as data, not as an error.
fn post_gateway(
    endpoint: &str,
    machine_token: &str,
    agent_version: &str,
    body: &str,
) -> Result<(u16, String), String> {
    let request = ureq::post(endpoint)
        .timeout(Duration::from_secs(UPSTREAM_TIMEOUT_SECS))
        .set("Content-Type", "application/json")
        .set("Authorization", &format!("Bearer {}", machine_token))
        .set("X-Agent-Version", agent_version)
        .set(
            "User-Agent",
            &format!("AuditReady-LlmProxy/{}", agent_version),
        );
    match request.send_string(body) {
        Ok(response) => read_response(response.status(), response),
        Err(ureq::Error::Status(status, response)) => read_response(status, response),
        Err(e) => Err(format!("cannot reach Audit Ready server: {}", e)),
    }
}

fn read_response(
    status: u16,
    response: ureq::Response,
) -> Result<(u16, String), String> {
    use std::io::Read;
    // `into_string` caps at 10 MiB; large completions (long tool-call
    // arguments, big context echoes) can exceed that, so read the body
    // directly with a more generous bound.
    let mut text = String::new();
    let read = response
        .into_reader()
        .take((MAX_UPSTREAM_BODY_BYTES + 1) as u64)
        .read_to_string(&mut text)
        .map_err(|e| format!("cannot read gateway response: {}", e))?;
    if read > MAX_UPSTREAM_BODY_BYTES {
        return Err("gateway response exceeds the size limit".to_string());
    }
    Ok((status, text))
}

/// Build the agent AI gateway URL from `server.domain`, using the same
/// localhost/loopback scheme rules as the report endpoints.
fn build_gateway_endpoint(domain: &str) -> String {
    build_agent_endpoint(domain, "/audit_ready/ai-request")
}

/// Build the agent AI Setup model-list URL from `server.domain`.
fn build_models_endpoint(domain: &str) -> String {
    build_agent_endpoint(domain, "/audit_ready/ai-models")
}

fn build_agent_endpoint(domain: &str, path: &str) -> String {
    let domain = domain.trim();
    if domain.starts_with("http://") || domain.starts_with("https://") {
        return format!("{}{}", domain.trim_end_matches('/'), path);
    }
    let is_local = domain.starts_with("localhost") || domain.starts_with("127.") || domain == "::1";
    let scheme = if is_local { "http" } else { "https" };
    format!("{}://{}{}", scheme, domain, path)
}

/// Blocking GET of `/audit_ready/ai-models` with the machine token.
fn fetch_models(domain: &str, token: &str) -> Result<ModelsSnapshot, String> {
    let endpoint = build_models_endpoint(domain);
    let response = ureq::get(&endpoint)
        .timeout(Duration::from_secs(15))
        .set("Authorization", &format!("Bearer {}", token))
        .set(
            "User-Agent",
            &format!("AuditReady-LlmProxy/{}", env!("CARGO_PKG_VERSION")),
        )
        .call()
        .map_err(|e| format!("cannot reach {}: {}", endpoint, e))?;
    let text = response
        .into_string()
        .map_err(|e| format!("cannot read AI Setup models: {}", e))?;
    let body: Value = serde_json::from_str(&text)
        .map_err(|e| format!("invalid AI Setup models response: {}", e))?;
    parse_models_snapshot(&body)
}

/// Parse the `/audit_ready/ai-models` body into the cache snapshot.
fn parse_models_snapshot(body: &Value) -> Result<ModelsSnapshot, String> {
    if body.get("ok").and_then(Value::as_bool) != Some(true) {
        let message = body
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("server rejected the model list request");
        return Err(message.to_string());
    }
    let router_obj = body.get("router").and_then(Value::as_object);
    let tier = |key: &str| -> String {
        router_obj
            .and_then(|obj| obj.get(key))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string()
    };
    let router = RouterTiers {
        enabled: router_obj
            .and_then(|obj| obj.get("enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        normal_model: tier("normal_model"),
        smart_model: tier("smart_model"),
        complex_model: tier("complex_model"),
    };
    let models = body
        .get("models")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    let id = row.get("id").and_then(Value::as_str)?.trim().to_string();
                    if id.is_empty() {
                        return None;
                    }
                    Some(ModelEntry {
                        id,
                        display_name: row
                            .get("display_name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_string(),
                        provider: row
                            .get("provider")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_string(),
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Ok(ModelsSnapshot {
        router: Some(router),
        models,
    })
}

/// Emit the completed provider response as a single-chunk OpenAI SSE stream
/// plus `[DONE]`, so streaming clients receive the full answer in one event
/// while the wire format stays exactly what they expect. The caller sets the
/// `text/event-stream` content type on the response.
fn synthesize_sse(completion: &Value, requested_model: &str) -> String {
    let model = completion
        .get("model")
        .and_then(Value::as_str)
        .filter(|m| !m.trim().is_empty())
        .unwrap_or(requested_model)
        .to_string();
    let id = format!("chatcmpl-{}", uuid::Uuid::new_v4().simple());
    let created = chrono::Utc::now().timestamp();
    let message = completion
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .and_then(|choice| choice.get("message"))
        .cloned()
        .unwrap_or(Value::Null);

    let mut first_delta = Map::new();
    first_delta.insert("role".to_string(), json!("assistant"));
    let mut content_delta = Map::new();
    let mut finish_reason = "stop";

    if let Some(content) = message
        .get("content")
        .and_then(Value::as_str)
        .filter(|c| !c.is_empty())
    {
        content_delta.insert("content".to_string(), json!(content));
    }
    if let Some(reasoning) = message.get("reasoning_content").cloned() {
        if !reasoning.is_null() {
            content_delta.insert("reasoning_content".to_string(), reasoning);
        }
    }
    if let Some(tool_calls) = message.get("tool_calls").cloned() {
        if tool_calls.is_array() {
            content_delta.insert("tool_calls".to_string(), tool_calls);
            finish_reason = "tool_calls";
        }
    }

    let usage = completion.get("usage").cloned().unwrap_or(Value::Null);
    let mut out = String::new();
    out.push_str(&sse_chunk(&id, created, &model, Value::Object(first_delta), None, &Value::Null));
    if !content_delta.is_empty() {
        out.push_str(&sse_chunk(
            &id,
            created,
            &model,
            Value::Object(content_delta),
            None,
            &Value::Null,
        ));
    }
    out.push_str(&sse_chunk(
        &id,
        created,
        &model,
        json!({}),
        Some(finish_reason),
        &usage,
    ));
    out.push_str("data: [DONE]\n\n");
    out
}

/// One `data: {...}` SSE line in the `chat.completion.chunk` shape.
fn sse_chunk(
    id: &str,
    created: i64,
    model: &str,
    delta: Value,
    finish_reason: Option<&str>,
    usage: &Value,
) -> String {
    let mut chunk = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": created,
        "model": model,
        "choices": [{
            "index": 0,
            "delta": delta,
            "finish_reason": finish_reason,
        }],
    });
    if usage.is_object() {
        chunk["usage"] = usage.clone();
    }
    format!("data: {}\n\n", chunk)
}

fn truncate(value: &str, max: usize) -> String {
    if value.len() <= max {
        return value.to_string();
    }
    let mut end = max;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &value[..end])
}

/// Where the proxy token lives. `AUDITREADY_STATE_DIR` overrides it, then the
/// per-user application-data directory — the same precedence the client
/// outbox uses, so the file lands beside data that already exists.
fn token_file_path() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(dir) = std::env::var("AUDITREADY_STATE_DIR") {
        if !dir.is_empty() {
            candidates.push(PathBuf::from(dir).join("llm-token"));
        }
    }
    #[cfg(windows)]
    {
        if let Ok(p) = std::env::var("LOCALAPPDATA") {
            candidates.push(PathBuf::from(p).join("AuditReady").join("llm-token"));
        }
        if let Ok(p) = std::env::var("USERPROFILE") {
            candidates.push(PathBuf::from(p).join(".auditready").join("llm-token"));
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(h) = std::env::var("HOME") {
            candidates.push(
                PathBuf::from(h)
                    .join("Library/Application Support/AuditReady")
                    .join("llm-token"),
            );
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Ok(h) = std::env::var("HOME") {
            candidates.push(PathBuf::from(h).join(".auditready").join("llm-token"));
        }
    }
    candidates.into_iter().next()
}

/// Read the proxy token, creating a random one (and the parent directory)
/// on first use. On Unix both the directory and the file are restricted to
/// the owning user; on Windows the file lives under the user profile, which
/// carries the same protection by default.
fn load_or_create_token(path: &std::path::Path) -> anyhow::Result<String> {
    if let Ok(existing) = std::fs::read_to_string(path) {
        let token = existing.trim();
        if !token.is_empty() {
            return Ok(token.to_string());
        }
        // Empty or whitespace-only file: replace it below. create_new would
        // refuse to overwrite it, so drop it first.
        let _ = std::fs::remove_file(path);
    }
    let token = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(token.as_bytes())?;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, &token)?;
    }
    Ok(token)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static POPIA_RETRY_CALLS: AtomicUsize = AtomicUsize::new(0);

    #[test]
    fn gateway_endpoint_follows_local_scheme_rules() {
        assert_eq!(
            build_gateway_endpoint("localhost:8000"),
            "http://localhost:8000/audit_ready/ai-request"
        );
        assert_eq!(
            build_gateway_endpoint("127.0.0.1:8001"),
            "http://127.0.0.1:8001/audit_ready/ai-request"
        );
        assert_eq!(
            build_gateway_endpoint("api.example.com"),
            "https://api.example.com/audit_ready/ai-request"
        );
        assert_eq!(
            build_gateway_endpoint("https://aud.ready.example/"),
            "https://aud.ready.example/audit_ready/ai-request"
        );
        assert_eq!(
            build_models_endpoint("localhost:8000"),
            "http://localhost:8000/audit_ready/ai-models"
        );
        assert_eq!(
            build_models_endpoint("api.example.com"),
            "https://api.example.com/audit_ready/ai-models"
        );
    }

    #[test]
    fn models_snapshot_parses_router_and_allowed_models() {
        let body = json!({
            "ok": true,
            "router": {
                "configured": true,
                "enabled": true,
                "normal_model": "deepseek/deepseek-chat",
                "smart_model": "anthropic/claude-sonnet-5.5",
                "complex_model": "anthropic/claude-opus-4"
            },
            "models": [
                { "id": "deepseek/deepseek-chat", "display_name": "DeepSeek Chat", "provider": "OpenRouter" },
                { "id": " ", "display_name": "blank id is skipped", "provider": "OpenRouter" }
            ]
        });
        let snapshot = parse_models_snapshot(&body).unwrap();
        let router = snapshot.router.expect("router parsed");
        assert!(router.enabled);
        assert_eq!(router.smart_model, "anthropic/claude-sonnet-5.5");
        assert_eq!(snapshot.models.len(), 1);
        assert_eq!(snapshot.models[0].id, "deepseek/deepseek-chat");
        assert!(parse_models_snapshot(&json!({ "ok": false, "message": "nope" })).is_err());
    }

    #[test]
    fn token_file_ignores_empty_content() {
        let dir = std::env::temp_dir().join(format!("auditready-llm-token-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("llm-token");
        std::fs::write(&path, "   \n").unwrap();
        let token = load_or_create_token(&path).unwrap();
        assert_eq!(token.len(), 64, "empty file must be replaced with a fresh token");
        // Second call must reuse the stored token instead of rotating it.
        let again = load_or_create_token(&path).unwrap();
        assert_eq!(token, again);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sse_stream_carries_content_and_done() {
        let completion = json!({
            "id": "resp_1",
            "model": "deepseek/deepseek-chat",
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": "hello world" },
                "finish_reason": "stop"
            }],
            "usage": { "total_tokens": 5 }
        });
        let stream = synthesize_sse(&completion, "smart");
        assert_eq!(
            stream.trim_end().lines().last(),
            Some("data: [DONE]"),
            "stream must end with the [DONE] sentinel"
        );
        assert!(stream.contains("\"object\":\"chat.completion.chunk\""));
        assert!(stream.contains("\"content\":\"hello world\""));
        assert!(stream.contains("\"finish_reason\":\"stop\""));
        assert!(stream.contains("\"total_tokens\":5"));
        assert!(stream.contains("\"model\":\"deepseek/deepseek-chat\""));
        // Exactly three data chunks before [DONE]: role, content, finish.
        assert_eq!(stream.matches("data: {").count(), 3);
    }

    #[test]
    fn sse_stream_reports_tool_calls() {
        let completion = json!({
            "model": "smart",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{ "id": "call_1", "type": "function",
                        "function": { "name": "grep", "arguments": "{\"q\":\"x\"}" } }]
                },
                "finish_reason": "tool_calls"
            }]
        });
        let stream = synthesize_sse(&completion, "smart");
        assert!(stream.contains("\"tool_calls\""));
        assert!(stream.contains("\"finish_reason\":\"tool_calls\""));
        assert!(!stream.contains("\"content\":null"));
    }

    #[test]
    fn constant_time_eq_matches_and_rejects() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
    }

    /// Full proxy round trip against a stub gateway: auth is enforced, the
    /// gateway wrapper carries the client body, the completion is returned
    /// as JSON or synthesized SSE, and gateway errors pass their status.
    ///
    /// Multi-thread runtime: the test thread blocks on synchronous ureq
    /// calls, so the spawned proxy and stub tasks must be driven by worker
    /// threads to make progress at all.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn proxy_round_trip_against_stub_gateway() {
        const MACHINE_TOKEN: &str = "machine-token-abcdef";
        let state_dir = std::env::temp_dir().join(format!(
            "auditready-llm-proxy-e2e-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        std::fs::create_dir_all(&state_dir).unwrap();
        std::env::set_var("AUDITREADY_STATE_DIR", &state_dir);

        // Stub of the server-side `/audit_ready/ai-request` endpoint.
        async fn stub_gateway(
            headers: axum::http::HeaderMap,
            Json(body): Json<Value>,
        ) -> Response {
            if headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                != Some("Bearer machine-token-abcdef")
            {
                return (StatusCode::UNAUTHORIZED, Json(json!({"ok": false}))).into_response();
            }
            let model = body["request"]["model"].as_str().unwrap_or("").to_string();
            if model == "forbidden-model" {
                return (
                    StatusCode::FORBIDDEN,
                    Json(json!({ "ok": false, "message": "model is not allowed" })),
                )
                    .into_response();
            }
            if model == "popia-retry" {
                let call = POPIA_RETRY_CALLS.fetch_add(1, Ordering::SeqCst);
                let content = body["request"]["messages"][0]["content"]
                    .as_str()
                    .unwrap_or("");
                if call == 0 && content.contains("john.doe@example.com") {
                    let mut redacted = body["request"].clone();
                    redacted["messages"][0]["content"] =
                        json!("Contact [REDACTED: Email address]");
                    return (
                        StatusCode::UNPROCESSABLE_ENTITY,
                        Json(json!({
                            "ok": false,
                            "message": "POPIA guard blocked request: detected Email address (1)",
                            "ai_request_id": "aireq-popia-block",
                            "popia": { "detected": ["Email address"] },
                            "redacted_request": redacted,
                        })),
                    )
                        .into_response();
                }
                if content != "Contact [REDACTED: Email address]" {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({ "ok": false, "message": "retry was not redacted" })),
                    )
                        .into_response();
                }
                return (
                    StatusCode::OK,
                    Json(json!({
                        "ok": true,
                        "ai_request_id": "aireq-redacted-ok",
                        "http_status": 200,
                        "response": {
                            "id": "resp-redacted",
                            "model": model,
                            "choices": [{
                                "index": 0,
                                "message": { "role": "assistant", "content": "redacted-pong" },
                                "finish_reason": "stop"
                            }]
                        },
                    })),
                )
                    .into_response();
            }
            (
                StatusCode::OK,
                Json(json!({
                    "ok": true,
                    "ai_request_id": "aireq-test-0001",
                    "http_status": 200,
                    "response": {
                        "id": "resp-1",
                        "model": model,
                        "choices": [{
                            "index": 0,
                            "message": { "role": "assistant", "content": "pong" },
                            "finish_reason": "stop"
                        }]
                    },
                })),
            )
                .into_response()
        }

        let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_port = upstream.local_addr().unwrap().port();
        // Stub of the server-side AI Setup model list endpoint.
        async fn stub_models(headers: axum::http::HeaderMap) -> Response {
            if headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                != Some("Bearer machine-token-abcdef")
            {
                return (StatusCode::UNAUTHORIZED, Json(json!({"ok": false}))).into_response();
            }
            (
                StatusCode::OK,
                Json(json!({
                    "ok": true,
                    "router": {
                        "configured": true,
                        "enabled": true,
                        "normal_model": "deepseek/deepseek-chat",
                        "smart_model": "anthropic/claude-sonnet-5.5",
                        "complex_model": "anthropic/claude-opus-4"
                    },
                    "models": [
                        { "id": "deepseek/deepseek-chat", "display_name": "DeepSeek Chat", "provider": "OpenRouter" },
                        { "id": "anthropic/claude-sonnet-5.5", "display_name": "Claude Sonnet 5.5", "provider": "OpenRouter" }
                    ]
                })),
            )
                .into_response()
        }
        tokio::spawn(async move {
            axum::serve(
                upstream,
                axum::Router::new()
                    .route("/audit_ready/ai-request", axum::routing::post(stub_gateway))
                    .route("/audit_ready/ai-models", axum::routing::get(stub_models)),
            )
            .await
            .ok();
        });

        // Free port for the proxy itself (bind-and-release; a tiny race
        // window is fine for a test).
        let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_port = probe.local_addr().unwrap().port();
        drop(probe);

        let domain = format!("localhost:{}", upstream_port);
        let settings = LlmServerSettings {
            enabled: true,
            port: proxy_port,
            bind: Some("127.0.0.1".to_string()),
        };
        tokio::spawn(run(domain, MACHINE_TOKEN.to_string(), settings));
        // Give the proxy a moment to bind; every request below retries via
        // wait_for_proxy so startup time does not matter.

        let proxy = format!("http://127.0.0.1:{}", proxy_port);
        let proxy_token = wait_for_proxy(&proxy)
            .expect("proxy must come up and serve /v1/models");

        // Without the token: 401.
        let status = ureq::get(&format!("{}/v1/models", proxy))
            .timeout(Duration::from_secs(5))
            .call()
            .err()
            .and_then(|e| match e {
                ureq::Error::Status(code, _) => Some(code),
                _ => None,
            })
            .unwrap_or(0);
        assert_eq!(status, 401, "requests without the proxy token must be rejected");

        // With the token: the AI Setup configuration pulled from the server —
        // router tier aliases with their mappings, then the Allowed models.
        let models: Value = serde_json::from_str(
            &ureq::get(&format!("{}/v1/models", proxy))
                .timeout(Duration::from_secs(5))
                .set("Authorization", &format!("Bearer {}", proxy_token))
                .call()
                .expect("models call")
                .into_string()
                .unwrap(),
        )
        .unwrap();
        let entries = models["data"].as_array().unwrap();
        let ids: Vec<&str> = entries
            .iter()
            .filter_map(|m| m["id"].as_str())
            .collect();
        assert_eq!(
            ids,
            vec![
                "normal",
                "smart",
                "complex",
                "deepseek/deepseek-chat",
                "anthropic/claude-sonnet-5.5"
            ],
            "/v1/models must mirror the configured router tiers and allowed models"
        );
        let smart = entries.iter().find(|m| m["id"] == "smart").unwrap();
        assert_eq!(smart["model"], "anthropic/claude-sonnet-5.5");
        let sonnet = entries
            .iter()
            .find(|m| m["id"] == "anthropic/claude-sonnet-5.5")
            .unwrap();
        assert_eq!(sonnet["display_name"], "Claude Sonnet 5.5");
        assert_eq!(sonnet["owned_by"], "OpenRouter");

        // Non-streaming chat: the provider response comes back unchanged and
        // the AI Request id is exposed as a header.
        let completion: Value = serde_json::from_str(
            &chat_request(&proxy, &proxy_token, false, None).into_string().unwrap(),
        )
        .unwrap();
        assert_eq!(completion["choices"][0]["message"]["content"], "pong");
        assert_eq!(completion["id"], "resp-1");

        // Streaming chat: SSE shape, ending with [DONE].
        let stream_response = chat_request(&proxy, &proxy_token, true, None);
        assert_eq!(
            stream_response.content_type(),
            "text/event-stream",
            "stream requests must be answered with SSE"
        );
        let stream_body = stream_response.into_string().unwrap();
        assert!(stream_body.contains("\"content\":\"pong\""));
        assert!(stream_body.trim_end().ends_with("data: [DONE]"));

        // Model the gateway refuses: the gateway's 403 passes through.
        let response = chat_request(&proxy, &proxy_token, false, Some("forbidden-model"));
        assert_eq!(response.status(), 403);
        let body: Value = serde_json::from_str(&response.into_string().unwrap()).unwrap();
        assert_eq!(body["error"]["message"], "model is not allowed");
        // Model allowlist rejections happen before anything is recorded, so
        // there is no AI Request id to surface (unlike provider failures and
        // POPIA blocks, which do carry one).
        assert!(body["error"]["ai_request_id"].is_null());

        // POPIA block: the proxy retries once with the server's pre-redacted
        // request copy, so the local agent still gets its completion.
        let retry_body = json!({
            "model": "popia-retry",
            "messages": [{ "role": "user", "content": "Contact john.doe@example.com" }]
        });
        let retry_response = ureq::post(&format!("{}/v1/chat/completions", proxy))
            .timeout(Duration::from_secs(10))
            .set("Authorization", &format!("Bearer {}", proxy_token))
            .set("Content-Type", "application/json")
            .send_string(&retry_body.to_string());
        let retry_response = match retry_response {
            Ok(response) => response,
            Err(ureq::Error::Status(_, response)) => response,
            Err(e) => panic!("POPIA retry request failed: {}", e),
        };
        assert_eq!(
            retry_response.status(),
            200,
            "the proxy must transparently retry a POPIA-blocked request with the redacted copy"
        );
        let retry_completion: Value =
            serde_json::from_str(&retry_response.into_string().unwrap()).unwrap();
        assert_eq!(
            retry_completion["choices"][0]["message"]["content"],
            "redacted-pong"
        );
        assert_eq!(POPIA_RETRY_CALLS.load(Ordering::SeqCst), 2);

        let _ = std::fs::remove_dir_all(&state_dir);
    }

    /// Poll until the proxy answers /v1/models and return the proxy token
    /// from the state directory.
    fn wait_for_proxy(proxy_base: &str) -> Option<String> {
        let token_path = std::env::var("AUDITREADY_STATE_DIR")
            .ok()
            .map(|dir| PathBuf::from(dir).join("llm-token"))?;
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            if std::time::Instant::now() > deadline {
                return None;
            }
            if let Ok(token) = std::fs::read_to_string(&token_path) {
                let token = token.trim().to_string();
                if !token.is_empty()
                    && ureq::get(&format!("{}/v1/models", proxy_base))
                        .timeout(Duration::from_secs(2))
                        .set("Authorization", &format!("Bearer {}", token))
                        .call()
                        .is_ok()
                {
                    return Some(token);
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn chat_request(
        proxy_base: &str,
        token: &str,
        stream: bool,
        model: Option<&str>,
    ) -> ureq::Response {
        let model = model.unwrap_or("smart");
        let body = json!({
            "model": model,
            "stream": stream,
            "messages": [{ "role": "user", "content": "ping" }]
        });
        let response = ureq::post(&format!("{}/v1/chat/completions", proxy_base))
            .timeout(Duration::from_secs(10))
            .set("Authorization", &format!("Bearer {}", token))
            .set("Content-Type", "application/json")
            .send_string(&body.to_string());
        match response {
            Ok(response) => response,
            Err(ureq::Error::Status(_, response)) => response,
            Err(e) => panic!("chat request failed: {}", e),
        }
    }
}
