//! Streaming chat dispatch (plan A3 / ADR-0006), through the provider
//! contract (#698).
//!
//! [`run_stream_request`] resolves the request's settings to ONE route's
//! provider ([`crate::llm::provider::resolve_stream_provider`]), mints the
//! request's sealed dispatch proof from that provider's content policy, and
//! streams through `audio_graph_provider_contract::llm::dispatch_stream`.
//! There is no second provider to try. Each terminal carries a
//! `DataMovementReceipt`, which is recorded here.
//!
//! The adapters behind the contract:
//!
//! - `Api` and `OpenRouter` (ADR-0005) speak OpenAI Chat Completions over SSE;
//!   this module owns their request builders and SSE loop
//!   ([`run_sse_stream`]).
//! - `LocalLlama` and the retired `MistralRs` own their token loops; their
//!   engine events are bridged into `TokenDelta`
//!   ([`drain_engine_stream_events`], [`mistralrs_stream_producer`]).
//! - `AwsBedrock` drives the `ConverseStream` event stream (see
//!   [`crate::llm::bedrock`]).
//!
//! Wire shape: see `crate::llm::sse` for the SSE chunk parser and the
//! OpenAI-compat `StreamChunk` deserialization shape that both SSE providers
//! emit.

use std::sync::Arc;

use audio_graph_ipc_contract::runtime_diagnostic::{RuntimeDiagnostic, RuntimeErrorCode as Code};
use futures_util::StreamExt;
use serde::Serialize;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::llm::engine::{
    ChatMessage, LlmChatParams, LlmStreamEvent, engine_failure, engine_not_loaded,
};
use crate::llm::http_diag::{HttpFailure, INFERENCE, diagnostic, same_origin_redirects};
use crate::llm::openrouter::OpenRouterConfig;
use crate::llm::sse::{SseDecoder, SseEvent, StreamChunk};
pub use crate::llm::stream_contract::{
    FinishReason, StreamBackendHandles, StreamChatRequest, StreamContextMetadata, StreamParams,
    StreamSourceMetadata, StreamTerminalEvent, StreamTerminalReason, StreamUsage,
};

/// One incremental update from the streaming-chat task.
///
/// Producer (this module): emits one `Delta` per `data:` chunk that contains
/// non-empty `choices[0].delta.content`, then exactly one terminal
/// `Done`/`Error`/`Cancelled`.
///
/// Consumer (the Tauri command in `commands.rs`): translates each variant
/// into a `chat-token-delta` or `chat-token-done` event for the frontend.
#[derive(Debug, Clone)]
pub enum TokenDelta {
    /// One token (or chunk of tokens) of generated content.
    Delta {
        content: String,
        finish_reason: Option<String>,
    },
    /// Final terminator on success. `usage` is populated when the provider
    /// honoured `stream_options.include_usage`. `finish_reason` is always a
    /// [`FinishReason`] token (`"stop"`, `"length"`, `"content_filter"`,
    /// `"tool_calls"`, `"unknown"`), never the provider's raw value. A turn the
    /// provider finished with `"error"` is an [`Self::Error`], not a `Done`.
    /// Defaults to `"stop"` if the stream ends without the provider declaring
    /// one (some providers omit it on `[DONE]`).
    Done {
        full_text: String,
        usage: Option<StreamUsage>,
        finish_reason: String,
    },
    /// Stream failed (network drop, HTTP non-2xx, provider fault, engine
    /// failure). `diagnostic` is the closed, typed failure. `full_text` is
    /// whatever was accumulated before the failure so the caller can show a
    /// partial reply rather than nothing.
    Error {
        diagnostic: RuntimeDiagnostic,
        full_text: String,
    },
    /// Caller invoked the cancel token. The stream task drops the HTTP
    /// connection and emits this as its terminal frame so the consumer
    /// can finalize the chat message with `finish_reason: "cancelled"`.
    Cancelled { full_text: String },
}

impl TokenDelta {
    /// Adapt the provider-neutral terminal event into the legacy IPC-facing
    /// frame shape. Future adapters should build [`StreamTerminalEvent`] first
    /// so Done/Error/Cancelled semantics stay shared.
    pub fn from_terminal_event(event: StreamTerminalEvent) -> Self {
        match event.reason {
            StreamTerminalReason::Done { finish_reason } => Self::Done {
                full_text: event.full_text,
                usage: event.usage,
                finish_reason: finish_reason.as_str().to_string(),
            },
            StreamTerminalReason::Diagnostic(diagnostic) => Self::Error {
                diagnostic,
                full_text: event.full_text,
            },
            StreamTerminalReason::Cancelled => Self::Cancelled {
                full_text: event.full_text,
            },
        }
    }
}

/// Configuration for a single streaming chat request.
///
/// A provider adapter materializes its request into this HTTP shape, so the
/// SSE loop itself stays provider-agnostic.
pub(crate) struct StreamRequest {
    pub(crate) url: String,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: serde_json::Value,
    /// Whether the request carries a provider credential.
    pub(crate) credential_sent: bool,
}

/// Build an OpenAI-style chat-completion `messages` array from the chat
/// history + a synthesized system prompt that injects the graph context.
///
/// The system prompt is the one the blocking clients render
/// ([`crate::llm::provider::knowledge_graph_system_prompt`]), so the streaming
/// and blocking paths produce comparable replies.
pub(crate) fn build_messages(
    history: &[ChatMessage],
    graph_context: &str,
) -> Vec<serde_json::Value> {
    let system_prompt = crate::llm::provider::knowledge_graph_system_prompt(graph_context);

    let mut messages = Vec::with_capacity(history.len() + 1);
    messages.push(serde_json::json!({
        "role": "system",
        "content": system_prompt,
    }));
    for msg in history {
        messages.push(serde_json::json!({
            "role": msg.role,
            "content": msg.content,
        }));
    }
    messages
}

/// Build the wire-shape request for a generic OpenAI-compatible endpoint. The
/// endpoint URL must already be validated upstream (see
/// `commands::validate_endpoint_url`).
pub(crate) fn build_api_request_with_messages(
    endpoint: &str,
    api_key: &str,
    model: &str,
    messages: Vec<serde_json::Value>,
    max_tokens: u32,
    temperature: f32,
) -> StreamRequest {
    let url = format!("{}/chat/completions", endpoint.trim_end_matches('/'));
    let mut headers = Vec::with_capacity(2);
    headers.push(("Content-Type".to_string(), "application/json".to_string()));
    // A whitespace-only key is no key, as in the blocking client.
    let api_key = api_key.trim();
    let credential_sent = !api_key.is_empty();
    if credential_sent {
        headers.push(("Authorization".to_string(), format!("Bearer {}", api_key)));
    }
    let body = serde_json::json!({
        "model": model,
        "messages": messages,
        "max_tokens": max_tokens,
        "temperature": temperature,
        "stream": true,
        "stream_options": { "include_usage": true },
    });
    StreamRequest {
        url,
        headers,
        body,
        credential_sent,
    }
}

/// Build the wire-shape request for the first-class OpenRouter provider.
/// Always sends attribution headers (`HTTP-Referer`, `X-OpenRouter-Title`)
/// and forwards `provider.order` when configured.
#[cfg(test)]
fn build_openrouter_request(
    config: &OpenRouterConfig,
    history: &[ChatMessage],
    graph_context: &str,
) -> StreamRequest {
    build_openrouter_request_with_messages(config, build_messages(history, graph_context))
}

/// [`build_openrouter_request`] for an already rendered `messages` array.
pub(crate) fn build_openrouter_request_with_messages(
    config: &OpenRouterConfig,
    messages: Vec<serde_json::Value>,
) -> StreamRequest {
    let url = format!("{}/chat/completions", config.base_url.trim_end_matches('/'));
    let headers = vec![
        ("Content-Type".to_string(), "application/json".to_string()),
        (
            "Authorization".to_string(),
            format!("Bearer {}", config.api_key),
        ),
        ("HTTP-Referer".to_string(), config.http_referer.clone()),
        ("X-OpenRouter-Title".to_string(), config.app_title.clone()),
    ];

    let mut body = serde_json::json!({
        "model": config.model,
        "messages": messages,
        "max_tokens": config.max_tokens,
        "temperature": config.temperature,
        "stream": true,
    });
    if config.include_usage_in_stream {
        body["stream_options"] = serde_json::json!({ "include_usage": true });
    }
    if let Some(provider) = config.provider_routing_value() {
        body["provider"] = provider;
    }
    StreamRequest {
        url,
        headers,
        body,
        credential_sent: !config.api_key.trim().is_empty(),
    }
}

/// The SSE request a streaming chat request's route would send, built through
/// the same route-resolved provider production dispatch uses. `Ok(None)` for
/// a provider that does not speak SSE (local engines, Bedrock).
///
/// `max_tokens` / `temperature` come from the request (the user-configured
/// `llm_api_config`, with the same fallback the blocking chat path uses), never
/// a literal.
#[cfg(test)]
fn build_request_for_provider(
    request: &StreamChatRequest,
) -> Result<Option<StreamRequest>, RuntimeDiagnostic> {
    let provider = crate::llm::provider::resolve_stream_provider(request);
    if !provider.speaks_sse() {
        return Ok(None);
    }
    let llm_request = provider.chat_request(
        &request.history,
        &request.graph_context,
        crate::llm::provider::stream_sampling(request.params),
    )?;
    provider.sse_request(&llm_request).transpose()
}

#[cfg(test)]
thread_local! {
    static BEFORE_REQUEST_BUILD: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Arm a one-shot hook that runs on the stream task after a request was handed
/// to [`stream_chat_with_request`] and before its HTTP request is built: the
/// window a settings save can land in. It is thread-local, so it reaches the
/// task only on a current-thread runtime.
#[cfg(test)]
pub(crate) fn before_next_request_build(hook: impl FnOnce() + 'static) {
    BEFORE_REQUEST_BUILD.set(Some(Box::new(hook)));
}

#[cfg(test)]
fn before_request_build_test_point() {
    if let Some(hook) = BEFORE_REQUEST_BUILD.take() {
        hook();
    }
}

/// Single-shot SSE mock that hands back the JSON body of the one request it
/// receives, then answers with `body`.
#[cfg(test)]
pub(crate) async fn spawn_capturing_sse_mock(
    body: &'static str,
) -> (String, tokio::sync::oneshot::Receiver<serde_json::Value>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let (captured, request_body) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let Ok((mut stream, _)) = listener.accept().await else {
            return;
        };
        let mut request = Vec::new();
        let mut buf = vec![0u8; 4096];
        let body_start = loop {
            if let Some(at) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                break at + 4;
            }
            match stream.read(&mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(n) => request.extend_from_slice(&buf[..n]),
            }
        };
        let content_length = String::from_utf8_lossy(&request[..body_start])
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())?
            })
            .unwrap_or(0);
        while request.len() < body_start + content_length {
            match stream.read(&mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(n) => request.extend_from_slice(&buf[..n]),
            }
        }
        let _ = captured.send(
            serde_json::from_slice(&request[body_start..body_start + content_length])
                .expect("the request body is JSON"),
        );
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(header.as_bytes()).await;
        let _ = stream.write_all(body.as_bytes()).await;
        let _ = stream.shutdown().await;
    });
    (format!("http://{}", addr), request_body)
}

/// Spawn a background tokio task that streams chat tokens for `request` and
/// emits them as [`TokenDelta`] messages on the returned receiver.
///
/// The task terminates after exactly one of `Done` / `Error` / `Cancelled`
/// has been sent, then drops `tx`. Callers should consume the channel to
/// completion; the dispatcher in `commands.rs` does this in a tokio task.
///
/// Cancellation: triggering `cancel` mid-stream causes the task to drop
/// the HTTP response (closing the upstream connection) and emit
/// [`TokenDelta::Cancelled`]. A token already cancelled when the task starts
/// sends nothing: every provider path checks it before its request.
///
/// The caller makes `cancel` and registers it wherever it may be cancelled
/// from (`cancel_streaming_chat`, clearing the chat) before calling this, so
/// no cancellation can land between the spawn and the registration.
///
/// The task builds the HTTP request after this returns, and settings can
/// change in between. Everything the request is built from is therefore in
/// `request`: the provider, its routing policy and the sampling settings, all
/// from the one settings snapshot the caller admitted the request under.
pub fn stream_chat_with_request(
    request: StreamChatRequest,
    cancel: CancellationToken,
) -> mpsc::Receiver<TokenDelta> {
    let (tx, rx) = mpsc::channel(64);
    crate::worker_group::process_workers().spawn_task_on(
        &tokio::runtime::Handle::current(),
        async move {
            #[cfg(test)]
            let request_id = request.metadata.source.request_id.clone();
            run_stream_request(request, tx, cancel).await;
            #[cfg(test)]
            producer_probe::ended(request_id);
        },
    );
    rx
}

/// The producer task of [`stream_chat_with_request`]: it sends exactly one
/// terminal frame, then drops `tx`.
///
/// The request's settings snapshot resolves to ONE route-resolved provider
/// ([`crate::llm::provider::resolve_stream_provider`]); its sealed dispatch
/// proof is minted from the request's own content policy, so a blocked policy
/// ends the stream before any request is built. The provider's contract stream
/// is then forwarded frame by frame. A failed route ends the stream: there is
/// no second provider to try (ADR-0038).
async fn run_stream_request(
    request: StreamChatRequest,
    tx: mpsc::Sender<TokenDelta>,
    cancel_for_task: CancellationToken,
) {
    use audio_graph_provider_contract::llm::{LlmStreamEnd, LlmStreamItem, dispatch_stream};

    let metadata = request.metadata.clone();
    let provider = crate::llm::provider::resolve_stream_provider(&request);
    if provider.speaks_sse() {
        #[cfg(test)]
        producer_probe::held(metadata.source.session_id.as_deref());
        #[cfg(test)]
        before_request_build_test_point();
    }
    let llm_request = match provider.chat_request(
        &request.history,
        &request.graph_context,
        crate::llm::provider::stream_sampling(request.params),
    ) {
        Ok(llm_request) => llm_request,
        Err(diagnostic) => {
            // Refused before any proof existed: a receipt that moved nothing.
            crate::llm::provider::record_receipt(&crate::llm::provider::unminted_receipt(
                &provider.capabilities(),
                diagnostic.clone(),
            ));
            send_terminal(
                &tx,
                StreamTerminalEvent::failure(diagnostic, String::new(), metadata),
            )
            .await;
            return;
        }
    };
    let mut stream =
        match dispatch_stream(provider.as_ref(), llm_request, cancel_for_task.clone()).await {
            Ok(stream) => stream,
            Err(error) => {
                crate::llm::provider::record_receipt(&error.receipt);
                let event = if cancel_for_task.is_cancelled() {
                    StreamTerminalEvent::cancelled(String::new(), metadata)
                } else {
                    StreamTerminalEvent::failure(error.diagnostic, String::new(), metadata)
                };
                send_terminal(&tx, event).await;
                return;
            }
        };
    loop {
        // A receiver dropped while the provider is silent abandons the stream
        // now, not at the next frame: dropping `stream` drops its in-flight
        // request and records the abandoned call's one receipt.
        let next = tokio::select! {
            biased;
            () = tx.closed() => return,
            next = futures_util::StreamExt::next(&mut stream) => next,
        };
        let Some(item) = next else {
            return;
        };
        let frame = match item {
            LlmStreamItem::Delta {
                content,
                finish_reason,
            } => TokenDelta::Delta {
                content,
                finish_reason: finish_reason.map(|reason| reason.as_str().to_string()),
            },
            LlmStreamItem::Terminal {
                end,
                full_text,
                usage,
                receipt,
            } => {
                crate::llm::provider::record_receipt(&receipt);
                match end {
                    LlmStreamEnd::Done { finish_reason } => TokenDelta::Done {
                        full_text,
                        usage: usage
                            .as_ref()
                            .map(crate::llm::provider::stream_usage_from_report),
                        finish_reason: finish_reason.as_str().to_string(),
                    },
                    LlmStreamEnd::Failed(diagnostic) => TokenDelta::Error {
                        diagnostic,
                        full_text,
                    },
                    LlmStreamEnd::Cancelled => TokenDelta::Cancelled { full_text },
                }
            }
        };
        let terminal = !matches!(frame, TokenDelta::Delta { .. });
        // A dropped receiver abandons the stream, and with it the provider's
        // in-flight request.
        if tx.send(frame).await.is_err() || terminal {
            return;
        }
    }
}

/// Test-only: which streaming producers, by their request id, have ended.
/// Process-wide, since a multi-thread runtime runs them on any thread.
#[cfg(test)]
pub(crate) mod producer_probe {
    use std::collections::HashSet;
    use std::sync::{Condvar, Mutex};

    static ENDED: (Mutex<Option<HashSet<String>>>, Condvar) = (Mutex::new(None), Condvar::new());

    pub(super) fn ended(request_id: Option<String>) {
        let Some(request_id) = request_id else {
            return;
        };
        ENDED
            .0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get_or_insert_with(HashSet::new)
            .insert(request_id);
        ENDED.1.notify_all();
    }

    /// Wait up to `bound` until the producer of `request_id` has ended.
    pub(crate) fn wait_ended(request_id: &str, bound: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + bound;
        let mut ended = ENDED.0.lock().unwrap_or_else(|p| p.into_inner());
        while !ended
            .as_ref()
            .is_some_and(|ended| ended.contains(request_id))
        {
            let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return false;
            };
            ended = ENDED
                .1
                .wait_timeout(ended, left)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
        true
    }

    type Hold = (String, crossbeam_channel::Receiver<()>);
    static HOLD_NEXT: Mutex<Option<Hold>> = Mutex::new(None);

    /// Hold the next streaming producer of session `session_id` before it
    /// builds its request, until `release` is sent to or dropped (or 20 s
    /// pass). Keyed by session, so no other test's producer takes the hold.
    pub(crate) fn hold_next(session_id: String, release: crossbeam_channel::Receiver<()>) {
        *HOLD_NEXT.lock().unwrap_or_else(|p| p.into_inner()) = Some((session_id, release));
    }

    pub(super) fn held(session_id: Option<&str>) {
        let release = {
            let mut hold = HOLD_NEXT.lock().unwrap_or_else(|p| p.into_inner());
            match hold.as_ref() {
                Some((held, _)) if Some(held.as_str()) == session_id => hold.take(),
                _ => None,
            }
        };
        if let Some((_, release)) = release {
            let _ = release.recv_timeout(std::time::Duration::from_secs(20));
        }
    }
}

async fn send_terminal(tx: &mpsc::Sender<TokenDelta>, event: StreamTerminalEvent) {
    let _ = tx.send(TokenDelta::from_terminal_event(event)).await;
}

fn local_usage_from_done(
    prompt_tokens: u32,
    completion_tokens: u32,
    total_tokens: u32,
) -> Option<StreamUsage> {
    (total_tokens > 0).then_some(StreamUsage {
        prompt_tokens: Some(prompt_tokens),
        completion_tokens: Some(completion_tokens),
        total_tokens: Some(total_tokens),
    })
}

/// mistral.rs (Candle GGUF) stream producer — retired backend (#695).
///
/// No build can load a mistral.rs engine any more, so in practice this always
/// reaches the missing-or-unloaded `Error` terminal below. It is kept so a
/// persisted `MistralRs` selection that slips past the start gates still ends
/// with exactly one terminal event. The engine is NOT `Clone` and drives its
/// whole stream synchronously, so the shared handle moves into a blocking
/// thread that locks it for the generation, exactly as the blocking chat path
/// does; tokens arrive over the engine's event channel as it generates.
pub(crate) async fn mistralrs_stream_producer(
    mistralrs: Arc<std::sync::Mutex<Option<crate::llm::MistralRsEngine>>>,
    history: Vec<ChatMessage>,
    graph_context: String,
    params: LlmChatParams,
    cancel: CancellationToken,
    tx: mpsc::Sender<TokenDelta>,
) {
    let metadata = StreamContextMetadata::default();
    if cancel.is_cancelled() {
        send_terminal(&tx, StreamTerminalEvent::cancelled(String::new(), metadata)).await;
        return;
    }
    let (event_tx, event_rx) = mpsc::channel(64);
    let engine_tx = event_tx.clone();
    tokio::task::spawn_blocking(move || {
        let guard = crate::llm::MistralRsEngine::lock_for_inference(&mistralrs);
        let Some(engine) = guard.as_ref() else {
            let _ = engine_tx.blocking_send(LlmStreamEvent::Error {
                diagnostic: engine_not_loaded(),
                full_text: String::new(),
            });
            return;
        };
        if let Err(diagnostic) =
            engine.stream_chat(history, graph_context, params, cancel, engine_tx.clone())
        {
            let _ = engine_tx.blocking_send(LlmStreamEvent::Error {
                diagnostic,
                full_text: String::new(),
            });
        }
    });
    // The drain loop owns the only remaining receiver end; drop our extra
    // sender clone so the channel closes once the blocking task finishes.
    drop(event_tx);

    drain_engine_stream_events(event_rx, &tx, metadata).await;
}

/// Drain an engine-owned [`LlmStreamEvent`] channel into [`TokenDelta`] frames.
///
/// Shared by both local-engine adapters. Each `Delta` forwards one content
/// fragment; the first `Done` / `Cancelled` / `Error` emits exactly one terminal
/// frame and returns. If the channel closes with no terminal frame (the engine
/// dropped its sender mid-stream), a single terminal `internal` failure is
/// emitted so the consumer never blocks waiting for a terminator that never
/// arrives. Sending stops early (without a terminal) only if the consumer has
/// already dropped its receiver — there is then no one to deliver to.
///
/// The consumer replaces what it showed with the terminal's text, so a failure
/// that brings no text of its own carries the fragments already forwarded.
pub(crate) async fn drain_engine_stream_events(
    mut event_rx: mpsc::Receiver<LlmStreamEvent>,
    tx: &mpsc::Sender<TokenDelta>,
    metadata: StreamContextMetadata,
) {
    let mut forwarded = String::new();
    while let Some(event) = event_rx.recv().await {
        match event {
            LlmStreamEvent::Delta { content } => {
                forwarded.push_str(&content);
                if tx
                    .send(TokenDelta::Delta {
                        content,
                        finish_reason: None,
                    })
                    .await
                    .is_err()
                {
                    return;
                }
            }
            LlmStreamEvent::Done {
                full_text,
                finish_reason,
                prompt_tokens,
                completion_tokens,
                total_tokens,
            } => {
                let usage = local_usage_from_done(prompt_tokens, completion_tokens, total_tokens);
                send_terminal(
                    tx,
                    StreamTerminalEvent::done(full_text, usage, finish_reason, metadata),
                )
                .await;
                return;
            }
            LlmStreamEvent::Cancelled { full_text } => {
                send_terminal(tx, StreamTerminalEvent::cancelled(full_text, metadata)).await;
                return;
            }
            LlmStreamEvent::Error {
                diagnostic,
                full_text,
            } => {
                let full_text = if full_text.is_empty() {
                    forwarded
                } else {
                    full_text
                };
                send_terminal(
                    tx,
                    StreamTerminalEvent::failure(diagnostic, full_text, metadata),
                )
                .await;
                return;
            }
        }
    }

    send_terminal(
        tx,
        StreamTerminalEvent::failure(engine_failure(Code::Internal), forwarded, metadata),
    )
    .await;
}

/// Drive the OpenAI-compatible SSE stream loop:
///
/// 1. POST `request.body` to `request.url` with attribution headers.
/// 2. Accumulate the response body via `bytes_stream()`.
/// 3. Push each chunk into [`SseDecoder`]; for every emitted `data:` frame,
///    parse it as a [`StreamChunk`] and forward each non-empty
///    `choices[0].delta.content` as a [`TokenDelta::Delta`].
/// 4. Terminate with [`TokenDelta::Done`] on `data: [DONE]`, or when the body
///    ends after a `finish_reason`. A body that ends with neither marker was
///    cut off and terminates with [`TokenDelta::Error`].
///
/// All early exits (HTTP non-2xx, network error, malformed JSON, cancel
/// token tripped) emit exactly one terminal frame, so the consumer side
/// always sees one terminator regardless of the failure mode.
/// The client builder for an SSE request to `url`, from `base`. An IP-literal
/// loopback endpoint gets the loopback invariant (#698): no proxy and no
/// redirect. Any other endpoint follows same-origin redirects only.
pub(crate) fn sse_client_builder(
    url: &str,
    base: reqwest::ClientBuilder,
) -> reqwest::ClientBuilder {
    let builder = base.connect_timeout(std::time::Duration::from_secs(10));
    if crate::settings::endpoint_is_ip_loopback(url) {
        crate::llm::http_diag::loopback_async_builder(builder)
    } else {
        builder.redirect(same_origin_redirects())
    }
}

/// `entered_send` is set once the request's send is first polled, and only
/// then: a stream cancelled or failed before it moved nothing (#773 review).
pub(crate) async fn run_sse_stream(
    request: StreamRequest,
    tx: mpsc::Sender<TokenDelta>,
    cancel: CancellationToken,
    metadata: StreamContextMetadata,
    entered_send: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    let client = match sse_client_builder(&request.url, reqwest::Client::builder()).build() {
        Ok(c) => c,
        Err(_) => {
            send_terminal(
                &tx,
                StreamTerminalEvent::failure(
                    RuntimeDiagnostic::internal(INFERENCE),
                    String::new(),
                    metadata,
                ),
            )
            .await;
            return;
        }
    };

    let mut req = client.post(&request.url).json(&request.body);
    for (k, v) in &request.headers {
        // We pre-set Content-Type via .json(); skip duplicating.
        if k.eq_ignore_ascii_case("content-type") {
            continue;
        }
        req = req.header(k, v);
    }

    // Build before marking `entered_send` so header/URL build rejections
    // (for example, an API key with an embedded newline) never report movement.
    let built = match req.build() {
        Ok(r) => r,
        Err(e) => {
            send_terminal(
                &tx,
                StreamTerminalEvent::failure(
                    HttpFailure::request(&e, INFERENCE).diagnostic,
                    String::new(),
                    metadata,
                ),
            )
            .await;
            return;
        }
    };

    // Issue the request, racing against cancellation. If the user cancels
    // before the headers come back we abort cleanly with no partial text.
    let resp = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            send_terminal(
                &tx,
                StreamTerminalEvent::cancelled(String::new(), metadata),
            ).await;
            return;
        }
        result = async {
            entered_send.store(true, std::sync::atomic::Ordering::Release);
            client.execute(built).await
        } => match result {
            Ok(r) => r,
            Err(e) => {
                send_terminal(
                    &tx,
                    StreamTerminalEvent::failure(HttpFailure::request(&e, INFERENCE).diagnostic, String::new(), metadata),
                ).await;
                return;
            }
        }
    };

    let status = resp.status();
    if !status.is_success() {
        send_terminal(
            &tx,
            StreamTerminalEvent::failure(
                HttpFailure::status(status, INFERENCE, request.credential_sent).diagnostic,
                String::new(),
                metadata,
            ),
        )
        .await;
        return;
    }

    let mut decoder = SseDecoder::new().with_credential_sent(request.credential_sent);
    let mut full_text = String::new();
    let mut usage: Option<StreamUsage> = None;
    let mut last_finish_reason: Option<FinishReason> = None;
    let mut byte_stream = resp.bytes_stream();

    loop {
        let next_chunk = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                send_terminal(
                    &tx,
                    StreamTerminalEvent::cancelled(full_text.clone(), metadata),
                ).await;
                return;
            }
            chunk = byte_stream.next() => chunk,
        };

        let ended = match next_chunk {
            Some(Ok(bytes)) => {
                decoder.feed(&bytes);
                false
            }
            Some(Err(e)) => {
                send_terminal(
                    &tx,
                    StreamTerminalEvent::failure(
                        HttpFailure::response(&e, INFERENCE).diagnostic,
                        full_text,
                        metadata,
                    ),
                )
                .await;
                return;
            }
            // The server closed the connection cleanly. What is still buffered
            // is its last event, sent without the blank line that ends one.
            None => {
                decoder.end_of_input();
                true
            }
        };

        loop {
            match decoder.next_event() {
                None => break,
                Some(SseEvent::Done) => {
                    send_terminal(
                        &tx,
                        StreamTerminalEvent::done(
                            std::mem::take(&mut full_text),
                            usage.take(),
                            last_finish_reason.take().unwrap_or(FinishReason::Stop),
                            metadata,
                        ),
                    )
                    .await;
                    return;
                }
                Some(SseEvent::Error(diagnostic)) => {
                    send_terminal(
                        &tx,
                        StreamTerminalEvent::failure(diagnostic, full_text, metadata),
                    )
                    .await;
                    return;
                }
                Some(SseEvent::Data(payload)) => {
                    match serde_json::from_str::<StreamChunk>(&payload) {
                        Ok(chunk) => {
                            // Keep the last usage block that actually carries a
                            // populated `total_tokens`. Some providers emit a
                            // trailing keepalive / `[DONE]`-adjacent chunk with
                            // `usage{}` (all-null); blindly overwriting would
                            // clobber a real earlier count down to 0.
                            if let Some(u) = chunk.usage
                                && u.has_reported_total()
                            {
                                usage = Some(u);
                            }
                            for choice in &chunk.choices {
                                // Normalize the provider's value once, here, so
                                // neither frame can carry it raw. The last
                                // non-blank one wins: it often rides the final
                                // delta, sometimes a separate trailer.
                                let finish_reason = choice
                                    .finish_reason
                                    .as_deref()
                                    .filter(|reason| !reason.trim().is_empty())
                                    .map(FinishReason::from_provider);
                                // Except over `error`: a turn the provider
                                // called failed stays failed whatever follows.
                                if finish_reason.is_some()
                                    && last_finish_reason != Some(FinishReason::Error)
                                {
                                    last_finish_reason = finish_reason;
                                }
                                if let Some(content) = choice.delta.content.as_deref()
                                    && !content.is_empty()
                                {
                                    full_text.push_str(content);
                                    if tx
                                        .send(TokenDelta::Delta {
                                            content: content.to_string(),
                                            finish_reason: finish_reason
                                                .map(|reason| reason.as_str().to_string()),
                                        })
                                        .await
                                        .is_err()
                                    {
                                        // Receiver dropped; abandon.
                                        return;
                                    }
                                }
                            }
                        }
                        Err(_) => {
                            log::warn!(
                                "Ignoring malformed SSE chunk: {}",
                                diagnostic(Code::InvalidResponse, INFERENCE)
                            );
                        }
                    }
                }
            }
        }
        if ended {
            break;
        }
    }

    // The body ended without `[DONE]`. A server that sent a `finish_reason`
    // and then closed has finished its turn. One that sent neither marker was
    // cut off: what arrived is a partial reply, not an answer.
    let terminal = match last_finish_reason {
        Some(finish_reason) => StreamTerminalEvent::done(full_text, usage, finish_reason, metadata),
        None => StreamTerminalEvent::failure(
            diagnostic(Code::InvalidResponse, INFERENCE),
            full_text,
            metadata,
        ),
    };
    send_terminal(&tx, terminal).await;
}

/// In-memory request_id → cancel token registry.
///
/// Lives on `AppState`; lookup-on-cancel is O(1). The registry is the
/// single source of truth for "is this stream still active?" — it removes
/// the entry when the stream task signals terminal, and `cancel_streaming_chat`
/// removes-and-cancels in one swap.
#[derive(Clone, Default)]
pub struct StreamRegistry {
    inner: Arc<std::sync::Mutex<std::collections::HashMap<String, CancellationToken>>>,
}

impl StreamRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert a `(request_id, cancel)` pair so [`StreamRegistry::cancel`]
    /// can find it later. Overwrites any prior token registered under the
    /// same id (which would only happen if the caller reuses request_ids,
    /// which it shouldn't).
    pub fn register(&self, request_id: String, cancel: CancellationToken) {
        if let Ok(mut g) = self.inner.lock() {
            g.insert(request_id, cancel);
        }
    }

    /// Mark a stream complete: remove it from the registry without firing
    /// cancel. Called from the stream task on its own terminal frame.
    pub fn finish(&self, request_id: &str) {
        if let Ok(mut g) = self.inner.lock() {
            g.remove(request_id);
        }
    }

    /// Whether no background stream still owns session-scoped chat/usage
    /// output. Session rotation uses this while holding the lifecycle mutex so
    /// an old request cannot finish into a newly reset session.
    pub fn is_empty(&self) -> bool {
        self.inner
            .lock()
            .map(|registry| registry.is_empty())
            .unwrap_or(false)
    }

    /// Cancel the stream associated with `request_id`.
    ///
    /// Returns `true` when a token was present and cancellation was requested,
    /// `false` when no such stream was registered. This is a best-effort signal:
    /// the stream task may concurrently finish after the token is removed but
    /// before `cancel()` runs, so callers must not assume `true` guarantees the
    /// next terminal frame will be `Cancelled` rather than `Done`/`Error`.
    /// Idempotent.
    pub fn cancel(&self, request_id: &str) -> bool {
        let token = {
            match self.inner.lock() {
                Ok(mut g) => g.remove(request_id),
                Err(_) => None,
            }
        };
        if let Some(t) = token {
            t.cancel();
            true
        } else {
            false
        }
    }

    /// Cancel + drop every currently-registered stream, returning how many
    /// live streams were cancelled.
    ///
    /// Used to enforce "at most one active chat stream per session": the
    /// frontend tracks only a single `streamingChatRequestId`, so a second
    /// `start_streaming_chat` while the first still drains would leave the
    /// first consumer task running (burning tokens) and unreachable by
    /// `cancel_streaming_chat`. Cancelling priors before registering the new
    /// stream guarantees the registry never holds an orphaned entry the UI
    /// can no longer reach. Idempotent on an empty registry (returns 0).
    pub fn cancel_all(&self) -> usize {
        let tokens: Vec<CancellationToken> = match self.inner.lock() {
            Ok(mut g) => g.drain().map(|(_, token)| token).collect(),
            Err(_) => Vec::new(),
        };
        let count = tokens.len();
        for t in tokens {
            t.cancel();
        }
        count
    }
}

// `Serialize` impl used for the IPC channel payload — defined here so it
// lives next to the producer.

/// Discriminated channel event for the streaming-chat hot path
/// (`audio-graph-1534`). Replaces the per-token `chat-token-delta` /
/// terminal `chat-token-done` `AppHandle::emit` pair with a single ordered,
/// per-invocation `tauri::ipc::Channel<ChatStreamEvent>` — Tauri v2's
/// recommended primitive for high-throughput Rust→frontend streaming (token
/// deltas fire 20-100+/sec, well past what the event system is designed for).
///
/// The `#[serde(tag = "event", content = "data")]` shape gives the frontend a
/// discriminated union (`{ event: "delta", data: {...} }` /
/// `{ event: "done", data: {...} }`) so a single `channel.onmessage` handler
/// routes both frame kinds. Variant `data` field names are kept identical to
/// the legacy `chat-token-delta` / `chat-token-done` event payloads
/// (snake_case, same `serde` skips) so the frontend delta/done store contract
/// is unchanged — only the transport moves from event to channel.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "event", content = "data")]
pub enum ChatStreamEvent {
    /// One generated token-delta chunk (the per-token hot frame). Mirrors the
    /// legacy `chat-token-delta` payload.
    #[serde(rename = "delta")]
    Delta {
        request_id: String,
        delta: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        finish_reason: Option<String>,
    },
    /// Terminal frame of a completed or cancelled stream, carrying the
    /// authoritative `full_text` + optional `usage`. `finish_reason` is the
    /// closed [`FinishReason`] token of a completed turn, or `"cancelled"`. A
    /// failed stream ends on [`crate::events::ChatStreamFrame::Failed`]
    /// instead. Mirrors the legacy `chat-token-done` payload.
    #[serde(rename = "done")]
    Done {
        request_id: String,
        full_text: String,
        finish_reason: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        usage: Option<StreamUsage>,
    },
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::openrouter::{DEFAULT_APP_TITLE, DEFAULT_HTTP_REFERER};
    use crate::llm::openrouter::{OpenRouterDataCollectionPolicy, OpenRouterRoutingPolicy};
    use crate::settings::LlmProvider;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Start `request` with a fresh cancel token, returned for the test to
    /// cancel with.
    fn stream_chat_for_test(
        request: StreamChatRequest,
    ) -> (mpsc::Receiver<TokenDelta>, CancellationToken) {
        let cancel = CancellationToken::new();
        (stream_chat_with_request(request, cancel.clone()), cancel)
    }

    /// A token cancelled before the stream starts sends nothing: the request
    /// never reaches the provider, and the one frame is `Cancelled`.
    #[tokio::test]
    async fn a_stream_cancelled_before_it_starts_sends_no_request() {
        let (url, mut request_body) = spawn_capturing_sse_mock("data: [DONE]\n\n").await;
        let cancel = CancellationToken::new();
        cancel.cancel();
        let mut rx = stream_chat_with_request(
            allowed_stream_request(
                api_provider(url),
                vec![],
                String::new(),
                StreamParams::default(),
            ),
            cancel,
        );
        assert!(matches!(
            rx.recv().await,
            Some(TokenDelta::Cancelled { full_text }) if full_text.is_empty()
        ));
        // The producer has ended, and it never connected.
        assert!(rx.recv().await.is_none());
        assert!(
            request_body.try_recv().is_err(),
            "the provider received no request"
        );
    }

    /// Tiny SSE mock server. Reads (and discards) the request, then writes
    /// an HTTP/1.1 200 response with `Transfer-Encoding: chunked` and the
    /// supplied SSE body. Single-shot — closes after responding.
    async fn spawn_sse_mock(body: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let mut total = String::new();
                loop {
                    let n = match stream.read(&mut buf).await {
                        Ok(0) => break,
                        Ok(n) => n,
                        Err(_) => break,
                    };
                    total.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if total.contains("\r\n\r\n") {
                        break;
                    }
                }
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes()).await;
                let _ = stream.write_all(body.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        format!("http://{}", addr)
    }

    async fn spawn_http_error_mock(
        status: u16,
        status_text: &'static str,
        body: String,
    ) -> (String, tokio::sync::oneshot::Sender<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (keep_open, closed) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let mut total = String::new();
                loop {
                    let n = match stream.read(&mut buf).await {
                        Ok(0) => break,
                        Ok(n) => n,
                        Err(_) => break,
                    };
                    total.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if total.contains("\r\n\r\n") {
                        break;
                    }
                }
                let response = format!(
                    "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nX-Request-Id: stream_req_123\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    status,
                    status_text,
                    body.len() + 1,
                    body,
                );
                let _ = stream.write_all(response.as_bytes()).await;
                // Keep the body incomplete until the test has seen the
                // terminal frame. Reading the body would block that frame.
                let _ = closed.await;
            }
        });
        (format!("http://{}", addr), keep_open)
    }

    /// Mock that streams the payload byte-by-byte with delays so the cancel
    /// token has a window to fire mid-stream.
    async fn spawn_slow_sse_mock(body: &'static str) -> (String, Arc<tokio::sync::Notify>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let started = Arc::new(tokio::sync::Notify::new());
        let started_for_task = started.clone();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                // Drain headers
                let mut buf = vec![0u8; 4096];
                let mut total = String::new();
                loop {
                    let n = match stream.read(&mut buf).await {
                        Ok(0) => break,
                        Ok(n) => n,
                        Err(_) => break,
                    };
                    total.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if total.contains("\r\n\r\n") {
                        break;
                    }
                }
                let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                let _ = stream.write_all(header.as_bytes()).await;
                started_for_task.notify_waiters();
                // Send each byte as its own chunked frame, with a small delay,
                // so the consumer has time to invoke cancel between bytes.
                for byte in body.bytes() {
                    let chunk = format!("1\r\n{}\r\n", byte as char);
                    if stream.write_all(chunk.as_bytes()).await.is_err() {
                        return;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                let _ = stream.write_all(b"0\r\n\r\n").await;
                let _ = stream.shutdown().await;
            }
        });
        (format!("http://{}", addr), started)
    }

    async fn spawn_connection_probe() -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let connections = Arc::new(AtomicUsize::new(0));
        let connections_for_task = connections.clone();
        let handle = tokio::spawn(async move {
            if let Ok(Ok((_stream, _))) =
                tokio::time::timeout(std::time::Duration::from_millis(300), listener.accept()).await
            {
                connections_for_task.fetch_add(1, Ordering::SeqCst);
            }
        });
        (format!("http://{}", addr), connections, handle)
    }

    fn api_provider(endpoint: String) -> LlmProvider {
        LlmProvider::Api {
            endpoint,
            api_key: "sk-test".to_string(),
            model: "test-model".to_string(),
        }
    }

    fn allowed_stream_request(
        provider: LlmProvider,
        history: Vec<ChatMessage>,
        graph_context: String,
        params: StreamParams,
    ) -> StreamChatRequest {
        StreamChatRequest::new(provider, None, history, graph_context, params)
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow())
    }

    #[tokio::test]
    async fn stream_chat_emits_deltas_and_done() {
        let body = "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n\
                    data: {\"choices\":[{\"delta\":{\"content\":\"lo \"}}]}\n\n\
                    data: {\"choices\":[{\"delta\":{\"content\":\"world\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2,\"total_tokens\":5}}\n\n\
                    data: [DONE]\n\n";
        let base = spawn_sse_mock(body).await;
        let provider = api_provider(base);

        let (mut rx, _cancel) = stream_chat_for_test(allowed_stream_request(
            provider,
            vec![],
            "graph context".to_string(),
            StreamParams::default(),
        ));

        let mut deltas: Vec<String> = Vec::new();
        let mut done_full: Option<String> = None;
        let mut done_usage: Option<StreamUsage> = None;
        while let Some(frame) = rx.recv().await {
            match frame {
                TokenDelta::Delta { content, .. } => deltas.push(content),
                TokenDelta::Done {
                    full_text,
                    usage,
                    finish_reason,
                } => {
                    done_full = Some(full_text);
                    done_usage = usage;
                    assert_eq!(
                        finish_reason, "stop",
                        "expected provider's finish_reason 'stop' to propagate"
                    );
                    break;
                }
                TokenDelta::Error { diagnostic, .. } => {
                    panic!("unexpected error: {diagnostic}");
                }
                TokenDelta::Cancelled { .. } => panic!("unexpected cancel"),
            }
        }

        assert_eq!(deltas, vec!["Hel", "lo ", "world"]);
        assert_eq!(done_full.as_deref(), Some("Hello world"));
        let u = done_usage.expect("usage on terminal chunk");
        assert_eq!(u.total_tokens, Some(5));
    }

    #[tokio::test]
    async fn stream_chat_rejects_non_2xx_without_waiting_for_error_body() {
        let api_key = "sk-stream-chat-secret";
        let prompt_echo = "patient transcript and private graph context";
        let body = format!(
            r#"{{"error":"bad auth {api_key}; {prompt_echo}","authorization":"Bearer bearer-stream-secret-12345","aws":"AKIA1234567890ABCDEF"}}"#
        );
        let (base, _keep_open) = spawn_http_error_mock(401, "Unauthorized", body).await;
        let provider = LlmProvider::Api {
            endpoint: base,
            api_key: api_key.to_string(),
            model: "test-model".to_string(),
        };

        let (mut rx, _cancel) = stream_chat_for_test(allowed_stream_request(
            provider,
            vec![],
            "graph context".to_string(),
            StreamParams::default(),
        ));

        match tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("non-2xx must not wait for the body")
            .expect("terminal frame")
        {
            // The request carried a key, so the 401 is about that credential.
            TokenDelta::Error { diagnostic, .. } => {
                assert_eq!(diagnostic.to_string(), "runtime/credential_rejected")
            }
            other => panic!("expected HTTP error terminal frame, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn malformed_chunk_and_provider_error_do_not_leak_content() {
        use crate::llm::http_diag::canary::assert_absent;
        use crate::test_log_capture::{ThreadLogCapture, render};

        let key = "sse-credential-canary";
        let prompt = format!("sse-prompt-canary{}", "x".repeat(2048));
        let malformed = format!(
            "{{\"choices\":\"sse-malformed-chunk-canary{}\"}}",
            "y".repeat(3000)
        );
        let provider_message = format!("sse-provider-body-canary {key} {prompt}");
        // A named error event with no code, then an error envelope on a plain
        // data frame whose code classifies it. Neither message goes anywhere.
        for (fault, expected) in [
            (
                format!("event: error\ndata: {{\"error\":\"{provider_message}\"}}\n\n"),
                "runtime/internal",
            ),
            (
                format!(
                    "data: {{\"error\":{{\"code\":\"rate_limit_exceeded\",\
                     \"message\":\"{provider_message}\"}}}}\n\n"
                ),
                "runtime/rate_limited",
            ),
        ] {
            let body = format!("data: {malformed}\n\n{fault}");
            // Exact sizes of the prompt, the malformed chunk, and the whole body.
            let lengths = [prompt.len(), malformed.len(), body.len()].map(|len| len.to_string());
            let base = spawn_sse_mock_owned(body).await;
            let capture = ThreadLogCapture::start();
            let (mut rx, _) = stream_chat_for_test(allowed_stream_request(
                LlmProvider::Api {
                    endpoint: format!("{base}/sse-path-canary?private=sse-query-canary"),
                    api_key: key.to_owned(),
                    model: "test-model".to_owned(),
                },
                vec![ChatMessage {
                    role: "user".to_owned(),
                    content: prompt.clone(),
                }],
                String::new(),
                StreamParams::default(),
            ));
            let terminal = rx.recv().await.expect("terminal frame");
            assert!(rx.recv().await.is_none());
            let logs = render(&capture.finish());
            assert!(
                matches!(&terminal, TokenDelta::Error { diagnostic, full_text }
                    if diagnostic.to_string() == expected && full_text.is_empty()),
                "{terminal:?}"
            );
            // The malformed chunk was logged, by diagnostic token only.
            assert!(
                logs.contains("Ignoring malformed SSE chunk: runtime/invalid_response"),
                "{logs}"
            );
            let observed = format!("{terminal:?}\n{logs}");
            assert_absent(
                &observed,
                &[
                    key,
                    "sse-prompt-canary",
                    "sse-malformed-chunk-canary",
                    "sse-provider-body-canary",
                    "sse-request-canary",
                    "sse-path-canary",
                    "sse-query-canary",
                ],
            );
            assert_absent(&observed, &lengths.each_ref().map(String::as_str));
        }
    }

    #[tokio::test]
    async fn provider_finish_reason_never_reaches_a_frame_or_a_log() {
        use crate::llm::http_diag::canary::assert_absent;
        use crate::test_log_capture::{ThreadLogCapture, render};

        // A chunk that does not parse, so the stream is known to log. Then a
        // hostile value shaped like the consumer's own failure marker, a
        // recognized value, and the hostile value again on the trailer.
        let base = spawn_sse_mock(concat!(
            "data: {\"choices\":\"unparsed\"}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"kept \"},\"finish_reason\":\"error: finish-reason-canary\"}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"reply\"},\"finish_reason\":\"length\"}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"error: finish-reason-canary\"}]}\n\n",
            "data: [DONE]\n\n",
        ))
        .await;
        let capture = ThreadLogCapture::start();
        let (mut rx, _) = stream_chat_for_test(allowed_stream_request(
            LlmProvider::Api {
                endpoint: base,
                api_key: String::new(),
                model: "test-model".to_owned(),
            },
            vec![],
            String::new(),
            StreamParams::default(),
        ));
        let mut frames = Vec::new();
        while let Some(frame) = rx.recv().await {
            frames.push(frame);
        }
        let logs = render(&capture.finish());

        assert!(
            matches!(&frames[..], [
                TokenDelta::Delta { content: first, finish_reason: Some(first_reason) },
                TokenDelta::Delta { content: second, finish_reason: Some(second_reason) },
                TokenDelta::Done { full_text, finish_reason, .. },
            ] if first == "kept " && first_reason == "unknown"
                && second == "reply" && second_reason == "length"
                && full_text == "kept reply" && finish_reason == "unknown"),
            "{frames:?}"
        );
        assert!(
            logs.contains("Ignoring malformed SSE chunk: runtime/invalid_response"),
            "{logs}"
        );
        assert_absent(&format!("{frames:?}"), &["finish-reason-canary", "error:"]);
        assert_absent(&logs, &["finish-reason-canary"]);
    }

    /// Each body arrives whole and the connection then closes cleanly, so
    /// this is the end of the stream and not a transport error.
    async fn frames_of(body: &'static str) -> Vec<TokenDelta> {
        let base = spawn_sse_mock(body).await;
        let (mut rx, _) = stream_chat_for_test(allowed_stream_request(
            api_provider(base),
            vec![],
            String::new(),
            StreamParams::default(),
        ));
        let mut frames = Vec::new();
        while let Some(frame) = rx.recv().await {
            frames.push(frame);
        }
        frames
    }

    #[tokio::test]
    async fn a_stream_that_ends_with_no_terminal_marker_is_a_failure() {
        let frames =
            frames_of("data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n").await;
        assert!(
            matches!(&frames[..], [
                TokenDelta::Delta { content, .. },
                TokenDelta::Error { diagnostic, full_text },
            ] if content == "partial"
                && diagnostic.to_string() == "runtime/invalid_response"
                && full_text == "partial"),
            "{frames:?}"
        );
    }

    #[tokio::test]
    async fn a_finish_reason_then_end_of_body_is_a_complete_answer() {
        // Some servers send the final chunk and close without `[DONE]`.
        let frames = frames_of(
            "data: {\"choices\":[{\"delta\":{\"content\":\"whole\"},\"finish_reason\":\"stop\"}]}\n\n",
        )
        .await;
        assert!(
            matches!(&frames[..], [
                TokenDelta::Delta { content, .. },
                TokenDelta::Done { full_text, finish_reason, .. },
            ] if content == "whole" && full_text == "whole" && finish_reason == "stop"),
            "{frames:?}"
        );
    }

    #[tokio::test]
    async fn a_final_event_without_its_blank_line_is_still_read() {
        // The last event carries the only terminal marker, and the server
        // closes without ending it.
        let frames = frames_of(concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"whole \"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"answer\"},\"finish_reason\":\"stop\"}]}",
        ))
        .await;
        assert!(
            matches!(&frames[..], [
                TokenDelta::Delta { content: first, .. },
                TokenDelta::Delta { content: second, .. },
                TokenDelta::Done { full_text, finish_reason, .. },
            ] if first == "whole " && second == "answer"
                && full_text == "whole answer" && finish_reason == "stop"),
            "{frames:?}"
        );
    }

    #[tokio::test]
    async fn a_final_fragment_that_does_not_parse_is_still_a_cut_off_stream() {
        let frames = frames_of(concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"lost",
        ))
        .await;
        assert!(
            matches!(&frames[..], [
                TokenDelta::Delta { content, .. },
                TokenDelta::Error { diagnostic, full_text },
            ] if content == "partial"
                && diagnostic.to_string() == "runtime/invalid_response"
                && full_text == "partial"),
            "{frames:?}"
        );
    }

    #[tokio::test]
    async fn a_blank_finish_reason_is_not_a_terminal_marker() {
        let frames = frames_of(
            "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"},\"finish_reason\":\"   \"}]}\n\n",
        )
        .await;
        assert!(
            matches!(&frames[..], [
                TokenDelta::Delta { content, finish_reason: None },
                TokenDelta::Error { diagnostic, full_text },
            ] if content == "partial"
                && diagnostic.to_string() == "runtime/invalid_response"
                && full_text == "partial"),
            "{frames:?}"
        );
    }

    #[tokio::test]
    async fn a_provider_reported_error_finish_is_a_failed_stream() {
        let base = spawn_sse_mock(concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"error\"}]}\n\n",
            "data: [DONE]\n\n",
        ))
        .await;
        let (mut rx, _) = stream_chat_for_test(allowed_stream_request(
            api_provider(base),
            vec![],
            String::new(),
            StreamParams::default(),
        ));
        let mut frames = Vec::new();
        while let Some(frame) = rx.recv().await {
            frames.push(frame);
        }

        // A `Done` would persist the answer as complete.
        assert!(
            matches!(&frames[..], [
                TokenDelta::Delta { content, .. },
                TokenDelta::Error { diagnostic, full_text },
            ] if content == "partial"
                && diagnostic.to_string() == "runtime/internal"
                && full_text == "partial"),
            "{frames:?}"
        );
    }

    #[tokio::test]
    async fn an_error_finish_is_not_undone_by_a_later_finish_reason() {
        // With `[DONE]`, and with the server closing after the last chunk.
        for body in [
            concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"error\"}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            ),
            concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"error\"}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            ),
        ] {
            let frames = frames_of(body).await;
            assert!(
                matches!(&frames[..], [
                    TokenDelta::Delta { content, .. },
                    TokenDelta::Error { diagnostic, full_text },
                ] if content == "partial"
                    && diagnostic.to_string() == "runtime/internal"
                    && full_text == "partial"),
                "{frames:?}"
            );
        }
    }

    #[tokio::test]
    async fn an_in_band_401_is_about_the_key_only_when_one_was_sent() {
        for (api_key, expected) in [
            ("sk-stream", "runtime/credential_rejected"),
            ("   ", "runtime/request_rejected"),
        ] {
            let base = spawn_sse_mock("data: {\"error\":{\"code\":401}}\n\n").await;
            let (mut rx, _) = stream_chat_for_test(allowed_stream_request(
                LlmProvider::Api {
                    endpoint: base,
                    api_key: api_key.to_owned(),
                    model: "test-model".to_owned(),
                },
                vec![],
                String::new(),
                StreamParams::default(),
            ));
            let terminal = rx.recv().await.expect("terminal frame");
            assert!(
                matches!(&terminal, TokenDelta::Error { diagnostic, .. }
                    if diagnostic.to_string() == expected),
                "key {api_key:?}: {terminal:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_cross_origin_redirect_is_not_followed_with_the_prompt() {
        let (elsewhere, connections, probe) = spawn_connection_probe().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("addr"));
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let mut total = String::new();
                while !total.contains("\r\n\r\n") {
                    match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => total.push_str(&String::from_utf8_lossy(&buf[..n])),
                    }
                }
                let response = format!(
                    "HTTP/1.1 307 Temporary Redirect\r\nLocation: {elsewhere}/chat/completions\r\n\
                     Content-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });

        let (mut rx, _) = stream_chat_for_test(allowed_stream_request(
            api_provider(base),
            vec![ChatMessage {
                role: "user".to_owned(),
                content: "sensitive question".to_owned(),
            }],
            String::new(),
            StreamParams::default(),
        ));
        let terminal = rx.recv().await.expect("terminal frame");
        assert!(
            matches!(&terminal, TokenDelta::Error { diagnostic, .. }
                if diagnostic.to_string() == "runtime/request_rejected"),
            "{terminal:?}"
        );
        probe.await.expect("connection probe task should finish");
        assert_eq!(connections.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn blocked_content_egress_prevents_cloud_stream_request_send() {
        for provider_name in ["llm.api", "llm.openrouter"] {
            let (base, connections, probe) = spawn_connection_probe().await;
            let provider = match provider_name {
                "llm.api" => LlmProvider::Api {
                    endpoint: base,
                    api_key: "sk-test".to_string(),
                    model: "test-model".to_string(),
                },
                "llm.openrouter" => LlmProvider::OpenRouter {
                    api_key: "sk-or-test".to_string(),
                    model: "openrouter/test-model".to_string(),
                    base_url: base,
                    provider_order: None,
                    include_usage_in_stream: true,
                },
                _ => unreachable!("test provider list is exhaustive"),
            };
            let request = StreamChatRequest::new(
                provider,
                None,
                vec![ChatMessage {
                    role: "user".to_string(),
                    content: "sensitive question".to_string(),
                }],
                "sensitive graph context".to_string(),
                StreamParams::default(),
            )
            .with_content_egress_policy(
                crate::asr::ProviderContentEgressPolicy::block("local_only"),
            );

            let (mut rx, _cancel) = stream_chat_for_test(request);
            match tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
                .await
                .expect("blocked policy terminal frame should arrive")
                .expect("terminal frame")
            {
                TokenDelta::Error {
                    diagnostic,
                    full_text,
                } => {
                    assert!(full_text.is_empty());
                    assert_eq!(diagnostic.to_string(), "runtime/policy_blocked");
                }
                other => panic!("expected blocked policy Error frame, got {other:?}"),
            }

            assert!(
                tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
                    .await
                    .expect("stream should close")
                    .is_none(),
                "blocked stream must end after exactly one terminal frame"
            );
            probe.await.expect("connection probe task should finish");
            assert_eq!(
                connections.load(Ordering::SeqCst),
                0,
                "blocked policy must not open a connection for {provider_name}"
            );
        }
    }

    #[test]
    fn default_content_egress_prevents_cloud_stream_request_build() {
        for provider_name in ["llm.api", "llm.openrouter"] {
            let provider = match provider_name {
                "llm.api" => LlmProvider::Api {
                    endpoint: "http://127.0.0.1:1/v1".to_string(),
                    api_key: "sk-test".to_string(),
                    model: "test-model".to_string(),
                },
                "llm.openrouter" => LlmProvider::OpenRouter {
                    api_key: "sk-or-test".to_string(),
                    model: "openrouter/test-model".to_string(),
                    base_url: "http://127.0.0.1:1/v1".to_string(),
                    provider_order: None,
                    include_usage_in_stream: true,
                },
                _ => unreachable!("test provider list is exhaustive"),
            };
            let request = StreamChatRequest::new(
                provider,
                None,
                vec![ChatMessage {
                    role: "user".to_string(),
                    content: "sensitive question".to_string(),
                }],
                "sensitive graph context".to_string(),
                StreamParams::default(),
            );

            let err = match build_request_for_provider(&request) {
                Err(err) => err,
                Ok(_) => panic!("default policy must reject before building a cloud request"),
            };
            assert_eq!(err, diagnostic(Code::PolicyBlocked, INFERENCE));
        }
    }

    #[tokio::test]
    async fn cancel_aborts_in_flight_stream() {
        // 100 byte-sized chunks so the producer takes ~2s — plenty of time
        // for our cancel to land mid-stream. The body itself is a single
        // SSE frame; the consumer should never observe a Done.
        let body =
            "data: {\"choices\":[{\"delta\":{\"content\":\"abcdefghijklmnopqrstuvwxyz\"}}]}\n\n";
        let (base, started) = spawn_slow_sse_mock(body).await;
        let provider = api_provider(base);

        let (mut rx, cancel) = stream_chat_for_test(allowed_stream_request(
            provider,
            vec![],
            "ctx".to_string(),
            StreamParams::default(),
        ));

        // Wait until the server has started writing, then cancel.
        started.notified().await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        cancel.cancel();

        // Drain until terminal. We expect a Cancelled, possibly preceded by
        // partial Deltas.
        let mut saw_cancelled = false;
        let mut saw_done = false;
        while let Some(frame) = rx.recv().await {
            match frame {
                TokenDelta::Delta { .. } => continue,
                TokenDelta::Cancelled { .. } => {
                    saw_cancelled = true;
                    break;
                }
                TokenDelta::Done { .. } => {
                    saw_done = true;
                    break;
                }
                TokenDelta::Error { .. } => {
                    // network error from dropping the connection counts as a
                    // valid cancel outcome from the consumer's perspective —
                    // partials may have been received but no Done.
                    saw_cancelled = true;
                    break;
                }
            }
        }
        assert!(
            saw_cancelled,
            "expected a Cancelled (or Error) terminator after cancel, got Done={}",
            saw_done
        );
    }

    #[tokio::test]
    async fn local_llama_stream_chat_requires_explicit_backend_handle() {
        let (mut rx, _cancel) = stream_chat_for_test(StreamChatRequest::new(
            LlmProvider::LocalLlama,
            None,
            vec![],
            String::new(),
            StreamParams::default(),
        ));
        let frame = rx.recv().await.expect("at least one terminal frame");
        match frame {
            TokenDelta::Error { diagnostic, .. } => {
                assert_eq!(diagnostic.to_string(), "runtime/internal")
            }
            other => panic!("expected Error for LocalLlama, got {other:?}"),
        }
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
                .await
                .expect("stream should close")
                .is_none(),
            "missing-handle stream must end after exactly one terminal frame"
        );
    }

    #[tokio::test]
    async fn local_llama_stream_chat_reports_unloaded_engine_from_handle() {
        let request = StreamChatRequest::new(
            LlmProvider::LocalLlama,
            None,
            vec![],
            String::new(),
            StreamParams::default(),
        )
        .with_backend_handles(StreamBackendHandles {
            local_llama: Some(Arc::default()),
            ..StreamBackendHandles::empty()
        });

        let (mut rx, _cancel) = stream_chat_for_test(request);
        let frame = rx.recv().await.expect("at least one terminal frame");
        match frame {
            TokenDelta::Error { diagnostic, .. } => {
                assert_eq!(diagnostic.to_string(), "runtime/provider_unavailable");
            }
            other => panic!("expected Error for unloaded LocalLlama, got {other:?}"),
        }
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
                .await
                .expect("stream should close")
                .is_none(),
            "unloaded-engine stream must end after exactly one terminal frame"
        );
    }

    #[cfg(feature = "llm-llama")]
    fn local_llama_request(handle: Arc<Mutex<crate::llm::engine::LlmSlot>>) -> StreamChatRequest {
        StreamChatRequest::new(
            LlmProvider::LocalLlama,
            None,
            vec![ChatMessage {
                role: "user".to_string(),
                content: "hello".to_string(),
            }],
            "graph context".to_string(),
            StreamParams::default(),
        )
        .with_backend_handles(StreamBackendHandles {
            local_llama: Some(handle),
            ..StreamBackendHandles::empty()
        })
    }

    #[cfg(feature = "llm-llama")]
    #[tokio::test]
    async fn local_llama_stream_chat_emits_multiple_deltas_and_done_from_engine_loop() {
        let engine = crate::llm::engine::LlmEngine::test_with_stream_pieces(
            vec!["local".to_string(), " answer".to_string(), ".".to_string()],
            std::time::Duration::ZERO,
            14,
        );
        let request = local_llama_request(Arc::new(Mutex::new(engine.into())));

        let (mut rx, _cancel) = stream_chat_for_test(request);
        let mut deltas = Vec::new();
        let mut done = None;
        while let Some(frame) = rx.recv().await {
            match frame {
                TokenDelta::Delta {
                    content,
                    finish_reason,
                } => {
                    assert_eq!(finish_reason, None);
                    deltas.push(content);
                }
                TokenDelta::Done {
                    full_text,
                    usage,
                    finish_reason,
                } => {
                    done = Some((full_text, usage, finish_reason));
                    break;
                }
                TokenDelta::Error { diagnostic, .. } => {
                    panic!("unexpected local error: {diagnostic}")
                }
                TokenDelta::Cancelled { .. } => panic!("unexpected local cancel"),
            }
        }

        assert_eq!(deltas, vec!["local", " answer", "."]);
        let (full_text, usage, finish_reason) = done.expect("local stream done frame");
        assert_eq!(full_text, "local answer.");
        assert_eq!(finish_reason, "stop");
        let usage = usage.expect("local usage on done");
        assert_eq!(usage.prompt_tokens, Some(14));
        assert_eq!(usage.completion_tokens, Some(3));
        assert_eq!(usage.total_tokens, Some(17));
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
                .await
                .expect("stream should close")
                .is_none(),
            "local stream must end after exactly one terminal frame"
        );
    }

    #[cfg(feature = "llm-llama")]
    #[tokio::test]
    async fn local_llama_stream_chat_cancel_before_first_token_returns_cancelled() {
        let engine = crate::llm::engine::LlmEngine::test_with_stream_pieces(
            vec!["late".to_string()],
            std::time::Duration::from_millis(50),
            4,
        );
        let request = local_llama_request(Arc::new(Mutex::new(engine.into())));

        let (mut rx, cancel) = stream_chat_for_test(request);
        cancel.cancel();

        match tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("cancel frame should arrive")
            .expect("cancel frame")
        {
            TokenDelta::Cancelled { full_text } => assert!(full_text.is_empty()),
            other => panic!("expected cancel-before-token terminal frame, got {other:?}"),
        }
    }

    #[cfg(feature = "llm-llama")]
    #[tokio::test]
    async fn local_llama_stream_chat_cancel_between_tokens_frees_engine_for_next_request() {
        let engine = crate::llm::engine::LlmEngine::test_with_stream_pieces(
            vec!["one".to_string(), " two".to_string(), " three".to_string()],
            std::time::Duration::from_millis(100),
            8,
        );
        let handle = Arc::new(Mutex::new(engine.into()));

        let (mut first_rx, first_cancel) =
            stream_chat_for_test(local_llama_request(handle.clone()));
        match tokio::time::timeout(std::time::Duration::from_secs(2), first_rx.recv())
            .await
            .expect("first delta should arrive")
            .expect("first delta")
        {
            TokenDelta::Delta { content, .. } => assert_eq!(content, "one"),
            other => panic!("expected first delta before cancellation, got {other:?}"),
        }
        first_cancel.cancel();

        let mut cancelled = None;
        while let Some(frame) =
            tokio::time::timeout(std::time::Duration::from_secs(2), first_rx.recv())
                .await
                .expect("cancelled terminal should arrive")
        {
            match frame {
                TokenDelta::Delta { .. } => continue,
                TokenDelta::Cancelled { full_text } => {
                    cancelled = Some(full_text);
                    break;
                }
                TokenDelta::Done { .. } => panic!("cancelled stream must not finish as done"),
                TokenDelta::Error { diagnostic, .. } => {
                    panic!("cancelled stream must not error: {diagnostic}")
                }
            }
        }
        assert_eq!(cancelled.as_deref(), Some("one"));

        let (mut second_rx, _second_cancel) = stream_chat_for_test(local_llama_request(handle));
        let mut second_deltas = Vec::new();
        while let Some(frame) =
            tokio::time::timeout(std::time::Duration::from_secs(2), second_rx.recv())
                .await
                .expect("second stream should not block behind cancelled request")
        {
            match frame {
                TokenDelta::Delta { content, .. } => second_deltas.push(content),
                TokenDelta::Done {
                    full_text, usage, ..
                } => {
                    assert_eq!(full_text, "one two three");
                    assert_eq!(usage.and_then(|u| u.total_tokens), Some(11));
                    break;
                }
                TokenDelta::Cancelled { .. } => panic!("second stream should complete"),
                TokenDelta::Error { diagnostic, .. } => {
                    panic!("second stream should not error: {diagnostic}")
                }
            }
        }
        assert_eq!(second_deltas, vec!["one", " two", " three"]);
    }

    #[cfg(feature = "llm-llama")]
    #[tokio::test]
    async fn local_llama_stream_chat_maps_engine_error_to_terminal_error() {
        let engine = crate::llm::engine::LlmEngine::test_with_stream_error(engine_failure(
            Code::InvalidResponse,
        ));
        let request = local_llama_request(Arc::new(Mutex::new(engine.into())));

        let (mut rx, _cancel) = stream_chat_for_test(request);
        match rx.recv().await.expect("error frame") {
            TokenDelta::Error {
                diagnostic,
                full_text,
            } => {
                assert_eq!(diagnostic.to_string(), "runtime/invalid_response");
                assert!(full_text.is_empty());
            }
            other => panic!("expected local Error frame, got {other:?}"),
        }
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
                .await
                .expect("stream should close")
                .is_none(),
            "local error stream must end after exactly one terminal frame"
        );
    }

    // ------------------------------------------------------------------
    // MistralRs streaming dispatch + drain
    //
    // The mistral.rs engine is model-backed and cannot generate without a loaded
    // GGUF, so these tests exercise the model-free seams: the dispatch guards
    // (missing handle / cancel-before-start) and the shared drain loop
    // (`drain_engine_stream_events`) fed synthetic `LlmStreamEvent`s. They run on
    // every build: the backend is retired (#695) and its engine slot can only be
    // missing or unloaded, and a synthetic event feed touches no engine internals.
    // ------------------------------------------------------------------

    fn mistralrs_request(handles: StreamBackendHandles) -> StreamChatRequest {
        StreamChatRequest::new(
            LlmProvider::MistralRs {
                model_id: "mistralrs-test-model".to_string(),
            },
            None,
            vec![ChatMessage {
                role: "user".to_string(),
                content: "hello".to_string(),
            }],
            "graph context".to_string(),
            StreamParams::default(),
        )
        .with_backend_handles(handles)
    }

    #[tokio::test]
    async fn mistralrs_stream_requires_explicit_backend_handle() {
        // No `mistralrs_engine` handle on the request -> single terminal Error
        // naming the missing explicit handle.
        let request = mistralrs_request(StreamBackendHandles::empty());
        let (mut rx, _cancel) = stream_chat_for_test(request);
        match rx.recv().await.expect("at least one terminal frame") {
            TokenDelta::Error { diagnostic, .. } => {
                assert_eq!(diagnostic.to_string(), "runtime/internal")
            }
            other => panic!("expected Error for MistralRs, got {other:?}"),
        }
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
                .await
                .expect("stream should close")
                .is_none(),
            "missing-handle stream must end after exactly one terminal frame"
        );
    }

    #[tokio::test]
    async fn mistralrs_stream_reports_unloaded_engine_from_handle() {
        // Handle present but `None` inside the mutex -> single terminal Error
        // naming the unloaded engine.
        let request = mistralrs_request(StreamBackendHandles {
            mistralrs_engine: Some(Arc::new(Mutex::new(None))),
            ..StreamBackendHandles::empty()
        });
        let (mut rx, _cancel) = stream_chat_for_test(request);
        match rx.recv().await.expect("at least one terminal frame") {
            TokenDelta::Error { diagnostic, .. } => {
                assert_eq!(diagnostic.to_string(), "runtime/provider_unavailable")
            }
            other => panic!("expected Error for unloaded MistralRs, got {other:?}"),
        }
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
                .await
                .expect("stream should close")
                .is_none(),
            "unloaded-engine stream must end after exactly one terminal frame"
        );
    }

    #[tokio::test]
    async fn mistralrs_stream_cancel_before_start_returns_cancelled() {
        // A token cancelled before the stream starts short-circuits to a single
        // Cancelled terminal with no partial text (mirrors the local path).
        let request = mistralrs_request(StreamBackendHandles {
            mistralrs_engine: Some(Arc::new(Mutex::new(None))),
            ..StreamBackendHandles::empty()
        });
        let (mut rx, cancel) = stream_chat_for_test(request);
        cancel.cancel();
        match tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("cancel frame should arrive")
            .expect("cancel frame")
        {
            TokenDelta::Cancelled { full_text } => assert!(full_text.is_empty()),
            // The cancel and dispatch race: an unloaded-engine Error is also an
            // acceptable single terminal here. Either way it must be terminal.
            TokenDelta::Error { .. } => {}
            other => panic!("expected cancel/error terminal, got {other:?}"),
        }
    }

    /// Drain helper: a run of `Delta`s followed by one `Done` maps to a run of
    /// `TokenDelta::Delta` then exactly one `TokenDelta::Done` carrying the
    /// engine's finish reason and split usage.
    #[tokio::test]
    async fn drain_engine_stream_events_maps_deltas_then_single_done() {
        let (event_tx, event_rx) = mpsc::channel(8);
        let (tx, mut rx) = mpsc::channel(8);
        let metadata = StreamContextMetadata::from_provider(&LlmProvider::MistralRs {
            model_id: "m".to_string(),
        });

        let drain = tokio::spawn(async move {
            drain_engine_stream_events(event_rx, &tx, metadata).await;
        });

        event_tx
            .send(LlmStreamEvent::Delta {
                content: "mis".to_string(),
            })
            .await
            .unwrap();
        event_tx
            .send(LlmStreamEvent::Delta {
                content: "tral".to_string(),
            })
            .await
            .unwrap();
        event_tx
            .send(LlmStreamEvent::Done {
                full_text: "mistral".to_string(),
                finish_reason: FinishReason::Length,
                prompt_tokens: 9,
                completion_tokens: 2,
                total_tokens: 11,
            })
            .await
            .unwrap();
        drop(event_tx);

        let mut deltas = Vec::new();
        let mut done = None;
        while let Some(frame) = rx.recv().await {
            match frame {
                TokenDelta::Delta { content, .. } => deltas.push(content),
                TokenDelta::Done {
                    full_text,
                    usage,
                    finish_reason,
                } => {
                    assert_eq!(finish_reason, "length");
                    done = Some((full_text, usage));
                    break;
                }
                other => panic!("unexpected frame: {other:?}"),
            }
        }
        drain.await.unwrap();

        assert_eq!(deltas, vec!["mis", "tral"]);
        let (full_text, usage) = done.expect("done frame");
        assert_eq!(full_text, "mistral");
        let usage = usage.expect("usage on done");
        assert_eq!(usage.prompt_tokens, Some(9));
        assert_eq!(usage.completion_tokens, Some(2));
        assert_eq!(usage.total_tokens, Some(11));
        assert!(
            rx.recv().await.is_none(),
            "drain must end after exactly one terminal frame"
        );
    }

    /// Drain helper: a `Cancelled` engine event maps to a single
    /// `TokenDelta::Cancelled` carrying the partial text.
    #[tokio::test]
    async fn drain_engine_stream_events_maps_cancelled() {
        let (event_tx, event_rx) = mpsc::channel(8);
        let (tx, mut rx) = mpsc::channel(8);
        let metadata = StreamContextMetadata::from_provider(&LlmProvider::MistralRs {
            model_id: "m".to_string(),
        });
        let drain = tokio::spawn(async move {
            drain_engine_stream_events(event_rx, &tx, metadata).await;
        });

        event_tx
            .send(LlmStreamEvent::Delta {
                content: "part".to_string(),
            })
            .await
            .unwrap();
        event_tx
            .send(LlmStreamEvent::Cancelled {
                full_text: "part".to_string(),
            })
            .await
            .unwrap();
        drop(event_tx);

        // Skip the leading delta, assert the terminal is Cancelled.
        let mut cancelled = None;
        while let Some(frame) = rx.recv().await {
            match frame {
                TokenDelta::Delta { .. } => continue,
                TokenDelta::Cancelled { full_text } => {
                    cancelled = Some(full_text);
                    break;
                }
                other => panic!("expected Cancelled terminal, got {other:?}"),
            }
        }
        drain.await.unwrap();
        assert_eq!(cancelled.as_deref(), Some("part"));
        assert!(rx.recv().await.is_none(), "exactly one terminal frame");
    }

    /// Drain helper: an `Error` engine event maps to a single `TokenDelta::Error`
    /// carrying the closed diagnostic and partial text.
    #[tokio::test]
    async fn drain_engine_stream_events_maps_error() {
        let (event_tx, event_rx) = mpsc::channel(8);
        let (tx, mut rx) = mpsc::channel(8);
        let metadata = StreamContextMetadata::from_provider(&LlmProvider::MistralRs {
            model_id: "m".to_string(),
        });
        let drain = tokio::spawn(async move {
            drain_engine_stream_events(event_rx, &tx, metadata).await;
        });

        event_tx
            .send(LlmStreamEvent::Error {
                diagnostic: engine_failure(Code::Internal),
                full_text: "so far".to_string(),
            })
            .await
            .unwrap();
        drop(event_tx);

        match rx.recv().await.expect("error frame") {
            TokenDelta::Error {
                diagnostic,
                full_text,
            } => {
                assert_eq!(diagnostic, engine_failure(Code::Internal));
                assert_eq!(full_text, "so far");
            }
            other => panic!("expected Error terminal, got {other:?}"),
        }
        drain.await.unwrap();
        assert!(rx.recv().await.is_none(), "exactly one terminal frame");
    }

    /// Drain helper: a channel that closes with no terminal event surfaces a
    /// single defensive `Error` so the consumer never blocks forever. That
    /// failure, like one the engine reports without text, keeps the fragments
    /// already forwarded: the consumer replaces what it showed with them.
    #[tokio::test]
    async fn drain_engine_stream_events_keeps_forwarded_text_on_a_textless_failure() {
        for (forwarded, engine_reports_failure) in [("", false), ("kept", false), ("kept", true)] {
            let (event_tx, event_rx) = mpsc::channel(8);
            let (tx, mut rx) = mpsc::channel(8);
            let metadata = StreamContextMetadata::from_provider(&LlmProvider::MistralRs {
                model_id: "m".to_string(),
            });
            let drain = tokio::spawn(async move {
                drain_engine_stream_events(event_rx, &tx, metadata).await;
            });

            if !forwarded.is_empty() {
                event_tx
                    .send(LlmStreamEvent::Delta {
                        content: forwarded.to_string(),
                    })
                    .await
                    .unwrap();
            }
            if engine_reports_failure {
                event_tx
                    .send(LlmStreamEvent::Error {
                        diagnostic: engine_failure(Code::Internal),
                        full_text: String::new(),
                    })
                    .await
                    .unwrap();
            }
            drop(event_tx);

            let mut frames = Vec::new();
            while let Some(frame) = rx.recv().await {
                frames.push(frame);
            }
            drain.await.unwrap();
            assert!(
                matches!(frames.last(), Some(TokenDelta::Error { diagnostic, full_text })
                    if *diagnostic == engine_failure(Code::Internal) && full_text == forwarded),
                "forwarded {forwarded:?}, engine reported {engine_reports_failure}: {frames:?}"
            );
            assert_eq!(
                frames.len(),
                usize::from(!forwarded.is_empty()) + 1,
                "exactly one terminal frame"
            );
        }
    }

    #[test]
    fn registry_cancel_finds_and_fires_token() {
        let reg = StreamRegistry::new();
        let token = CancellationToken::new();
        reg.register("req-1".into(), token.clone());

        assert!(reg.cancel("req-1"), "first cancel must report success");
        assert!(token.is_cancelled());
        assert!(
            !reg.cancel("req-1"),
            "second cancel of the same id must be a no-op"
        );
    }

    #[test]
    fn registry_finish_removes_without_cancel() {
        let reg = StreamRegistry::new();
        let token = CancellationToken::new();
        reg.register("req-fin".into(), token.clone());

        reg.finish("req-fin");
        assert!(
            !token.is_cancelled(),
            "finish() must NOT fire cancel — the stream completed normally"
        );
        assert!(
            !reg.cancel("req-fin"),
            "cancel after finish must observe the entry is gone"
        );
    }

    /// AUD-STR1 P1: starting a new stream must cancel every prior live one so
    /// the registry never holds an orphaned entry the frontend can no longer
    /// reach (it tracks only one `streamingChatRequestId`).
    #[test]
    fn registry_cancel_all_fires_every_live_token() {
        let reg = StreamRegistry::new();
        let t1 = CancellationToken::new();
        let t2 = CancellationToken::new();
        reg.register("req-a".into(), t1.clone());
        reg.register("req-b".into(), t2.clone());

        assert_eq!(
            reg.cancel_all(),
            2,
            "must report every live stream cancelled"
        );
        assert!(t1.is_cancelled(), "prior stream a must be cancelled");
        assert!(t2.is_cancelled(), "prior stream b must be cancelled");

        // Registry is now empty: cancel_all is a no-op, and the old ids are
        // gone so a later targeted cancel finds nothing.
        assert_eq!(
            reg.cancel_all(),
            0,
            "cancel_all on empty registry is a no-op"
        );
        assert!(
            !reg.cancel("req-a"),
            "drained id must be unknown afterwards"
        );
    }

    #[test]
    fn stream_chat_request_carries_explicit_backend_handles_and_metadata() {
        let provider = LlmProvider::MistralRs {
            model_id: "mistralrs-test-model".to_string(),
        };
        let handles = StreamBackendHandles {
            mistralrs_engine: Some(Arc::new(Mutex::new(None))),
            ..StreamBackendHandles::empty()
        };

        let request = StreamChatRequest::new(
            provider.clone(),
            None,
            vec![ChatMessage {
                role: "user".to_string(),
                content: "hello".to_string(),
            }],
            "ctx".to_string(),
            StreamParams::default(),
        )
        .with_backend_handles(handles)
        .with_source_metadata(StreamSourceMetadata {
            session_id: Some("session-1".to_string()),
            source_id: Some("source-mic".to_string()),
            request_id: Some("request-1".to_string()),
        })
        .with_context_id("graph-context:session-1");

        assert!(request.backend_handles.mistralrs_engine.is_some());
        assert_eq!(request.metadata.backend.provider, "MistralRs");
        assert_eq!(
            request.metadata.backend.model.as_deref(),
            Some("mistralrs-test-model")
        );
        assert_eq!(
            request.metadata.source.session_id.as_deref(),
            Some("session-1")
        );
        assert_eq!(
            request.metadata.context_id.as_deref(),
            Some("graph-context:session-1")
        );
        // `build_request_for_provider` still returns `None` for MistralRs — but
        // NOT because streaming is deferred: its route's provider streams from
        // the engine's own token loop and speaks no SSE, so the HTTP/SSE request
        // builder is never consulted for it. The `None` here just confirms the
        // local engine path owns this provider rather than the cloud egress path.
        assert!(
            build_request_for_provider(&request)
                .expect("local engine providers do not require cloud egress")
                .is_none(),
            "MistralRs streams from its engine, not the HTTP/SSE builder, so the builder yields None"
        );
    }

    fn aws_bedrock_provider() -> LlmProvider {
        LlmProvider::AwsBedrock {
            region: "us-west-2".to_string(),
            model_id: "anthropic.claude-3-5-sonnet-20241022-v2:0".to_string(),
            credential_source: crate::settings::AwsCredentialSource::DefaultChain,
        }
    }

    /// AwsBedrock is a non-SSE adapter: it must NOT be routed through the SSE
    /// request builder. It stays in the `=> None` arm so the dispatch branches
    /// to the ConverseStream adapter before `build_request_for_provider`.
    #[test]
    fn aws_bedrock_is_not_an_sse_request_provider() {
        let request = StreamChatRequest::new(
            aws_bedrock_provider(),
            None,
            vec![ChatMessage {
                role: "user".to_string(),
                content: "hello".to_string(),
            }],
            "ctx".to_string(),
            StreamParams::default(),
        )
        .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
        assert!(
            build_request_for_provider(&request)
                .expect("AwsBedrock does not build an SSE request")
                .is_none(),
            "AwsBedrock must stay in the SSE builder's None arm — it uses the ConverseStream adapter"
        );
        assert_eq!(request.metadata.backend.provider, "AwsBedrock");
    }

    /// The Bedrock dispatch branch must enforce the content-egress policy before
    /// constructing the SDK client / making any cloud call. With the default
    /// (block) policy the stream must terminate with a single Error frame and
    /// never reach AWS. This mirrors the SSE providers' egress gate test and
    /// requires no live AWS credentials.
    #[tokio::test]
    async fn aws_bedrock_blocked_egress_rejects_before_cloud_call() {
        let request = StreamChatRequest::new(
            aws_bedrock_provider(),
            None,
            vec![ChatMessage {
                role: "user".to_string(),
                content: "sensitive question".to_string(),
            }],
            "sensitive graph context".to_string(),
            StreamParams::default(),
        )
        .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::block("local_only"));

        let (mut rx, _cancel) = stream_chat_for_test(request);
        match tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("blocked Bedrock terminal frame should arrive")
            .expect("terminal frame")
        {
            TokenDelta::Error {
                diagnostic,
                full_text,
            } => {
                assert!(full_text.is_empty());
                assert_eq!(diagnostic.to_string(), "runtime/policy_blocked");
            }
            other => panic!("expected blocked-egress Error frame, got {other:?}"),
        }
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
                .await
                .expect("stream should close")
                .is_none(),
            "blocked Bedrock stream must end after exactly one terminal frame"
        );
    }

    #[test]
    fn terminal_event_maps_to_legacy_token_delta() {
        let metadata = StreamContextMetadata::from_provider(&LlmProvider::Api {
            endpoint: "http://localhost:11434/v1".to_string(),
            api_key: String::new(),
            model: "llama3.2".to_string(),
        });
        let usage = Some(StreamUsage {
            prompt_tokens: Some(3),
            completion_tokens: Some(4),
            total_tokens: Some(7),
        });

        match TokenDelta::from_terminal_event(StreamTerminalEvent::done(
            "answer".to_string(),
            usage.clone(),
            FinishReason::Stop,
            metadata.clone(),
        )) {
            TokenDelta::Done {
                full_text,
                usage: got_usage,
                finish_reason,
            } => {
                assert_eq!(full_text, "answer");
                assert_eq!(got_usage, usage);
                assert_eq!(finish_reason, "stop");
            }
            other => panic!("expected Done terminal mapping, got {other:?}"),
        }

        match TokenDelta::from_terminal_event(StreamTerminalEvent::failure(
            diagnostic(Code::ProviderUnavailable, INFERENCE),
            "partial".to_string(),
            metadata.clone(),
        )) {
            TokenDelta::Error {
                diagnostic,
                full_text,
            } => {
                assert_eq!(diagnostic.to_string(), "runtime/provider_unavailable");
                assert_eq!(full_text, "partial");
            }
            other => panic!("expected Error terminal mapping, got {other:?}"),
        }

        match TokenDelta::from_terminal_event(StreamTerminalEvent::cancelled(
            "partial".to_string(),
            metadata,
        )) {
            TokenDelta::Cancelled { full_text } => assert_eq!(full_text, "partial"),
            other => panic!("expected Cancelled terminal mapping, got {other:?}"),
        }
    }

    /// audio-graph-1534: the `ChatStreamEvent` channel wire shape is the
    /// frontend contract — a discriminated `{ event, data }` union whose
    /// `data` field names match the legacy `chat-token-delta` /
    /// `chat-token-done` event payloads (snake_case). Lock it so a future
    /// rename (e.g. an accidental `rename_all = "camelCase"`) can't silently
    /// break the `channel.onmessage` router in the store.
    #[test]
    fn chat_stream_event_serializes_to_frontend_contract() {
        let delta = ChatStreamEvent::Delta {
            request_id: "req-1".to_string(),
            delta: "Hello".to_string(),
            finish_reason: None,
        };
        assert_eq!(
            serde_json::to_value(&delta).expect("serialize delta"),
            serde_json::json!({
                "event": "delta",
                "data": { "request_id": "req-1", "delta": "Hello" }
            }),
            "delta frame must be {{event:delta, data:{{request_id, delta}}}} \
             with finish_reason omitted when None"
        );

        let delta_finish = ChatStreamEvent::Delta {
            request_id: "req-1".to_string(),
            delta: String::new(),
            finish_reason: Some("stop".to_string()),
        };
        assert_eq!(
            serde_json::to_value(&delta_finish).expect("serialize delta+finish"),
            serde_json::json!({
                "event": "delta",
                "data": { "request_id": "req-1", "delta": "", "finish_reason": "stop" }
            })
        );

        let done = ChatStreamEvent::Done {
            request_id: "req-1".to_string(),
            full_text: "Hello world".to_string(),
            finish_reason: "stop".to_string(),
            usage: Some(StreamUsage {
                prompt_tokens: Some(3),
                completion_tokens: Some(4),
                total_tokens: Some(7),
            }),
        };
        assert_eq!(
            serde_json::to_value(&done).expect("serialize done"),
            serde_json::json!({
                "event": "done",
                "data": {
                    "request_id": "req-1",
                    "full_text": "Hello world",
                    "finish_reason": "stop",
                    "usage": {
                        "prompt_tokens": 3,
                        "completion_tokens": 4,
                        "total_tokens": 7
                    }
                }
            }),
            "done frame must be {{event:done, data:{{request_id, full_text, \
             finish_reason, usage}}}}"
        );

        let done_no_usage = ChatStreamEvent::Done {
            request_id: "req-1".to_string(),
            full_text: "hi".to_string(),
            finish_reason: "cancelled".to_string(),
            usage: None,
        };
        assert_eq!(
            serde_json::to_value(&done_no_usage).expect("serialize done sans usage"),
            serde_json::json!({
                "event": "done",
                "data": {
                    "request_id": "req-1",
                    "full_text": "hi",
                    "finish_reason": "cancelled"
                }
            }),
            "usage must be omitted when None"
        );
    }

    /// AUD-STR1 P2: the user-configured `max_tokens` / `temperature` must flow
    /// into the wire request body, not the streaming path's own literals.
    #[test]
    fn build_request_threads_configured_sampling_params() {
        let provider = LlmProvider::Api {
            endpoint: "http://localhost:1234/v1".to_string(),
            api_key: "sk-test".to_string(),
            model: "test-model".to_string(),
        };
        let params = StreamParams {
            max_tokens: 4096,
            temperature: 0.9,
        };
        let request = allowed_stream_request(provider, vec![], "ctx".to_string(), params);
        let req = build_request_for_provider(&request)
            .expect("explicit allow permits request build")
            .expect("Api provider builds a request");
        assert_eq!(
            req.body["max_tokens"], 4096,
            "configured max_tokens must reach the request body, not the old 512 literal"
        );
        // f32 0.9 widens to ~0.8999999761 as JSON f64, so compare within an
        // epsilon rather than against the exact 0.9 literal.
        assert!(
            (req.body["temperature"]
                .as_f64()
                .expect("temperature is a number")
                - 0.9)
                .abs()
                < 1e-6,
            "configured temperature must reach the request body, not the old 0.7 literal"
        );

        // Same for OpenRouter.
        let or_provider = LlmProvider::OpenRouter {
            model: "anthropic/claude-sonnet-4.5".to_string(),
            base_url: "https://openrouter.ai/api/v1".to_string(),
            provider_order: None,
            include_usage_in_stream: true,
            api_key: "sk-or".to_string(),
        };
        let or_request = allowed_stream_request(or_provider, vec![], "ctx".to_string(), params);
        let or_req = build_request_for_provider(&or_request)
            .expect("explicit allow permits OpenRouter request build")
            .expect("OpenRouter provider builds a request");
        assert_eq!(or_req.body["max_tokens"], 4096);
        assert!(
            (or_req.body["temperature"]
                .as_f64()
                .expect("temperature is a number")
                - 0.9)
                .abs()
                < 1e-6
        );
    }

    #[test]
    fn openrouter_streaming_provider_matches_blocking_provider_serializer() {
        let config = OpenRouterConfig {
            api_key: "sk-or".to_string(),
            model: "anthropic/claude-sonnet-4.5".to_string(),
            base_url: "https://openrouter.ai/api/v1".to_string(),
            provider_order: Some(vec!["anthropic".to_string(), "openai".to_string()]),
            routing_policy: None,
            include_usage_in_stream: true,
            http_referer: DEFAULT_HTTP_REFERER.to_string(),
            app_title: DEFAULT_APP_TITLE.to_string(),
            max_tokens: 512,
            temperature: 0.1,
        };

        let streaming = build_openrouter_request(&config, &[], "ctx");
        let blocking_provider =
            crate::llm::openrouter::blocking_chat_provider_value_for_test(&config)
                .expect("blocking provider value");

        assert_eq!(
            streaming.body.get("provider"),
            Some(&blocking_provider),
            "streaming and blocking OpenRouter requests must share the provider object serializer"
        );

        let rich_config = OpenRouterConfig {
            provider_order: Some(vec!["legacy-provider".to_string()]),
            routing_policy: Some(OpenRouterRoutingPolicy {
                order: vec!["cerebras".to_string(), "groq".to_string()],
                only: vec!["cerebras".to_string(), "groq".to_string()],
                allow_fallbacks: Some(false),
                ..OpenRouterRoutingPolicy::default()
            }),
            ..config.clone()
        };
        let rich_streaming = build_openrouter_request(&rich_config, &[], "ctx");
        let rich_blocking_provider =
            crate::llm::openrouter::blocking_chat_provider_value_for_test(&rich_config)
                .expect("rich blocking provider value");
        let expected_rich = serde_json::json!({
            "order": ["cerebras", "groq"],
            "only": ["cerebras", "groq"],
            "allow_fallbacks": false
        });
        assert_eq!(rich_blocking_provider, expected_rich);
        assert_eq!(
            rich_streaming.body.get("provider"),
            Some(&rich_blocking_provider),
            "rich routing policy must serialize identically for streaming and blocking requests"
        );

        let empty_config = OpenRouterConfig {
            provider_order: None,
            routing_policy: None,
            ..config
        };
        let streaming = build_openrouter_request(&empty_config, &[], "ctx");
        assert!(
            streaming.body.get("provider").is_none(),
            "empty routing must omit provider in streaming requests"
        );
        assert_eq!(
            crate::llm::openrouter::blocking_chat_provider_value_for_test(&empty_config),
            None,
            "empty routing must omit provider in blocking requests"
        );
    }

    fn openrouter_provider(base_url: &str, provider_order: Option<Vec<String>>) -> LlmProvider {
        LlmProvider::OpenRouter {
            api_key: "sk-or".to_string(),
            model: "anthropic/claude-sonnet-4.5".to_string(),
            base_url: base_url.to_string(),
            provider_order,
            include_usage_in_stream: true,
        }
    }

    /// The restrictions a user approves a request under.
    fn restricted_routing() -> OpenRouterRoutingPolicy {
        OpenRouterRoutingPolicy {
            data_collection: Some(OpenRouterDataCollectionPolicy::Deny),
            zdr: Some(true),
            ..OpenRouterRoutingPolicy::default()
        }
    }

    fn openrouter_request(
        provider: LlmProvider,
        routing_policy: Option<OpenRouterRoutingPolicy>,
    ) -> StreamChatRequest {
        StreamChatRequest::new(
            provider,
            routing_policy,
            vec![],
            "ctx".to_string(),
            StreamParams::default(),
        )
        .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow())
    }

    #[test]
    fn openrouter_stream_request_takes_its_routing_policy_from_the_request_alone() {
        let base_url = "https://openrouter.ai/api/v1";
        let provider_object = |request: &StreamChatRequest| {
            build_request_for_provider(request)
                .expect("request builds")
                .expect("OpenRouter provider builds a stream request")
                .body
                .get("provider")
                .cloned()
        };

        let restricted = openrouter_request(
            openrouter_provider(base_url, None),
            Some(restricted_routing()),
        );
        assert_eq!(
            provider_object(&restricted),
            Some(serde_json::json!({ "data_collection": "deny", "zdr": true }))
        );

        // A request admitted with no policy has none to send.
        let unrestricted = openrouter_request(openrouter_provider(base_url, None), None);
        assert_eq!(provider_object(&unrestricted), None);

        // The rich policy still precedes the legacy provider order.
        let rich = openrouter_request(
            openrouter_provider(base_url, Some(vec!["legacy-provider".to_string()])),
            Some(OpenRouterRoutingPolicy {
                order: vec!["cerebras".to_string(), "groq".to_string()],
                only: vec!["cerebras".to_string(), "groq".to_string()],
                allow_fallbacks: Some(false),
                ..OpenRouterRoutingPolicy::default()
            }),
        );
        assert_eq!(
            provider_object(&rich),
            Some(serde_json::json!({
                "order": ["cerebras", "groq"],
                "only": ["cerebras", "groq"],
                "allow_fallbacks": false
            }))
        );
    }

    /// The routing policy a request was admitted with is what reaches the
    /// endpoint. A stream request holds no handle to the shared client slots,
    /// so there is nothing here for a settings save to change; the three
    /// callers' tests in `commands.rs` run a save in that window.
    #[tokio::test]
    async fn an_openrouter_stream_sends_the_routing_policy_it_was_admitted_with() {
        let (base_url, request_body) = spawn_capturing_sse_mock(
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n\
             data: [DONE]\n\n",
        )
        .await;
        let (mut rx, _cancel) = stream_chat_for_test(openrouter_request(
            openrouter_provider(&base_url, None),
            Some(restricted_routing()),
        ));

        let mut frames = Vec::new();
        while let Some(frame) = rx.recv().await {
            frames.push(frame);
        }
        assert!(
            matches!(frames.last(), Some(TokenDelta::Done { .. })),
            "{frames:?}"
        );
        let body = request_body.await.expect("the mock received the request");
        assert_eq!(
            body["provider"],
            serde_json::json!({ "data_collection": "deny", "zdr": true })
        );
    }

    /// AUD-STR1 P3: a real `usage` block earlier in the stream must NOT be
    /// clobbered by a trailing keepalive chunk that carries an all-null
    /// `usage{}` (some providers emit one right before `[DONE]`).
    #[tokio::test]
    async fn usage_not_clobbered_by_trailing_null_usage_chunk() {
        // Real usage on the content chunk, then a trailer with usage{} (all
        // null) — last-writer-wins would zero out the real count.
        let body = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":4,\"total_tokens\":11}}\n\n\
                    data: {\"choices\":[],\"usage\":{}}\n\n\
                    data: [DONE]\n\n";
        let base = spawn_sse_mock(body).await;
        let provider = api_provider(base);

        let (mut rx, _cancel) = stream_chat_for_test(allowed_stream_request(
            provider,
            vec![],
            "ctx".to_string(),
            StreamParams::default(),
        ));

        let mut done_usage: Option<StreamUsage> = None;
        while let Some(frame) = rx.recv().await {
            match frame {
                TokenDelta::Delta { .. } => continue,
                TokenDelta::Done { usage, .. } => {
                    done_usage = usage;
                    break;
                }
                TokenDelta::Error { diagnostic, .. } => panic!("unexpected error: {diagnostic}"),
                TokenDelta::Cancelled { .. } => panic!("unexpected cancel"),
            }
        }

        let u = done_usage.expect("real usage must survive the trailing null-usage chunk");
        assert_eq!(
            u.total_tokens,
            Some(11),
            "trailing usage{{}} must not clobber the real total_tokens"
        );
    }

    /// SSE mock whose body is owned (not `&'static`) so a test can stream an
    /// arbitrarily large frame. Mirrors [`spawn_sse_mock`] otherwise: drains
    /// the request headers, writes a 200 `text/event-stream` response with the
    /// supplied body, then closes.
    async fn spawn_sse_mock_owned(body: String) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let mut total = String::new();
                loop {
                    let n = match stream.read(&mut buf).await {
                        Ok(0) => break,
                        Ok(n) => n,
                        Err(_) => break,
                    };
                    total.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if total.contains("\r\n\r\n") {
                        break;
                    }
                }
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nX-Request-Id: sse-request-canary\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes()).await;
                let _ = stream.write_all(body.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        format!("http://{}", addr)
    }

    /// An oversized frame may contain provider data but its terminal diagnostic cannot.
    #[tokio::test]
    async fn stream_chat_sse_error_event_redacts_provider_secrets() {
        let api_key = "sk-sse-error-provider-secret-12345";
        // One oversized `data:` frame: >1 MiB of filler with secrets sprinkled
        // in, and crucially NO blank-line (`\n\n`) terminator so the decoder
        // trips its frame-size cap and yields `SseEvent::Error`.
        let secrets_blob = concat!(
            "Bearer bearer-sse-secret-12345 ",
            "aws=AKIA1234567890ABCDEF ",
            "url=https://provider.example/v1?token=sse-query-secret-12345 "
        );
        let mut body = String::with_capacity(1_200_000);
        body.push_str("data: ");
        body.push_str(api_key);
        body.push(' ');
        body.push_str(secrets_blob);
        body.push_str(&"x".repeat(1_200_000));
        let base = spawn_sse_mock_owned(body).await;
        let provider = LlmProvider::Api {
            endpoint: base,
            api_key: api_key.to_string(),
            model: "test-model".to_string(),
        };

        let (mut rx, _cancel) = stream_chat_for_test(allowed_stream_request(
            provider,
            vec![],
            "graph context".to_string(),
            StreamParams::default(),
        ));

        match tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("SSE error terminal frame should arrive")
            .expect("terminal frame")
        {
            TokenDelta::Error { diagnostic, .. } => {
                let message = diagnostic.to_string();
                assert_eq!(message, "runtime/protocol_error");
                for leaked in [
                    api_key,
                    "bearer-sse-secret-12345",
                    "AKIA1234567890ABCDEF",
                    "sse-query-secret-12345",
                ] {
                    assert!(
                        !message.contains(leaked),
                        "SSE error frame leaked {leaked}: {message}"
                    );
                }
            }
            other => panic!("expected SSE error terminal frame, got {other:?}"),
        }
    }

    /// Even a transport error whose source contains the URL only returns a diagnostic token.
    #[tokio::test]
    async fn stream_chat_transport_error_redacts_registered_secrets() {
        let api_key = "sk-transport-provider-secret-12345";
        // Port 1 is unroutable for an HTTP client; the connect attempt fails
        // fast. The endpoint embeds userinfo + a query credential so the URL
        // (echoed by reqwest's error Display) carries multiple secret shapes.
        let endpoint = format!(
            "http://svc-user:{api_key}@127.0.0.1:1/v1?api_key=transport-query-secret-12345"
        );
        let provider = LlmProvider::Api {
            endpoint,
            api_key: api_key.to_string(),
            model: "test-model".to_string(),
        };

        let (mut rx, _cancel) = stream_chat_for_test(allowed_stream_request(
            provider,
            vec![],
            "graph context".to_string(),
            StreamParams::default(),
        ));

        match tokio::time::timeout(std::time::Duration::from_secs(15), rx.recv())
            .await
            .expect("transport error terminal frame should arrive")
            .expect("terminal frame")
        {
            TokenDelta::Error {
                diagnostic,
                full_text,
            } => {
                let message = diagnostic.to_string();
                assert!(full_text.is_empty(), "transport error has no partial text");
                assert_eq!(message, "runtime/network_unreachable");
                for leaked in [api_key, "svc-user", "transport-query-secret-12345"] {
                    assert!(
                        !message.contains(leaked),
                        "transport error leaked {leaked}: {message}"
                    );
                }
            }
            other => panic!("expected transport Error terminal frame, got {other:?}"),
        }
    }

    /// Drives the mid-stream read-error arm (streaming.rs `run_sse_stream`,
    /// the `byte_stream.next()` -> `Some(Err(e))` branch). The mock declares a
    /// large `Content-Length`, writes a partial SSE delta, then aborts the
    /// connection before satisfying it, forcing reqwest to surface a stream
    /// read error whose native source must not cross the terminal boundary.
    #[tokio::test]
    async fn stream_chat_read_error_redacts_registered_secrets() {
        let api_key = "sk-readerr-provider-secret-12345";
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let mut total = String::new();
                loop {
                    let n = match stream.read(&mut buf).await {
                        Ok(0) => break,
                        Ok(n) => n,
                        Err(_) => break,
                    };
                    total.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if total.contains("\r\n\r\n") {
                        break;
                    }
                }
                // Promise far more body than we deliver, emit one delta, then
                // drop the socket so the client's body read errors. The delta
                // carries a `finish_reason`, so a clean end of body here would
                // be a complete answer and only a read error is a failure.
                let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 65536\r\nConnection: close\r\n\r\n";
                let _ = stream.write_all(header.as_bytes()).await;
                let _ = stream
                    .write_all(
                        b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n",
                    )
                    .await;
                // Abort without flushing the promised Content-Length.
                drop(stream);
            }
        });
        let endpoint = format!(
            "http://svc-user:{api_key}@127.0.0.1:{}/v1?api_key=readerr-query-secret-12345",
            addr.port()
        );
        let provider = LlmProvider::Api {
            endpoint,
            api_key: api_key.to_string(),
            model: "test-model".to_string(),
        };

        let (mut rx, _cancel) = stream_chat_for_test(allowed_stream_request(
            provider,
            vec![],
            "graph context".to_string(),
            StreamParams::default(),
        ));

        // Drain to the terminal frame. We may see the partial "hi" delta first;
        // the connection drop must then surface as a redacted Error (not Done).
        let mut saw_error = false;
        while let Some(frame) = tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
            .await
            .expect("read-error stream must terminate")
        {
            match frame {
                TokenDelta::Delta { .. } => continue,
                TokenDelta::Error { diagnostic, .. } => {
                    let message = diagnostic.to_string();
                    assert_eq!(message, "runtime/invalid_response");
                    for leaked in [api_key, "svc-user", "readerr-query-secret-12345"] {
                        assert!(
                            !message.contains(leaked),
                            "stream read error leaked {leaked}: {message}"
                        );
                    }
                    saw_error = true;
                    break;
                }
                TokenDelta::Done { .. } => break,
                TokenDelta::Cancelled { .. } => panic!("unexpected cancel"),
            }
        }
        // The under-delivered Content-Length must surface as a read error, so
        // the redacted Error frame is the branch under test. (If a future
        // platform delivered the truncated body as a clean EOF instead, this
        // assertion would flag that the read-error redaction went uncovered.)
        assert!(
            saw_error,
            "truncated Content-Length must surface as a redacted stream read Error"
        );
    }

    /// A finished stream records one receipt: the route it ran on, the data
    /// classes it carried, and the usage its last frame reported. A stream
    /// reports no cache counts, so they stay unknown.
    #[tokio::test]
    async fn a_finished_stream_records_its_receipt_and_usage() {
        let body = "data: {\"choices\":[{\"delta\":{\"content\":\"heron\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":3111,\"completion_tokens\":2,\"total_tokens\":3113}}\n\n\
                    data: [DONE]\n\n";
        let base = spawn_sse_mock(body).await;
        let (mut rx, _cancel) = stream_chat_for_test(allowed_stream_request(
            api_provider(base),
            vec![],
            "graph context".to_string(),
            StreamParams::default(),
        ));
        loop {
            match rx.recv().await.expect("a terminal frame") {
                TokenDelta::Delta { .. } => {}
                TokenDelta::Done { .. } => break,
                other => panic!("unexpected frame: {other:?}"),
            }
        }
        let receipts =
            crate::llm::provider::recorded_receipts(|r| r.usage.input_tokens == Some(3111));
        assert_eq!(receipts.len(), 1, "one stream, one receipt");
        let receipt = &receipts[0];
        assert_eq!(receipt.route_id, "route.openai_compatible");
        assert_eq!(
            receipt.data_classes,
            vec![
                audio_graph_provider_contract::DataClass::Prompts,
                audio_graph_provider_contract::DataClass::GraphContext,
            ]
        );
        assert_eq!(receipt.usage.output_tokens, Some(2));
        assert_eq!(receipt.usage.total_tokens, Some(3113));
        assert_eq!(receipt.usage.cache_read_tokens, None);
        assert_eq!(receipt.terminal_diagnostic, None);
    }

    /// #698: a consumer that drops its receiver while deltas are still being
    /// forwarded abandons the stream before its terminal. The call already
    /// sent its prompt, so it still records exactly one receipt: sent, with
    /// the closed `cancelled` diagnostic.
    ///
    /// A current-thread runtime runs the producer task on this thread, so the
    /// capture sees this call's receipts and no other test's.
    #[tokio::test]
    async fn a_receiver_dropped_mid_stream_still_records_one_cancelled_receipt() {
        let capture = crate::llm::provider::ReceiptCapture::start();
        let body = "data: {\"choices\":[{\"delta\":{\"content\":\"first\"}}]}\n\n\
                    data: {\"choices\":[{\"delta\":{\"content\":\"second\"}}]}\n\n\
                    data: [DONE]\n\n";
        let (base, _started) = spawn_slow_sse_mock(body).await;
        let (mut rx, _cancel) = stream_chat_for_test(allowed_stream_request(
            api_provider(base),
            vec![],
            "graph context".to_string(),
            StreamParams::default(),
        ));
        assert!(
            matches!(rx.recv().await, Some(TokenDelta::Delta { .. })),
            "the first delta arrives"
        );
        assert_eq!(capture.count(), 0, "no terminal yet, no receipt yet");
        drop(rx);

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while capture.count() == 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        // Long enough for a second receipt, were one ever recorded.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let receipts = capture.finish();
        assert_eq!(receipts.len(), 1, "exactly one receipt: {receipts:?}");
        let receipt = &receipts[0];
        assert_eq!(receipt.route_id, "route.openai_compatible");
        assert_eq!(
            receipt.data_classes,
            vec![
                audio_graph_provider_contract::DataClass::Prompts,
                audio_graph_provider_contract::DataClass::GraphContext,
            ],
            "the prompt was sent"
        );
        assert_eq!(
            receipt
                .terminal_diagnostic
                .as_ref()
                .map(ToString::to_string)
                .as_deref(),
            Some("runtime/cancelled")
        );
    }

    /// #698: a stream that runs to its terminal records exactly one receipt,
    /// the terminal's: the abandoned-stream guard adds none.
    #[tokio::test]
    async fn a_finished_stream_records_exactly_one_receipt() {
        let capture = crate::llm::provider::ReceiptCapture::start();
        let base = spawn_sse_mock(
            "data: {\"choices\":[{\"delta\":{\"content\":\"heron\"},\"finish_reason\":\"stop\"}]}\n\n\
             data: [DONE]\n\n",
        )
        .await;
        let (mut rx, _cancel) = stream_chat_for_test(allowed_stream_request(
            api_provider(base),
            vec![],
            String::new(),
            StreamParams::default(),
        ));
        while let Some(frame) = rx.recv().await {
            if !matches!(frame, TokenDelta::Delta { .. }) {
                break;
            }
        }
        // The producer drops its stream after the terminal.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let receipts = capture.finish();
        assert_eq!(receipts.len(), 1, "{receipts:?}");
        assert_eq!(receipts[0].terminal_diagnostic, None);
    }

    /// An SSE server that sends `first` and then stays silent, holding the
    /// connection open. The returned receiver fires when the client closes
    /// the connection.
    async fn spawn_stalling_sse_mock(
        first: &'static str,
    ) -> (String, tokio::sync::oneshot::Receiver<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let mut total = String::new();
                while !total.contains("\r\n\r\n") {
                    match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => total.push_str(&String::from_utf8_lossy(&buf[..n])),
                    }
                }
                let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                              Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                let chunk = format!("{:x}\r\n{first}\r\n", first.len());
                if stream.write_all(header.as_bytes()).await.is_err()
                    || stream.write_all(chunk.as_bytes()).await.is_err()
                {
                    return;
                }
                // Silent from here on: only the client closing ends this.
                loop {
                    match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
                let _ = closed_tx.send(());
            }
        });
        (format!("http://{}", addr), closed_rx)
    }

    /// #773 review: a consumer that drops its receiver while the provider is
    /// silent abandons the stream at once, not at the provider's next frame:
    /// the request is dropped, and the call records exactly one receipt,
    /// sent, with the closed `cancelled` diagnostic.
    #[tokio::test]
    async fn a_receiver_dropped_while_the_provider_is_silent_records_one_receipt() {
        let capture = crate::llm::provider::ReceiptCapture::start();
        let (base, closed) = spawn_stalling_sse_mock(
            "data: {\"choices\":[{\"delta\":{\"content\":\"first\"}}]}\n\n",
        )
        .await;
        let (mut rx, _cancel) = stream_chat_for_test(allowed_stream_request(
            api_provider(base),
            vec![],
            "graph context".to_string(),
            StreamParams::default(),
        ));
        assert!(
            matches!(rx.recv().await, Some(TokenDelta::Delta { .. })),
            "the first delta arrives"
        );
        assert_eq!(capture.count(), 0, "no terminal yet, no receipt yet");
        drop(rx);

        tokio::time::timeout(std::time::Duration::from_secs(10), closed)
            .await
            .expect("the provider connection is closed while the server is silent")
            .expect("the server saw the close");
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while capture.count() == 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        // Long enough for a second receipt, were one ever recorded.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let receipts = capture.finish();
        assert_eq!(receipts.len(), 1, "exactly one receipt: {receipts:?}");
        assert_eq!(
            receipts[0].data_classes,
            vec![
                audio_graph_provider_contract::DataClass::Prompts,
                audio_graph_provider_contract::DataClass::GraphContext,
            ],
            "the prompt was sent"
        );
        assert_eq!(
            receipts[0]
                .terminal_diagnostic
                .as_ref()
                .map(ToString::to_string)
                .as_deref(),
            Some("runtime/cancelled")
        );
    }

    /// #773 review: an SSE client for a hostname endpoint takes the
    /// non-loopback redirect policy, [`same_origin_redirects`]: it follows a
    /// same-origin 307 with the prompt, and stops at a cross-origin one
    /// without opening a connection there. The server listens on
    /// `127.0.0.1` and is addressed as `localhost`, a hostname.
    #[tokio::test]
    async fn a_hostname_sse_client_follows_only_same_origin_redirects() {
        let elsewhere = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let elsewhere_port = elsewhere.local_addr().expect("addr").port();
        let elsewhere_connections = Arc::new(AtomicUsize::new(0));
        let counted = elsewhere_connections.clone();
        tokio::spawn(async move {
            while let Ok((_stream, _)) = elsewhere.accept().await {
                counted.fetch_add(1, Ordering::SeqCst);
            }
        });

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let moved = Arc::new(AtomicUsize::new(0));
        let moved_for_task = moved.clone();
        // The body the redirected hop carried.
        let moved_body = Arc::new(std::sync::Mutex::new(None::<String>));
        let moved_body_for_task = moved_body.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let moved = moved_for_task.clone();
                let moved_body = moved_body_for_task.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let mut total = Vec::new();
                    let head_end = loop {
                        if let Some(at) = total.windows(4).position(|w| w == b"\r\n\r\n") {
                            break at + 4;
                        }
                        match stream.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => total.extend_from_slice(&buf[..n]),
                        }
                    };
                    let head = String::from_utf8_lossy(&total[..head_end]).into_owned();
                    let declared = head
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.trim()
                                .eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    while total.len() < head_end + declared {
                        match stream.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => total.extend_from_slice(&buf[..n]),
                        }
                    }
                    let body_end = total.len().min(head_end + declared);
                    let body = String::from_utf8_lossy(&total[head_end..body_end]).into_owned();
                    let path = head.split_whitespace().nth(1).unwrap_or_default();
                    let response = if path.starts_with("/moved") {
                        moved.fetch_add(1, Ordering::SeqCst);
                        *moved_body.lock().expect("moved body") = Some(body);
                        "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_string()
                    } else if path.starts_with("/cross") {
                        format!(
                            "HTTP/1.1 307 Temporary Redirect\r\n\
                             Location: http://127.0.0.1:{elsewhere_port}/chat/completions\r\n\
                             Content-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                    } else {
                        "HTTP/1.1 307 Temporary Redirect\r\nLocation: /moved/chat/completions\r\n\
                         Content-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_string()
                    };
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        let base = format!("http://localhost:{port}");
        let target = format!("{base}/v1/chat/completions");
        assert!(
            !crate::settings::endpoint_is_ip_loopback(&target),
            "a hostname is not an IP-literal loopback"
        );
        // No proxy from the environment: the test must reach its own server.
        let client = sse_client_builder(&target, reqwest::Client::builder().no_proxy())
            .build()
            .expect("sse client");

        let same = client
            .post(&target)
            .body("prompt")
            .send()
            .await
            .expect("a same-origin redirect is followed");
        assert_eq!(same.status(), reqwest::StatusCode::OK);
        assert_eq!(
            moved.load(Ordering::SeqCst),
            1,
            "the hop carried the request"
        );
        assert_eq!(
            moved_body.lock().expect("moved body").as_deref(),
            Some("prompt"),
            "the redirected POST kept its body"
        );

        let cross = client
            .post(format!("{base}/cross/chat/completions"))
            .body("prompt")
            .send()
            .await
            .expect("the redirect is handed back");
        assert_eq!(cross.status(), reqwest::StatusCode::TEMPORARY_REDIRECT);
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(
            elsewhere_connections.load(Ordering::SeqCst),
            0,
            "no connection was opened to the other origin"
        );
    }
}
