//! Shared WebSocket upgrade-request builder for hand-rolled streaming clients.
//!
//! tungstenite's `IntoClientRequest for http::Request` is the identity function:
//! a hand-built `http::Request` passed to `connect_async` gets **no**
//! auto-injected upgrade headers, and `generate_request` then hard-fails on the
//! five mandatory WebSocket headers
//! (`Host` / `Connection` / `Upgrade` / `Sec-WebSocket-Version` /
//! `Sec-WebSocket-Key`) with `Protocol(InvalidHeader("sec-websocket-key"))`
//! **before any TCP/TLS**. Clients that hand-built a `Request` with only their
//! auth header (AssemblyAI, Gemini Live) were therefore 100% non-functional in
//! production — see the 2026-07-05 provider-connections review (B1/B2) and
//! seed `audio-graph-7086`.
//!
//! This helper always starts from `url.into_client_request()` — which injects
//! the five mandatory headers — and then layers the provider auth/content
//! headers on top. It is the same shape `openai_realtime.rs` already uses
//! correctly; centralizing it means the mandatory-header set cannot silently
//! diverge between clients again.
//!
//! **Security**: credentials must be passed as header pairs here, never smuggled
//! into `url`'s query string. URLs are logged by DNS, proxies, firewalls, and
//! cert monitoring — defeating TLS protection — whereas headers are not logged
//! by default (see the Gemini header-not-query comment at `gemini/mod.rs`).

use std::time::Duration;

use tokio::net::TcpStream;
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{
        Error as WsError,
        client::IntoClientRequest,
        handshake::client::Response,
        http::{HeaderName, HeaderValue, Request},
    },
};

/// Upper bound on a single WebSocket connect (DNS + TCP + TLS + HTTP upgrade
/// handshake) before it is abandoned as a synthetic timeout.
///
/// `tokio_tungstenite::connect_async` has **no** built-in deadline: a peer that
/// completes the TCP connect but then stalls the TLS or HTTP-upgrade handshake
/// leaves the connect future pending forever, wedging the provider's connect /
/// reconnect loop with no error and no ladder advance (PR #79 CodeRabbit note
/// on `connect_gemini_ws` and its siblings). 15s comfortably clears a healthy
/// handshake (normally well under 2s) while still failing fast enough that the
/// per-provider reconnect ladder (`asr/reconnect.rs`, 1/2/5/10s) can take over.
pub(crate) const WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Install aws-lc-rs as the process-wide rustls [`CryptoProvider`] if none is
/// installed yet.
///
/// tokio-tungstenite's rustls path builds its client config with
/// `ClientConfig::builder()`, which uses the process default provider. This
/// dependency graph enables both the `aws-lc-rs` and `ring` rustls features
/// (`ring` comes from gcp_auth's hyper-rustls), so rustls cannot pick a
/// default on its own and would panic on the first `wss://` handshake.
/// aws-lc-rs matches the provider reqwest and the AWS SDK already use.
///
/// Every WebSocket connect path calls this before connecting. It is
/// idempotent, and if another component installed a default first, that
/// provider is kept.
///
/// [`CryptoProvider`]: rustls::crypto::CryptoProvider
pub(crate) fn ensure_rustls_crypto_provider() {
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(|| {
        if rustls::crypto::CryptoProvider::get_default().is_none() {
            // Losing a race to another installer is fine: some provider is set.
            let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        }
    });
}

/// `connect_async(request)` with a hard [`WS_CONNECT_TIMEOUT`] wall-clock bound.
///
/// On timeout, synthesizes a `tungstenite` [`WsError::Io`] with
/// [`std::io::ErrorKind::TimedOut`] so callers keep their existing single
/// `Err(WsError)` handling (redaction wrappers, `classify_*` error mappers,
/// reconnect-ladder advance) unchanged — a stalled handshake now surfaces as an
/// ordinary connect error instead of hanging the task forever.
///
/// The error message carries only the (non-secret) elapsed budget; callers that
/// hold credentials still route it through their provider redactor for defense
/// in depth.
pub(crate) async fn connect_async_bounded<R>(
    request: R,
) -> Result<(WebSocketStream<MaybeTlsStream<TcpStream>>, Response), WsError>
where
    R: IntoClientRequest + Unpin,
{
    connect_async_with_deadline(request, WS_CONNECT_TIMEOUT).await
}

/// [`connect_async_bounded`] with an explicit `timeout`. Split out only so the
/// timeout path can be exercised deterministically with a short real deadline
/// (the public entry always uses the production [`WS_CONNECT_TIMEOUT`]).
async fn connect_async_with_deadline<R>(
    request: R,
    timeout: Duration,
) -> Result<(WebSocketStream<MaybeTlsStream<TcpStream>>, Response), WsError>
where
    R: IntoClientRequest + Unpin,
{
    ensure_rustls_crypto_provider();
    match tokio::time::timeout(timeout, connect_async(request)).await {
        Ok(result) => result,
        Err(_elapsed) => Err(WsError::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!(
                "WebSocket connect timed out after {}s (TLS/HTTP-upgrade handshake stalled)",
                timeout.as_secs_f32()
            ),
        ))),
    }
}

/// Build a WebSocket client upgrade `Request` for `url` with the five mandatory
/// upgrade headers (injected by `IntoClientRequest`) plus the supplied
/// auth/content header pairs layered on top.
///
/// `url` MUST carry no secret material in its query string; pass credentials as
/// `headers` entries instead.
///
/// Returns a redaction-safe error string on an invalid URL / header value —
/// the URL parse error carries only the (non-secret) URL, and header-value
/// parse errors from `http` do not echo the value; callers still route the
/// message through the provider redactor for defense in depth.
pub(crate) fn build_ws_upgrade_request<I>(url: &str, headers: I) -> Result<Request<()>, String>
where
    I: IntoIterator<Item = (HeaderName, HeaderValue)>,
{
    let mut request = url
        .into_client_request()
        .map_err(|e| format!("Failed to build WebSocket request: {e}"))?;
    let map = request.headers_mut();
    for (name, value) in headers {
        map.insert(name, value);
    }
    Ok(request)
}

/// Test-only fixture support for asserting the exact PRODUCTION upgrade-request
/// shape on the wire. Shared by the AssemblyAI and Gemini production-path
/// regression tests (audio-graph-7086 / review B1+B2) so the header-capturing
/// server exists exactly once.
#[cfg(test)]
pub(crate) mod test_support {
    /// URI + lowercased header `(name, value)` pairs captured from the
    /// client's WebSocket upgrade request.
    pub(crate) type CapturedHandshake = (String, Vec<(String, String)>);

    /// Bind a local listener, accept ONE WebSocket handshake, and capture the
    /// client's upgrade request (URI + headers). Returns the bound address and
    /// a `JoinHandle` resolving to the captured handshake once the server side
    /// completes.
    ///
    /// If the client request is missing any of the five mandatory upgrade
    /// headers the handshake never completes and the join panics — which is
    /// exactly the regression the callers pin.
    pub(crate) async fn spawn_header_capturing_ws_server() -> (
        std::net::SocketAddr,
        tokio::task::JoinHandle<CapturedHandshake>,
    ) {
        use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local websocket server");
        let addr = listener.local_addr().expect("local addr");

        let handle = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept websocket");
            let mut captured: Option<CapturedHandshake> = None;
            // The closure signature (including the large `ErrorResponse` Err
            // variant) is dictated by tungstenite's `Callback` trait; it cannot
            // be boxed or shrunk on our side. Test-only code.
            #[allow(clippy::result_large_err)]
            let callback = |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
                let uri = req.uri().to_string();
                let headers = req
                    .headers()
                    .iter()
                    .map(|(name, value)| {
                        (
                            name.as_str().to_ascii_lowercase(),
                            String::from_utf8_lossy(value.as_bytes()).into_owned(),
                        )
                    })
                    .collect::<Vec<_>>();
                captured = Some((uri, headers));
                Ok(resp)
            };
            let _ws = tokio_tungstenite::accept_hdr_async(stream, callback)
                .await
                .expect("server completes websocket handshake with production request");
            captured.expect("handshake callback captured the client request")
        });

        (addr, handle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_tungstenite::tungstenite::http::header;

    /// The five headers `tungstenite::handshake::client::generate_request` hard-
    /// requires. If any is absent the connect fails with
    /// `Protocol(InvalidHeader("sec-websocket-key"))` before any network I/O.
    const MANDATORY_WS_HEADERS: [&str; 5] = [
        "host",
        "connection",
        "upgrade",
        "sec-websocket-version",
        "sec-websocket-key",
    ];

    #[test]
    fn builds_request_with_mandatory_ws_headers_and_auth() {
        // Obviously-fake sentinel; never a real credential.
        let key = "test-key-not-real";
        let request = build_ws_upgrade_request(
            "wss://example.com/v1/stream?foo=bar",
            [
                (header::AUTHORIZATION, HeaderValue::from_str(key).unwrap()),
                (
                    HeaderName::from_static("x-goog-api-key"),
                    HeaderValue::from_str(key).unwrap(),
                ),
            ],
        )
        .expect("request builds");

        let headers = request.headers();
        for mandatory in MANDATORY_WS_HEADERS {
            assert!(
                headers.contains_key(mandatory),
                "production upgrade request is missing mandatory `{mandatory}` header"
            );
        }
        // The mandatory headers must carry usable values, not just be present.
        assert_eq!(
            headers
                .get("sec-websocket-version")
                .and_then(|v| v.to_str().ok()),
            Some("13")
        );
        assert!(
            headers
                .get("sec-websocket-key")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|k| !k.is_empty()),
            "sec-websocket-key must be generated and non-empty"
        );

        // The layered auth/content headers are present with the exact values.
        assert_eq!(
            headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok()),
            Some(key)
        );
        assert_eq!(
            headers.get("x-goog-api-key").and_then(|v| v.to_str().ok()),
            Some(key)
        );

        // The key must never be smuggled into the URL / query string.
        assert!(
            !request.uri().to_string().contains(key),
            "credential must not appear in the request URI"
        );
        assert_eq!(request.uri().query(), Some("foo=bar"));
    }

    #[test]
    fn rejects_invalid_url() {
        let err = build_ws_upgrade_request("not a url", Vec::<(HeaderName, HeaderValue)>::new())
            .expect_err("an unparseable URL must fail request construction");
        assert!(err.contains("Failed to build WebSocket request"), "{err}");
    }

    /// A peer that accepts the TCP connection but never completes the WebSocket
    /// upgrade handshake must NOT hang the connect forever — the bounded connect
    /// has to abandon it as a synthetic `Io(TimedOut)` so the caller's error path
    /// (and reconnect ladder) runs. Uses a short real deadline against a server
    /// that accepts the TCP connect but never sends the `101` upgrade response,
    /// so the connect future parks on the stalled handshake read until the
    /// deadline fires.
    #[tokio::test]
    async fn connect_async_bounded_times_out_on_stalled_handshake() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local listener");
        let addr = listener.local_addr().expect("local addr");

        // Accept the TCP connection but never respond, holding the socket open
        // so the client parks on the upgrade-response read.
        let server = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.expect("accept");
            std::future::pending::<()>().await;
        });

        let url = format!("ws://{addr}");
        let result = connect_async_with_deadline(url.as_str(), Duration::from_millis(150)).await;
        server.abort();

        match result {
            Err(WsError::Io(io)) => {
                assert_eq!(
                    io.kind(),
                    std::io::ErrorKind::TimedOut,
                    "stalled handshake must surface as a TimedOut Io error, got: {io}"
                );
            }
            Err(other) => panic!("expected Io(TimedOut), got a different error: {other:?}"),
            Ok(_) => panic!("a stalled handshake must not connect successfully"),
        }
    }

    const FRESH_RUSTLS_CHILD_ENV: &str = "AUDIOGRAPH_WS_FRESH_RUSTLS_CHILD";

    /// A `wss://` connect must install a process-default rustls provider and
    /// fail as an ordinary TLS/I/O error rather than panicking, even in a fresh
    /// process where no earlier test has installed a `CryptoProvider` (#716).
    ///
    /// Runs the connect check in a child process of the current test binary so
    /// sibling tests in the same `cargo test` run cannot mask a missing
    /// `ensure_rustls_crypto_provider()` call.
    #[test]
    fn wss_connect_uses_a_rustls_provider_instead_of_panicking() {
        let exe = std::env::current_exe().expect("locate current test binary");
        let output = std::process::Command::new(exe)
            .env(FRESH_RUSTLS_CHILD_ENV, "1")
            .args([
                "--exact",
                "ws_request::tests::wss_connect_installs_rustls_provider_child",
                "--ignored",
                "--test-threads=1",
                "--nocapture",
            ])
            .output()
            .expect("spawn fresh-process rustls regression check");

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "fresh-process wss connect check failed (status: {:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
            output.status,
        );
        assert!(
            stdout.contains("1 passed"),
            "fresh-process helper filter must actually run the child test\nstdout:\n{stdout}\nstderr:\n{stderr}",
        );
    }

    /// Child-process body for [`wss_connect_uses_a_rustls_provider_instead_of_panicking`].
    #[tokio::test]
    #[ignore = "subprocess helper invoked by wss_connect_uses_a_rustls_provider_instead_of_panicking"]
    async fn wss_connect_installs_rustls_provider_child() {
        if std::env::var_os(FRESH_RUSTLS_CHILD_ENV).is_some() {
            assert!(
                rustls::crypto::CryptoProvider::get_default().is_none(),
                "fresh child process must start without a pre-installed rustls CryptoProvider"
            );
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local listener");
        let addr = listener.local_addr().expect("local addr");

        // Accept the TCP connection and close it, so the client TLS handshake
        // fails with an I/O error once the rustls config has been built.
        let mut server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            drop(stream);
        });

        let url = format!("wss://{addr}");
        let result = connect_async_with_deadline(url.as_str(), Duration::from_secs(5)).await;
        match tokio::time::timeout(Duration::from_secs(2), &mut server).await {
            Ok(join_result) => join_result.expect("server task"),
            Err(_) => {
                server.abort();
                panic!("local TLS test server timed out waiting for client connection to {addr}");
            }
        }

        assert!(
            result.is_err(),
            "a peer that closes before the TLS handshake must not connect"
        );
        assert!(
            rustls::crypto::CryptoProvider::get_default().is_some(),
            "the WebSocket connect path must leave a process-default rustls provider installed"
        );
    }
}
