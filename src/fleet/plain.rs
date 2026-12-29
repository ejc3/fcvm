//! The plain (no TLS) listeners of the servers a fleet agent or the coordinator runs beside
//! itself (the aggregator, starts-demo): their supervisor's side, on loopback only. Browsers
//! are served by the TLS listeners.

use anyhow::{Context, Result};
use tokio::net::TcpListener;

/// The address of a plain listener on `port` of a host that publishes on `publish_ip`: that
/// address when it is a loopback one (a local run), else 127.0.0.1.
pub fn listen_addr(publish_ip: &str, port: u16) -> String {
    let ip = publish_ip
        .trim_matches(['[', ']'])
        .parse::<std::net::IpAddr>()
        .ok()
        .filter(|ip| ip.is_loopback())
        .unwrap_or(std::net::Ipv4Addr::LOCALHOST.into());
    std::net::SocketAddr::new(ip, port).to_string()
}

/// The addresses `option`'s value names for a plain listener, which must all be on loopback.
pub async fn addresses(option: &str, addr: &str) -> Result<Vec<std::net::SocketAddr>> {
    let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host(addr)
        .await
        .with_context(|| format!("{option} {addr}"))?
        .collect();
    anyhow::ensure!(
        !addrs.is_empty() && addrs.iter().all(|a| a.ip().to_canonical().is_loopback()),
        "{option} {addr} is not a loopback address: other machines are served over TLS"
    );
    Ok(addrs)
}

/// Bind the plain listener of `--listen`.
pub async fn bind(addr: &str) -> Result<TcpListener> {
    TcpListener::bind(&addresses("--listen", addr).await?[..])
        .await
        .with_context(|| format!("listening on {addr}"))
}

/// Whether two secrets are equal, in time that depends only on their lengths.
pub fn same_secret(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len()
        && std::hint::black_box(a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y))) == 0
}

/// Whether an `Authorization` header carries `token` as its bearer token.
pub fn bearer_is(authorization: Option<&str>, token: &str) -> bool {
    authorization
        .and_then(|a| a.strip_prefix("Bearer "))
        .is_some_and(|given| same_secret(given.as_bytes(), token.as_bytes()))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use futures_util::StreamExt;

    /// The body of `fn <name>(` in `source`, to its closing brace at the margin.
    fn body<'a>(source: &'a str, name: &str) -> &'a str {
        let at = source
            .find(&format!("fn {name}("))
            .unwrap_or_else(|| panic!("no fn {name}"));
        let end = source[at..].find("\n}").expect("the function ends");
        &source[at..at + end]
    }

    /// The paths of a router, from the function that makes it: axum lists none.
    pub(crate) fn routes(source: &str, name: &str) -> Vec<String> {
        let body = body(source, name);
        let paths: Vec<String> = body
            .split(".route(")
            .skip(1)
            .map(|r| {
                let r = r.trim_start();
                let r = r.strip_prefix('"').expect("a route's path is a literal");
                r[..r.find('"').unwrap()].to_string()
            })
            .collect();
        assert!(!paths.is_empty(), "{name} has no route");
        for other in [".merge(", ".nest(", ".fallback", "route_service"] {
            assert!(
                !body.contains(other),
                "{name} adds routes with {other}) that this does not read"
            );
        }
        paths
    }

    /// Ask every route of `app`, made by `fn <name>` in `source`, with every method and as a
    /// WebSocket, and fail when an answer holds `secret`. The paths asked.
    pub(crate) async fn ask_every_route(
        source: &str,
        name: &str,
        app: axum::Router,
        secret: &str,
    ) -> Vec<String> {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(
                l,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap()
        });
        let http = crate::tls_provider::client_builder()
            .no_proxy()
            .build()
            .unwrap();
        let raw = hex::decode(secret).unwrap();
        let holds = |b: &[u8]| {
            b.windows(secret.len()).any(|w| w == secret.as_bytes())
                || b.windows(raw.len()).any(|w| w == raw)
        };
        let paths = routes(source, name);
        for path in &paths {
            for method in ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"] {
                let r = http
                    .request(method.parse().unwrap(), format!("http://{addr}{path}"))
                    .send()
                    .await
                    .unwrap();
                let head = format!("{:?}", r.headers());
                assert!(!holds(head.as_bytes()), "{name}: {method} {path}");
                let body = r.bytes().await.unwrap();
                assert!(!holds(&body), "{name}: {method} {path} returns the keys");
            }
            // The first message of a WebSocket, when the route is one and opens.
            let Ok((mut ws, _)) =
                crate::tls_provider::ws_connect(format!("ws://{addr}{path}")).await
            else {
                continue;
            };
            use futures_util::SinkExt;
            let _ = ws
                .send(tokio_tungstenite::tungstenite::Message::Text("{}".into()))
                .await;
            let first = tokio::time::timeout(std::time::Duration::from_secs(60), ws.next())
                .await
                .expect("a WebSocket route answers");
            if let Some(Ok(m)) = first {
                assert!(!holds(&m.into_data()), "{name}: the socket at {path}");
            }
        }
        server.abort();
        paths
    }

    /// Every router of the fleet's servers is one whose answers are checked for the admission
    /// keys, or is named here with why it need not be. A new one must be added to either.
    #[test]
    fn every_router_is_known() {
        let mut found = Vec::new();
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/fleet");
        for e in walkdir(&root) {
            let text = std::fs::read_to_string(&e).unwrap();
            // The file's code, without its test module (a test-only item before it stays).
            let code = ["mod ", "pub(super) mod ", "pub(crate) mod "]
                .iter()
                .filter_map(|m| text.find(&format!("\n#[cfg(test)]\n{m}")))
                .min()
                .map_or(&text[..], |end| &text[..end]);
            let file = e.strip_prefix(&root).unwrap().display().to_string();
            for (at, _) in code.match_indices("Router::new()") {
                let f = code[..at].rfind("fn ").unwrap();
                let name: String = code[f + 3..]
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_')
                    .collect();
                found.push(format!("{file} {name}"));
            }
        }
        found.sort();
        assert_eq!(
            found,
            [
                "aggregate/mod.rs public_router", // asked: no_route_returns_the_admission_keys
                "aggregate/mod.rs router",        // asked
                // The coordinator's own: the operator's one POST, which answers a constant.
                "coord/mod.rs admin_router",
                // `/agent` gives an agent its scene, keys included, once it proved who it is.
                "coord/live.rs router",
                // The frame process holds no key.
                "renders/frames.rs router",
                "starts.rs build_router",  // asked
                "starts.rs public_router", // asked
            ]
            .map(String::from)
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>()
        );
    }

    fn walkdir(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut out = Vec::new();
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                out.extend(walkdir(&p));
            } else if p.extension().is_some_and(|x| x == "rs")
                && !p.file_name().unwrap().to_string_lossy().contains("testing")
                && !p.ends_with("fleet/plain.rs")
            {
                out.push(p);
            }
        }
        out
    }

    /// A plain listener binds on loopback and nowhere else.
    #[tokio::test]
    async fn a_plain_listener_is_on_loopback_only() {
        for (publish_ip, want) in [
            ("0.0.0.0", "127.0.0.1:20200"),
            ("::", "127.0.0.1:20200"),
            ("192.0.2.7", "127.0.0.1:20200"),
            ("2001:db8::7", "127.0.0.1:20200"),
            ("a-host", "127.0.0.1:20200"),
            ("127.0.0.1", "127.0.0.1:20200"),
            ("127.0.0.9", "127.0.0.9:20200"),
            ("[::1]", "[::1]:20200"),
            ("::1", "[::1]:20200"),
        ] {
            assert_eq!(listen_addr(publish_ip, 20200), want, "{publish_ip}");
        }
        for ok in ["127.0.0.1:0", "[::1]:0", "127.0.0.9:0"] {
            let l = bind(ok).await.unwrap();
            assert!(l.local_addr().unwrap().ip().is_loopback(), "{ok}");
        }
        for refused in ["0.0.0.0:0", "[::]:0", "192.0.2.7:0", "[2001:db8::7]:0"] {
            let e = bind(refused).await.unwrap_err().to_string();
            assert!(e.contains("not a loopback address"), "{refused}: {e}");
        }
    }

    #[test]
    fn a_bearer_token_is_the_whole_token() {
        assert!(bearer_is(Some("Bearer abc"), "abc"));
        for no in [
            None,
            Some(""),
            Some("abc"),
            Some("Bearer "),
            Some("Bearer ab"),
            Some("Bearer abd"),
            Some("Bearer abcd"),
            Some("bearer abc"),
        ] {
            assert!(!bearer_is(no, "abc"), "{no:?}");
        }
    }

    /// No secret of the fleet's servers is compared with `==`: each goes through [`bearer_is`]
    /// or [`same_secret`].
    #[test]
    fn the_supervisors_tokens_are_compared_in_constant_time() {
        for (file, source, f) in [
            (
                "aggregate/mod.rs",
                include_str!("aggregate/mod.rs"),
                "layout_allowed",
            ),
            (
                "starts.rs",
                include_str!("starts.rs"),
                "post_admit_keys_handler",
            ),
        ] {
            let body = body(source, f);
            assert!(body.contains("plain::bearer_is("), "{file} {f}");
            assert!(!body.contains("=="), "{file} {f}");
            assert!(!body.contains("!="), "{file} {f}");
        }
    }
}
