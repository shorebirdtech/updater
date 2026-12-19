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
    /// The longest the whole request may take, or `None` for no limit
    /// beyond the transport's idle timeout.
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

/// The longest a connection may wait for the server, with nothing sent or
/// received, before the request fails. A slow but steady download never
/// times out; a stalled one does, instead of holding the update (and the
/// updater's lock) for the life of the process. The engine's clients use
/// the same value.
#[cfg(any(not(engine_http), test))]
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// The agent `ureq_send` uses, failing a connection idle for `idle`.
#[cfg(any(not(engine_http), test))]
fn ureq_agent(idle: Duration) -> ureq::Agent {
    use ureq::tls::{RootCerts, TlsConfig};
    use ureq::unversioned::resolver::DefaultResolver;
    use ureq::unversioned::transport::{Connector, DefaultConnector};

    let config = ureq::Agent::config_builder()
        // Statuses are the caller's to judge, so ureq must not turn 4xx/5xx
        // into errors.
        .http_status_as_error(false)
        // Also refuses a redirect to a plain http URL.
        .https_only(!crate::network::HTTP_ALLOWED)
        .tls_config(
            TlsConfig::builder()
                .root_certs(RootCerts::PlatformVerifier)
                .unversioned_rustls_crypto_provider(std::sync::Arc::new(tls_crypto_provider()))
                .build(),
        )
        // Opening the TCP connection happens before `IdleTimeout` wraps it.
        .timeout_connect(Some(idle))
        .build();
    let connector = DefaultConnector::new().chain(IdleTimeout(idle));
    ureq::Agent::with_parts(config, connector, DefaultResolver::default())
}

/// Bounds every wait on a connection (for the response, for the next body
/// bytes, to send) at an idle timeout. ureq has only timeouts for a whole
/// phase (the whole body, say), which also fail a large download on a slow
/// network; each wait here is one socket read or write, so the limit is on
/// time without progress.
#[cfg(any(not(engine_http), test))]
#[derive(Debug)]
struct IdleTimeout(Duration);

#[cfg(any(not(engine_http), test))]
impl ureq::unversioned::transport::Connector<Box<dyn ureq::unversioned::transport::Transport>>
    for IdleTimeout
{
    type Out = IdleTransport;

    fn connect(
        &self,
        _: &ureq::unversioned::transport::ConnectionDetails,
        chained: Option<Box<dyn ureq::unversioned::transport::Transport>>,
    ) -> Result<Option<IdleTransport>, ureq::Error> {
        Ok(chained.map(|inner| IdleTransport {
            inner,
            idle: self.0,
        }))
    }
}

#[cfg(any(not(engine_http), test))]
#[derive(Debug)]
struct IdleTransport {
    inner: Box<dyn ureq::unversioned::transport::Transport>,
    idle: Duration,
}

#[cfg(any(not(engine_http), test))]
impl IdleTransport {
    /// `timeout`, or the idle timeout if that comes first.
    fn bounded(
        &self,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> ureq::unversioned::transport::NextTimeout {
        use ureq::unversioned::transport::time::Duration as UreqDuration;
        if *timeout.after <= self.idle {
            return timeout;
        }
        ureq::unversioned::transport::NextTimeout {
            after: UreqDuration::Exact(self.idle),
            ..timeout
        }
    }

    /// Says a wait that timed out on the idle timeout did so, rather than
    /// letting it carry the reason of ureq's own, later, timeout.
    fn idle_error<T>(
        &self,
        timeout: ureq::unversioned::transport::NextTimeout,
        bounded: ureq::unversioned::transport::NextTimeout,
        result: Result<T, ureq::Error>,
    ) -> Result<T, ureq::Error> {
        match result {
            Err(ureq::Error::Timeout(_)) if bounded != timeout => {
                Err(ureq::Error::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("no data sent or received for {:?}", self.idle),
                )))
            }
            other => other,
        }
    }
}

#[cfg(any(not(engine_http), test))]
impl ureq::unversioned::transport::Transport for IdleTransport {
    fn buffers(&mut self) -> &mut dyn ureq::unversioned::transport::Buffers {
        self.inner.buffers()
    }

    fn transmit_output(
        &mut self,
        amount: usize,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> Result<(), ureq::Error> {
        let bounded = self.bounded(timeout);
        let result = self.inner.transmit_output(amount, bounded);
        self.idle_error(timeout, bounded, result)
    }

    fn await_input(
        &mut self,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> Result<bool, ureq::Error> {
        let bounded = self.bounded(timeout);
        // With a socket timeout set , Linux doesn't restart a
        // read that a signal interrupted even for SA_RESTART handlers; it
        // fails the read as interrupted. Nothing was read, so wait again.
        let result = loop {
            match self.inner.await_input(bounded) {
                Err(ureq::Error::Io(e)) if e.kind() == std::io::ErrorKind::Interrupted => {
                    continue;
                }
                r => break r,
            }
        };
        self.idle_error(timeout, bounded, result)
    }

    fn is_open(&mut self) -> bool {
        self.inner.is_open()
    }

    fn is_tls(&self) -> bool {
        self.inner.is_tls()
    }
}

/// Sends through `ureq`.
#[cfg(any(not(engine_http), test))]
pub fn ureq_send(request: &Request, handler: &mut dyn ResponseHandler) -> anyhow::Result<()> {
    static AGENT: std::sync::LazyLock<ureq::Agent> =
        std::sync::LazyLock::new(|| ureq_agent(IDLE_TIMEOUT));
    ureq_send_with(&AGENT, request, handler)
}

#[cfg(any(not(engine_http), test))]
fn ureq_send_with(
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
        Err(
            e @ (ureq::Error::HostNotFound
            | ureq::Error::ConnectionFailed
            | ureq::Error::Io(_)
            | ureq::Error::Timeout(_)
            // An untrusted certificate, or no system roots to check it with.
            | ureq::Error::Tls(_)
            | ureq::Error::Rustls(_)),
        ) => return Err(anyhow::Error::new(e).context(NetworkError::Transport)),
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

    /// Serves one request on a local port, answering with `respond`, and
    /// returns its URL.
    fn serve_once(respond: fn(&mut std::net::TcpStream)) -> String {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/patch", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut byte = [0u8; 1];
            while !request.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                request.push(byte[0]);
            }
            respond(&mut stream);
        });
        url
    }

    struct Collect(Vec<u8>);
    impl ResponseHandler for Collect {
        fn on_response(&mut self, _: u16, _: &[Header]) -> anyhow::Result<()> {
            Ok(())
        }
        fn on_body(&mut self, data: &[u8]) -> anyhow::Result<()> {
            self.0.extend_from_slice(data);
            Ok(())
        }
    }

    /// Gets `url` with no overall timeout through an agent whose idle
    /// timeout is `idle`.
    fn get_with_idle_timeout(url: &str, idle: Duration) -> (anyhow::Result<()>, Vec<u8>, Duration) {
        let agent = ureq_agent(idle);
        let request = Request {
            method: "GET",
            url,
            headers: &[],
            body: &[],
            timeout: None,
        };
        let mut body = Collect(Vec::new());
        let start = std::time::Instant::now();
        let result = ureq_send_with(&agent, &request, &mut body);
        (result, body.0, start.elapsed())
    }

    #[test]
    fn server_that_never_answers_times_out_as_network() {
        let url = serve_once(|_| std::thread::sleep(Duration::from_secs(10)));
        let (result, _, elapsed) = get_with_idle_timeout(&url, Duration::from_millis(300));
        let err = result.unwrap_err();
        assert_eq!(
            err.downcast_ref::<NetworkError>(),
            Some(&NetworkError::Transport),
            "{err:#}"
        );
        assert!(
            format!("{err:#}").contains("no data sent or received for 300ms"),
            "{err:#}"
        );
        assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
    }

    #[test]
    fn download_that_stalls_mid_body_times_out_as_network() {
        use std::io::Write;
        let url = serve_once(|stream| {
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\npartial");
            let _ = stream.flush();
            std::thread::sleep(Duration::from_secs(10));
        });
        let (result, body, elapsed) = get_with_idle_timeout(&url, Duration::from_millis(300));
        let err = result.unwrap_err();
        assert_eq!(
            err.downcast_ref::<NetworkError>(),
            Some(&NetworkError::Transport),
            "{err:#}"
        );
        assert!(
            format!("{err:#}").contains("no data sent or received for 300ms"),
            "{err:#}"
        );
        assert_eq!(body, b"partial");
        assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
    }

    /// The limit is on time without progress, not on the whole download.
    #[test]
    fn slow_but_steady_download_does_not_time_out() {
        use std::io::Write;
        let url = serve_once(|stream| {
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\n\r\n");
            for _ in 0..20 {
                std::thread::sleep(Duration::from_millis(100));
                let _ = stream.write_all(b"x");
                let _ = stream.flush();
            }
        });
        let (result, body, elapsed) = get_with_idle_timeout(&url, Duration::from_secs(1));
        result.unwrap();
        assert_eq!(body, [b'x'; 20]);
        assert!(elapsed > Duration::from_millis(1900), "{elapsed:?}");
    }

    /// Signals that interrupt a read (the Dart VM's, say) don't fail the
    /// request.
    #[cfg(unix)]
    #[test]
    fn signals_during_a_read_do_not_fail_the_request() {
        use std::io::Write;
        use std::os::unix::thread::JoinHandleExt;
        extern "C" fn ignore(_: libc::c_int) {}
        // SAFETY: installs a handler that does nothing, with SA_RESTART as
        // the VM's are.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = ignore as extern "C" fn(libc::c_int) as usize;
            action.sa_flags = libc::SA_RESTART;
            libc::sigaction(libc::SIGUSR2, &action, std::ptr::null_mut());
        }
        let url = serve_once(|stream| {
            std::thread::sleep(Duration::from_millis(500));
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
        });
        let request =
            std::thread::spawn(move || get_with_idle_timeout(&url, Duration::from_secs(5)));
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(20));
            // SAFETY: the thread is alive until joined below.
            unsafe { libc::pthread_kill(request.as_pthread_t(), libc::SIGUSR2) };
        }
        let (result, body, _) = request.join().unwrap();
        result.unwrap();
        assert_eq!(body, b"ok");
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
}
