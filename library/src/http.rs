//! The HTTP transport under `network`. On iOS, macOS and Android requests go
//! through the engine's client, which uses the platform's HTTP stack
//! (registered with `shorebird_set_engine_callbacks`). Elsewhere they go
//! through `ureq` and rustls, checking certificates with the platform's
//! verifier.

use std::time::Duration;

use crate::network::NetworkError;

/// A request for a [`SendFn`].
pub struct Request<'a> {
    /// "GET" or "POST".
    pub method: &'a str,
    pub url: &'a str,
    pub headers: &'a [(&'a str, &'a str)],
    pub body: &'a [u8],
    /// The longest the whole request may take, or `None` for no limit.
    pub timeout: Option<Duration>,
}

/// A response header.
pub struct Header {
    pub name: String,
    pub value: String,
}

/// Finds the first header named `name`, ignoring ASCII case.
pub fn find_header<'a>(headers: &'a [Header], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case(name))
        .map(|h| h.value.as_str())
}

/// Receives a response from a [`SendFn`].
pub trait ResponseHandler {
    /// The final status and headers, before any body bytes.
    fn on_response(&mut self, status: u16, headers: &[Header]) -> anyhow::Result<()>;
    /// The next run of body bytes.
    fn on_body(&mut self, data: &[u8]) -> anyhow::Result<()>;
}

/// Sends a request and delivers the response, whatever its status, to the
/// handler, blocking until it is complete. A handler error stops the request
/// and is returned as is. Failing to reach the server, or the connection
/// failing mid-response, is a [`NetworkError::Transport`] with the cause
/// attached.
pub type SendFn = fn(&Request, &mut dyn ResponseHandler) -> anyhow::Result<()>;

#[cfg(engine_http)]
pub const PLATFORM_SEND: SendFn = engine_send;
#[cfg(not(engine_http))]
pub const PLATFORM_SEND: SendFn = ureq_send;

/// Sends through the engine's HTTP client.
#[cfg(any(engine_http, test))]
pub fn engine_send(request: &Request, handler: &mut dyn ResponseHandler) -> anyhow::Result<()> {
    crate::engine_callbacks::http_request(request, handler)
        .map_err(|e| engine_error(e, request.url))
}

#[cfg(any(engine_http, test))]
fn with_reason(reason: Option<String>) -> String {
    reason.map(|r| format!(": {r}")).unwrap_or_default()
}

#[cfg(any(engine_http, test))]
fn engine_error(error: crate::engine_callbacks::HttpError, url: &str) -> anyhow::Error {
    use crate::engine_callbacks::HttpError;
    match error {
        HttpError::Handler(e) => e,
        HttpError::Transport(None) => NetworkError::Transport.into(),
        HttpError::Transport(Some(reason)) => {
            anyhow::anyhow!(reason).context(NetworkError::Transport)
        }
        // An untrusted certificate (a TLS-inspecting proxy, say) means the
        // server couldn't be reached, as ureq reports it.
        HttpError::Tls(reason) => anyhow::anyhow!("TLS handshake failed{}", with_reason(reason))
            .context(NetworkError::Transport),
        HttpError::Protocol(reason) => {
            anyhow::anyhow!("Invalid HTTP response{}", with_reason(reason))
        }
        HttpError::InvalidRequest => anyhow::anyhow!("Invalid HTTP request for URL: {url}"),
    }
}

/// rustls on aws-lc-rs, which offers the hybrid X25519MLKEM768 key exchange
/// first and falls back to X25519 (see library/Cargo.toml).
#[cfg(any(not(engine_http), test))]
fn tls_crypto_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::aws_lc_rs::default_provider()
}

/// Whether `err` means the server could not be reached (as opposed to the
/// server answering with something we don't like).
#[cfg(any(not(engine_http), test))]
fn is_transport_failure(err: &ureq::Error) -> bool {
    matches!(
        err,
        ureq::Error::HostNotFound
            | ureq::Error::ConnectionFailed
            | ureq::Error::Io(_)
            | ureq::Error::Timeout(_)
            // The proxy refused to open a tunnel to the server (for example,
            // a 403 to CONNECT).
            | ureq::Error::ConnectProxyFailed(_)
            // An untrusted certificate, or no system roots to check it with.
            | ureq::Error::Tls(_)
            | ureq::Error::Rustls(_)
    )
}

/// Sends through `ureq`.
#[cfg(any(not(engine_http), test))]
pub fn ureq_send(request: &Request, handler: &mut dyn ResponseHandler) -> anyhow::Result<()> {
    use ureq::tls::{RootCerts, TlsConfig};

    // Statuses are the caller's to judge, so ureq must not turn 4xx/5xx into
    // errors.
    static AGENT: std::sync::LazyLock<ureq::Agent> = std::sync::LazyLock::new(|| {
        ureq::Agent::config_builder()
            .http_status_as_error(false)
            .tls_config(
                TlsConfig::builder()
                    .root_certs(RootCerts::PlatformVerifier)
                    .unversioned_rustls_crypto_provider(std::sync::Arc::new(tls_crypto_provider()))
                    .build(),
            )
            .build()
            .new_agent()
    });

    send_with_agent(&AGENT, request, handler)
}

/// Sends `request` with `agent`, which must not turn HTTP statuses into
/// errors.
#[cfg(any(not(engine_http), test))]
fn send_with_agent(
    agent: &ureq::Agent,
    request: &Request,
    handler: &mut dyn ResponseHandler,
) -> anyhow::Result<()> {
    use std::io::{ErrorKind, Read};

    let mut builder = ureq::http::Request::builder()
        .method(request.method)
        .uri(request.url);
    for (name, value) in request.headers {
        builder = builder.header(*name, *value);
    }
    let http_request = builder
        .body(request.body)
        .map_err(|e| anyhow::anyhow!("Invalid HTTP request for URL {}: {e}", request.url))?;
    let http_request = agent
        .configure_request(http_request)
        .timeout_global(request.timeout)
        .build();
    let response = match agent.run(http_request) {
        Ok(response) => response,
        // Keep ureq's error as the cause, so logs and the failure event say
        // why the server couldn't be reached (an untrusted certificate, a DNS
        // failure, a refused connection) instead of only that it couldn't.
        Err(e) if is_transport_failure(&e) => {
            return Err(anyhow::Error::new(e).context(NetworkError::Transport))
        }
        Err(e) => return Err(e.into()),
    };

    let headers: Vec<Header> = response
        .headers()
        .iter()
        .map(|(name, value)| Header {
            name: name.as_str().to_string(),
            value: String::from_utf8_lossy(value.as_bytes()).into_owned(),
        })
        .collect();
    handler.on_response(response.status().as_u16(), &headers)?;

    // A body that stops mid-way (the peer disconnected, the connection timed
    // out) is a network failure; only the handler's own errors (a failed
    // write) are something else.
    let mut body = response.into_body().into_reader();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match body.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => handler.on_body(&buf[..n])?,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(anyhow::Error::new(e).context(NetworkError::Transport)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tls_offers_hybrid_post_quantum_key_exchange_first() {
        let groups: Vec<_> = tls_crypto_provider()
            .kx_groups
            .iter()
            .map(|g| g.name())
            .collect();
        assert_eq!(groups[0], rustls::NamedGroup::X25519MLKEM768);
        assert!(groups.contains(&rustls::NamedGroup::X25519));
    }

    #[test]
    fn find_header_ignores_case() {
        let headers = vec![Header {
            name: "Content-Length".to_string(),
            value: "12".to_string(),
        }];
        assert_eq!(find_header(&headers, "content-length"), Some("12"));
        assert_eq!(find_header(&headers, "content-range"), None);
    }

    #[test]
    fn engine_tls_failure_is_a_transport_failure_with_its_cause() {
        use crate::engine_callbacks::HttpError;
        let err = engine_error(
            HttpError::Tls(Some("certificate unknown".to_string())),
            "https://example.com",
        );
        assert_eq!(
            err.downcast_ref::<NetworkError>(),
            Some(&NetworkError::Transport)
        );
        assert_eq!(
            format!("{err:#}"),
            "Network request failed; the server could not be reached.: \
             TLS handshake failed: certificate unknown"
        );
        let err = engine_error(
            HttpError::Transport(Some("Connection refused".to_string())),
            "https://example.com",
        );
        assert_eq!(
            format!("{err:#}"),
            "Network request failed; the server could not be reached.: Connection refused"
        );
        let err = engine_error(HttpError::Protocol(None), "https://example.com");
        assert_eq!(err.downcast_ref::<NetworkError>(), None);
    }

    #[test]
    fn connection_failures_are_transport_failures() {
        let transport = [
            ureq::Error::HostNotFound,
            ureq::Error::ConnectionFailed,
            ureq::Error::Io(std::io::Error::other("reset")),
            ureq::Error::Timeout(ureq::Timeout::Global),
            ureq::Error::ConnectProxyFailed("403 Forbidden".to_string()),
            ureq::Error::Tls("no roots"),
            ureq::Error::Rustls(rustls::Error::General("bad certificate".to_string())),
        ];
        for err in &transport {
            assert!(is_transport_failure(err), "{err:?}");
        }
        let other = [
            ureq::Error::StatusCode(500),
            ureq::Error::BadUri("nope".to_string()),
            ureq::Error::TooManyRedirects,
        ];
        for err in &other {
            assert!(!is_transport_failure(err), "{err:?}");
        }
    }

    struct NoHandler;

    impl ResponseHandler for NoHandler {
        fn on_response(&mut self, _status: u16, _headers: &[Header]) -> anyhow::Result<()> {
            panic!("no response expected");
        }

        fn on_body(&mut self, _data: &[u8]) -> anyhow::Result<()> {
            panic!("no body expected");
        }
    }

    #[test]
    fn proxy_refusing_connect_is_a_transport_failure_with_its_cause() {
        use std::io::{Read, Write};

        // A proxy that refuses every CONNECT. It answers before any TLS, so
        // the request never leaves this machine.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_url = format!("http://{}", listener.local_addr().unwrap());
        let proxy = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut received = Vec::new();
            let mut buf = [0u8; 1024];
            while !received.ends_with(b"\r\n\r\n") {
                let n = stream.read(&mut buf).unwrap();
                assert_ne!(n, 0, "client closed before finishing CONNECT");
                received.extend_from_slice(&buf[..n]);
            }
            stream.write_all(b"HTTP/1.1 403 Forbidden\r\n\r\n").unwrap();
            String::from_utf8_lossy(&received).into_owned()
        });

        // The proxy is set explicitly: the agent in `ureq_send` reads
        // HTTPS_PROXY and friends, which tests running in parallel must not
        // touch.
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .proxy(Some(ureq::Proxy::new(&proxy_url).unwrap()))
            .build()
            .new_agent();
        let request = Request {
            method: "GET",
            url: "https://updates.example.com/api/v1/patches/check",
            headers: &[],
            body: &[],
            timeout: Some(Duration::from_secs(10)),
        };
        let err = send_with_agent(&agent, &request, &mut NoHandler).unwrap_err();

        assert!(proxy
            .join()
            .unwrap()
            .starts_with("CONNECT updates.example.com:443 HTTP/1.1"));
        assert_eq!(
            err.downcast_ref::<NetworkError>(),
            Some(&NetworkError::Transport)
        );
        assert!(
            matches!(
                err.downcast_ref::<ureq::Error>(),
                Some(ureq::Error::ConnectProxyFailed(_))
            ),
            "{err:#}"
        );
    }
}
