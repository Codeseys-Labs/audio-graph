//! The HTTP clients that were `reqwest::blocking` clients until #717 part 2,
//! all built by [`build`].
//!
//! A `reqwest::blocking::Client` runs a Tokio runtime of its own on a hidden
//! thread, and panics when it is built, used or dropped inside another
//! runtime (#516). Every client here is an async `reqwest::Client`. A
//! synchronous caller on a dedicated worker or Rayon thread waits with
//! [`crate::shared_runtime::block_on`]; async code awaits it.
//!
//! One [`ClientSpec`] per policy, because the sites differ in redirect policy,
//! proxy and connect timeout and none of those can be set per request:
//!
//! | Spec | Used by | Redirects | Proxy | Connect timeout |
//! |---|---|---|---|---|
//! | [`ClientSpec::LlmJob`] | `ApiClient`, `OpenRouterClient` | none followed by reqwest; `send_admitted` follows a same-origin 307/308 itself | system proxy, none for a loopback endpoint | 10 s |
//! | [`ClientSpec::CloudAsrUpload`] | `asr::cloud::transcribe_segment` | reqwest's default (10 hops); with a key, none to another origin | system proxy | none |
//! | [`ClientSpec::ModelDownload`] | `models` | reqwest's default (10 hops) | system proxy | 10 s |
//!
//! Each LLM client owns its admitted configuration. For transfers the process
//! owns three lazy pools: keyed uploads, anonymous uploads, and downloads.
//! Each upload or install borrows a cheap client clone. An endpoint change
//! selects reqwest's pool for that scheme and authority. The keyed redirect
//! policy admits only the initial origin of the current request chain, and
//! the request supplies its own bearer header, including after key rotation.
//! A change to proxy settings (environment or native configuration) or connect
//! timeout replaces the policy's cached client on acquisition. Existing
//! transfers finish with the settings they acquired.
//!
//! Timeouts that are not client settings are kept where the blocking client
//! applied them: an LLM request carries its own (`send_admitted` sets it per
//! request, as before); the upload and the download wait for each phase with
//! `tokio::time::timeout`, as the blocking client's own wait did.

use std::time::Duration;

mod pool;
#[cfg(test)]
pub(crate) mod test_server;

/// What one client is for, and so how it is built.
pub(crate) enum ClientSpec {
    /// The client an LLM job, or a blocking-surface call, sends a chat
    /// completion from. Hardened by [`crate::llm::http_diag::job_client_builder`]:
    /// no automatic redirect and no implicit retry. A loopback endpoint (#698)
    /// also uses no proxy.
    ///
    /// `request_timeout` is the client's default; every request
    /// `send_admitted` makes sets its own, the time left in its chain.
    LlmJob {
        connect_timeout: Duration,
        request_timeout: Duration,
        loopback: bool,
        default_headers: reqwest::header::HeaderMap,
    },
    /// The client one cloud ASR upload is sent from. With a credential, a
    /// redirect to another origin is not followed: reqwest would drop the
    /// `Authorization` header there, and the audio would still go.
    CloudAsrUpload { credentialed: bool },
    /// The client one model download is fetched with. Model hosts answer with
    /// redirects to their CDN, which are followed.
    ModelDownload { connect_timeout: Duration },
}

/// Build the client for `spec`.
pub(crate) fn build(spec: ClientSpec) -> reqwest::Result<reqwest::Client> {
    match spec {
        ClientSpec::LlmJob {
            connect_timeout,
            request_timeout,
            loopback,
            default_headers,
        } => {
            let builder = crate::llm::http_diag::job_client_builder()
                .connect_timeout(connect_timeout)
                .timeout(request_timeout)
                .default_headers(default_headers);
            if loopback {
                crate::llm::http_diag::loopback_async_builder(builder)
            } else {
                builder
            }
            .build()
        }
        ClientSpec::CloudAsrUpload { credentialed: true } => {
            static KEYED: pool::Slot = pool::Slot::new();
            KEYED.client(None, || {
                reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::custom(|attempt| {
                        // The first URL is the initial request of this chain.
                        if attempt
                            .previous()
                            .first()
                            .is_some_and(|initial| initial.origin() == attempt.url().origin())
                        {
                            reqwest::redirect::Policy::default().redirect(attempt)
                        } else {
                            attempt.stop()
                        }
                    }))
                    .build()
            })
        }
        ClientSpec::CloudAsrUpload {
            credentialed: false,
        } => {
            static ANONYMOUS: pool::Slot = pool::Slot::new();
            ANONYMOUS.client(None, || reqwest::Client::builder().build())
        }
        ClientSpec::ModelDownload { connect_timeout } => {
            static DOWNLOAD: pool::Slot = pool::Slot::new();
            DOWNLOAD.client(Some(connect_timeout), || {
                reqwest::Client::builder()
                    .connect_timeout(connect_timeout)
                    .build()
            })
        }
    }
}

// ---------------------------------------------------------------------------
// Model download
// ---------------------------------------------------------------------------

/// The asynchronous model download client used by [`crate::models`].
///
/// It keeps the blocking client's timeouts: the response headers must arrive
/// within `read_timeout` of the send, and each read of the body must return
/// within `read_timeout`. Its errors read as the blocking client's did.
pub(crate) struct DownloadClient {
    client: reqwest::Client,
    read_timeout: Duration,
}

impl DownloadClient {
    pub(crate) fn new(client: reqwest::Client, read_timeout: Duration) -> Self {
        Self {
            client,
            read_timeout,
        }
    }

    /// Send a GET for `url` and wait for its response headers.
    #[cfg(test)]
    pub(crate) async fn get(&self, url: &str) -> Result<DownloadResponse, DownloadError> {
        self.get_from(url, 0).await
    }

    pub(crate) async fn get_from(
        &self,
        url: &str,
        offset: u64,
    ) -> Result<DownloadResponse, DownloadError> {
        let read_timeout = self.read_timeout;
        let mut request = self
            .client
            .get(url)
            .header(reqwest::header::ACCEPT_ENCODING, "identity");
        if offset > 0 {
            request = request.header(reqwest::header::RANGE, format!("bytes={offset}-"));
        }
        // The URL the blocking client named in its timeout error: the one
        // requested, as reqwest parsed it.
        let requested = reqwest::Url::parse(url).ok();
        let response = tokio::time::timeout(read_timeout, request.send()).await;
        match response {
            Ok(Ok(response)) => Ok(DownloadResponse {
                content_length: response.content_length(),
                response: Some(response),
                body: None,
                pending: bytes::Bytes::new(),
                read_timeout,
            }),
            Ok(Err(error)) => Err(DownloadError::Http(error)),
            Err(_) => Err(DownloadError::HeadersTimedOut(requested)),
        }
    }
}

/// Why a download produced no response, or an error status.
#[derive(Debug)]
pub(crate) enum DownloadError {
    Http(reqwest::Error),
    /// No response headers within the read timeout. `None` when the URL did
    /// not parse, which reqwest reports before any timeout can run.
    HeadersTimedOut(Option<reqwest::Url>),
}

impl DownloadError {
    #[cfg(test)]
    pub(crate) fn status(&self) -> Option<reqwest::StatusCode> {
        match self {
            Self::Http(error) => error.status(),
            Self::HeadersTimedOut(_) => None,
        }
    }
}

impl std::fmt::Display for DownloadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Http(error) => std::fmt::Display::fmt(error, f),
            // What the blocking client's `send` returned at its timeout.
            Self::HeadersTimedOut(Some(url)) => {
                write!(f, "error sending request for url ({url})")
            }
            Self::HeadersTimedOut(None) => f.write_str("error sending request"),
        }
    }
}

impl std::error::Error for DownloadError {}

/// A streamed download response.
///
/// The body is read as the blocking client read it: the frames of
/// `reqwest::Body::wrap` over the response body, so a transfer cut off
/// part-way fails with the same error ("request or response body error").
/// `Response::chunk` would report it as a decode error instead.
pub(crate) struct DownloadResponse {
    /// Until the first read, which turns it into `body`.
    response: Option<reqwest::Response>,
    body: Option<reqwest::Body>,
    content_length: Option<u64>,
    /// What the last frame had left after the last read.
    pending: bytes::Bytes,
    read_timeout: Duration,
}

impl std::fmt::Debug for DownloadResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DownloadResponse")
            .field("response", &self.response)
            .field("content_length", &self.content_length)
            .finish_non_exhaustive()
    }
}

impl DownloadResponse {
    pub(crate) fn header(&self, key: reqwest::header::HeaderName) -> Option<&str> {
        self.response.as_ref()?.headers().get(key)?.to_str().ok()
    }

    pub(crate) fn status(&self) -> reqwest::StatusCode {
        self.response
            .as_ref()
            .expect("the status is read before the body")
            .status()
    }

    pub(crate) fn content_length(&self) -> Option<u64> {
        self.content_length
    }

    /// This response, or the error a non-2xx status is.
    pub(crate) fn error_for_status(mut self) -> Result<Self, DownloadError> {
        let Some(response) = self.response.take() else {
            // The body is being read, so the status was already accepted.
            return Ok(self);
        };
        match response.error_for_status() {
            Ok(response) => {
                self.response = Some(response);
                Ok(self)
            }
            Err(error) => Err(DownloadError::Http(error)),
        }
    }
}

/// The error a body read that timed out returns. Reads as the blocking
/// client's did (`reqwest`'s decode error).
#[derive(Debug)]
struct BodyReadTimedOut;

impl std::fmt::Display for BodyReadTimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("error decoding response body")
    }
}

impl std::error::Error for BodyReadTimedOut {}

impl DownloadResponse {
    pub(crate) async fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.pending.is_empty() {
            if let Some(response) = self.response.take() {
                self.body = Some(http::Response::<reqwest::Body>::from(response).into_body());
            }
            let Some(body) = self.body.as_mut() else {
                return Ok(0);
            };
            let next = tokio::time::timeout(self.read_timeout, next_data(body)).await;
            match next {
                Ok(Ok(Some(data))) => self.pending = data,
                Ok(Ok(None)) => return Ok(0),
                // Both as the blocking client's `Read` returned them: an
                // `Other` I/O error around the body's error, or around its
                // decode-timeout error.
                Ok(Err(error)) => return Err(std::io::Error::other(error)),
                Err(_) => return Err(std::io::Error::other(BodyReadTimedOut)),
            }
        }
        let n = buf.len().min(self.pending.len());
        buf[..n].copy_from_slice(&self.pending.split_to(n));
        Ok(n)
    }
}

/// The next non-empty data frame of `body`, skipping trailers and empty
/// frames, or `None` at its end.
async fn next_data(body: &mut reqwest::Body) -> reqwest::Result<Option<bytes::Bytes>> {
    use http_body::Body as _;

    loop {
        let frame = std::future::poll_fn(|cx| std::pin::Pin::new(&mut *body).poll_frame(cx)).await;
        match frame {
            None => return Ok(None),
            Some(Err(error)) => return Err(error),
            Some(Ok(frame)) => {
                if let Ok(data) = frame.into_data()
                    && !data.is_empty()
                {
                    return Ok(Some(data));
                }
            }
        }
    }
}
