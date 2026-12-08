//! The one rustls CryptoProvider every TLS client in this crate runs on.
//!
//! reqwest 0.13 is built with `rustls-no-provider`, so that ring (already selected for
//! rustls, tokio-rustls, instant-acme and rcgen) is the only provider compiled in and
//! tokio-tungstenite's `ClientConfig::builder()` can pick it without a process default.
//! reqwest itself requires a process default before it builds a `Client`, so every client
//! in this crate is built through [`client_builder`], which installs ring first.

use std::sync::Once;

static INSTALL: Once = Once::new();

/// ring's provider, the one every rustls config in this crate is built with. rustls
/// 0.23.48 deprecates it because ring has no post-quantum key exchange; this is the one
/// place that names it, so a move to another provider is a change here.
#[allow(deprecated)]
pub fn provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

/// Install ring as the process-wide default provider. Idempotent; a default another
/// component already installed is kept.
pub fn install() {
    INSTALL.call_once(|| {
        let _ = provider().install_default();
    });
}

/// `reqwest::Client::builder()` with the provider installed. clippy.toml refuses
/// `reqwest::Client::builder` and `reqwest::Client::new` everywhere else.
#[allow(clippy::disallowed_methods)]
pub fn client_builder() -> reqwest::ClientBuilder {
    install();
    reqwest::Client::builder()
}

/// `reqwest::get` with the provider installed.
pub async fn get(url: impl reqwest::IntoUrl) -> reqwest::Result<reqwest::Response> {
    client_builder().build()?.get(url).send().await
}
