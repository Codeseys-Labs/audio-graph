use http::Uri;
use hyper_util::client::proxy::matcher::{Intercept, Matcher};
use reqwest::Proxy as HttpProxy;
use reqwest::{NoProxy, Url};
use sha2::{Digest, Sha256};

/// The inputs consumed by hyper-util 0.1.20's system matcher. Keep secrets
/// out of Debug and logs. The cache key holds only their digest.
#[derive(Default)]
pub(super) struct ProxyPolicy {
    pub(super) http: String,
    pub(super) https: String,
    pub(super) all: String,
    pub(super) no: String,
}

impl ProxyPolicy {
    pub(super) fn capture() -> Self {
        // The pinned matcher disables *all* routes when REQUEST_METHOD exists.
        if std::env::var_os("REQUEST_METHOD").is_some() {
            return Self::default();
        }
        let env = |upper, lower| {
            std::env::var(upper)
                .or_else(|_| std::env::var(lower))
                .unwrap_or_default()
        };
        let policy = Self {
            all: env("ALL_PROXY", "all_proxy"),
            http: env("HTTP_PROXY", "http_proxy"),
            https: env("HTTPS_PROXY", "https_proxy"),
            no: env("NO_PROXY", "no_proxy"),
        };
        #[cfg(any(windows, target_os = "macos"))]
        let policy = policy.with_native_settings();
        policy
    }

    #[cfg(windows)]
    fn with_native_settings(mut self) -> Self {
        if let Ok(key) = windows_registry::CURRENT_USER
            .open(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings")
            && key.get_u32("ProxyEnable").unwrap_or(0) != 0
        {
            if let Ok(server) = key.get_string("ProxyServer") {
                if self.http.is_empty() {
                    self.http = server.clone();
                }
                if self.https.is_empty() {
                    self.https = server;
                }
            }
            if self.no.is_empty()
                && let Ok(list) = key.get_string("ProxyOverride")
            {
                self.no = list
                    .split(';')
                    .map(str::trim)
                    .collect::<Vec<_>>()
                    .join(",")
                    .replace("*.", "");
            }
        }
        self
    }

    #[cfg(target_os = "macos")]
    fn with_native_settings(mut self) -> Self {
        use system_configuration::core_foundation::{number::CFNumber, string::CFString};
        use system_configuration::dynamic_store::SCDynamicStoreBuilder;

        if let Some(settings) = SCDynamicStoreBuilder::new("AudioGraph HTTP")
            .build()
            .and_then(|store| store.get_proxies())
        {
            let number = |key: &str| {
                settings
                    .find(CFString::new(key))?
                    .downcast::<CFNumber>()?
                    .to_i32()
            };
            for (value, enable, host, port) in [
                (&mut self.http, "HTTPEnable", "HTTPProxy", "HTTPPort"),
                (&mut self.https, "HTTPSEnable", "HTTPSProxy", "HTTPSPort"),
            ] {
                if value.is_empty()
                    && number(enable) == Some(1)
                    && let Some(host) = settings
                        .find(CFString::new(host))
                        .and_then(|v| v.downcast::<CFString>())
                {
                    *value = match number(port) {
                        Some(port) => format!("{host}:{port}"),
                        None => host.to_string(),
                    };
                }
            }
        }
        self
    }

    pub(super) fn stamp(&self) -> [u8; 32] {
        let mut hash = Sha256::new();
        for field in [&self.http, &self.https, &self.all, &self.no] {
            hash.update((field.len() as u64).to_le_bytes());
            hash.update(field.as_bytes());
        }
        hash.finalize().into()
    }

    /// Resolve the two scheme routes *before* bypass matching. Each explicit
    /// reqwest rule then uses the pinned matcher's NoProxy parser on every hop.
    pub(super) fn proxies(&self) -> Option<Vec<HttpProxy>> {
        let routes = self.matcher("");
        let mut proxies = Vec::new();
        for (dst, rule) in [
            (
                "http://unused.invalid",
                HttpProxy::http::<Url> as fn(_) -> _,
            ),
            ("https://unused.invalid", HttpProxy::https::<Url>),
        ] {
            if let Some(route) = routes.intercept(&Uri::from_static(dst)) {
                let url = proxy_url(&route)?;
                let mut proxy = rule(url).ok()?.no_proxy(NoProxy::from_string(&self.no));
                if let Some(auth) = route.basic_auth() {
                    proxy = proxy.custom_http_auth(auth.clone());
                }
                proxies.push(proxy);
            }
        }
        Some(proxies)
    }

    fn matcher(&self, bypass: &str) -> Matcher {
        Matcher::builder()
            .http(&self.http)
            .https(&self.https)
            .all(&self.all)
            .no(bypass)
            .build()
    }
}

/// System proxies use http::Uri; explicit reqwest proxies pass through Url.
/// Fall back to an uncached system client if that conversion changes the
/// route or SOCKS credentials. HTTP Basic auth is carried as the exact header.
fn proxy_url(route: &Intercept) -> Option<Url> {
    let mut url = Url::parse(&route.uri().to_string()).ok()?;
    if url.scheme().starts_with("socks") && url.port().is_none() {
        // reqwest's IntoProxy would silently insert port 1080.
        return None;
    }
    if let Some((user, pass)) = route.raw_auth() {
        use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
        let encoded = |s: &str| utf8_percent_encode(s, NON_ALPHANUMERIC).to_string();
        url.set_username(&encoded(user)).ok()?;
        url.set_password(Some(&encoded(pass))).ok()?;
    }
    let actual = Matcher::builder()
        .all(url.as_str())
        .build()
        .intercept(&Uri::from_static("http://unused.invalid"))?;
    let before = route.uri();
    let after = actual.uri();
    // Url elides default HTTP ports. The connector chooses the same port
    // when it receives the normalized URI.
    let default_port_elided = matches!(
        (before.scheme_str(), before.port_u16()),
        (Some("http"), Some(80)) | (Some("https"), Some(443))
    ) && after.port().is_none()
        && before.scheme() == after.scheme()
        && before.host() == after.host()
        && before.path_and_query() == after.path_and_query();
    ((before == after || default_port_elided) && actual.raw_auth() == route.raw_auth())
        .then_some(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_agrees_with_the_locked_system_matcher() {
        const CHILD: &str = "AUDIOGRAPH_TEST_PROXY_MATCHER";
        if std::env::var_os(CHILD).is_none() {
            // Give each process immutable inputs. With no environment
            // overrides, both matchers also read this machine's native settings.
            let cases: &[&[(&str, &str)]] = &[
                &[],
                &[
                    ("all_proxy", "u:p%40ss@fallback.invalid:8080"),
                    ("HTTPS_PROXY", "socks5h://u:p%2540@secure.invalid:1080"),
                    ("NO_PROXY", ".internal,192.0.2.0/24,::1"),
                ],
                &[
                    ("http_proxy", "lower.invalid:8080"),
                    ("HTTP_PROXY", "upper.invalid:8081"),
                    ("HTTPS_PROXY", "bad uri"),
                    ("ALL_PROXY", "proxy.invalid:8082"),
                    ("no_proxy", "*"),
                    ("NO_PROXY", "other.invalid"),
                ],
                &[
                    ("http_proxy", "lower.invalid:8080"),
                    ("HTTP_PROXY", ""),
                    ("ALL_PROXY", "proxy.invalid:8082"),
                    ("NO_PROXY", "*"),
                ],
                &[
                    ("HTTP_PROXY", "proxy.invalid:8080"),
                    ("ALL_PROXY", "proxy.invalid:8081"),
                    ("REQUEST_METHOD", ""),
                ],
            ];
            for (index, vars) in cases.iter().enumerate() {
                let mut child = std::process::Command::new(std::env::current_exe().unwrap());
                child
                    .args(["--exact", std::thread::current().name().unwrap()])
                    .env(CHILD, "1");
                child.env_remove("REQUEST_METHOD");
                for key in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY"] {
                    child.env_remove(key).env_remove(key.to_ascii_lowercase());
                }
                let output = child.envs(vars.iter().copied()).output().unwrap();
                assert!(
                    output.status.success()
                        && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                    "matcher case {index}"
                );
            }
            return;
        }
        let policy = ProxyPolicy::capture();
        let captured = policy.matcher(&policy.no);
        let system = Matcher::from_system();
        for scheme in ["http", "https"] {
            for host in [
                "public.invalid",
                "sub.internal",
                "other.invalid",
                "192.0.2.1",
                "[::1]",
            ] {
                let dst = format!("{scheme}://{host}/item").parse().unwrap();
                let same = match (system.intercept(&dst), captured.intercept(&dst)) {
                    (Some(a), Some(b)) => {
                        a.uri() == b.uri()
                            && a.basic_auth() == b.basic_auth()
                            && a.raw_auth() == b.raw_auth()
                    }
                    (None, None) => true,
                    _ => false,
                };
                assert!(same, "matcher differed for {dst}");
            }
        }
    }

    #[test]
    fn explicit_url_must_preserve_the_native_route_and_socks_credentials() {
        let route = |value: &str| {
            Matcher::builder()
                .all(value)
                .build()
                .intercept(&Uri::from_static("https://test.invalid"))
                .unwrap()
        };
        assert!(proxy_url(&route("socks5h://u:p%2540@proxy.invalid:1080")).is_some());
        assert!(proxy_url(&route("socks5h://proxy.invalid")).is_none());
        assert!(proxy_url(&route("http://127.1:3128")).is_none());
        for value in [
            "proxy.invalid:80",
            "http://proxy.invalid:80",
            "https://proxy.invalid:443",
        ] {
            assert!(proxy_url(&route(value)).is_some(), "{value}");
        }
    }
}
