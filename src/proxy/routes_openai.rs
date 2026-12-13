use super::stream::{transform_google_sse_to_openai_stream_with_callback, StreamFinishCallback};
use crate::account::manager::AccountManager;
use crate::config::AppConfig;
use crate::logger::LogBroadcaster;
use crate::upstream::headers::get_openai_inference_headers;
use crate::upstream::request_policy::validate_openai_upstream_body;
use crate::upstream::transform::{
    determine_pool, is_sandbox_only_model, openai_tool_call_id, openai_tool_name,
    transform_to_google_body, validate_openai_input, SensitiveWordMatcher,
};
use axum::{
    body::Body,
    extract::State,
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use futures_util::StreamExt;
use serde_json::Value;
use std::sync::Arc;
use uuid::Uuid;

pub const SUPPORTED_MODELS: &[&str] = &[
    "gemini-4-argon",
    "gemini-4-hydrogen",
    "gemini-3.8-flash",
    "gemini-3.7-flash",
    "gemini-3.1-pro",
    "gemini-3-flash",
    "gemini-2.5-pro",
    "gemini-2.5-flash",
    "claude-opus-5-5",
    "claude-sonnet-5-5",
    "claude-sonnet-4-6",
    "claude-opus-4-6",
    "claude-sonnet-4-5",
    "gpt-oss-120b",
];

fn validate_openai_model(model: &str) -> Result<(), &'static str> {
    if model.trim().is_empty() {
        return Err("model must be a non-empty base model ID");
    }
    let lower = model.to_ascii_lowercase();
    if [
        "-high",
        "-medium",
        "-low",
        "-xhigh",
        "-max",
        "-minimal",
        "-min",
        "-thinking",
    ]
    .iter()
    .any(|suffix| lower.ends_with(suffix))
    {
        return Err("Use a base model ID and reasoning_effort instead of a reasoning suffix");
    }
    Ok(())
}

pub struct AppState {
    pub account_manager: Arc<AccountManager>,
    pub config: Arc<AppConfig>,
    pub broadcaster: Arc<LogBroadcaster>,
    pub sensitive_words: SensitiveWordMatcher,
}

pub async fn list_models() -> Response {
    let data: Vec<Value> = SUPPORTED_MODELS
        .iter()
        .map(|id| {
            serde_json::json!({
                "id": id,
                "object": "model",
                "created": 1700000000,
                "owned_by": "antigravity"
            })
        })
        .collect();

    Json(serde_json::json!({
        "object": "list",
        "data": data
    }))
    .into_response()
}

pub async fn chat_completions(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Response {
    let raw_model = body
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("gemini-3.8-flash")
        .to_string();

    if let Err(message) = validate_openai_model(&raw_model) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": {
                "message": message, "type": "invalid_request_error",
                "param": "model", "code": "invalid_model"
            }})),
        )
            .into_response();
    }
    if let Err(message) = validate_openai_input(&body) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": {
                "message": message, "type": "invalid_request_error", "code": "invalid_request"
            }})),
        )
            .into_response();
    }

    let is_stream = body
        .get("stream")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let include_usage = body
        .get("stream_options")
        .and_then(|so| so.get("include_usage"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let session_id = Uuid::new_v4().to_string();
    let request_id = format!("chatcmpl-{}", Uuid::new_v4().simple());

    let pool = determine_pool(&raw_model);

    let endpoints: Vec<String> = if pool == "cli" {
        state.config.endpoints.cli.clone()
    } else if is_sandbox_only_model(&raw_model) {
        let compatible: Vec<String> = state
            .config
            .endpoints
            .sandbox
            .iter()
            .filter(|ep| ep.contains(".sandbox.googleapis.com"))
            .cloned()
            .collect();
        if !compatible.is_empty() {
            compatible
        } else {
            state.config.endpoints.sandbox.clone()
        }
    } else {
        state.config.endpoints.sandbox.clone()
    };

    let max_attempts = state.config.retry.max_attempts;
    let mut tried_emails = Vec::new();
    let request_start = std::time::Instant::now();

    state.broadcaster.broadcast(
        "request",
        &format!(
            "POST /v1/chat/completions - Model: {} | Stream: {}",
            raw_model, is_stream
        ),
    );

    for attempt in 1..=max_attempts {
        let account = match state
            .account_manager
            .get_best_account(pool, &raw_model, &tried_emails)
            .await
        {
            Some(acc) => acc,
            None => break,
        };

        tried_emails.push(account.email.clone());
        let project_id = account.project_id.clone().unwrap_or_default();
        let access_token = account.access_token.clone().unwrap_or_default();
        let fp = account.fingerprint.clone().unwrap();

        let endpoint = &endpoints[(attempt - 1) % endpoints.len()];
        let mut google_body =
            transform_to_google_body(&body, &project_id, pool == "cli", &session_id, false);
        if pool != "cli" {
            state.sensitive_words.apply(&mut google_body);
        }
        if let Err(error) = validate_openai_upstream_body(&google_body) {
            tracing::error!(%error, "Blocked an upstream request outside the protocol allowlist");
            return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"error": {
                "message": error, "type": "invalid_request_error", "code": "invalid_upstream_body"
            }}))).into_response();
        }
        let target_model = google_body
            .get("model")
            .and_then(|m| m.as_str())
            .unwrap_or(&raw_model);

        let is_claude = target_model.contains("claude");
        let headers = match get_openai_inference_headers(
            &access_token,
            &fp,
            pool == "cli" && !is_claude,
        ) {
            Ok(headers) => headers,
            Err(error) => {
                tracing::error!(%error, "Invalid upstream authentication header");
                return (StatusCode::BAD_GATEWAY, Json(serde_json::json!({"error": {
                    "message": "Invalid upstream authentication header", "type": "upstream_error", "code": 502
                }}))).into_response();
            }
        };

        if crate::logger::wire_enabled() {
            tracing::debug!(target: "wire", id = %request_id, url = %endpoint, headers = ?headers, body = %google_body, "UPSTREAM request");
        }

        tracing::info!(
            model = %raw_model,
            target_model = %target_model,
            account = %account.email,
            endpoint = %endpoint,
            attempt = attempt,
            max_attempts = max_attempts,
            "Sending request to Google v1internal"
        );

        let client = state.account_manager.client().await;
        state.account_manager.acquire_busy(&account.email).await;
        match client
            .post(endpoint)
            .headers(headers)
            .json(&google_body)
            .send()
            .await
        {
            Ok(upstream_res) => {
                let status = upstream_res.status();
                tracing::debug!(target: "wire", id = %request_id, %status, headers = ?upstream_res.headers(), "UPSTREAM response");

                if status.is_success() {
                    state.broadcaster.broadcast(
                        "info",
                        &format!(
                            "Upstream response 200 OK from {} for {}",
                            account.email, raw_model
                        ),
                    );

                    if is_stream {
                        let wire_id = request_id.clone();
                        let am_cb = state.account_manager.clone();
                        let email_cb = account.email.clone();
                        let handle = tokio::runtime::Handle::current();
                        let on_finish: StreamFinishCallback =
                            Arc::new(move |ok, status_msg, usage| {
                                let am = am_cb.clone();
                                let email = email_cb.clone();
                                handle.spawn(async move {
                                    am.release_busy(&email).await;
                                    am.record_request(&email, ok, status_msg, usage).await;
                                });
                            });
                        let stream = transform_google_sse_to_openai_stream_with_callback(
                            upstream_res.bytes_stream().inspect(move |chunk| {
                                if let Ok(bytes) = chunk {
                                    crate::logger::log_chunk(&wire_id, "UPSTREAM response", bytes);
                                }
                            }),
                            raw_model.clone(),
                            body.get("tools").cloned(),
                            request_id.clone(),
                            include_usage,
                            request_start,
                            state.broadcaster.clone(),
                            Some(on_finish),
                        );

                        return Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "text/event-stream")
                            .header(header::CACHE_CONTROL, "no-cache")
                            .header(header::CONNECTION, "keep-alive")
                            .body(Body::from_stream(stream))
                            .unwrap();
                    } else {
                        let text = match upstream_res.text().await {
                            Ok(text) => text,
                            Err(error) => {
                                state.account_manager.release_busy(&account.email).await;
                                state
                                    .account_manager
                                    .record_request(&account.email, false, "read failed", None)
                                    .await;
                                tracing::error!(%error, "Failed to read upstream response");
                                return (StatusCode::BAD_GATEWAY, Json(serde_json::json!({"error": {
                                    "message": "Failed to read upstream response", "type": "upstream_error", "code": 502
                                }}))).into_response();
                            }
                        };
                        if crate::logger::wire_enabled() {
                            crate::logger::log_chunk(
                                &request_id,
                                "UPSTREAM response",
                                text.as_bytes(),
                            );
                        }
                        let mut full_content = String::new();
                        let mut full_reasoning = String::new();
                        let mut tool_calls = Vec::new();
                        let mut seen_tool_calls: std::collections::HashSet<String> =
                            std::collections::HashSet::new();
                        let mut last_usage_meta: Option<Value> = None;
                        let mut upstream_finish_reason = None;

                        for line in text.lines() {
                            let trimmed = line.trim();
                            if let Some(data_str) = trimmed.strip_prefix("data: ") {
                                if data_str == "[DONE]" {
                                    break;
                                }
                                let json = match serde_json::from_str::<Value>(data_str) {
                                    Ok(json) => json,
                                    Err(error) => {
                                        state.account_manager.release_busy(&account.email).await;
                                        state
                                            .account_manager
                                            .record_request(
                                                &account.email,
                                                false,
                                                "invalid SSE JSON",
                                                None,
                                            )
                                            .await;
                                        tracing::error!(%error, "Invalid upstream SSE JSON");
                                        return (StatusCode::BAD_GATEWAY, Json(serde_json::json!({"error": {
                                            "message": "Invalid upstream SSE JSON", "type": "upstream_error", "code": 502
                                        }}))).into_response();
                                    }
                                };
                                {
                                    let resp_obj = json.get("response").unwrap_or(&json);
                                    if resp_obj.get("error").is_some()
                                        || json.get("error").is_some()
                                    {
                                        state.account_manager.release_busy(&account.email).await;
                                        state
                                            .account_manager
                                            .record_request(
                                                &account.email,
                                                false,
                                                "upstream error event",
                                                None,
                                            )
                                            .await;
                                        tracing::error!("Upstream returned an error event");
                                        return (StatusCode::BAD_GATEWAY, Json(serde_json::json!({"error": {
                                            "message": "Upstream returned an error event", "type": "upstream_error", "code": 502
                                        }}))).into_response();
                                    }
                                    if let Some(um) = resp_obj.get("usageMetadata") {
                                        last_usage_meta = Some(um.clone());
                                    }
                                    if let Some(candidates) =
                                        resp_obj.get("candidates").and_then(|c| c.as_array())
                                    {
                                        if let Some(first_cand) = candidates.first() {
                                            if let Some(reason) = first_cand
                                                .get("finishReason")
                                                .and_then(Value::as_str)
                                            {
                                                upstream_finish_reason = Some(reason.to_string());
                                            }
                                            if let Some(parts) = first_cand
                                                .get("content")
                                                .and_then(|c| c.get("parts"))
                                                .and_then(|p| p.as_array())
                                            {
                                                for part in parts {
                                                    if let Some(t) =
                                                        part.get("text").and_then(|t| t.as_str())
                                                    {
                                                        if part
                                                            .get("thought")
                                                            .and_then(|th| th.as_bool())
                                                            .unwrap_or(false)
                                                        {
                                                            full_reasoning.push_str(t);
                                                        } else {
                                                            full_content.push_str(t);
                                                        }
                                                    }
                                                    if let Some(fc) = part.get("functionCall") {
                                                        let name = fc
                                                            .get("name")
                                                            .and_then(|n| n.as_str())
                                                            .unwrap_or("");
                                                        let generated_id = format!(
                                                            "call_{}",
                                                            Uuid::new_v4().simple()
                                                        );
                                                        let call_id = fc
                                                            .get("id")
                                                            .and_then(|id| id.as_str())
                                                            .unwrap_or(&generated_id);
                                                        let dedupe_key =
                                                            format!("{}:{}", call_id, name);

                                                        if !seen_tool_calls.contains(&dedupe_key) {
                                                            seen_tool_calls.insert(dedupe_key);
                                                            let args = fc
                                                                .get("args")
                                                                .map(|a| {
                                                                    if a.is_string() {
                                                                        a.as_str()
                                                                            .unwrap()
                                                                            .to_string()
                                                                    } else {
                                                                        a.to_string()
                                                                    }
                                                                })
                                                                .unwrap_or_else(|| {
                                                                    "{}".to_string()
                                                                });

                                                            tool_calls.push(serde_json::json!({
                                                                "id": openai_tool_call_id(call_id, part.get("thoughtSignature").and_then(Value::as_str)),
                                                                "type": "function",
                                                                "function": {
                                                                    "name": openai_tool_name(name, body.get("tools")),
                                                                    "arguments": args
                                                                }
                                                            }));
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }

                        let total_duration = request_start.elapsed();
                        let total_secs = total_duration.as_secs_f64();
                        let mut prompt_tok = 0i64;
                        let mut comp_tok = 0i64;
                        let mut total_tok = 0i64;
                        let mut cached_tok = 0i64;
                        let mut thoughts_tok = 0i64;

                        if let Some(ref meta) = last_usage_meta {
                            prompt_tok = meta
                                .get("promptTokenCount")
                                .and_then(|v| v.as_i64())
                                .unwrap_or(0);
                            comp_tok = meta
                                .get("candidatesTokenCount")
                                .and_then(|v| v.as_i64())
                                .unwrap_or(0);
                            total_tok = meta
                                .get("totalTokenCount")
                                .and_then(|v| v.as_i64())
                                .unwrap_or(prompt_tok + comp_tok);
                            cached_tok = meta
                                .get("cachedContentTokenCount")
                                .and_then(|v| v.as_i64())
                                .unwrap_or(0);
                            thoughts_tok = meta
                                .get("thoughtsTokenCount")
                                .and_then(|v| v.as_i64())
                                .unwrap_or(0);
                        }

                        let generated_tok = if thoughts_tok > 0 {
                            comp_tok + thoughts_tok
                        } else if total_tok > prompt_tok && comp_tok == 0 {
                            total_tok - prompt_tok
                        } else {
                            comp_tok
                        };

                        let tps_str = if generated_tok > 0 && total_secs > 0.05 {
                            format!("{:.1} tok/s", (generated_tok as f64) / total_secs)
                        } else {
                            "-".to_string()
                        };

                        let cache_rate_str = if prompt_tok > 0 {
                            format!("{:.1}%", (cached_tok as f64 / prompt_tok as f64) * 100.0)
                        } else {
                            "-".to_string()
                        };

                        let metric_log = format!(
                            "[METRICS] Model: {} | Total Tokens: {} (Prompt: {}, Output: {} [Visible: {}, Thinking: {}], Cache: {}) | Duration: {:.2}s | TTFT: - | Speed: {} | Cache Hit: {}",
                            raw_model, total_tok, prompt_tok, generated_tok, comp_tok, thoughts_tok, cached_tok, total_secs, tps_str, cache_rate_str
                        );
                        tracing::info!(target: "metrics", "{}", metric_log);
                        state.broadcaster.broadcast("info", &metric_log);

                        let mut message_obj = serde_json::json!({
                            "role": "assistant",
                            "content": full_content
                        });

                        if !tool_calls.is_empty() {
                            message_obj
                                .as_object_mut()
                                .unwrap()
                                .insert("tool_calls".to_string(), Value::Array(tool_calls.clone()));
                        }

                        if !full_reasoning.is_empty() {
                            message_obj.as_object_mut().unwrap().insert(
                                "reasoning_content".to_string(),
                                Value::String(full_reasoning),
                            );
                        }

                        let finish_reason = if !tool_calls.is_empty() {
                            "tool_calls"
                        } else {
                            match upstream_finish_reason.as_deref() {
                                Some("MAX_TOKENS") => "length",
                                Some("SAFETY") => "content_filter",
                                _ => "stop",
                            }
                        };

                        let mut res_json = serde_json::json!({
                            "id": request_id,
                            "object": "chat.completion",
                            "created": chrono::Utc::now().timestamp(),
                            "model": raw_model,
                            "choices": [{
                                "index": 0,
                                "message": message_obj,
                                "finish_reason": finish_reason
                            }]
                        });

                        if last_usage_meta.is_some() {
                            let usage_obj = serde_json::json!({
                                "prompt_tokens": prompt_tok,
                                "completion_tokens": generated_tok,
                                "total_tokens": total_tok,
                                "prompt_tokens_details": {
                                    "cached_tokens": cached_tok
                                },
                                "completion_tokens_details": {
                                    "reasoning_tokens": thoughts_tok
                                }
                            });
                            res_json
                                .as_object_mut()
                                .unwrap()
                                .insert("usage".to_string(), usage_obj);
                        }

                        state.account_manager.release_busy(&account.email).await;
                        let usage_tuple = last_usage_meta.as_ref().map(|_| {
                            (
                                prompt_tok.max(0) as u64,
                                generated_tok.max(0) as u64,
                                cached_tok.max(0) as u64,
                                thoughts_tok.max(0) as u64,
                            )
                        });
                        state
                            .account_manager
                            .record_request(&account.email, true, "ready", usage_tuple)
                            .await;
                        return Json(res_json).into_response();
                    }
                } else if status.as_u16() == 429 {
                    state.account_manager.release_busy(&account.email).await;
                    state
                        .account_manager
                        .record_request(&account.email, false, "429 rate limited", None)
                        .await;
                    tracing::warn!(account = %account.email, "Google API returned 429 RESOURCE_EXHAUSTED; cooling down account");
                    state
                        .account_manager
                        .mark_cooldown(&account.email, pool, state.config.rotation.cooldown_ms)
                        .await;
                    continue;
                } else {
                    state.account_manager.release_busy(&account.email).await;
                    let err_body = upstream_res.text().await.unwrap_or_default();
                    if crate::logger::wire_enabled() {
                        crate::logger::log_chunk(
                            &request_id,
                            "UPSTREAM response",
                            err_body.as_bytes(),
                        );
                    }
                    tracing::error!(status = %status, account = %account.email, error = %err_body, "Google API error");
                    state
                        .account_manager
                        .record_request(&account.email, false, "upstream HTTP error", None)
                        .await;
                    state
                        .account_manager
                        .mark_cooldown(&account.email, pool, 30_000)
                        .await;
                    continue;
                }
            }
            Err(e) => {
                state.account_manager.release_busy(&account.email).await;
                state
                    .account_manager
                    .record_request(&account.email, false, "upstream connect failed", None)
                    .await;
                tracing::error!(account = %account.email, error = %e, "Failed to connect to Google upstream");
                continue;
            }
        }
    }

    (
        StatusCode::BAD_GATEWAY,
        Json(serde_json::json!({
            "error": {
                "message": "All accounts or upstream routes exhausted/temporarily unavailable.",
                "type": "upstream_error",
                "code": 502
            }
        })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::storage::AccountStorage;
    use axum::{body::to_bytes, http::Request, routing::post, Router};
    use reqwest::Client;
    use tower::ServiceExt;

    fn empty_state() -> Arc<AppState> {
        let config = Arc::new(AppConfig::default());
        let client = Client::builder().no_proxy().build().unwrap();
        let storage =
            AccountStorage::new(std::env::temp_dir().join(format!("{}.json", Uuid::new_v4())));
        Arc::new(AppState {
            account_manager: Arc::new(AccountManager::new(storage, config.clone(), client)),
            config,
            broadcaster: Arc::new(LogBroadcaster::new()),
            sensitive_words: SensitiveWordMatcher::new(&[]).unwrap(),
        })
    }

    #[tokio::test]
    async fn openai_catalog_and_suffix_validation() {
        let response = list_models().await;
        let body: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        let ids: Vec<&str> = body["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert!(ids.contains(&"gemini-3.1-pro") && ids.contains(&"gpt-oss-120b"));
        assert!(ids.iter().all(|id| validate_openai_model(id).is_ok()));

        let app = Router::new()
            .route("/v1/chat/completions", post(chat_completions))
            .with_state(empty_state());
        for suffix in [
            "high",
            "medium",
            "low",
            "xhigh",
            "max",
            "thinking",
            "thinking-high",
        ] {
            let response = app.clone().oneshot(Request::builder().method("POST")
                .uri("/v1/chat/completions").header("content-type", "application/json")
                .body(Body::from(serde_json::json!({"model": format!("gemini-3.8-flash-{suffix}"), "messages": []}).to_string())).unwrap()).await.unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let body: Value =
                serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                    .unwrap();
            assert_eq!(body["error"]["code"], "invalid_model");
        }
    }

    #[tokio::test]
    async fn local_upstream_receives_allowlisted_requests_and_agents_can_return_tools() {
        use crate::account::storage::AntigravityAccount;
        use crate::upstream::headers::generate_fingerprint;
        use std::collections::HashMap;
        use tokio::sync::mpsc;

        let (sender, mut received) = mpsc::unbounded_channel();
        let upstream = Router::new().route("/generate", post(move |headers: axum::http::HeaderMap, Json(body): Json<Value>| {
            let sender = sender.clone();
            async move {
                let malformed = body["request"]["contents"][0]["parts"][0]["text"].as_str().unwrap().contains("malformed-response");
                let length = body["request"]["contents"][0]["parts"][0]["text"].as_str().unwrap().contains("length-response");
                sender.send((headers, body)).unwrap();
                if malformed {
                    return ([("content-type", "text/event-stream")], "data: invalid\n\n".to_string());
                }
                if length {
                    let response = serde_json::json!({"response": {"candidates": [{"content": {"parts": [{"text": "partial"}]}, "finishReason": "MAX_TOKENS"}]}});
                    return ([("content-type", "text/event-stream")], format!("data: {response}\n\n"));
                }
                let response = serde_json::json!({"response": {"candidates": [{"content": {"parts": [
                    {"functionCall": {"id": "one", "name": "mcp_lookup", "args": {"project": "value", "metadata": {"debug": true}}}, "thoughtSignature": "signature+/="},
                    {"functionCall": {"id": "two", "name": "mcp_lookup", "args": {"project": "other"}}}
                ]}, "finishReason": "STOP"}], "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 2, "totalTokenCount": 12}}});
                ([("content-type", "text/event-stream")], format!("data: {response}\n\ndata: [DONE]\n\n"))
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/generate", listener.local_addr().unwrap());
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            axum::serve(listener, upstream)
                .with_graceful_shutdown(async {
                    let _ = shutdown_rx.await;
                })
                .await
                .unwrap();
        });
        let storage_path =
            std::env::temp_dir().join(format!("antigravity-proxy-test-{}.json", Uuid::new_v4()));
        let mut config = AppConfig::default();
        config.endpoints.sandbox = vec![endpoint];
        let config = Arc::new(config);
        let client = Client::builder().no_proxy().build().unwrap();
        let manager = Arc::new(AccountManager::new(
            AccountStorage::new(&storage_path),
            config.clone(),
            client,
        ));
        manager
            .add_or_update_account(AntigravityAccount {
                email: "test@example.invalid".into(),
                refresh_token: "unused".into(),
                access_token: Some("test-token".into()),
                expires_at: Some(chrono::Utc::now().timestamp_millis() + 3_600_000),
                project_id: Some("test-project".into()),
                health_score: 100.0,
                last_used: 0,
                token_usage: 0,
                cooldowns: HashMap::new(),
                disabled: false,
                fingerprint: Some(generate_fingerprint(None)),
                quota: None,
            })
            .await
            .unwrap();
        let state = Arc::new(AppState {
            account_manager: manager,
            config,
            broadcaster: Arc::new(LogBroadcaster::new()),
            sensitive_words: SensitiveWordMatcher::new(&[]).unwrap(),
        });
        let app = Router::new()
            .route("/v1/chat/completions", post(chat_completions))
            .with_state(state);
        let mut input = serde_json::json!({"model": "gemini-4-hydrogen", "reasoning_effort": "xhigh",
            "messages": [{"role": "user", "content": "Use tools"}], "stream": false,
            "tools": [{"type": "function", "function": {"name": "mcp.lookup", "parameters": {"type": "object", "properties": {"project": {"type": "string"}}}}}],
            "labels": {"private": "not-forwarded"}, "user": "not-forwarded"});
        let request = |input: &Value| {
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("authorization", "Bearer downstream-token")
                .header("cookie", "private=cookie")
                .header("x-agent-id", "private-agent")
                .body(Body::from(input.to_string()))
                .unwrap()
        };
        let response = app.clone().oneshot(request(&input)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let result: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(result["model"], "gemini-4-hydrogen");
        let calls = &result["choices"][0]["message"]["tool_calls"];
        assert_eq!(calls[0]["id"], "sig:signature+/=:one");
        assert_eq!(calls[0]["function"]["name"], "mcp.lookup");
        let (headers, outbound) =
            tokio::time::timeout(std::time::Duration::from_secs(5), received.recv())
                .await
                .unwrap()
                .unwrap();
        assert_eq!(headers["authorization"], "Bearer test-token");
        assert!(
            headers.keys().all(|name| [
                "authorization",
                "content-type",
                "user-agent",
                "accept",
                "host",
                "content-length",
                "transfer-encoding"
            ]
            .contains(&name.as_str())),
            "{headers:?}"
        );
        assert_eq!(outbound["model"], "gemini-4-hydrogen-xhigh");
        assert_eq!(
            outbound["request"]["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            100
        );
        assert!(outbound.get("labels").is_none() && outbound.get("user").is_none());
        validate_openai_upstream_body(&outbound).unwrap();

        input["messages"]
            .as_array_mut()
            .unwrap()
            .push(result["choices"][0]["message"].clone());
        for call in calls.as_array().unwrap() {
            input["messages"].as_array_mut().unwrap().push(serde_json::json!({"role": "tool", "tool_call_id": call["id"], "content": "{\"metadata\":{\"trace\":true}}"}));
        }
        input["stream"] = serde_json::json!(true);
        let response = app.clone().oneshot(request(&input)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let output = std::str::from_utf8(&bytes).unwrap();
        let events: Vec<Value> = output
            .lines()
            .filter_map(|line| serde_json::from_str(line.strip_prefix("data: ")?).ok())
            .collect();
        assert!(events
            .iter()
            .all(|event| event["model"] == "gemini-4-hydrogen"));
        assert!(output.ends_with("data: [DONE]\n\n"));
        let (_, outbound) =
            tokio::time::timeout(std::time::Duration::from_secs(5), received.recv())
                .await
                .unwrap()
                .unwrap();
        assert_eq!(
            outbound["request"]["contents"][1]["parts"][0]["thoughtSignature"],
            "signature+/="
        );
        assert_eq!(
            outbound["request"]["contents"][1]["parts"][0]["functionCall"]["id"],
            "one"
        );
        assert_eq!(
            outbound["request"]["contents"][2]["parts"][0]["functionResponse"]["id"],
            "one"
        );
        assert_eq!(
            outbound["request"]["contents"][2]["parts"][0]["functionResponse"]["response"]
                ["metadata"]["trace"],
            true
        );
        input["stream"] = serde_json::json!(false);
        input["messages"] = serde_json::json!([{"role": "user", "content": "length-response"}]);
        let response = app.clone().oneshot(request(&input)).await.unwrap();
        let result: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(result["choices"][0]["finish_reason"], "length");
        input["messages"] = serde_json::json!([{"role": "user", "content": "malformed-response"}]);
        let response = app.oneshot(request(&input)).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        shutdown_tx.send(()).unwrap();
        server.await.unwrap();
        std::fs::remove_file(storage_path).unwrap();
    }
}
