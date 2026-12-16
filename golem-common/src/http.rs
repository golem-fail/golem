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

/// Make ring the process's rustls crypto provider, if none is yet.
///
/// reqwest is compiled without a provider of its own, so a client that sets
/// up its own TLS panics when built unless one is installed. golem's clients
/// come from [`client_builder`], but a dependency's do not: chromiumoxide
/// builds one to connect to the browser it launches.
pub fn install_crypto_provider() {
    // An error means a provider is already installed, which is all this needs.
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// A reqwest client builder with golem's TLS settings.
///
/// Build every client from this, not `reqwest::Client::builder()`: it carries
/// its provider and roots itself, so it works whether or not
/// [`install_crypto_provider`] has run.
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
    #[allow(clippy::disallowed_methods)]
    fn a_dependencys_own_client_builds_once_the_provider_is_installed() {
        install_crypto_provider();
        install_crypto_provider();
        reqwest::Client::new();
    }

    #[test]
    fn a_client_builds_without_a_process_wide_crypto_provider() {
        assert!(rustls::crypto::CryptoProvider::get_default().is_none());
        client();
    }
}
