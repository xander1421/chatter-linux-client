//! Post-quantum TLS for every connection pinned to the Chatter CA.
//!
//! Owner decision 2026-11-13: require post-quantum key exchange, no classical
//! fallback. Every client config that trusts `config::TLS_ROOT_CA_PEM` offers
//! exactly one key-exchange group, the X25519 + ML-KEM-768 hybrid, over TLS 1.3
//! only, so a server (or a TLS-terminating middlebox) that cannot do the
//! hybrid fails the handshake instead of silently negotiating plain X25519.
//! A recorded session therefore stays confidential against a future quantum
//! adversary ("harvest now, decrypt later").
//!
//! Endpoints that are not pinned to the Chatter CA (public HTTPS, Nostr
//! relays, Tor's own link TLS) keep rustls' default provider policy: we do not
//! control those servers and cannot require PQ from them.

use std::sync::Arc;

use rustls::crypto::{CryptoProvider, aws_lc_rs};
use rustls::pki_types::{CertificateDer, pem::PemObject};
use rustls::{ClientConfig, RootCertStore};

/// The pinned-endpoint provider: aws-lc-rs with its key-exchange list reduced
/// to the hybrid group. Cipher suites and signature algorithms stay rustls'
/// defaults.
pub fn provider() -> CryptoProvider {
    CryptoProvider {
        kx_groups: vec![aws_lc_rs::kx_group::X25519MLKEM768],
        ..aws_lc_rs::default_provider()
    }
}

/// A client config trusting only `roots`, PQ-only and TLS 1.3-only. No ALPN
/// is set; callers that need one add it.
pub fn client_config(roots: RootCertStore) -> ClientConfig {
    ClientConfig::builder_with_provider(Arc::new(provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("aws-lc-rs supports TLS 1.3 with X25519MLKEM768")
        .with_root_certificates(roots)
        .with_no_client_auth()
}

/// A PQ-only TLS 1.3 client config with explicit ALPN protocol IDs.
pub fn client_config_with_alpn(roots: RootCertStore, alpn: &[&[u8]]) -> ClientConfig {
    let mut config = client_config(roots);
    config.alpn_protocols = alpn.iter().map(|proto| proto.to_vec()).collect();
    config
}

/// Parse a PEM bundle into a trust store. Rejects a malformed bundle and one
/// with no certificate at all.
pub fn roots_from_pem(pem: &str) -> Result<RootCertStore, String> {
    let mut roots = RootCertStore::empty();
    for certificate in CertificateDer::pem_slice_iter(pem.as_bytes()) {
        let certificate = certificate.map_err(|e| format!("invalid pinned TLS CA: {e}"))?;
        roots
            .add(certificate)
            .map_err(|e| format!("invalid pinned TLS CA: {e}"))?;
    }
    if roots.is_empty() {
        return Err("no certificates in pinned TLS CA".to_string());
    }
    Ok(roots)
}

/// The trust store for the build's pinned Chatter CA.
pub fn pinned_roots() -> Result<RootCertStore, String> {
    let pem = crate::config::TLS_ROOT_CA_PEM.ok_or_else(|| {
        "no TLS root CA provisioned; refusing to open an unpinned TLS connection \
         (build with CHATTER_TLS_ROOT_CA_PEM, or --features dev-trust-root)"
            .to_string()
    })?;
    roots_from_pem(pem)
}

/// The PQ-only client config for the build's pinned Chatter CA.
pub fn pinned_client_config() -> Result<ClientConfig, String> {
    pinned_roots().map(client_config)
}

/// The PQ-only client config for the build's pinned Chatter CA with ALPN.
pub fn pinned_client_config_with_alpn(alpn: &[&[u8]]) -> Result<ClientConfig, String> {
    pinned_roots().map(|roots| client_config_with_alpn(roots, alpn))
}

/// Inner TLS policy for `.onion` streams.
///
/// Tor v3 hidden services use classical Curve25519 (`hs_ntor`), vulnerable to
/// harvest-now-decrypt-later (HNDL). Chatter layers its pinned
/// `X25519MLKEM768`-only TLS 1.3 inside every `.onion` stream using the
/// server's existing private-PKI leaf certificate and pinned clearnet domain
/// as SNI. Plaintext over `.onion` is compiled ONLY under `dev-trust-root` or
/// `test` builds, and only when the direct server URL itself is loopback
/// `http://`.
#[cfg_attr(not(feature = "onion"), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OnionTlsPolicy {
    PqTls(rustls::pki_types::ServerName<'static>),
    #[cfg(any(test, feature = "dev-trust-root"))]
    DevCleartext,
}

#[cfg_attr(not(feature = "onion"), allow(dead_code))]
pub(crate) fn server_name_from_host(
    host: &str,
) -> Result<rustls::pki_types::ServerName<'static>, String> {
    let trimmed = host.trim().trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = trimmed.parse::<std::net::IpAddr>() {
        return Ok(rustls::pki_types::ServerName::IpAddress(ip.into()));
    }
    rustls::pki_types::ServerName::try_from(trimmed.to_owned())
        .map_err(|_| "invalid TLS server hostname".to_string())
}

/// Production-strict inner TLS SNI resolution: requires an `https://` direct
/// server URL with a non-`.onion` host. Fails closed on missing/cleartext URL.
#[cfg_attr(not(feature = "onion"), allow(dead_code))]
pub(crate) fn resolve_onion_tls_sni_strict(
    direct_server_url: Option<&str>,
) -> Result<rustls::pki_types::ServerName<'static>, String> {
    let raw = direct_server_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "onion inner PQ-TLS requires a pinned server domain".to_string())?;
    let url =
        url::Url::parse(raw).map_err(|_| "invalid server URL for onion inner TLS".to_string())?;
    if url.scheme() != "https" {
        return Err("onion inner PQ-TLS requires an https:// pinned server origin".to_string());
    }
    match url.host() {
        Some(url::Host::Domain(domain)) => {
            if domain.to_ascii_lowercase().ends_with(".onion") {
                return Err(
                    "onion inner PQ-TLS SNI must be the pinned server domain, not a .onion host"
                        .to_string(),
                );
            }
            rustls::pki_types::ServerName::try_from(domain.to_owned())
                .map_err(|_| "invalid pinned server domain for onion inner TLS".to_string())
        }
        Some(url::Host::Ipv4(ip)) => Ok(rustls::pki_types::ServerName::IpAddress(ip.into())),
        Some(url::Host::Ipv6(ip)) => Ok(rustls::pki_types::ServerName::IpAddress(ip.into())),
        None => Err("pinned server URL has no host for onion inner TLS".to_string()),
    }
}

/// Resolve the inner TLS policy for `.onion` streams from the client's direct
/// server URL. Non-dev builds fail closed if the pinned TLS domain is missing
/// or not `https://`; `dev-trust-root`/`test` builds allow cleartext only when
/// the direct server URL itself is literal loopback `http://`.
#[cfg_attr(not(feature = "onion"), allow(dead_code))]
pub(crate) fn resolve_onion_tls_policy(
    direct_server_url: Option<&str>,
) -> Result<OnionTlsPolicy, String> {
    #[cfg(any(test, feature = "dev-trust-root"))]
    if let Some(raw) = direct_server_url.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(url) = url::Url::parse(raw) {
            let is_loopback = match url.host() {
                Some(url::Host::Domain("localhost")) => true,
                Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                _ => false,
            };
            if url.scheme() == "http" && is_loopback {
                return Ok(OnionTlsPolicy::DevCleartext);
            }
        }
    }
    resolve_onion_tls_sni_strict(direct_server_url).map(OnionTlsPolicy::PqTls)
}

/// Wrap an already-connected stream in PQ-only TLS 1.3 (`X25519MLKEM768`) with
/// full certificate and hostname verification against `server_name`.
///
/// Fails closed if the handshake stalls, negotiates anything other than
/// TLS 1.3 + `X25519MLKEM768`, or fails to negotiate `required_alpn` when set.
#[cfg_attr(not(feature = "onion"), allow(dead_code))]
pub(crate) async fn connect_inner_tls<S>(
    stream: S,
    config: Arc<ClientConfig>,
    server_name: rustls::pki_types::ServerName<'static>,
    required_alpn: Option<&[u8]>,
    timeout: std::time::Duration,
) -> Result<tokio_rustls::client::TlsStream<S>, std::io::Error>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let connector = tokio_rustls::TlsConnector::from(config);
    let tls = tokio::time::timeout(timeout, connector.connect(server_name, stream))
        .await
        .map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "inner PQ-TLS handshake timed out",
            )
        })??;
    let (_, conn) = tls.get_ref();
    if conn.protocol_version() != Some(rustls::ProtocolVersion::TLSv1_3)
        || conn
            .negotiated_key_exchange_group()
            .map(|group| group.name())
            != Some(rustls::NamedGroup::X25519MLKEM768)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "inner TLS did not negotiate TLS 1.3 with X25519MLKEM768",
        ));
    }
    if let Some(expected) = required_alpn {
        if conn.alpn_protocol() != Some(expected) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "inner TLS did not negotiate required ALPN",
            ));
        }
    }
    Ok(tls)
}

/// The direct gRPC connector: TCP with the endpoint's socket settings, then
/// the pinned PQ-only TLS with ALPN `h2`. tonic's `ClientTlsConfig` cannot
/// restrict key-exchange groups, so tonic's TLS feature is off and this
/// connector does the handshake. `http://` passes through untouched (only
/// dev-loopback reaches it, see `GrpcClientPool::validate_direct_url`).
///
/// A CA that fails to parse leaves the trust store empty, so every handshake
/// fails closed; `create_endpoint` reports that error before any channel is
/// built.
pub(crate) fn grpc_connector(
    endpoint: &tonic::transport::Endpoint,
) -> hyper_rustls::HttpsConnector<hyper_util::client::legacy::connect::HttpConnector> {
    let mut http = hyper_util::client::legacy::connect::HttpConnector::new();
    http.enforce_http(false);
    http.set_nodelay(endpoint.get_tcp_nodelay());
    http.set_keepalive(endpoint.get_tcp_keepalive());
    http.set_keepalive_interval(endpoint.get_tcp_keepalive_interval());
    http.set_keepalive_retries(endpoint.get_tcp_keepalive_retries());
    http.set_connect_timeout(endpoint.get_connect_timeout());
    let roots = pinned_roots().unwrap_or_else(|_| RootCertStore::empty());
    hyper_rustls::HttpsConnectorBuilder::new()
        .with_tls_config(client_config(roots))
        .https_or_http()
        .enable_http2()
        .wrap_connector(http)
}

#[cfg(test)]
pub(crate) mod test_pki {
    use super::*;
    use rustls::pki_types::PrivateKeyDer;

    pub(crate) struct Pki {
        pub(crate) ca_pem: String,
        pub(crate) leaf: CertificateDer<'static>,
        pub(crate) key: PrivateKeyDer<'static>,
    }

    pub(crate) fn for_domain(domain: &str) -> Pki {
        let ca_key = rcgen::KeyPair::generate().unwrap();
        let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let ca = ca_params.self_signed(&ca_key).unwrap();
        let leaf_key = rcgen::KeyPair::generate().unwrap();
        let leaf = rcgen::CertificateParams::new(vec![domain.to_string()])
            .unwrap()
            .signed_by(&leaf_key, &ca, &ca_key)
            .unwrap();
        Pki {
            ca_pem: ca.pem(),
            leaf: leaf.der().clone(),
            key: PrivateKeyDer::try_from(leaf_key.serialize_der()).unwrap(),
        }
    }

    pub(crate) fn server_config(
        pki: &Pki,
        kx_groups: Vec<&'static dyn rustls::crypto::SupportedKxGroup>,
        alpn: &[&[u8]],
    ) -> rustls::ServerConfig {
        let server_provider = CryptoProvider {
            kx_groups,
            ..aws_lc_rs::default_provider()
        };
        let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(server_provider))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![pki.leaf.clone()], pki.key.clone_key())
            .unwrap();
        config.alpn_protocols = alpn.iter().map(|proto| proto.to_vec()).collect();
        config
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::pki_types::ServerName;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn pinned_config_offers_only_x25519mlkem768() {
        let config = pinned_client_config().expect("test builds pin the dev CA");
        let groups: Vec<_> = config
            .crypto_provider()
            .kx_groups
            .iter()
            .map(|g| g.name())
            .collect();
        assert_eq!(groups, [rustls::NamedGroup::X25519MLKEM768]);
    }

    #[test]
    fn onion_tls_policy_enforces_strict_sni_and_dev_loopback_only() {
        // Production-strict policy: https:// non-.onion domains and IPs only.
        assert_eq!(
            resolve_onion_tls_sni_strict(Some("https://chat.example.com:443")).unwrap(),
            ServerName::try_from("chat.example.com").unwrap()
        );
        assert_eq!(
            resolve_onion_tls_sni_strict(Some("https://192.168.0.10:50051")).unwrap(),
            ServerName::IpAddress(
                std::net::IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 0, 10)).into()
            )
        );
        assert_eq!(
            resolve_onion_tls_sni_strict(Some("https://[::1]:50051")).unwrap(),
            ServerName::IpAddress(std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST).into())
        );

        // Fail closed on missing, cleartext, or .onion SNI in strict mode.
        for bad in [
            None,
            Some(""),
            Some("   "),
            Some("http://127.0.0.1:50051"),
            Some("http://localhost:50051"),
            Some("http://chat.example.com:443"),
            Some("https://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.onion:443"),
            Some("not a url"),
        ] {
            assert!(
                resolve_onion_tls_sni_strict(bad).is_err(),
                "strict policy must reject {bad:?}"
            );
        }

        // Under test/dev-trust-root, literal loopback http:// permits DevCleartext,
        // while non-loopback http:// and missing URLs still fail closed.
        assert_eq!(
            resolve_onion_tls_policy(Some("http://127.0.0.1:50051")).unwrap(),
            OnionTlsPolicy::DevCleartext
        );
        assert_eq!(
            resolve_onion_tls_policy(Some("http://localhost:50051")).unwrap(),
            OnionTlsPolicy::DevCleartext
        );
        assert_eq!(
            resolve_onion_tls_policy(Some("http://[::1]:50051")).unwrap(),
            OnionTlsPolicy::DevCleartext
        );
        assert!(resolve_onion_tls_policy(Some("http://192.168.0.10:50051")).is_err());
        assert!(resolve_onion_tls_policy(Some("http://chat.example.com:443")).is_err());
        assert!(resolve_onion_tls_policy(None).is_err());
        assert_eq!(
            resolve_onion_tls_policy(Some("https://chat.example.com:443")).unwrap(),
            OnionTlsPolicy::PqTls(ServerName::try_from("chat.example.com").unwrap())
        );
    }

    /// One loopback handshake: a rustls server offering `server_groups`
    /// against the production client config for this test CA.
    async fn handshake(
        server_groups: Vec<&'static dyn rustls::crypto::SupportedKxGroup>,
    ) -> Result<(), String> {
        let pki = test_pki::for_domain("localhost");
        let server_config = test_pki::server_config(&pki, server_groups, &[]);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_config));
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            if let Ok(mut tls) = acceptor.accept(tcp).await {
                let _ = tls.write_all(b"ok").await;
                let _ = tls.shutdown().await;
            }
        });

        let client = client_config(roots_from_pem(&pki.ca_pem)?);
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let result = async {
            let mut tls = connect_inner_tls(
                tcp,
                Arc::new(client),
                ServerName::try_from("localhost").unwrap(),
                None,
                std::time::Duration::from_secs(5),
            )
            .await
            .map_err(|e| e.to_string())?;
            let mut reply = Vec::new();
            tls.read_to_end(&mut reply)
                .await
                .map_err(|e| e.to_string())?;
            assert_eq!(reply, b"ok");
            Ok(())
        }
        .await;
        let _ = server.await;
        result
    }

    #[tokio::test]
    async fn handshake_succeeds_against_a_hybrid_pq_server() {
        // A server that supports the hybrid alongside classical groups, like
        // Go's and OpenSSL 3.5's defaults.
        handshake(aws_lc_rs::default_provider().kx_groups)
            .await
            .expect("PQ-capable server must accept the PQ-only client");
    }

    #[tokio::test]
    async fn handshake_fails_against_a_classical_only_server() {
        let err = handshake(vec![aws_lc_rs::kx_group::X25519])
            .await
            .expect_err("a server without X25519MLKEM768 must be refused");
        assert!(
            err.contains("HandshakeFailure") || err.contains("handshake"),
            "unexpected error: {err}"
        );
    }
}
