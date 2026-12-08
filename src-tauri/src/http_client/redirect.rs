use reqwest::{Method, Request, RequestBuilder, Response, StatusCode, Url, header};

#[derive(Debug, thiserror::Error)]
pub(crate) enum TransferError {
    #[error(transparent)]
    Http(#[from] reqwest::Error),
    #[error("error following redirect for url ({0})")]
    TooManyRedirects(Url),
}

/// Send a model GET or a streaming multipart ASR POST on its acquired client.
/// Each hop enters reqwest as a new request so its connector and forward-proxy
/// headers both use that hop's destination. Callers time the entire chain.
pub(crate) async fn send_transfer(
    initial: RequestBuilder,
    same_origin_only: bool,
) -> Result<Response, TransferError> {
    let (client, request) = initial.build_split();
    let mut request = request?;
    request.headers_mut().remove(header::PROXY_AUTHORIZATION);
    // Only application headers needed by a redirected GET survive. A new GET
    // never inherits multipart framing or headers installed by the transport.
    let mut headers = header::HeaderMap::new();
    for name in [
        header::RANGE,
        header::ACCEPT_ENCODING,
        header::AUTHORIZATION,
    ] {
        if let Some(value) = request.headers().get(&name) {
            headers.insert(name, value.clone());
        }
    }
    let mut redirects_left = 10;
    loop {
        let was_get = request.method() == Method::GET;
        let response = client.execute(request).await?;
        let follow = match response.status() {
            StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND | StatusCode::SEE_OTHER => true,
            // reqwest's multipart stream cannot be replayed on a 307/308.
            StatusCode::TEMPORARY_REDIRECT | StatusCode::PERMANENT_REDIRECT => was_get,
            _ => false,
        };
        if !follow {
            return Ok(response);
        }
        let previous = response.url();
        let Some(mut next) = response
            .headers()
            .get(header::LOCATION)
            .and_then(|value| std::str::from_utf8(value.as_bytes()).ok())
            .and_then(|location| previous.join(location).ok())
            .filter(|url| url.as_str().parse::<http::Uri>().is_ok())
        else {
            return Ok(response);
        };
        if previous.origin() != next.origin() {
            if same_origin_only {
                return Ok(response);
            }
            headers.remove(header::AUTHORIZATION);
        }
        if redirects_left == 0 {
            return Err(TransferError::TooManyRedirects(previous.clone()));
        }
        redirects_left -= 1;
        // A Location may name a destination, never authorize a new origin
        // credential. Preserve reqwest's sanitized Referer and downgrade rule.
        let _ = next.set_username("");
        let _ = next.set_password(None);
        next.set_fragment(None);
        if previous.scheme() == "https" && next.scheme() == "http" {
            headers.remove(header::REFERER);
        } else {
            let mut referer = previous.clone();
            let _ = referer.set_username("");
            let _ = referer.set_password(None);
            referer.set_fragment(None);
            if let Ok(value) = referer.as_str().parse() {
                headers.insert(header::REFERER, value);
            }
        }
        request = Request::new(Method::GET, next);
        *request.headers_mut() = headers.clone();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_client::test_server::{Server, ok};

    fn direct_client() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap()
    }

    #[tokio::test]
    async fn downloads_follow_ten_redirects_and_stop_at_the_limit() {
        let host = Server::start(|request| {
            let count: u32 = request.target.trim_start_matches('/').parse().unwrap();
            if count == 0 {
                ok("done")
            } else {
                format!(
                    "HTTP/1.1 308 Permanent Redirect\r\nLocation: {}\r\nContent-Length: 0\r\n\r\n",
                    count - 1
                )
            }
        })
        .await;
        let client = direct_client();
        let get = |count| send_transfer(client.get(format!("{}/{count}", host.url)), false);
        assert_eq!(get(10).await.unwrap().text().await.unwrap(), "done");
        assert!(matches!(
            get(11).await,
            Err(TransferError::TooManyRedirects(_))
        ));
        assert_eq!(host.requests().len(), 22);
    }

    #[tokio::test]
    async fn a_method_preserving_redirect_returns_the_multipart_upload_response() {
        for status in [307, 308] {
            let host = Server::start(move |_| {
                format!(
                    "HTTP/1.1 {status} Redirect\r\nLocation: /upload\r\nContent-Length: 0\r\n\r\n"
                )
            })
            .await;
            let upload = direct_client()
                .post(&host.url)
                .multipart(reqwest::multipart::Form::new().text("model", "fixture"));
            assert_eq!(send_transfer(upload, false).await.unwrap().status(), status);
            assert_eq!(host.requests().len(), 1);
        }
    }
}
