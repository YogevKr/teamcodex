use crate::{
    auth::Token,
    models, now,
    pool::{Lease, Pool},
    quota, reset,
    sse::Parser,
    topup,
};
use anyhow::Context;
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
};
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

// Codex resends base64 image history on later turns and during compaction.
const MAX_REQUEST_BODY: usize = 128 * 1024 * 1024;
const MAX_RESPONSE_BODY: usize = 16 * 1024 * 1024;

/// A connect failure never sends the request, so a retry on the same account
/// is safe. Codex retries a failed request for about three seconds. The
/// in-place retries and the connect hold complete inside that window, so a
/// short outage on the only eligible account recovers without a visible error.
const CONNECT_RETRY_DELAYS: [Duration; 2] =
    [Duration::from_millis(200), Duration::from_millis(600)];
const CONNECT_HOLD_SECONDS: u64 = 1;

#[derive(Clone)]
struct App {
    pool: Arc<Pool>,
    client_token: Arc<String>,
}

pub fn router(pool: Arc<Pool>, client_token: String) -> Router {
    Router::new().fallback(handle).with_state(App {
        pool,
        client_token: Arc::new(client_token),
    })
}

fn error(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        Json(json!({"error":{"type":code,"code":code,"message":message}})),
    )
        .into_response()
}

/// Codex parses a 429 body with `type: usage_limit_reached` as a final
/// usage-limit error and reports `resets_at` instead of retrying a bare 429.
/// `code` stays `pool_exhausted` for proxy clients.
fn pool_exhausted(resets_at: Option<u64>) -> Response {
    let mut body = json!({"error":{
        "type":"usage_limit_reached",
        "code":"pool_exhausted",
        "message":"No account is eligible; wait for quota reset or enable an account",
    }});
    if let Some(at) = resets_at {
        body["error"]["resets_at"] = json!(at);
    }
    (StatusCode::TOO_MANY_REQUESTS, Json(body)).into_response()
}

/// A held account is waiting out a transient failure. The answer uses 503 so
/// Codex retries it and carries `retry-after`, never a usage-limit reset time
/// that the upstream did not send.
fn held(reason: &str) -> Refusal {
    match reason {
        "rate_limited" => (
            StatusCode::SERVICE_UNAVAILABLE,
            "rate_limited",
            "Every eligible account is rate limited; retry after the hold",
        ),
        "overloaded" | "stream_overloaded" => (
            StatusCode::SERVICE_UNAVAILABLE,
            "rate_limit_exceeded",
            "The selected model is temporarily at capacity; retry shortly",
        ),
        r if crate::pool::credential_failure(r) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "credentials_unavailable",
            "No eligible account has working credentials",
        ),
        _ => (
            StatusCode::SERVICE_UNAVAILABLE,
            "upstream_unavailable",
            "An eligible account is waiting out an upstream failure",
        ),
    }
}

fn refusal_response(
    pool: &Pool,
    model: &str,
    group: Option<&str>,
    pinned: Option<usize>,
    auth_failure: bool,
    connect_failure: bool,
) -> (Response, u16, &'static str, u64) {
    let (status, code, message): Refusal = if pool.model_unavailable(model, group, pinned) {
        (
            StatusCode::NOT_FOUND,
            "model_unavailable",
            "No account eligible for this request supports the requested model",
        )
    } else if auth_failure {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "credentials_unavailable",
            "No eligible account has working credentials",
        )
    } else if connect_failure {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "upstream_unavailable",
            "Cannot connect to an eligible upstream",
        )
    } else if let Some((_, reason)) = pool.active_hold(model, group, pinned) {
        held(&reason)
    } else {
        (StatusCode::TOO_MANY_REQUESTS, "pool_exhausted", "")
    };
    let quota_reset = pool.quota_reset_at(model, group, pinned);
    let retry_after = pool.retry_seconds(model, group, pinned);
    let response = if code == "pool_exhausted" {
        pool_exhausted(quota_reset)
    } else {
        error(status, code, message)
    };
    (response, status.as_u16(), code, retry_after)
}

/// Status, error code, and message of a pool refusal.
type Refusal = (StatusCode, &'static str, &'static str);

fn authorized(headers: &HeaderMap, expected: &str) -> bool {
    let Some(actual) = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
    else {
        return false;
    };
    let difference = actual
        .as_bytes()
        .iter()
        .zip(expected.as_bytes())
        .fold(0, |diff, (a, b)| diff | (a ^ b));
    actual.len() == expected.len() && difference == 0
}

async fn handle(State(app): State<App>, request: Request) -> Response {
    if !authorized(request.headers(), &app.client_token) {
        return error(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "A valid local proxy token is required",
        );
    }
    if request.headers().contains_key("origin") {
        return error(
            StatusCode::FORBIDDEN,
            "browser_request",
            "Browser requests are not supported",
        );
    }
    let (parts, body) = request.into_parts();
    let path = parts.uri.path();
    if path == "/health" && parts.method == Method::GET {
        return Json(json!({"status":"ok","version":env!("CARGO_PKG_VERSION")})).into_response();
    }
    if path == "/status" && parts.method == Method::GET {
        return Json(app.pool.snapshot()).into_response();
    }
    if path == "/reload" && parts.method == Method::POST {
        return match app.pool.reload_from_disk() {
            Ok(summary) => Json(summary).into_response(),
            Err(failure) => error(
                StatusCode::SERVICE_UNAVAILABLE,
                "reload_failed",
                &failure.to_string(),
            ),
        };
    }
    if let Some(name) = path
        .strip_prefix("/accounts/")
        .and_then(|p| p.strip_suffix("/enabled"))
    {
        if parts.method != Method::POST {
            return error(StatusCode::METHOD_NOT_ALLOWED, "method", "Use POST");
        }
        let Ok(bytes) = to_bytes(body, 1024).await else {
            return error(StatusCode::BAD_REQUEST, "body", "Invalid control body");
        };
        let Some(enabled) = serde_json::from_slice::<Value>(&bytes)
            .ok()
            .and_then(|v| v.get("enabled").and_then(Value::as_bool))
        else {
            return error(StatusCode::BAD_REQUEST, "body", "Expected enabled boolean");
        };
        return if app.pool.set_enabled(name, enabled) {
            Json(json!({"enabled":enabled})).into_response()
        } else {
            error(StatusCode::NOT_FOUND, "account", "Unknown account")
        };
    }
    if let Some((name, disable)) = path.strip_prefix("/accounts/").and_then(|p| {
        p.strip_suffix("/auto-top-up")
            .map(|n| (n, false))
            .or_else(|| p.strip_suffix("/auto-top-up/disable").map(|n| (n, true)))
    }) {
        let expected = if disable { Method::POST } else { Method::GET };
        if parts.method != expected {
            return error(
                StatusCode::METHOD_NOT_ALLOWED,
                "method",
                if disable { "Use POST" } else { "Use GET" },
            );
        }
        let Some(idx) = app.pool.index(name) else {
            return error(StatusCode::NOT_FOUND, "account", "Unknown account");
        };
        let result = if disable {
            topup::disable(&app.pool, idx).await
        } else {
            topup::settings(&app.pool, idx).await
        };
        return match result {
            Ok(value) => Json(value).into_response(),
            Err(failure) => error(
                StatusCode::BAD_GATEWAY,
                "auto_top_up_failed",
                &failure.to_string(),
            ),
        };
    }
    if let Some(name) = path
        .strip_prefix("/accounts/")
        .and_then(|p| p.strip_suffix("/reset-credits"))
    {
        if parts.method != Method::GET {
            return error(StatusCode::METHOD_NOT_ALLOWED, "method", "Use GET");
        }
        let Some(idx) = app.pool.index(name) else {
            return error(StatusCode::NOT_FOUND, "account", "Unknown account");
        };
        return match reset::list(&app.pool, idx).await {
            Ok(value) => Json(value).into_response(),
            Err(failure) => error(
                StatusCode::BAD_GATEWAY,
                "reset_credits_failed",
                &failure.to_string(),
            ),
        };
    }
    if let Some(name) = path
        .strip_prefix("/accounts/")
        .and_then(|p| p.strip_suffix("/reset"))
    {
        if parts.method != Method::POST {
            return error(StatusCode::METHOD_NOT_ALLOWED, "method", "Use POST");
        }
        let Some(idx) = app.pool.index(name) else {
            return error(StatusCode::NOT_FOUND, "account", "Unknown account");
        };
        let Ok(bytes) = to_bytes(body, 4096).await else {
            return error(StatusCode::BAD_REQUEST, "body", "Invalid control body");
        };
        let value = if bytes.is_empty() {
            json!({})
        } else {
            match serde_json::from_slice::<Value>(&bytes) {
                Ok(value) if value.is_object() => value,
                _ => return error(StatusCode::BAD_REQUEST, "body", "Expected a JSON object"),
            }
        };
        let field = |key: &str| {
            value
                .get(key)
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
        };
        return match reset::redeem(&app.pool, idx, field("credit_id"), field("request_id")).await {
            Ok(outcome) => {
                let account = app.pool.snapshot().accounts.into_iter().nth(idx);
                Json(json!({
                    "account": name,
                    "code": outcome.code,
                    "windows_reset": outcome.windows_reset,
                    "reset_credits": account.as_ref().and_then(|a| a.reset_credits),
                    "quotas": account.map(|a| a.quotas).unwrap_or_default(),
                }))
                .into_response()
            }
            Err(failure) => error(
                StatusCode::BAD_GATEWAY,
                "reset_failed",
                &failure.to_string(),
            ),
        };
    }
    let endpoint = path
        .strip_prefix("/v1")
        .or_else(|| path.strip_prefix("/backend-api/codex"))
        .unwrap_or(path);
    let valid = (parts.method == Method::POST
        && matches!(endpoint, "/responses" | "/responses/compact"))
        || (parts.method == Method::GET && endpoint == "/models");
    if !valid {
        return error(
            StatusCode::NOT_FOUND,
            "route",
            "Unsupported endpoint or method",
        );
    }
    if parts
        .headers
        .get("content-encoding")
        .is_some_and(|v| v != "identity")
    {
        return error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "encoding",
            "Send an uncompressed JSON request",
        );
    }
    let bytes = match to_bytes(body, MAX_REQUEST_BODY).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "body",
                "Request body exceeds 128 MiB",
            );
        }
    };
    let value = if parts.method == Method::POST {
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(value) if value.is_object() => value,
            _ => {
                return error(
                    StatusCode::BAD_REQUEST,
                    "json",
                    "Request must be a JSON object",
                );
            }
        }
    } else {
        Value::Null
    };
    let model = value.get("model").and_then(Value::as_str).unwrap_or("");
    if parts.method == Method::POST && model.is_empty() {
        return error(StatusCode::BAD_REQUEST, "model", "A model is required");
    }
    if model.len() > 256 {
        return error(
            StatusCode::BAD_REQUEST,
            "model",
            "Model name exceeds 256 bytes",
        );
    }
    let group = parts
        .headers
        .get("x-tcx-group")
        .and_then(|v| v.to_str().ok());
    let session = [
        "session-id",
        "session_id",
        "thread-id",
        "x-codex-thread-id",
        "thread_id",
    ]
    .into_iter()
    .find_map(|name| {
        parts
            .headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .filter(|v| !v.is_empty())
    })
    .or_else(|| {
        value
            .get("prompt_cache_key")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
    });
    let previous = value.get("previous_response_id").and_then(Value::as_str);
    let stream_requested = value.get("stream").and_then(Value::as_bool) == Some(true);
    let pinned = match previous {
        Some(id) => match app.pool.response_account(id) {
            Some(idx) => Some(idx),
            None => {
                return error(
                    StatusCode::CONFLICT,
                    "unknown_previous_response",
                    "Previous response is unknown; resend full conversation history",
                );
            }
        },
        None => None,
    };
    // An exhausted pool may hold an account that opted into automatic resets.
    // Redeem before selection, so this request lands on the cleared account.
    if !app.pool.has_eligible(model, group, pinned)
        && let Some(idx) = app.pool.auto_reset_candidate(model, group, pinned)
    {
        reset::auto(&app.pool, idx, model, group).await;
    }
    let mut tried = Vec::new();
    let mut auth_failure = false;
    let mut connect_failure = false;
    while let Some(lease) = app.pool.select(model, group, session, pinned, &tried) {
        let idx = lease.idx;
        tried.push(idx);
        let Some((account, auth)) = app.pool.entry(idx) else {
            continue;
        };
        let account = &account;
        let token = match auth.get(account, None).await {
            Ok(token) => token,
            Err(_) => {
                auth_failure = true;
                app.pool.hold(idx, now() + 30, "credential_unavailable");
                log_hold(&app.pool, idx, "credential_unavailable", model);
                continue;
            }
        };
        let started = Instant::now();
        let mut result =
            send_with_connect_retry(&app.pool, account.base(), endpoint, &parts, &bytes, &token)
                .await;
        if result
            .as_ref()
            .is_ok_and(|r| r.status() == StatusCode::UNAUTHORIZED)
        {
            match auth.get(account, Some(token.generation)).await {
                Ok(token) => {
                    result = send_with_connect_retry(
                        &app.pool,
                        account.base(),
                        endpoint,
                        &parts,
                        &bytes,
                        &token,
                    )
                    .await
                }
                Err(_) => {
                    auth_failure = true;
                    app.pool.hold(idx, now() + 30, "credential_refresh_failed");
                    log_hold(&app.pool, idx, "credential_refresh_failed", model);
                    continue;
                }
            }
        }
        let upstream = match result {
            Ok(response) => response,
            Err(SendError::Connect) => {
                connect_failure = true;
                app.pool
                    .hold(idx, now() + CONNECT_HOLD_SECONDS, "connect_failed");
                log_hold(&app.pool, idx, "connect_failed", model);
                continue;
            }
            Err(SendError::Unknown { reason, io_kind }) => {
                return send_failure(&app.pool, idx, reason, io_kind, started.elapsed());
            }
        };
        let status = upstream.status();
        app.pool
            .update_quotas(idx, quota::headers(upstream.headers()));
        app.pool
            .set_credits(idx, quota::credit_headers(upstream.headers()));
        if account.kind == crate::config::Kind::Api {
            app.pool
                .update_quotas(idx, quota::api_headers(upstream.headers(), model, now()));
        }
        if status == StatusCode::TOO_MANY_REQUESTS {
            // Record first: the hold reason must stay `rate_limited`, which
            // the refusal path maps to a retryable 503.
            app.pool
                .record_model(idx, 429, "upstream_rate_limited", None, model);
            app.pool.hold(
                idx,
                quota::retry_at(upstream.headers(), now()),
                "rate_limited",
            );
            log_failure(&app.pool, idx, 429, "upstream_rate_limited", None, model);
            continue;
        }
        if status == StatusCode::UNAUTHORIZED {
            auth_failure = true;
            app.pool.hold(idx, now() + 30, "authentication_failed");
            log_hold(&app.pool, idx, "authentication_failed", model);
            continue;
        }
        if !model.is_empty()
            && matches!(
                status,
                StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN | StatusCode::NOT_FOUND
            )
            && !is_event_stream(upstream.headers())
        {
            let headers = response_headers(upstream.headers());
            let body = match read_bounded(
                upstream,
                MAX_RESPONSE_BODY,
                app.pool.config.idle_timeout_seconds,
            )
            .await
            {
                Ok(body) => body,
                Err(_) => {
                    app.pool.record(idx, 502, "response_read_failed", None);
                    return error(
                        StatusCode::BAD_GATEWAY,
                        "response_read_failed",
                        "Upstream response exceeded limits or ended early",
                    );
                }
            };
            let value = serde_json::from_slice::<Value>(&body).ok();
            let code = value.as_ref().and_then(quota::error_code);
            if value
                .as_ref()
                .is_some_and(|value| models::unavailable(value, model))
            {
                app.pool.mark_model_unavailable(idx, model);
                log_failure(
                    &app.pool,
                    idx,
                    status.as_u16(),
                    "model_unavailable",
                    code,
                    model,
                );
                app.pool
                    .record_model(idx, status.as_u16(), "model_unavailable", None, model);
                continue;
            }
            log_failure(
                &app.pool,
                idx,
                status.as_u16(),
                "upstream_rejected",
                code,
                model,
            );
            app.pool.record_model(
                idx,
                status.as_u16(),
                "upstream_rejected",
                value.as_ref(),
                model,
            );
            return buffered_response(status, headers, body);
        }
        if status.is_server_error() && !is_event_stream(upstream.headers()) {
            // An overload rejection before streaming was not processed upstream.
            // Hold the model on this account briefly and select another account.
            let headers = response_headers(upstream.headers());
            let body = match read_bounded(
                upstream,
                MAX_RESPONSE_BODY,
                app.pool.config.idle_timeout_seconds,
            )
            .await
            {
                Ok(body) => body,
                Err(_) => {
                    app.pool.record(idx, 502, "response_read_failed", None);
                    return error(
                        StatusCode::BAD_GATEWAY,
                        "response_read_failed",
                        "Upstream response exceeded limits or ended early",
                    );
                }
            };
            let value = serde_json::from_slice::<Value>(&body).ok();
            let code = value.as_ref().and_then(quota::error_code);
            if let Some(until) = value
                .as_ref()
                .and_then(|value| quota::overload_hold(value, now()))
            {
                app.pool.defer_model(idx, model, until);
                log_failure(
                    &app.pool,
                    idx,
                    status.as_u16(),
                    "upstream_overloaded",
                    code,
                    model,
                );
                app.pool
                    .record_model(idx, status.as_u16(), "upstream_overloaded", None, model);
                continue;
            }
            log_failure(
                &app.pool,
                idx,
                status.as_u16(),
                "upstream_rejected",
                code,
                model,
            );
            app.pool.record_model(
                idx,
                status.as_u16(),
                "upstream_rejected",
                value.as_ref(),
                model,
            );
            return buffered_response(status, headers, body);
        }
        let mut observation = Observation {
            lease,
            status: status.as_u16(),
            recorded: false,
            model: model.to_owned(),
            group: group.map(str::to_owned),
            pinned,
            first_output: None,
        };
        // The upstream can answer a streaming request without a content-type
        // header. The client asked for a stream, so a successful answer is one:
        // forward it as it arrives and observe its events. Buffering it would hide
        // in-stream errors and delay every token until the turn ends.
        let headers = upstream.headers().clone();
        if !(is_event_stream(&headers) || (stream_requested && status.is_success())) {
            return forward(upstream, observation).await;
        }
        let mut source: Source = upstream
            .bytes_stream()
            .map(|chunk| chunk.map_err(std::io::Error::other))
            .boxed();
        let mut held = Vec::new();
        if status.is_success() {
            let opening = open(&app.pool, idx, model, &mut source).await;
            if let Some((until, code)) = opening.overload {
                // Hold first: an account with quota on a hold stops credit use.
                app.pool.defer_model(idx, model, until);
                if app.pool.has_candidate(model, group, pinned, &tried) {
                    // No byte of this stream reached Codex. Another account takes
                    // the request now, so the overload uses no Codex stream retry.
                    let mut record = failure_record(
                        &app.pool,
                        idx,
                        status.as_u16(),
                        "stream_overloaded",
                        code,
                        model,
                    );
                    record["replayed"] = json!(true);
                    crate::log(record);
                    observation.finish("stream_overloaded", None);
                    continue;
                }
            }
            held = opening.chunks;
        }
        let source = futures_util::stream::iter(held).chain(source).boxed();
        return relay(status, &headers, source, observation);
    }
    let (mut response, status, code, retry_after) = refusal_response(
        &app.pool,
        model,
        group,
        pinned,
        auth_failure,
        connect_failure,
    );
    log_refusal(&app.pool, status, code, model, &tried, retry_after);
    response.headers_mut().insert(
        "retry-after",
        HeaderValue::from_str(&retry_after.to_string()).unwrap(),
    );
    response
}

/// Write a JSON record to stderr when the pool answers a request itself. It
/// names the accounts this request already tried and the retry-after it sent.
fn log_refusal(
    pool: &Pool,
    status: u16,
    code: &str,
    model: &str,
    tried: &[usize],
    retry_after: u64,
) {
    let tried: Vec<String> = tried
        .iter()
        .filter_map(|&idx| pool.account(idx).map(|a| a.name))
        .collect();
    crate::log(json!({
        "at": now(), "event": "refused", "status": status, "code": code,
        "model": model, "tried": tried, "retry_after": retry_after,
    }));
}

/// Write a JSON record to stderr for a hold that no upstream response caused:
/// a failed credential fetch, a failed connection, or a rejected token.
fn log_hold(pool: &Pool, idx: usize, reason: &str, model: &str) {
    crate::log(json!({
        "at": now(), "account": pool.account(idx).map(|a| a.name),
        "outcome": reason, "model": model, "hold_until": pool.hold_until(idx, model),
    }));
}

enum SendError {
    Connect,
    Unknown {
        reason: &'static str,
        io_kind: Option<std::io::ErrorKind>,
    },
}

fn classify_send_error(error: reqwest::Error) -> SendError {
    if error.is_connect() {
        return SendError::Connect;
    }
    let reason = if error.is_timeout() {
        "upstream_request_timeout"
    } else if error.is_builder() {
        "upstream_request_invalid"
    } else if error.is_body() {
        "upstream_request_body_error"
    } else {
        "upstream_transport_error"
    };
    let mut source = std::error::Error::source(&error);
    let mut io_kind = None;
    while let Some(cause) = source {
        if let Some(error) = cause.downcast_ref::<std::io::Error>() {
            io_kind = Some(error.kind());
            break;
        }
        source = cause.source();
    }
    SendError::Unknown { reason, io_kind }
}

fn send_failure(
    pool: &Pool,
    idx: usize,
    reason: &str,
    io_kind: Option<std::io::ErrorKind>,
    elapsed: Duration,
) -> Response {
    let elapsed_ms = elapsed.as_millis();
    let timeout_seconds = pool.config.idle_timeout_seconds;
    let io_kind = io_kind.map(|kind| format!("{kind:?}"));
    pool.record(idx, 502, reason, None);
    // Error text and its source chain can contain URLs, credentials, or request data.
    // Emit only fixed categories and numeric timing data, never their Display/Debug text.
    crate::log(json!({
        "at": now(), "account": pool.account(idx).map(|a| a.name),
        "status": 502, "outcome": "upstream_outcome_unknown", "reason": reason,
        "io_kind": io_kind, "elapsed_ms": elapsed_ms,
        "timeout_seconds": timeout_seconds, "replayed": false,
    }));
    error(
        StatusCode::BAD_GATEWAY,
        "upstream_outcome_unknown",
        &format!(
            "Upstream request failed before response headers: {reason}; I/O: {}. \
             Elapsed: {elapsed_ms} ms; timeout: {timeout_seconds} s. \
             Upstream outcome is unknown; request was not replayed",
            io_kind.as_deref().unwrap_or("unavailable"),
        ),
    )
}

async fn send_with_connect_retry(
    pool: &Pool,
    base: &str,
    endpoint: &str,
    parts: &axum::http::request::Parts,
    body: &Bytes,
    token: &Token,
) -> Result<reqwest::Response, SendError> {
    let mut delays = CONNECT_RETRY_DELAYS.iter();
    loop {
        match send(pool, base, endpoint, parts, body, token).await {
            Err(SendError::Connect) => match delays.next() {
                Some(delay) => tokio::time::sleep(*delay).await,
                None => return Err(SendError::Connect),
            },
            result => return result,
        }
    }
}

async fn send(
    pool: &Pool,
    base: &str,
    endpoint: &str,
    parts: &axum::http::request::Parts,
    body: &Bytes,
    token: &Token,
) -> Result<reqwest::Response, SendError> {
    let mut url =
        reqwest::Url::parse(&format!("{base}{endpoint}")).map_err(|_| SendError::Unknown {
            reason: "upstream_url_invalid",
            io_kind: None,
        })?;
    url.set_query(parts.uri.query());
    let mut headers = HeaderMap::new();
    // Only protocol headers pass. Client credentials and cookies never pass.
    for name in [
        "content-type",
        "accept",
        "user-agent",
        "openai-beta",
        "session-id",
        "thread-id",
        "session_id",
        "thread_id",
        "x-codex-thread-id",
        "x-client-request-id",
        "x-codex-turn-state",
        "x-codex-routing-hint",
        "x-codex-turn-metadata",
        "originator",
    ] {
        if let Some(value) = parts.headers.get(name) {
            headers.insert(name, value.clone());
        }
    }
    headers.insert("accept-encoding", HeaderValue::from_static("identity"));
    if let Some(id) = &token.account_id {
        headers.insert(
            "chatgpt-account-id",
            HeaderValue::from_str(id).map_err(|_| SendError::Unknown {
                reason: "upstream_account_header_invalid",
                io_kind: None,
            })?,
        );
    }
    let request = pool
        .client
        .request(parts.method.clone(), url)
        .headers(headers)
        .bearer_auth(&token.access_token)
        .body(body.clone())
        .send();
    match tokio::time::timeout(
        Duration::from_secs(pool.config.idle_timeout_seconds),
        request,
    )
    .await
    {
        Ok(Ok(response)) => Ok(response),
        Ok(Err(error)) => Err(classify_send_error(error)),
        Err(_) => Err(SendError::Unknown {
            reason: "upstream_response_header_timeout",
            io_kind: None,
        }),
    }
}

fn response_headers(source: &HeaderMap) -> HeaderMap {
    let mut output = HeaderMap::new();
    for (name, value) in source {
        let key = name.as_str();
        if matches!(
            key,
            "content-type"
                | "content-encoding"
                | "cache-control"
                | "retry-after"
                | "x-request-id"
                | "x-codex-turn-state"
        ) || (key.starts_with("x-codex-")
            && (key.contains("used-percent")
                || key.contains("reset-at")
                || key.contains("window-minutes")))
        {
            output.insert(name.clone(), value.clone());
        }
    }
    output
}

fn is_event_stream(headers: &HeaderMap) -> bool {
    headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("text/event-stream"))
}

fn buffered_response(status: StatusCode, headers: HeaderMap, bytes: Vec<u8>) -> Response {
    let mut response = Response::new(Body::from(bytes));
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    response
}

/// Write a JSON failure record to stderr. It carries the upstream error code,
/// a fixed category, and never the message, headers, or request data.
fn log_failure(
    pool: &Pool,
    idx: usize,
    status: u16,
    outcome: &str,
    code: Option<String>,
    model: &str,
) {
    crate::log(failure_record(pool, idx, status, outcome, code, model));
}

fn failure_record(
    pool: &Pool,
    idx: usize,
    status: u16,
    outcome: &str,
    code: Option<String>,
    model: &str,
) -> Value {
    json!({
        "at": now(), "account": pool.account(idx).map(|a| a.name),
        "status": status, "outcome": outcome, "code": code,
        "model": model, "hold_until": pool.hold_until(idx, model),
    })
}

/// Upstream body bytes. A read failure ends the stream.
type Source = futures_util::stream::BoxStream<'static, std::io::Result<Bytes>>;

/// Events that carry no output. The proxy holds them at the start of a stream.
/// Codex reads them in order, so a later delivery before the output is safe.
const OPENING_EVENTS: [&str; 7] = [
    "response.created",
    "response.in_progress",
    "response.queued",
    "response.metadata",
    "codex.response.metadata",
    "codex.rate_limits",
    // The upstream sends it while a request waits, before an overload too.
    "keepalive",
];

/// Held bytes at the start of a stream. Past this size the proxy forwards them.
const MAX_OPENING: usize = 4 * 1024 * 1024;

struct Opening {
    /// Bytes read so far, in order. A read failure or timeout is the last item.
    chunks: Vec<std::io::Result<Bytes>>,
    /// Hold end and error code of an overload that arrived before any output.
    overload: Option<(u64, Option<String>)>,
}

/// Read a successful stream until its first event that is not in
/// `OPENING_EVENTS`. The caller holds these bytes. An overload in this part
/// reached no client, so the request can move to another account.
async fn open(pool: &Pool, idx: usize, model: &str, source: &mut Source) -> Opening {
    let idle = pool.config.idle_timeout_seconds;
    let mut parser = Parser::default();
    let mut chunks = Vec::new();
    let mut size = 0;
    loop {
        let bytes = match tokio::time::timeout(Duration::from_secs(idle), source.next()).await {
            Ok(Some(Ok(bytes))) => bytes,
            Ok(Some(Err(failure))) => {
                chunks.push(Err(failure));
                break;
            }
            Ok(None) => break,
            Err(_) => {
                chunks.push(Err(std::io::ErrorKind::TimedOut.into()));
                break;
            }
        };
        size += bytes.len();
        let frames = parser.feed(&bytes);
        chunks.push(Ok(bytes));
        for event in frames.iter().filter_map(|frame| frame.event.as_ref()) {
            observe_quotas(pool, idx, event);
            match event.get("type").and_then(Value::as_str) {
                Some(kind) if OPENING_EVENTS.contains(&kind) => {}
                // Classify as `Observation::event` does: an overload is not a
                // model access or rate-limit failure.
                Some("response.failed" | "response.incomplete" | "error") => {
                    let overload = (!models::unavailable(event, model)
                        && quota::stream_hold(event, now()).is_none())
                    .then(|| quota::overload_hold(event, now()))
                    .flatten()
                    .map(|until| (until, quota::error_code(event)));
                    return Opening { chunks, overload };
                }
                _ => {
                    return Opening {
                        chunks,
                        overload: None,
                    };
                }
            }
        }
        if parser.overflowed || size >= MAX_OPENING {
            break;
        }
    }
    Opening {
        chunks,
        overload: None,
    }
}

/// Keep the type of the first event outside `OPENING_EVENTS`, bounded for logs.
fn note_output(first: &mut Option<String>, kind: Option<&str>) {
    if first.is_none() && kind.is_none_or(|kind| !OPENING_EVENTS.contains(&kind)) {
        *first = Some(kind.unwrap_or("untyped").chars().take(64).collect());
    }
}

/// Record the quota windows and credits that a stream event reports.
fn observe_quotas(pool: &Pool, idx: usize, event: &Value) {
    pool.update_quotas(idx, quota::usage(event, now()));
    if event.get("type").and_then(Value::as_str) == Some("codex.rate_limits") {
        pool.set_credits(idx, quota::credits(event));
    }
}

struct Observation {
    lease: Lease,
    status: u16,
    recorded: bool,
    model: String,
    group: Option<String>,
    pinned: Option<usize>,
    /// Type of the first event outside `OPENING_EVENTS`. A stream failure log
    /// carries it, so an overload that was not replayed shows why.
    first_output: Option<String>,
}
impl Observation {
    fn event(&mut self, event: &Value) -> Option<u64> {
        observe_quotas(&self.lease.pool, self.lease.idx, event);
        match event.get("type").and_then(Value::as_str) {
            Some("response.completed") => self.finish("complete", event.get("response")),
            Some("response.failed" | "response.incomplete" | "error") => {
                let mut retry_at = None;
                let outcome = if models::unavailable(event, &self.model) {
                    self.lease
                        .pool
                        .mark_model_unavailable(self.lease.idx, &self.model);
                    "stream_model_unavailable"
                } else if let Some(until) = quota::stream_hold(event, now()) {
                    self.lease.pool.defer(self.lease.idx, until, "rate_limited");
                    "stream_rate_limited"
                } else if let Some(until) = quota::overload_hold(event, now()) {
                    self.lease
                        .pool
                        .defer_model(self.lease.idx, &self.model, until);
                    retry_at = Some(
                        if self.lease.pool.has_eligible(
                            &self.model,
                            self.group.as_deref(),
                            self.pinned,
                        ) {
                            now() + 1
                        } else {
                            until
                        },
                    );
                    "stream_overloaded"
                } else {
                    "stream_failed"
                };
                // The upstream sends an `error` event and then `response.failed`
                // for one failure. Record and log the first only.
                if !self.recorded {
                    let mut record = failure_record(
                        &self.lease.pool,
                        self.lease.idx,
                        self.status,
                        outcome,
                        quota::error_code(event),
                        &self.model,
                    );
                    record["first_output"] = json!(self.first_output);
                    crate::log(record);
                }
                self.finish(outcome, event.get("response"));
                return retry_at;
            }
            kind => note_output(&mut self.first_output, kind),
        }
        None
    }

    fn finish(&mut self, outcome: &str, response: Option<&Value>) {
        if !self.recorded {
            self.lease.pool.record_model(
                self.lease.idx,
                self.status,
                outcome,
                response,
                &self.model,
            );
            self.recorded = true;
        }
    }
}
impl Drop for Observation {
    fn drop(&mut self) {
        self.finish("client_disconnected", None);
    }
}

/// Forward an event stream as it arrives and observe its events. The source
/// can start with bytes that `open` held.
fn relay(
    status: StatusCode,
    upstream_headers: &HeaderMap,
    mut source: Source,
    mut observation: Observation,
) -> Response {
    let idle = observation.lease.pool.config.idle_timeout_seconds;
    let mut headers = response_headers(upstream_headers);
    if !headers.contains_key("content-type") {
        headers.insert(
            "content-type",
            HeaderValue::from_static("text/event-stream"),
        );
    }
    let output = async_stream::stream! {
        let mut parser = Parser::default();
        loop {
            match tokio::time::timeout(Duration::from_secs(idle), source.next()).await {
                Ok(Some(Ok(bytes))) => {
                    for frame in parser.feed(&bytes) {
                        if let Some(until) = frame.event.as_ref().and_then(|event| observation.event(event)) {
                            // Codex treats server_is_overloaded as terminal. A rate-limit
                            // event keeps its bounded retry loop and honors the hold delay.
                            let seconds = until.saturating_sub(now()).max(1);
                            let event = json!({"type":"response.failed","response":{"error":{
                                "code":"rate_limit_exceeded",
                                "message":format!("Model capacity is temporarily unavailable. Please try again in {seconds}s.")
                            }}});
                            yield Ok::<Bytes, std::io::Error>(Bytes::from(format!("event: response.failed\ndata: {event}\n\n")));
                            return;
                        }
                        yield Ok::<Bytes, std::io::Error>(Bytes::from(frame.bytes));
                    }
                }
                Ok(None) => {
                    let remaining = parser.finish();
                    if !remaining.is_empty() {
                        yield Ok(Bytes::from(remaining));
                    }
                    if !observation.recorded {
                        observation.finish(if parser.overflowed { "observation_overflow" } else { "stream_truncated" }, None);
                    }
                    break;
                }
                _ => {
                    observation.finish("stream_transport_failed", None);
                    yield Err(std::io::Error::other("upstream stream interrupted"));
                    break;
                }
            }
        }
    };
    let mut response = Response::new(Body::from_stream(output));
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    response
}

/// Forward a response that is not an event stream after it ends.
async fn forward(upstream: reqwest::Response, mut observation: Observation) -> Response {
    let idle = observation.lease.pool.config.idle_timeout_seconds;
    let status = upstream.status();
    let headers = response_headers(upstream.headers());
    let bytes = match read_bounded(upstream, MAX_RESPONSE_BODY, idle).await {
        Ok(bytes) => bytes,
        Err(_) => {
            observation.finish("response_read_failed", None);
            return error(
                StatusCode::BAD_GATEWAY,
                "response_read_failed",
                "Upstream response exceeded limits or ended early",
            );
        }
    };
    let value = serde_json::from_slice::<Value>(&bytes).ok();
    observation.finish(
        if status.is_success() {
            "complete"
        } else {
            "upstream_rejected"
        },
        value.as_ref(),
    );
    buffered_response(status, headers, bytes)
}

pub async fn read_bounded(
    response: reqwest::Response,
    maximum: usize,
    idle: u64,
) -> anyhow::Result<Vec<u8>> {
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = tokio::time::timeout(Duration::from_secs(idle), stream.next()).await? {
        let chunk = chunk?;
        anyhow::ensure!(
            bytes.len() + chunk.len() <= maximum,
            "response exceeds limit"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// Read one account's usage endpoint and record its quota windows, credit
/// balance, and reset credit count. Accounts without a usage endpoint are skipped as an error.
pub async fn probe_account(pool: &Arc<Pool>, idx: usize) -> anyhow::Result<()> {
    let (account, auth) = pool.entry(idx).context("unknown account")?;
    let account = &account;
    let usage = account.usage().context("no usage endpoint")?;
    let credential = auth.get(account, None).await;
    let credential_ok = credential.is_ok();
    let result = async {
        let token = credential?;
        let get = |token: Token| {
            let mut request = pool
                .client
                .get(usage)
                .bearer_auth(token.access_token)
                .timeout(Duration::from_secs(15));
            if let Some(id) = token.account_id {
                request = request.header("chatgpt-account-id", id);
            }
            request.send()
        };
        let mut response = get(token.clone()).await?;
        if response.status() == StatusCode::UNAUTHORIZED {
            response = get(auth.get(account, Some(token.generation)).await?).await?;
        }
        anyhow::ensure!(response.status().is_success(), "probe rejected");
        let bytes = read_bounded(response, 1024 * 1024, 15).await?;
        let value: Value = serde_json::from_slice(&bytes)?;
        pool.update_quotas(idx, quota::usage(&value, now()));
        pool.set_credits(idx, quota::credits(&value));
        pool.set_reset_credits(idx, quota::reset_credits(&value));
        // A failed read keeps the last known state. Credits are never spent
        // before a read reports auto top-up off.
        if account.auto_top_up().is_some() {
            let _ = topup::settings(pool, idx).await;
        }
        Ok::<(), anyhow::Error>(())
    }
    .await;
    {
        let mut state = pool.state.lock().unwrap();
        state.accounts[idx].last_probe = Some(now());
        state.accounts[idx].last_probe_ok = Some(result.is_ok());
    }
    if credential_ok {
        pool.credentials_verified(idx);
    } else {
        // A broken login stays out of selection until a probe fetches a
        // token again. Without this the 30-second request hold expires and
        // the idle account wins the in-flight tie-break every time.
        let until = now() + pool.config.probe_interval_seconds.max(30) + 5;
        pool.defer(idx, until, "credential_unavailable");
        log_hold(pool, idx, "credential_unavailable", "");
    }
    result
}

pub async fn probe_once(pool: &Arc<Pool>) {
    let jobs = pool
        .entries()
        .into_iter()
        .filter(|(idx, account, _)| {
            account.usage().is_some() && !pool.state.lock().unwrap().accounts[*idx].disabled
        })
        .map(|(idx, _, _)| async move {
            let _ = probe_account(pool, idx).await;
        });
    futures_util::future::join_all(jobs).await;
}

pub async fn probe_loop(pool: Arc<Pool>) {
    if pool.config.probe_interval_seconds == 0 {
        return;
    }
    loop {
        probe_once(&pool).await;
        tokio::time::sleep(Duration::from_secs(pool.config.probe_interval_seconds)).await;
    }
}

/// Save the routing journal again after a failed save, such as on a full disk.
/// Requests continue from memory. Notify once when a retry also fails, and once
/// after the repair.
pub async fn routing_loop(pool: Arc<Pool>, interval: Duration) {
    let mut notified = false;
    loop {
        tokio::time::sleep(interval).await;
        if pool.routing_healthy() {
            continue;
        }
        let saver = pool.clone();
        match tokio::task::spawn_blocking(move || saver.recover_routing()).await {
            Ok(Ok(Some(since))) => {
                crate::log(json!({"at": now(), "event": "routing_save_restored", "since": since}));
                if std::mem::take(&mut notified) {
                    crate::auth::notify(
                        &pool.config.notify_command,
                        "TeamCodex: storage restored",
                        "Routing state is saved to disk again.",
                    );
                }
            }
            Ok(Ok(None)) => {}
            _ if !notified => {
                notified = true;
                crate::auth::notify(
                    &pool.config.notify_command,
                    "TeamCodex: cannot save routing state",
                    "Requests continue from memory. Free disk space; do not restart tcx before that.",
                );
            }
            _ => {}
        }
    }
}

fn modified(path: &std::path::Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).ok().and_then(|m| m.modified().ok())
}

/// Apply the configuration file to the pool each time its modification time changes.
/// `tcx login` and manual edits replace the file atomically, so a change is complete when seen.
pub async fn reload_loop(pool: Arc<Pool>, interval: Duration) {
    let Some(path) = pool.config_path() else {
        return;
    };
    let mut last = modified(&path);
    loop {
        tokio::time::sleep(interval).await;
        let current = modified(&path);
        if current == last {
            continue;
        }
        last = current;
        if current.is_none() {
            continue;
        }
        match pool.reload_from_disk() {
            Ok(summary) => crate::log(
                json!({"at": now(), "event": "config_reloaded", "added": summary.added,
                    "updated": summary.updated, "removed": summary.removed,
                    "restart_required": summary.restart_required}),
            ),
            // The message names a fixed category; Config::load emits no paths or values.
            Err(error) => crate::log(
                json!({"at": now(), "event": "config_reload_failed", "reason": error.to_string()}),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_output_skips_held_events_and_keeps_the_first() {
        let mut first = None;
        for kind in OPENING_EVENTS {
            note_output(&mut first, Some(kind));
        }
        assert_eq!(first, None);
        note_output(&mut first, Some("response.output_item.added"));
        note_output(&mut first, Some("response.output_text.delta"));
        assert_eq!(first.as_deref(), Some("response.output_item.added"));
        let mut untyped = None;
        note_output(&mut untyped, None);
        assert_eq!(untyped.as_deref(), Some("untyped"));
        let mut long = None;
        note_output(&mut long, Some(&"x".repeat(100)));
        assert_eq!(long.map(|kind| kind.len()), Some(64));
    }
}
