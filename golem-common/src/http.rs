//! The HTTP client and TLS settings for golem's outbound connections.

use std::sync::Arc;

/// TLS for outbound connections: rustls on ring, trusting the Mozilla root
/// certificates that `webpki-roots` bundles.
pub fn tls_config() -> rustls::ClientConfig {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .expect("ring supports rustls's default TLS versions")
        .with_root_certificates(roots)
        .with_no_client_auth()
}

/// A reqwest client builder with golem's TLS settings.
///
/// Build every client from this, not `reqwest::Client::builder()`: reqwest is
/// compiled without a crypto provider, so a client that sets up its own TLS
/// panics when built.
#[allow(clippy::disallowed_methods)]
pub fn client_builder() -> reqwest::ClientBuilder {
    let mut tls = tls_config();
    // A preconfigured config is used as given, so reqwest no longer offers
    // HTTP/2 over ALPN itself.
    tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    reqwest::Client::builder().tls_backend_preconfigured(tls)
}

/// A reqwest client with golem's TLS settings and no other options.
pub fn client() -> reqwest::Client {
    client_builder()
        .build()
        .expect("a client with a preconfigured TLS config builds")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_client_builds_without_a_process_wide_crypto_provider() {
        assert!(rustls::crypto::CryptoProvider::get_default().is_none());
        client();
    }
}
