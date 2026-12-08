use super::*;
use crate::embeddings::route::{EMBEDDING_ROUTES, EmbeddingScope, resolve_route};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

fn make_provider(
    kind: EmbeddingRouteKind,
    base_url: String,
    policy: ProviderContentEgressPolicy,
) -> EmbeddingHttpProvider {
    make_provider_in(PrivacyMode::ByokCloud, kind, base_url, policy)
}

fn make_provider_in(
    privacy: PrivacyMode,
    kind: EmbeddingRouteKind,
    base_url: String,
    policy: ProviderContentEgressPolicy,
) -> EmbeddingHttpProvider {
    let route = EMBEDDING_ROUTES.iter().find(|r| r.kind == kind).unwrap();
    let resolved = resolve_route(route.id.0, EmbeddingScope::Session, privacy, true).unwrap();
    EmbeddingHttpProvider::new(resolved, fixture_config(base_url, policy)).unwrap()
}

fn fixture_config(
    base_url: String,
    content_policy: ProviderContentEgressPolicy,
) -> EmbeddingHttpConfig {
    EmbeddingHttpConfig {
        base_url,
        content_policy,
        credential: Some(Zeroizing::new("fixture-token".into())),
        prefixes: EmbeddingPrefixes {
            query: "query: ".into(),
            document: "document: ".into(),
            ..Default::default()
        },
        spec: EmbeddingModelSpec {
            model_id: "fixture-model".into(),
            model_pin_digest: None,
            dimensions: 2,
            max_input_tokens: 128,
            max_batch_size: 8,
            metric: DistanceMetric::Cosine,
            l2_normalized: false,
            supported_matryoshka_dims: None,
        },
    }
}

fn request(provider: &EmbeddingHttpProvider) -> EmbeddingRequest {
    request_under("byok_cloud", provider)
}

/// A session-content request minted while the session is in `privacy_mode`.
fn request_under(privacy_mode: &'static str, provider: &EmbeddingHttpProvider) -> EmbeddingRequest {
    let classes = vec![DataClass::TranscriptText];
    EmbeddingRequest {
        auth: provider
            .route
            .authorize(
                EmbeddingScope::Session,
                ProviderContentEgressPolicy::allow(privacy_mode),
                classes.clone(),
            )
            .unwrap(),
        inputs: vec![
            EmbeddingInput {
                text: "fixture document".into(),
                purpose: EmbeddingPurpose::Document,
            },
            EmbeddingInput {
                text: "fixture query".into(),
                purpose: EmbeddingPurpose::Query,
            },
        ],
        dimensions: None,
        source_data_classes: classes,
    }
}

async fn fixture() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    (listener, base)
}

async fn read_request(socket: &mut tokio::net::TcpStream) -> String {
    let mut buf = Vec::new();
    loop {
        let mut chunk = [0u8; 1024];
        let count = socket.read(&mut chunk).await.unwrap();
        assert!(count > 0);
        buf.extend_from_slice(&chunk[..count]);
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let headers = std::str::from_utf8(&buf[..end]).unwrap();
            let length = headers
                .lines()
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            if buf.len() >= end + 4 + length {
                return String::from_utf8(buf).unwrap();
            }
        }
    }
}

async fn serve(listener: TcpListener, body: &'static str) -> String {
    serve_status(listener, "200 OK", body).await
}

async fn serve_status(listener: TcpListener, status: &'static str, body: &'static str) -> String {
    let (mut socket, _) = listener.accept().await.unwrap();
    let request = read_request(&mut socket).await;
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    socket.write_all(response.as_bytes()).await.unwrap();
    request
}

#[tokio::test]
async fn blocked_policy_never_connects_for_any_http_route() {
    for kind in [
        EmbeddingRouteKind::OllamaLoopback,
        EmbeddingRouteKind::VllmLoopback,
        EmbeddingRouteKind::OpenAiCompatible,
    ] {
        let (listener, base) = fixture().await;
        let base = if kind == EmbeddingRouteKind::OpenAiCompatible {
            base.replacen("http:", "https:", 1)
        } else {
            base
        };
        let provider = make_provider(kind, base, ProviderContentEgressPolicy::default());
        // An otherwise valid sealed dispatch reaches the adapter's own blocked gate.
        let error = provider
            .embed(request(&provider), CancellationToken::new())
            .await
            .err()
            .unwrap();
        assert_eq!(
            error.receipt.terminal_diagnostic,
            Some(failure(RuntimeErrorCode::PolicyBlocked))
        );
        assert!(error.receipt.data_classes.is_empty());
        assert!(
            tokio::time::timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err(),
            "blocked transport connected"
        );
    }
}

#[tokio::test]
async fn loopback_positive_control_sends_ordered_inputs_and_reorders_vectors() {
    for kind in [
        EmbeddingRouteKind::OllamaLoopback,
        EmbeddingRouteKind::VllmLoopback,
    ] {
        let (listener, base) = fixture().await;
        let provider = make_provider(kind, base, ProviderContentEgressPolicy::allow("byok_cloud"));
        let server = tokio::spawn(serve(
            listener,
            r#"{"data":[{"index":1,"embedding":[3,4]},{"index":0,"embedding":[1,2]}],"model":"fixture-model","usage":{"prompt_tokens":5,"total_tokens":5}}"#,
        ));
        let response = provider
            .embed(request(&provider), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(response.vectors(), &[vec![1.0, 2.0], vec![3.0, 4.0]]);
        assert_eq!(response.truncated_inputs(), None);
        assert_eq!(response.usage().input_tokens, Some(5));
        assert_eq!(
            response.receipt().data_classes,
            vec![DataClass::TranscriptText]
        );
        assert_eq!(
            response.model_identity_source(),
            ModelIdentitySource::Served
        );
        let wire = server.await.unwrap();
        assert!(wire.starts_with("POST /v1/embeddings HTTP/1.1"));
        let (_, body) = wire.split_once("\r\n\r\n").unwrap();
        let json: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(
            json["input"],
            serde_json::json!(["document: fixture document", "query: fixture query"])
        );
    }
}

#[tokio::test]
async fn a_local_only_session_still_embeds_on_a_loopback_route() {
    for kind in [
        EmbeddingRouteKind::OllamaLoopback,
        EmbeddingRouteKind::VllmLoopback,
    ] {
        let (listener, base) = fixture().await;
        let provider = make_provider_in(
            PrivacyMode::LocalOnly,
            kind,
            base,
            ProviderContentEgressPolicy::allow("local_only"),
        );
        let server = tokio::spawn(serve(
            listener,
            r#"{"data":[{"index":0,"embedding":[1,2]},{"index":1,"embedding":[3,4]}]}"#,
        ));
        let response = provider
            .embed(
                request_under("local_only", &provider),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(response.vectors(), &[vec![1.0, 2.0], vec![3.0, 4.0]]);
        assert_eq!(response.truncated_inputs(), None);
        assert_eq!(response.receipt().egress, EgressBoundary::LoopbackEndpoint);
        server.await.unwrap();
    }
}

#[tokio::test]
async fn a_refused_answer_records_what_was_sent_and_why_it_failed() {
    for (status, code) in [
        ("401 Unauthorized", RuntimeErrorCode::CredentialRejected),
        ("429 Too Many Requests", RuntimeErrorCode::RateLimited),
        (
            "422 Unprocessable Entity",
            RuntimeErrorCode::RequestRejected,
        ),
        (
            "500 Internal Server Error",
            RuntimeErrorCode::ProviderUnavailable,
        ),
    ] {
        let (listener, base) = fixture().await;
        let provider = make_provider(
            EmbeddingRouteKind::VllmLoopback,
            base,
            ProviderContentEgressPolicy::allow("byok_cloud"),
        );
        let server = tokio::spawn(serve_status(listener, status, "{}"));
        let error = provider
            .embed(request(&provider), CancellationToken::new())
            .await
            .err()
            .unwrap();
        assert_eq!(
            error.receipt.terminal_diagnostic,
            Some(failure(code)),
            "{status}"
        );
        // The request reached the endpoint, so its content counts as sent.
        assert_eq!(error.receipt.data_classes, vec![DataClass::TranscriptText]);
        assert_eq!(error.invalid_response, None);
        server.await.unwrap();
    }
}

#[tokio::test]
async fn invalid_bearer_records_no_transfer() {
    let (listener, base) = fixture().await;
    let route = resolve_route(
        "route.embedding.ollama_loopback",
        EmbeddingScope::Session,
        PrivacyMode::LocalOnly,
        true,
    )
    .unwrap();
    let config = EmbeddingHttpConfig {
        credential: Some(Zeroizing::new("fixture\ntoken".into())),
        ..fixture_config(base, ProviderContentEgressPolicy::allow("local_only"))
    };
    let provider = EmbeddingHttpProvider::new(route, config).unwrap();
    let err = provider
        .embed(
            request_under("local_only", &provider),
            CancellationToken::new(),
        )
        .await
        .err()
        .expect("invalid bearer must fail");
    assert!(err.receipt.data_classes.is_empty());
    assert_eq!(
        err.receipt.terminal_diagnostic,
        Some(failure(RuntimeErrorCode::InvalidConfiguration))
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(100), listener.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn connection_to_a_non_listening_port_records_attempted_source_classes() {
    // Keep the port bound without listening, so another test cannot claim it.
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let provider = make_provider(
        EmbeddingRouteKind::VllmLoopback,
        format!("http://{}/v1", socket.local_addr().unwrap()),
        ProviderContentEgressPolicy::allow("local_only"),
    );
    let err = provider
        .embed(
            request_under("local_only", &provider),
            CancellationToken::new(),
        )
        .await
        .err()
        .expect("connection to a non-listening port must fail");
    assert_eq!(err.receipt.data_classes, vec![DataClass::TranscriptText]);
    // The connection can be refused or time out, depending on the host.
    let diagnostic = err.receipt.terminal_diagnostic;
    assert!(
        diagnostic == Some(failure(RuntimeErrorCode::NetworkUnreachable))
            || diagnostic == Some(failure(RuntimeErrorCode::Timeout)),
        "unexpected transport diagnostic: {diagnostic:?}"
    );
}

#[tokio::test]
async fn cancellation_after_request_delivery_records_attempted_source_classes() {
    let (listener, base) = fixture().await;
    let provider = make_provider(
        EmbeddingRouteKind::OllamaLoopback,
        base,
        ProviderContentEgressPolicy::allow("local_only"),
    );
    let cancel = CancellationToken::new();
    let embed = provider.embed(request_under("local_only", &provider), cancel.clone());
    tokio::pin!(embed);
    let receive_request = async {
        let (mut socket, _) = listener.accept().await.unwrap();
        read_request(&mut socket).await;
        socket
    };
    // Keep the connection open without replying while cancelling the client.
    let _socket = tokio::select! {
        _ = &mut embed => panic!("embedding returned before cancellation"),
        socket = tokio::time::timeout(Duration::from_secs(5), receive_request) => socket.unwrap(),
    };
    cancel.cancel();
    let err = embed.await.err().expect("in-flight call must be cancelled");
    assert_eq!(err.receipt.data_classes, vec![DataClass::TranscriptText]);
    assert_eq!(
        err.receipt.terminal_diagnostic,
        Some(failure(RuntimeErrorCode::Cancelled))
    );
}

#[tokio::test]
async fn cloud_probe_rechecks_current_session_mode_before_connecting() {
    let (listener, base) = fixture().await;
    let provider = make_provider(
        EmbeddingRouteKind::OpenAiCompatible,
        base.replacen("http:", "https:", 1),
        ProviderContentEgressPolicy::allow("byok_cloud"),
    );
    for mode in [
        PrivacyMode::LocalOnly,
        PrivacyMode::CloudDisabledReadinessOnly,
        PrivacyMode::OrgSync,
    ] {
        tokio::select! {
            biased;
            connection = listener.accept() => panic!("cloud probe connected under {mode:?}: {connection:?}"),
            result = provider.probe(mode, CancellationToken::new()) => {
                let RuntimeDiagnostic::Runtime(diagnostic) = result.unwrap_err() else { panic!("expected policy diagnostic") };
                assert_eq!(diagnostic.code, RuntimeErrorCode::PolicyBlocked);
                assert_eq!(diagnostic.context.operation, RuntimeOperation::ProviderReadiness);
            }
        }
    }
    // The same instance can start a connection when the caller switches back to BYOK.
    tokio::select! {
        result = provider.probe(PrivacyMode::ByokCloud, CancellationToken::new()) => panic!("probe returned before its TLS handshake: {result:?}"),
        socket = tokio::time::timeout(Duration::from_secs(5), listener.accept()) => { socket.unwrap().unwrap(); }
    }
}

#[tokio::test]
async fn a_dispatch_cancelled_before_it_starts_sends_nothing() {
    let (listener, base) = fixture().await;
    let provider = make_provider(
        EmbeddingRouteKind::VllmLoopback,
        base,
        ProviderContentEgressPolicy::allow("byok_cloud"),
    );
    let cancel = CancellationToken::new();
    cancel.cancel();
    let error = provider
        .embed(request(&provider), cancel)
        .await
        .err()
        .unwrap();
    assert_eq!(
        error.receipt.terminal_diagnostic,
        Some(failure(RuntimeErrorCode::Cancelled))
    );
    assert!(error.receipt.data_classes.is_empty());
    assert!(
        tokio::time::timeout(Duration::from_millis(100), listener.accept())
            .await
            .is_err(),
        "a cancelled dispatch connected"
    );
}

#[tokio::test]
async fn readiness_uses_auth_only_get_even_when_content_is_blocked() {
    let (listener, base) = fixture().await;
    let provider = make_provider(
        EmbeddingRouteKind::OllamaLoopback,
        base,
        ProviderContentEgressPolicy::default(),
    );
    let server = tokio::spawn(serve(listener, "{}"));
    assert!(
        provider
            .probe(PrivacyMode::LocalOnly, CancellationToken::new())
            .await
            .unwrap()
            .healthy
    );
    let wire = server.await.unwrap();
    assert!(wire.starts_with("GET /v1/models HTTP/1.1"));
    assert!(
        wire.to_ascii_lowercase()
            .contains("authorization: bearer fixture-token")
    );
    assert!(wire.split_once("\r\n\r\n").unwrap().1.is_empty());
    assert!(!wire.contains("fixture-model"));
}

#[tokio::test]
async fn malformed_vectors_are_typed_errors_with_attempted_receipts() {
    let (listener, base) = fixture().await;
    let provider = make_provider(
        EmbeddingRouteKind::VllmLoopback,
        base,
        ProviderContentEgressPolicy::allow("byok_cloud"),
    );
    let server = tokio::spawn(serve(
        listener,
        r#"{"data":[{"index":0,"embedding":[1,2]}]}"#,
    ));
    let error = provider
        .embed(request(&provider), CancellationToken::new())
        .await
        .err()
        .unwrap();
    assert_eq!(
        error.invalid_response,
        Some(EmbeddingResponseError::VectorCount)
    );
    assert_eq!(error.receipt.data_classes, vec![DataClass::TranscriptText]);
    server.await.unwrap();
}

#[tokio::test]
async fn a_rejected_answer_keeps_the_usage_and_served_model_it_reported() {
    // One vector for two inputs, then two vectors whose indexes skip an input.
    for (body, invalid_response) in [
        (
            r#"{"data":[{"index":0,"embedding":[1,2]}],"model":"served-model","usage":{"prompt_tokens":5,"total_tokens":6}}"#,
            Some(EmbeddingResponseError::VectorCount),
        ),
        (
            r#"{"data":[{"index":0,"embedding":[1,2]},{"index":2,"embedding":[3,4]}],"model":"served-model","usage":{"prompt_tokens":5,"total_tokens":6}}"#,
            None,
        ),
    ] {
        let (listener, base) = fixture().await;
        let provider = make_provider(
            EmbeddingRouteKind::VllmLoopback,
            base,
            ProviderContentEgressPolicy::allow("byok_cloud"),
        );
        let server = tokio::spawn(serve(listener, body));
        let error = provider
            .embed(request(&provider), CancellationToken::new())
            .await
            .err()
            .unwrap();
        assert_eq!(error.invalid_response, invalid_response);
        let receipt = error.receipt;
        assert_eq!(
            receipt.terminal_diagnostic,
            Some(failure(RuntimeErrorCode::InvalidResponse))
        );
        assert_eq!(receipt.usage.input_tokens, Some(5));
        assert_eq!(receipt.usage.total_tokens, Some(6));
        assert_eq!(receipt.usage.embedding_inputs, Some(2));
        assert_eq!(receipt.served_model.as_deref(), Some("served-model"));
        assert_eq!(receipt.model_identity_source, ModelIdentitySource::Served);
        assert_eq!(receipt.data_classes, vec![DataClass::TranscriptText]);
        server.await.unwrap();
    }
}

#[test]
fn endpoint_admission_rejects_non_loopback_names_cloud_tags_and_insecure_cloud() {
    let spec = EmbeddingModelSpec {
        model_id: "test".into(),
        model_pin_digest: None,
        dimensions: 2,
        max_input_tokens: 10,
        max_batch_size: 1,
        metric: DistanceMetric::Cosine,
        l2_normalized: false,
        supported_matryoshka_dims: None,
    };
    for kind in [
        EmbeddingRouteKind::OllamaLoopback,
        EmbeddingRouteKind::VllmLoopback,
    ] {
        for url in [
            "http://localhost:11434/v1",
            "http://192.168.0.1/v1",
            "http://127.0.0.1/v1?secret=1",
            "http://user@127.0.0.1/v1",
        ] {
            assert!(endpoints(url, kind, &spec).is_err());
        }
        assert!(endpoints("http://[::1]:11434/v1/", kind, &spec).is_ok());
        for (model_id, allowed) in [
            ("model:cloud", false),
            ("gpt-oss:120b-cloud", false),
            ("Model:120B-Cloud", false),
            ("cloud-embed:latest", true),
            ("localhost:5000/library/my-cloud", true),
            ("localhost:5000/library/my-cloud:120B-Cloud", false),
        ] {
            let spec = EmbeddingModelSpec {
                model_id: model_id.into(),
                ..spec.clone()
            };
            assert_eq!(
                endpoints("http://127.0.0.1/v1", kind, &spec).is_ok(),
                allowed,
                "{model_id}"
            );
        }
    }
    assert!(
        endpoints(
            "http://127.0.0.1/v1",
            EmbeddingRouteKind::OpenAiCompatible,
            &spec
        )
        .is_err()
    );
}
