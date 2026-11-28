use crate::{App, error::Result, storage};
use axum::Json;
use axum::{extract::State, http::StatusCode};

pub async fn index() -> Json<serde_json::Value> {
    Json(serde_json::json!({"service":"Santolv Services API", "health":"/health/live"}))
}

pub async fn health(State(s): State<App>) -> Result<StatusCode> {
    sqlx::query("SELECT 1").execute(&s.db).await?;
    storage::capacity(&s.root, 0).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Public names that reach this loopback server through Cloudflare Tunnel. Empty by default: the
/// suite is then only reachable locally. A request is treated as public only when its `Host` is one
/// of these names; only then are the tunnel's forwarding headers read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PublicHosts {
    /// Exact host names (custom domains), lowercase, without port.
    pub hosts: Vec<String>,
    /// Also accept Cloudflare quick-tunnel names (`<name>.trycloudflare.com`), which change on
    /// every start of `cloudflared tunnel --url`.
    pub quick_tunnels: bool,
}

/// Domain of Cloudflare's temporary (quick) tunnels.
pub const QUICK_TUNNEL_DOMAIN: &str = "trycloudflare.com";

impl PublicHosts {
    /// Whether `host` (a `Host` header value) names this suite through the tunnel. Public names
    /// are HTTPS on the default port, so a host with a port never matches.
    pub fn allows(&self, host: &str) -> bool {
        let host = host.to_ascii_lowercase();
        if self.hosts.contains(&host) {
            return true;
        }
        self.quick_tunnels
            && host
                .strip_suffix(QUICK_TUNNEL_DOMAIN)
                .and_then(|name| name.strip_suffix('.'))
                .is_some_and(|label| {
                    (1..=63).contains(&label.len())
                        && !label.starts_with('-')
                        && !label.ends_with('-')
                        && label
                            .bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                })
    }

    /// A custom public host name as written in the configuration: a lowercase DNS name with at
    /// least two labels, no port, no wildcard, and not a local or IP-literal name.
    pub fn valid_name(name: &str) -> bool {
        let labels: Vec<&str> = name.split('.').collect();
        name.len() <= 253
            && labels.len() >= 2
            && name.parse::<std::net::IpAddr>().is_err()
            && !matches!(name, "localhost")
            && !name.ends_with(".localhost")
            && labels.iter().all(|label| {
                (1..=63).contains(&label.len())
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            })
            && labels
                .last()
                .is_some_and(|tld| !tld.bytes().all(|b| b.is_ascii_digit()))
    }
}

/// The origin a browser used for this request, established by the security middleware from the
/// validated `Host` (and, for tunnel requests, the forwarded scheme). Pages, the API and the
/// collaboration WebSocket are all served from it, so every browser request is same-origin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Site {
    /// `scheme://host[:port]`, exactly as a same-origin browser sends it in `Origin`.
    pub origin: String,
    /// Reached through Cloudflare Tunnel (HTTPS at the edge): cookies are `Secure`.
    pub public: bool,
}

impl Site {
    /// The WebSocket origin of this site (`ws://…` or `wss://…`), for CSP `connect-src`.
    pub fn websocket_origin(&self) -> String {
        match self.origin.split_once("://") {
            Some(("https", rest)) => format!("wss://{rest}"),
            Some((_, rest)) => format!("ws://{rest}"),
            None => self.origin.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_hosts_match_only_configured_names() {
        let none = PublicHosts::default();
        assert!(!none.allows("suite.example.com"));
        assert!(!none.allows("abc.trycloudflare.com"));
        let custom = PublicHosts {
            hosts: vec!["suite.example.com".into()],
            quick_tunnels: false,
        };
        assert!(custom.allows("suite.example.com"));
        assert!(custom.allows("Suite.Example.com"));
        assert!(!custom.allows("suite.example.com:443"));
        assert!(!custom.allows("evil.suite.example.com"));
        assert!(!custom.allows("abc.trycloudflare.com"));
        let quick = PublicHosts {
            hosts: vec![],
            quick_tunnels: true,
        };
        assert!(quick.allows("plain-words-three-more.trycloudflare.com"));
        assert!(!quick.allows("trycloudflare.com"));
        assert!(!quick.allows("a.b.trycloudflare.com"));
        assert!(!quick.allows("x.trycloudflare.com.evil.example"));
        assert!(!quick.allows("xtrycloudflare.com"));
        assert!(!quick.allows("-bad.trycloudflare.com"));
    }

    #[test]
    fn configured_names_are_plain_public_dns_names() {
        for good in ["suite.example.com", "a-b.example.org", "x.y.z.example"] {
            assert!(PublicHosts::valid_name(good), "{good}");
        }
        for bad in [
            "",
            "localhost",
            "app.localhost",
            "example",
            "*.example.com",
            "Suite.example.com",
            "suite.example.com:443",
            "127.0.0.1",
            "1.2.3.4",
            "-a.example.com",
            "a..example.com",
            "https://suite.example.com",
        ] {
            assert!(!PublicHosts::valid_name(bad), "{bad}");
        }
    }

    #[test]
    fn websocket_origin_follows_the_scheme() {
        let local = Site {
            origin: "http://localhost:8443".into(),
            public: false,
        };
        assert_eq!(local.websocket_origin(), "ws://localhost:8443");
        let public = Site {
            origin: "https://suite.example.com".into(),
            public: true,
        };
        assert_eq!(public.websocket_origin(), "wss://suite.example.com");
    }
}
