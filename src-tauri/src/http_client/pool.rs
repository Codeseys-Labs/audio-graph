//! A slot owns one transfer policy's current reqwest pool. Reqwest snapshots
//! its system proxy matcher at construction, including rules for redirect
//! destinations. Compare the inputs to that matcher, rather than only the
//! route to the initial URL. Reqwest itself still interprets those inputs.
use reqwest::Client;
use sha2::{Digest, Sha256};
use std::sync::Mutex;
use std::time::Duration;

type ProxyStamp = [u8; 32];

pub(super) struct Slot(Mutex<Option<Entry>>);

struct Entry {
    proxy: ProxyStamp,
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
        build: impl FnOnce() -> reqwest::Result<Client>,
    ) -> reqwest::Result<Client> {
        self.acquire(
            connect_timeout,
            || proxy_stamp(|key| std::env::var_os(key)),
            build,
        )
    }

    fn acquire(
        &self,
        connect_timeout: Option<Duration>,
        observe: impl Fn() -> Option<ProxyStamp>,
        build: impl FnOnce() -> reqwest::Result<Client>,
    ) -> reqwest::Result<Client> {
        // No network request or response read holds this lock.
        let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let before = observe();
        if let (Some(proxy), Some(entry)) = (&before, slot.as_ref())
            && *proxy == entry.proxy
            && connect_timeout == entry.connect_timeout
        {
            return Ok(entry.client.clone());
        }
        *slot = None;
        let client = build()?;
        // Cache only when both observations agree. If settings moved while
        // reqwest was building, use its ordinary client for this transfer.
        if let Some(proxy) = before
            && Some(proxy) == observe()
        {
            *slot = Some(Entry {
                proxy,
                connect_timeout,
                client: client.clone(),
            });
        }
        Ok(client)
    }
}

// Length-frame each value, distinguishing unset from empty. The cache retains
// only the digest, even when a proxy URL contains credentials.
fn field(hash: &mut Sha256, bytes: Option<&[u8]>) {
    match bytes {
        Some(value) => {
            hash.update((value.len() as u64).to_le_bytes());
            hash.update(value);
        }
        None => hash.update(u64::MAX.to_le_bytes()),
    }
}

fn proxy_stamp(read_env: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<ProxyStamp> {
    let mut hash = Sha256::new();
    // Inputs to hyper-util 0.1.20's system matcher, as used by reqwest 0.13.
    for name in [
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "NO_PROXY",
        "no_proxy",
        "REQUEST_METHOD",
    ] {
        let value = read_env(name);
        field(&mut hash, value.as_deref().map(|v| v.as_encoded_bytes()));
    }
    #[cfg(windows)]
    {
        let settings = windows_registry::CURRENT_USER
            .open(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings")
            .ok();
        let enabled = settings
            .as_ref()
            .and_then(|key| key.get_u32("ProxyEnable").ok())
            .unwrap_or(0);
        hash.update(enabled.to_le_bytes());
        if enabled != 0 {
            for name in ["ProxyServer", "ProxyOverride"] {
                let value = settings.as_ref()?.get_string(name).ok();
                field(&mut hash, value.as_deref().map(str::as_bytes));
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        use system_configuration::core_foundation::{number::CFNumber, string::CFString};
        use system_configuration::dynamic_store::SCDynamicStoreBuilder;
        let store = SCDynamicStoreBuilder::new("AudioGraph HTTP").build()?;
        if let Some(settings) = store.get_proxies() {
            // The locked matcher reads these six global HTTP(S) properties.
            // Scoped network dictionaries can change independently.
            for key in ["HTTPEnable", "HTTPPort", "HTTPSEnable", "HTTPSPort"] {
                let value = settings
                    .find(CFString::new(key))
                    .and_then(|v| v.downcast::<CFNumber>())
                    .and_then(|n| n.to_i32())
                    .map(i32::to_le_bytes);
                field(&mut hash, value.as_ref().map(|b| b.as_slice()));
            }
            for key in ["HTTPProxy", "HTTPSProxy"] {
                let value = settings
                    .find(CFString::new(key))
                    .and_then(|v| v.downcast::<CFString>())
                    .map(|s| s.to_string());
                field(&mut hash, value.as_deref().map(str::as_bytes));
            }
        }
    }
    Some(hash.finalize().into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_client::test_server::{Server, ok};
    use crate::http_client::{ClientSpec, build};

    async fn body(client: Client, url: &str) -> String {
        client
            .get(url)
            .timeout(Duration::from_secs(5))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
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
            let observe = || {
                proxy_stamp(|key| match key {
                    "HTTP_PROXY" => Some(proxy.into()),
                    "NO_PROXY" => Some(bypass.into()),
                    _ => None,
                })
            };
            slot.acquire(None, observe, || {
                Client::builder()
                    .proxy(
                        reqwest::Proxy::http(proxy)?
                            .no_proxy(reqwest::NoProxy::from_string(bypass)),
                    )
                    .build()
            })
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
                    child.env(name, &proxy.url);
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
                assert_eq!(proxy.requests().len(), 3);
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
            #[cfg(windows)]
            {
                // Windows supports changing the process environment with other
                // threads running. This child owns its environment. Exercise
                // the production discovery path while the old socket is warm.
                let replacement = Server::start(|_| ok("replacement proxy")).await;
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
