//! A slot owns one transfer policy's current reqwest connection pool.
use reqwest::{Client, ClientBuilder};
use std::sync::Mutex;
use std::time::Duration;

mod proxy;
use proxy::ProxyPolicy;

pub(super) struct Slot(Mutex<Option<Entry>>);

struct Entry {
    proxy: [u8; 32],
    connect_timeout: Option<Duration>,
    client: Client,
}

impl Slot {
    pub const fn new() -> Self {
        Self(Mutex::new(None))
    }

    pub fn client(
        &self,
        connect_timeout: Option<Duration>,
        builder: impl FnOnce() -> ClientBuilder,
    ) -> reqwest::Result<Client> {
        self.acquire(connect_timeout, ProxyPolicy::capture, builder)
    }

    fn acquire(
        &self,
        connect_timeout: Option<Duration>,
        capture: impl FnOnce() -> ProxyPolicy,
        builder: impl FnOnce() -> ClientBuilder,
    ) -> reqwest::Result<Client> {
        // No network request or response read holds this lock.
        let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let policy = capture();
        let proxy = policy.stamp();
        if let Some(entry) = slot.as_ref()
            && proxy == entry.proxy
            && connect_timeout == entry.connect_timeout
        {
            return Ok(entry.client.clone());
        }

        *slot = None;
        // Each redirect re-enters reqwest through send_transfer. This also
        // applies when reqwest has to discover its own system proxy below.
        let builder = builder().redirect(reqwest::redirect::Policy::none());
        let Some(rules) = policy.proxies() else {
            // Only an uncached client may rediscover the system policy.
            return builder.build();
        };
        let client = rules
            .into_iter()
            .fold(builder.no_proxy(), ClientBuilder::proxy)
            .build()?;
        *slot = Some(Entry {
            proxy,
            connect_timeout,
            client: client.clone(),
        });
        Ok(client)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_client::test_server::{Server, ok};
    use crate::http_client::{ClientSpec, build};

    async fn body(client: Client, url: &str) -> String {
        tokio::time::timeout(Duration::from_secs(5), async {
            crate::http_client::send_transfer(client.get(url), false)
                .await
                .unwrap()
                .text()
                .await
                .unwrap()
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn stable_a_reuses_the_captured_proxy_after_b_at_construction() {
        let a = Server::start(|_| ok("proxy A")).await;
        let b = Server::start(|_| ok("proxy B")).await;
        let slot = Slot::new();
        let ambient = std::cell::Cell::new(a.url.as_str());
        let observe = || policy(ambient.get(), "");
        let first = slot
            .acquire(None, observe, || {
                ambient.set(&b.url);
                let client = Client::builder().proxy(reqwest::Proxy::http(ambient.get()).unwrap());
                ambient.set(&a.url);
                client
            })
            .unwrap();
        let later = slot
            .acquire(None, observe, || panic!("stable A should reuse"))
            .unwrap();
        let target = "http://transfer.invalid/item";
        let first_body = body(first, target).await;
        assert_eq!(body(later, target).await, "proxy A");
        assert_eq!(first_body, "proxy A");
        let requests = a.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].peer, requests[1].peer);
        assert!(b.requests().is_empty());
    }

    fn policy(http: &str, bypass: &str) -> ProxyPolicy {
        ProxyPolicy {
            http: http.into(),
            no: bypass.into(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn an_in_flight_redirect_keeps_its_acquired_proxy_and_auth() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let a = Server::start(|_| ok("A")).await;
        let b = Server::start(|_| ok("B")).await;
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/model", origin.local_addr().unwrap());
        let cdn = "http://cdn.invalid/item";
        let slot = Slot::new();
        let acquire = |proxy: &str| {
            slot.acquire(None, || policy(proxy, "127.0.0.0/8"), Client::builder)
                .unwrap()
        };
        let a_client = acquire(&a.url.replace("://", "://u:p%40ss@"));
        assert_eq!(body(a_client.clone(), cdn).await, "A");
        let pending = tokio::spawn(async move { body(a_client, &url).await });
        let (direct, _) = tokio::time::timeout(Duration::from_secs(5), origin.accept())
            .await
            .unwrap()
            .unwrap();
        let mut direct = BufReader::new(direct);
        let mut line = String::new();
        direct.read_line(&mut line).await.unwrap();
        assert!(line.starts_with("GET /model "));
        loop {
            line.clear();
            assert_ne!(direct.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            assert!(
                !line
                    .to_ascii_lowercase()
                    .starts_with("proxy-authorization:")
            );
        }
        assert_eq!(body(acquire(&b.url), cdn).await, "B");
        let redirect =
            format!("HTTP/1.1 302 Found\r\nLocation: {cdn}\r\nContent-Length: 0\r\n\r\n");
        direct
            .get_mut()
            .write_all(redirect.as_bytes())
            .await
            .unwrap();
        assert_eq!(pending.await.unwrap(), "A");
        assert_eq!(
            a.requests()[0].proxy_authorization.as_deref(),
            Some("Basic dTpwQHNz")
        );
        assert_eq!(
            a.requests()[1].proxy_authorization.as_deref(),
            Some("Basic dTpwQHNz")
        );
        assert!(b.requests()[0].proxy_authorization.is_none());
    }

    #[tokio::test]
    async fn proxy_and_bypass_changes_replace_a_warm_pool() {
        let first = Server::start(|_| ok("first proxy")).await;
        let second = Server::start(|_| ok("second proxy")).await;
        let origin = Server::start(|_| ok("direct")).await;
        let slot = Slot::new();
        // Supply each generation's proxy settings locally. No process-wide
        // environment mutation while other tests or a resolver could read it.
        let client = |proxy: &str, bypass: &str| {
            slot.acquire(None, || policy(proxy, bypass), Client::builder)
                .unwrap()
        };
        for (proxy, bypass, expected) in [
            (&first.url, "localhost", "first proxy"),
            (&first.url, "localhost", "first proxy"),
            (&second.url, "localhost", "second proxy"),
            (&second.url, "127.0.0.1", "direct"),
        ] {
            assert_eq!(body(client(proxy, bypass), &origin.url).await, expected);
        }
        let requests = first.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].peer, requests[1].peer);
        assert_eq!(second.requests().len(), 1);
        assert_eq!(origin.requests().len(), 1);
    }

    #[test]
    fn transfer_clients_follow_system_proxy_and_resolve_bypassed_hostname_with_one_slot() {
        const CHILD: &str = "AUDIOGRAPH_TEST_TRANSFER_PROXY";
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            if std::env::var_os(CHILD).is_none() {
                let proxy = Server::start(|_| ok("proxy")).await;
                let proxy_url = proxy.url.replace("://", "://u:p%40ss@");
                let thread = std::thread::current();
                let mut child = std::process::Command::new(std::env::current_exe().unwrap());
                child
                    .args(["--exact", thread.name().unwrap()])
                    .env(CHILD, "1")
                    .env_remove("REQUEST_METHOD");
                for name in [
                    "HTTP_PROXY",
                    "http_proxy",
                    "HTTPS_PROXY",
                    "https_proxy",
                    "ALL_PROXY",
                    "all_proxy",
                ] {
                    child.env(name, &proxy_url);
                }
                child
                    .env("NO_PROXY", "localhost")
                    .env("no_proxy", "localhost");
                let output = tokio::task::spawn_blocking(move || child.output())
                    .await
                    .unwrap()
                    .unwrap();
                let stdout = String::from_utf8_lossy(&output.stdout);
                assert!(
                    output.status.success() && stdout.contains("1 passed"),
                    "{stdout}{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                let requests = proxy.requests();
                assert_eq!(requests.len(), 4);
                // The three explicit transfer clients and the ordinary
                // reqwest system client all supplied the same proxy auth.
                assert!(
                    requests
                        .iter()
                        .all(|r| r.proxy_authorization.as_deref() == Some("Basic dTpwQHNz"))
                );
                return;
            }
            let origin = Server::start(|_| ok("direct")).await;
            let hostname = origin.url.replace("127.0.0.1", "localhost");
            for spec in [
                ClientSpec::CloudAsrUpload {
                    credentialed: false,
                },
                ClientSpec::CloudAsrUpload { credentialed: true },
                ClientSpec::ModelDownload {
                    connect_timeout: Duration::from_secs(10),
                },
            ] {
                let client = build(spec).unwrap();
                assert_eq!(body(client.clone(), &origin.url).await, "proxy");
                assert_eq!(body(client, &hostname).await, "direct");
            }
            assert_eq!(origin.requests().len(), 3);
            assert!(
                origin
                    .requests()
                    .iter()
                    .all(|r| r.proxy_authorization.is_none())
            );
            // reqwest's explicit SOCKS URL would supply a missing port. Keep
            // the native system client for this transfer, outside the slot.
            let slot = Slot::new();
            let a = Server::start(|_| ok("A")).await;
            let fallback = slot
                .acquire(
                    None,
                    || ProxyPolicy {
                        https: "socks5://proxy.invalid".into(),
                        ..policy(&a.url, "")
                    },
                    Client::builder,
                )
                .unwrap();
            let manifest = Server::start(|_| {
                "HTTP/1.1 302 Found\r\nLocation: http://cdn.invalid/item\r\nContent-Length: 0\r\n\r\n".into()
            }).await;
            let manifest_url = manifest.url.replace("127.0.0.1", "localhost");
            assert_eq!(body(fallback, &manifest_url).await, "proxy");
            assert_eq!(manifest.requests().len(), 1);
            assert!(manifest.requests()[0].proxy_authorization.is_none());
            assert!(slot.0.lock().unwrap().is_none());
            let captured_a = || {
                slot.acquire(None, || policy(&a.url, ""), Client::builder)
                    .unwrap()
            };
            assert_eq!(body(captured_a(), &origin.url).await, "A");
            assert_eq!(body(captured_a(), &origin.url).await, "A");
            assert_eq!(a.requests()[0].peer, a.requests()[1].peer);
            #[cfg(windows)]
            {
                // Windows supports changing the process environment with other
                // threads running. This child owns its environment. Exercise
                // the production discovery path while the old socket is warm.
                let replacement = Server::start(|_| ok("replacement proxy")).await;
                let race = Slot::new();
                unsafe { std::env::set_var("HTTP_PROXY", &a.url) };
                let first = race
                    .acquire(None, ProxyPolicy::capture, || {
                        unsafe { std::env::set_var("HTTP_PROXY", &replacement.url) };
                        Client::builder()
                    })
                    .unwrap();
                unsafe { std::env::set_var("HTTP_PROXY", &a.url) };
                let later = race
                    .client(None, || panic!("stable A should reuse"))
                    .unwrap();
                assert_eq!(body(first, &origin.url).await, "A");
                assert_eq!(body(later, &origin.url).await, "A");
                assert!(replacement.requests().is_empty());
                unsafe { std::env::set_var("HTTP_PROXY", &replacement.url) };
                let download = || {
                    build(ClientSpec::ModelDownload {
                        connect_timeout: Duration::from_secs(10),
                    })
                    .unwrap()
                };
                assert_eq!(body(download(), &origin.url).await, "replacement proxy");
                unsafe { std::env::set_var("NO_PROXY", "127.0.0.1") };
                assert_eq!(body(download(), &origin.url).await, "direct");
                assert_eq!(replacement.requests().len(), 1);
            }
        });
    }
}
