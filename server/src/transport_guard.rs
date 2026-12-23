//! Scheme-aware connect-time transport guard shared by the signaling proxy dial
//! and the connection-verify probe.
//!
//! Both dial arbitrary operator-configured signaling / manager endpoints, so both
//! must apply the same policy at the moment of connection:
//!
//! - the cloud-metadata hard floor is never reachable ([`AddressClass::AlwaysBlock`]);
//! - private / loopback / LAN targets stay reachable over plaintext (a self-hosted
//!   signaling server on a LAN commonly has no TLS);
//! - a *public* address may be refused over a plaintext scheme when the host's
//!   `require_secure_signaling` switch is on, so the API token and all signaling
//!   never cross an untrusted network in the clear.
//!
//! The judgment itself lives in [`desk_utils::ssrf::check_transport`]; this module
//! is the actix `Resolve` adapter that runs it per resolved candidate. The scheme
//! is fixed per dial and baked into the resolver ([`TransportPolicy::scheme_is_tls`]),
//! so the decision is made on a *single authoritative resolution* with no second
//! lookup that could rebind (the classic connect-time SSRF TOCTOU). Domain hosts
//! and IP literals both flow through the same filter because `lookup_host` echoes
//! literals back unchanged.
//!
//! DNS resolution is behind the [`HostResolver`] seam so the guard can be
//! unit-tested with a deterministic host→IP map (including a domain that "rebinds"
//! to an internal address) without touching the network.

use std::net::{IpAddr, SocketAddr};
use std::rc::Rc;

use actix_tls::connect::Resolve;
use futures_util::future::LocalBoxFuture;

/// Injectable DNS resolution seam. Production uses [`SystemHostResolver`]
/// (`tokio::net::lookup_host`); tests inject a fixed map so a domain can be made
/// to resolve to an internal / metadata address deterministically.
pub trait HostResolver {
    /// Resolve `host:port` to candidate socket addresses. The returned list is the
    /// single authoritative resolution the connector will use — no address is
    /// looked up a second time.
    fn resolve<'a>(
        &'a self,
        host: &'a str,
        port: u16,
    ) -> LocalBoxFuture<'a, std::io::Result<Vec<SocketAddr>>>;
}

/// Production resolver over the system DNS via `tokio::net::lookup_host`.
#[derive(Clone, Copy, Default)]
pub struct SystemHostResolver;

impl HostResolver for SystemHostResolver {
    fn resolve<'a>(
        &'a self,
        host: &'a str,
        port: u16,
    ) -> LocalBoxFuture<'a, std::io::Result<Vec<SocketAddr>>> {
        // `http::Uri::host()` preserves IPv6 authority brackets, while Unix
        // socket resolvers expect the raw literal and reject names like `[::1]`.
        let host = host
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .unwrap_or(host);
        Box::pin(async move { Ok(tokio::net::lookup_host((host, port)).await?.collect()) })
    }
}

/// The connect-time transport policy for one dial, fixed before the socket opens.
#[derive(Clone, Copy, Debug)]
pub struct TransportPolicy {
    /// Whether private / loopback / LAN targets are reachable. Signaling always
    /// allows them (a self-hosted server on a LAN); the model-provider guard sets
    /// this from its SSRF mode (`Strict` → false, `Relaxed` → true).
    pub allow_private: bool,
    /// Whether the scheme about to be dialed is TLS (`wss` / `https`). Baked in so
    /// the resolver can refuse plaintext to a public address without a second
    /// lookup.
    pub scheme_is_tls: bool,
    /// Whether public plaintext is refused (the `require_secure_signaling` /
    /// `enforce_public_tls` switch).
    pub enforce_public_tls: bool,
}

/// Build a rustls client config pinned to the `ring` provider with native root
/// certificates, skipping individual platform entries that fail to parse.
pub(crate) fn build_ring_tls_config() -> rustls::ClientConfig {
    let mut root_store = rustls::RootCertStore::empty();
    for cert in rustls_native_certs::load_native_certs().certs {
        let _ = root_store.add(cert);
    }
    rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("ring supports default TLS protocol versions")
    .with_root_certificates(std::sync::Arc::new(root_store))
    .with_no_client_auth()
}

/// An actix `Resolve` that drops every resolved candidate the transport policy
/// forbids, just before the connector uses them.
#[derive(Clone)]
pub struct TransportGuardResolver {
    resolver: Rc<dyn HostResolver>,
    policy: TransportPolicy,
}

impl TransportGuardResolver {
    /// Build a guard over the production system resolver.
    pub fn system(policy: TransportPolicy) -> Self {
        Self {
            resolver: Rc::new(SystemHostResolver),
            policy,
        }
    }

    #[cfg(test)]
    /// Build a guard over an injected resolver (tests).
    pub fn with_resolver(resolver: Rc<dyn HostResolver>, policy: TransportPolicy) -> Self {
        Self { resolver, policy }
    }
}

impl Resolve for TransportGuardResolver {
    fn lookup<'a>(
        &'a self,
        host: &'a str,
        port: u16,
    ) -> LocalBoxFuture<'a, Result<Vec<SocketAddr>, Box<dyn std::error::Error>>> {
        let policy = self.policy;
        let resolver = Rc::clone(&self.resolver);
        Box::pin(async move {
            let resolved = resolver.resolve(host, port).await?;
            // Track whether any candidate was dropped specifically for being a
            // public plaintext target vs an SSRF-blocked address, so the coarse
            // error can hint "use TLS" without ever naming the internal host.
            let mut insecure_only = false;
            let mut allowed: Vec<SocketAddr> = Vec::new();
            for addr in resolved {
                match desk_utils::ssrf::check_transport(
                    addr.ip(),
                    policy.allow_private,
                    policy.scheme_is_tls,
                    policy.enforce_public_tls,
                ) {
                    Ok(()) => allowed.push(addr),
                    Err(desk_utils::ssrf::SsrfError::InsecureTransport) => insecure_only = true,
                    Err(_) => {}
                }
            }
            if allowed.is_empty() {
                let msg = if insecure_only {
                    // Public plaintext refused: distinct marker the probe maps to a
                    // dedicated outcome, but still no internal address leaked.
                    "target requires TLS: plaintext transport to a public address is not allowed"
                } else {
                    "host resolves to a blocked address"
                };
                return Err(Box::<dyn std::error::Error>::from(msg));
            }
            Ok(allowed)
        })
    }
}

/// Whether an upstream connection dialed to `ip` may carry owner secret values.
///
/// Only the device knows which address it actually dialed and whether the link
/// is encrypted, so it declares this per dial attempt and the central host
/// releases a value only to a connection that declared it:
///
/// - a TLS scheme (`wss`) always may;
/// - a loopback address always may: the traffic never leaves the machine;
/// - plaintext to a private IPv4 range (RFC 1918) or an IPv6 ULA only when the
///   owner turned `allow_lan_plaintext` on;
/// - plaintext to anything else (public, CGNAT) never may, and the metadata
///   floor (including IPv4 and IPv6 link-local) never may under any scheme.
pub fn receives_secrets(ip: IpAddr, scheme_is_tls: bool, allow_lan_plaintext: bool) -> bool {
    if desk_utils::ssrf::classify_address(ip) == desk_utils::ssrf::AddressClass::AlwaysBlock {
        return false;
    }
    if scheme_is_tls {
        return true;
    }
    match ip.to_canonical() {
        IpAddr::V4(v4) if v4.is_loopback() => true,
        IpAddr::V6(v6) if v6.is_loopback() => true,
        IpAddr::V4(v4) => v4.is_private() && allow_lan_plaintext,
        IpAddr::V6(v6) => (v6.segments()[0] & 0xfe00) == 0xfc00 && allow_lan_plaintext,
    }
}

/// An actix `Resolve` that returns exactly one address for any host: the
/// candidate one dial attempt has fixed. The URL keeps the original host name,
/// so the `Host` header and TLS server name stay unchanged.
#[derive(Clone, Copy, Debug)]
pub struct PinnedResolver(pub SocketAddr);

impl Resolve for PinnedResolver {
    fn lookup<'a>(
        &'a self,
        _host: &'a str,
        _port: u16,
    ) -> LocalBoxFuture<'a, Result<Vec<SocketAddr>, Box<dyn std::error::Error>>> {
        let addr = self.0;
        Box::pin(async move { Ok(vec![addr]) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    /// A fake resolver returning a fixed address set for any host, so a "domain"
    /// can be made to resolve to an internal / public / metadata address.
    struct FakeResolver(Vec<SocketAddr>);

    impl HostResolver for FakeResolver {
        fn resolve<'a>(
            &'a self,
            _host: &'a str,
            _port: u16,
        ) -> LocalBoxFuture<'a, std::io::Result<Vec<SocketAddr>>> {
            let addrs = self.0.clone();
            Box::pin(async move { Ok(addrs) })
        }
    }

    fn sock(a: u8, b: u8, c: u8, d: u8, port: u16) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(a, b, c, d)), port)
    }

    fn guard(addrs: Vec<SocketAddr>, policy: TransportPolicy) -> TransportGuardResolver {
        TransportGuardResolver::with_resolver(Rc::new(FakeResolver(addrs)), policy)
    }

    fn signaling_policy(scheme_is_tls: bool, enforce_public_tls: bool) -> TransportPolicy {
        TransportPolicy {
            allow_private: true,
            scheme_is_tls,
            enforce_public_tls,
        }
    }

    #[actix_web::test]
    async fn system_resolver_accepts_bracketed_ipv6_literal() {
        let port = 48123;
        let resolved = SystemHostResolver
            .resolve("[::1]", port)
            .await
            .expect("bracketed IPv6 literal should resolve");

        assert!(
            resolved.contains(&SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port)),
            "resolver should return the IPv6 loopback address"
        );
    }

    #[actix_web::test]
    async fn metadata_floor_blocked_even_with_switch_off() {
        // AlwaysBlock ignores the switch: a domain rebinding to 169.254.169.254 is
        // dropped whether the scheme is TLS or not and whether enforcement is on.
        for scheme_is_tls in [true, false] {
            let g = guard(
                vec![sock(169, 254, 169, 254, 80)],
                signaling_policy(scheme_is_tls, false),
            );
            assert!(g.lookup("metadata.example", 80).await.is_err());
        }
    }

    #[actix_web::test]
    async fn private_target_allowed_over_plaintext() {
        // A LAN address stays reachable over ws:// regardless of enforcement.
        let g = guard(
            vec![sock(192, 168, 1, 10, 80)],
            signaling_policy(false, true),
        );
        assert!(g.lookup("lan.example", 80).await.is_ok());
    }

    #[actix_web::test]
    async fn public_plaintext_blocked_when_enforced_but_tls_allowed() {
        let public = vec![sock(1, 1, 1, 1, 443)];
        // Plaintext + enforce on → all candidates dropped → error.
        let blocked = guard(public.clone(), signaling_policy(false, true));
        assert!(blocked.lookup("public.example", 443).await.is_err());
        // TLS scheme → allowed even with enforcement on.
        let tls_ok = guard(public.clone(), signaling_policy(true, true));
        assert!(tls_ok.lookup("public.example", 443).await.is_ok());
        // Plaintext + enforce off (escape hatch) → allowed.
        let escape = guard(public, signaling_policy(false, false));
        assert!(escape.lookup("public.example", 443).await.is_ok());
    }

    #[actix_web::test]
    async fn mixed_candidates_keep_only_allowed_addresses() {
        // A host resolving to both a public and a private address, dialed over
        // plaintext with enforcement on: the public candidate is dropped, the
        // private one survives, so the dial still proceeds to the LAN address.
        let g = guard(
            vec![sock(1, 1, 1, 1, 80), sock(10, 0, 0, 5, 80)],
            signaling_policy(false, true),
        );
        let allowed = g
            .lookup("split.example", 80)
            .await
            .expect("private survives");
        assert_eq!(allowed, vec![sock(10, 0, 0, 5, 80)]);
    }

    /// The load-bearing guarantee: when the guard drops every candidate, the awc
    /// connector opens **no TCP socket at all** — not merely "sends no HTTP
    /// request". Proven with a real listener whose accept count must stay 0 for a
    /// dropped candidate, while a sanity pass shows an allowed candidate does
    /// connect (so the zero is meaningful). The drop reason here is
    /// `allow_private=false`, which takes the identical `allowed.is_empty() → Err`
    /// path as the public-plaintext refusal.
    #[actix_web::test]
    async fn dropped_candidate_opens_no_socket() {
        use std::sync::Arc as StdArc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepts = StdArc::new(AtomicUsize::new(0));
        let accepts_task = accepts.clone();
        actix_web::rt::spawn(async move {
            loop {
                if listener.accept().await.is_ok() {
                    accepts_task.fetch_add(1, Ordering::SeqCst);
                }
            }
        });

        let build_client = |allow_private: bool| {
            let policy = TransportPolicy {
                allow_private,
                scheme_is_tls: false,
                enforce_public_tls: true,
            };
            let guard =
                TransportGuardResolver::with_resolver(Rc::new(FakeResolver(vec![addr])), policy);
            let tcp =
                actix_tls::connect::Connector::new(actix_tls::connect::Resolver::custom(guard))
                    .service();
            awc::Client::builder()
                .connector(awc::Connector::new().connector(tcp))
                .finish()
        };

        // Dropped candidate: the connector must never reach the listener.
        let _ = build_client(false)
            .get(format!("http://blocked.example:{}/", addr.port()))
            .timeout(Duration::from_secs(2))
            .send()
            .await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            0,
            "a dropped candidate must open no TCP socket"
        );

        // Sanity: an allowed candidate DOES connect, so the zero above is a real
        // signal, not a broken harness.
        let _ = build_client(true)
            .get(format!("http://allowed.example:{}/", addr.port()))
            .timeout(Duration::from_secs(2))
            .send()
            .await;
        let mut connected = false;
        for _ in 0..40 {
            if accepts.load(Ordering::SeqCst) >= 1 {
                connected = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            connected,
            "an allowed candidate must open a socket (harness sanity)"
        );
    }

    #[actix_web::test]
    async fn strict_style_drops_private() {
        // allow_private=false (model-provider Strict style): a private address is
        // dropped even though it is not the metadata floor.
        let g = guard(
            vec![sock(10, 0, 0, 5, 443)],
            TransportPolicy {
                allow_private: false,
                scheme_is_tls: true,
                enforce_public_tls: true,
            },
        );
        assert!(g.lookup("internal.example", 443).await.is_err());
    }

    #[test]
    fn secret_declaration_follows_the_dialed_address_and_scheme() {
        let v4 = |a, b, c, d| IpAddr::V4(Ipv4Addr::new(a, b, c, d));
        let ula: IpAddr = "fd12:3456::1".parse().unwrap();
        let v6_link_local: IpAddr = "fe80::1".parse().unwrap();
        let aws_v6_metadata: IpAddr = "fd00:ec2::254".parse().unwrap();
        let mapped_private: IpAddr = "::ffff:192.168.1.10".parse().unwrap();
        // (address, wss, plain ws with the switch off, plain ws with it on)
        let cases = [
            (v4(203, 0, 113, 7), true, false, false),
            (v4(127, 0, 0, 1), true, true, true),
            (IpAddr::V6(Ipv6Addr::LOCALHOST), true, true, true),
            (v4(10, 1, 2, 3), true, false, true),
            (v4(172, 16, 0, 9), true, false, true),
            (v4(192, 168, 1, 10), true, false, true),
            (mapped_private, true, false, true),
            (ula, true, false, true),
            // CGNAT is not the owner's LAN.
            (v4(100, 64, 0, 1), true, false, false),
            (v4(169, 254, 1, 1), false, false, false),
            (v4(169, 254, 169, 254), false, false, false),
            (v6_link_local, false, false, false),
            (aws_v6_metadata, false, false, false),
        ];
        for (ip, tls, plain_off, plain_on) in cases {
            assert_eq!(receives_secrets(ip, true, false), tls, "{ip} wss");
            assert_eq!(receives_secrets(ip, true, true), tls, "{ip} wss, switch on");
            assert_eq!(receives_secrets(ip, false, false), plain_off, "{ip} ws");
            assert_eq!(
                receives_secrets(ip, false, true),
                plain_on,
                "{ip} ws, switch on"
            );
        }
    }

    /// A pinned dial reaches exactly the fixed address while the request keeps
    /// the URL's host name.
    #[actix_web::test]
    async fn a_pinned_dial_reaches_the_fixed_address_with_the_original_host() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = actix_web::rt::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut chunk = [0u8; 1024];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = stream.read(&mut chunk).await.unwrap();
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..n]);
            }
            let _ = stream
                .write_all(b"HTTP/1.1 204 No Content\r\ncontent-length: 0\r\n\r\n")
                .await;
            String::from_utf8_lossy(&request).into_owned()
        });
        let tcp = actix_tls::connect::Connector::new(actix_tls::connect::Resolver::custom(
            PinnedResolver(addr),
        ))
        .service();
        let client = awc::Client::builder()
            .connector(awc::Connector::new().connector(tcp))
            .finish();
        let response = client
            .get(format!("http://signal.example:{}/", addr.port()))
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .await
            .expect("the pinned address answers");
        assert_eq!(response.status().as_u16(), 204);
        let request = server.await.unwrap().to_ascii_lowercase();
        assert!(
            request.contains(&format!("host: signal.example:{}", addr.port())),
            "{request}"
        );
    }

    #[test]
    fn ring_tls_config_builds_without_aws_lc_rs() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let config = build_ring_tls_config();
        assert!(
            config
                .crypto_provider()
                .key_provider
                .load_private_key(rustls::pki_types::PrivateKeyDer::Pkcs8(vec![0u8].into()))
                .is_err()
        );
        assert!(
            std::any::type_name_of_val(&config.crypto_provider().cipher_suites)
                .contains("SupportedCipherSuite")
        );
    }
}
