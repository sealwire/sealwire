use std::sync::{Arc, LazyLock};

// reqwest is built provider-less: its bundled aws-lc-rs beside ring would stop rustls picking
// a default for tokio-tungstenite. So a bare `reqwest::Client::new()` panics; build from here.
static TLS: LazyLock<rustls::ClientConfig> = LazyLock::new(|| {
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("ring supports the default TLS versions")
    .with_root_certificates(roots)
    .with_no_client_auth();
    // reqwest only negotiates ALPN for configs it builds itself; APNs needs h2.
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    config
});

/// The starting point for every outbound HTTP client: ring and the bundled Mozilla roots.
pub fn builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder().tls_backend_preconfigured(TLS.clone())
}

pub fn new() -> reqwest::Client {
    builder()
        .build()
        .expect("the default HTTP client always builds")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_without_a_process_provider_and_offers_h2() {
        assert_eq!(TLS.alpn_protocols, [b"h2".to_vec(), b"http/1.1".to_vec()]);
        new();
    }
}
