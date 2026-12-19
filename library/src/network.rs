// This file's job is to deal with the update_server and network side
// of the updater library.

use anyhow::bail;
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;
use std::string::ToString;

use crate::config::{current_arch, current_platform, UpdateConfig};
use crate::crash_reporting::{CrashFramePayload, CrashRecordV1};
use crate::events::PatchEvent;
use crate::file_errors::{FileOperation, IoResultExt};
use crate::http::{find_header, Header, Request, ResponseHandler, SendFn, PLATFORM_SEND};

pub fn patches_check_url(base_url: &str) -> String {
    format!("{base_url}/api/v1/patches/check")
}

fn patches_events_url(base_url: &str) -> String {
    format!("{base_url}/api/v1/patches/events")
}

pub fn patches_crashes_url(base_url: &str) -> String {
    format!("{base_url}/api/v1/patches/crashes")
}

/// Whether this build may send requests to plain `http` URLs: only with the
/// `allow-http` Cargo feature (see library/Cargo.toml), and in this crate's
/// own unit tests, whose servers speak plain http.
///
/// cbindgen:ignore
pub(crate) const HTTP_ALLOWED: bool = cfg!(any(test, feature = "allow-http"));

/// A URL the updater won't send a request to: not `https`.
#[derive(Debug, PartialEq, Eq)]
pub struct InsecureUrl(pub String);

impl std::fmt::Display for InsecureUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Refusing a URL that isn't https: {}", self.0)
    }
}

impl std::error::Error for InsecureUrl {}

/// Whether `url` is an absolute `https` URL with a host. The scheme (up to
/// the first `:`, RFC 3986 §3.1) compares case-insensitively; `http`, any
/// other scheme, and a URL with no scheme are all refused.
pub fn is_https_url(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once(':') else {
        return false;
    };
    let Some(after_slashes) = rest.strip_prefix("//") else {
        return false;
    };
    let authority = after_slashes
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    let host_and_port = authority.rsplit('@').next().unwrap_or_default();
    scheme.eq_ignore_ascii_case("https")
        && !host_and_port.is_empty()
        && !host_and_port.starts_with(':')
}

/// Refuses `url` unless it's `https` (see [`is_https_url`]) or this build
/// allows plain http ([`HTTP_ALLOWED`]).
pub fn require_https(url: &str) -> Result<(), InsecureUrl> {
    if http_allowed() || is_https_url(url) {
        Ok(())
    } else {
        Err(InsecureUrl(url.to_string()))
    }
}

#[cfg(not(test))]
fn http_allowed() -> bool {
    HTTP_ALLOWED
}

#[cfg(test)]
thread_local! {
    static ENFORCE_HTTPS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn http_allowed() -> bool {
    !ENFORCE_HTTPS.with(std::cell::Cell::get)
}

/// Runs `f` with https required on this thread, as a build without the
/// `allow-http` feature requires it, so a unit test can check where a URL is
/// refused.
#[cfg(test)]
pub(crate) fn testing_with_https_required<R>(f: impl FnOnce() -> R) -> R {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            ENFORCE_HTTPS.with(|e| e.set(false));
        }
    }
    ENFORCE_HTTPS.with(|e| e.set(true));
    let _reset = Reset;
    f()
}

pub type PatchCheckRequestFn = fn(&str, PatchCheckRequest) -> anyhow::Result<PatchCheckResponse>;
pub type DownloadToPathFn = fn(
    url: &str,
    dest: &Path,
    resume: Option<&Resume>,
    on_response: &mut dyn FnMut(&DownloadResponse) -> anyhow::Result<()>,
) -> anyhow::Result<DownloadResult>;

/// Where a download picks up: the bytes already in the file, and the
/// validator recorded for the object (a strong `ETag` or `Last-Modified`),
/// sent as `If-Range`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Resume {
    pub offset: u64,
    pub validator: Option<String>,
}

/// What the server said about the object, passed to the download's
/// `on_response` before any body byte is written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadResponse {
    /// The object's full size, when the response says it.
    pub expected_size: Option<u64>,
    /// What to send as `If-Range` on a resume: the object's strong `ETag`,
    /// else its `Last-Modified`, when the response has one.
    pub validator: Option<String>,
}
pub type ReportEventFn = fn(&str, CreatePatchEventRequest) -> anyhow::Result<()>;
pub type ReportCrashFn = fn(&str, CreateCrashReportRequest) -> anyhow::Result<()>;

/// Result of a download operation.
#[derive(Debug, Clone)]
pub struct DownloadResult {
    /// Total bytes written to the file (including any previously downloaded bytes on resume).
    pub total_bytes: u64,
    /// The object's full size, from `Content-Length` (200) or
    /// `Content-Range` (206 or 416), if the response said it.
    pub content_length: Option<u64>,
}

/// A container for network callbacks which can be mocked out for testing.
#[derive(Clone)]
pub struct NetworkHooks {
    /// The function to call to send a patch check request.
    pub patch_check_request_fn: PatchCheckRequestFn,
    /// The function to call to download a file.
    pub download_to_path_fn: DownloadToPathFn,
    /// The function to call to report patch install success.
    pub report_event_fn: ReportEventFn,
    /// The function to call to upload a crash report.
    pub report_crash_fn: ReportCrashFn,
}

// We have to implement Debug by hand since fn types don't implement it.
impl core::fmt::Debug for NetworkHooks {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NetworkHooks")
            .field("patch_check_request_fn", &"<fn>")
            .field("download_to_path_fn", &"<fn>")
            .field("report_event_fn", &"<fn>")
            .field("report_crash_fn", &"<fn>")
            .finish()
    }
}

impl Default for NetworkHooks {
    fn default() -> Self {
        Self {
            patch_check_request_fn: patch_check_request_default,
            download_to_path_fn: download_to_path_default,
            report_event_fn: report_event_default,
            report_crash_fn: report_crash_default,
        }
    }
}

pub fn patch_check_request_default(
    url: &str,
    request: PatchCheckRequest,
) -> anyhow::Result<PatchCheckResponse> {
    patch_check_request_with(PLATFORM_SEND, url, request)
}

fn patch_check_request_with(
    send: SendFn,
    url: &str,
    request: PatchCheckRequest,
) -> anyhow::Result<PatchCheckResponse> {
    shorebird_info!("Sending patch check request: {}", request.log_line());
    let body = post_json(send, url, &request, None)?;
    let parsed = serde_json::from_slice(&body).map_err(from_patch_check_body_error)?;
    shorebird_debug!("Patch check response: {:?}", parsed);
    Ok(parsed)
}

/// Default download implementation: streams to a file, resuming a partial
/// download with standard HTTP range requests (RFC 9110 §14).
pub fn download_to_path_default(
    url: &str,
    dest: &Path,
    resume: Option<&Resume>,
    on_response: &mut dyn FnMut(&DownloadResponse) -> anyhow::Result<()>,
) -> anyhow::Result<DownloadResult> {
    download_to_path_with(PLATFORM_SEND, url, dest, resume, on_response)
}

/// The server can't continue the file on disk from its end: a 416, or a 206
/// for a different range than asked. A 416 always means this updater's state
/// is out of step with the server, whatever its `Content-Range` says, so the
/// bytes on disk are useless.
#[derive(Debug)]
struct RangeUnusable(String);

impl std::fmt::Display for RangeUnusable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RangeUnusable {}

pub(crate) fn download_to_path_with(
    send: SendFn,
    url: &str,
    dest: &Path,
    resume: Option<&Resume>,
    on_response: &mut dyn FnMut(&DownloadResponse) -> anyhow::Result<()>,
) -> anyhow::Result<DownloadResult> {
    match download_once(send, url, dest, resume, on_response) {
        Err(e) if resume.is_some() && e.downcast_ref::<RangeUnusable>().is_some() => {
            shorebird_info!("{}; downloading the whole file", e);
            if let Err(e) = std::fs::remove_file(dest) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    return Err(e).with_file_context(FileOperation::DeleteFile, dest);
                }
            }
            crate::crash_point::crash_point("unusable partial download removed");
            download_once(send, url, dest, None, on_response)
        }
        result => result,
    }
}

fn download_once(
    send: SendFn,
    url: &str,
    dest: &Path,
    resume: Option<&Resume>,
    on_response: &mut dyn FnMut(&DownloadResponse) -> anyhow::Result<()>,
) -> anyhow::Result<DownloadResult> {
    let offset = resume.map_or(0, |r| r.offset);
    let range = format!("bytes={offset}-");
    let mut headers: Vec<(&str, &str)> = Vec::new();
    if offset > 0 {
        headers.push(("Range", &range));
        if let Some(validator) = resume.and_then(|r| r.validator.as_deref()) {
            headers.push(("If-Range", validator));
        }
    }
    let mut download = DownloadHandler {
        dest,
        offset,
        resume_validator: resume.and_then(|r| r.validator.clone()),
        on_response,
        file: None,
        expected_size: None,
    };
    let result = send_checked(
        send,
        &Request {
            method: "GET",
            url,
            headers: &headers,
            body: &[],
            timeout: None,
        },
        &mut download,
    );
    let unsatisfiable = result.as_ref().err().is_some_and(|e| {
        matches!(
            e.downcast_ref::<NetworkError>(),
            Some(NetworkError::Server { status: 416, .. })
        )
    });
    if offset > 0 && unsatisfiable {
        return Err(anyhow::Error::new(RangeUnusable(format!(
            "Server can't resume from byte {offset} (416)"
        ))));
    }
    if let Err(e) = result {
        // The transport failed after the last byte arrived (a connection
        // that drops before the server's end-of-stream, say): the download
        // is complete all the same.
        let on_disk = std::fs::metadata(dest).map(|m| m.len()).ok();
        match (download.file.is_some(), download.expected_size, on_disk) {
            (true, Some(size), Some(len)) if len == size => {
                shorebird_info!(
                    "All {} bytes arrived before the request failed: {:#}",
                    size,
                    e
                );
            }
            _ => return Err(e),
        }
    }
    if download.file.is_none() {
        bail!("HTTP client completed without delivering a response");
    }

    // On disk before the caller records `Downloaded`, so a power loss can't
    // leave that record over bytes that were never written.
    if let Some(file) = &download.file {
        file.sync_all()
            .with_file_context(FileOperation::WriteFile, dest)?;
    }
    let total_bytes = std::fs::metadata(dest)
        .with_file_context(FileOperation::ReadFile, dest)?
        .len();

    Ok(DownloadResult {
        total_bytes,
        content_length: download.expected_size,
    })
}

/// How long an event post may take. The flush that sends it holds a lock
/// other flushes wait on, so one that never gets an answer must give up.
const REPORT_EVENT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

pub fn report_event_default(url: &str, request: CreatePatchEventRequest) -> anyhow::Result<()> {
    report_event_with(PLATFORM_SEND, url, request)
}

fn report_event_with(
    send: SendFn,
    url: &str,
    request: CreatePatchEventRequest,
) -> anyhow::Result<()> {
    post_json(send, url, &request, Some(REPORT_EVENT_TIMEOUT))?;
    Ok(())
}

pub fn report_crash_default(url: &str, request: CreateCrashReportRequest) -> anyhow::Result<()> {
    report_crash_with(PLATFORM_SEND, url, request)
}

fn report_crash_with(
    send: SendFn,
    url: &str,
    request: CreateCrashReportRequest,
) -> anyhow::Result<()> {
    post_json(send, url, &request, Some(REPORT_EVENT_TIMEOUT))?;
    Ok(())
}

/// The largest JSON response body we read, the limit `ureq` applies to
/// `read_json`. Patch check responses are a few hundred bytes.
const MAX_JSON_RESPONSE_BYTES: usize = 10 * 1024 * 1024;

/// POSTs `request` as JSON and returns the response body.
fn post_json<T: Serialize>(
    send: SendFn,
    url: &str,
    request: &T,
    timeout: Option<std::time::Duration>,
) -> anyhow::Result<Vec<u8>> {
    let body = serde_json::to_vec(request)?;
    let mut response = BufferHandler { body: Vec::new() };
    send_checked(
        send,
        &Request {
            method: "POST",
            url,
            headers: &[("Content-Type", "application/json; charset=utf-8")],
            body: &body,
            timeout,
        },
        &mut response,
    )?;
    Ok(response.body)
}

/// Sends `request`, turning a non-2xx status into [`NetworkError::Server`]
/// before `handler` sees the response, so `handler` never reads or writes an
/// error body. A JSON error body is read (up to [`MAX_ERROR_BODY_BYTES`]) for
/// the server's own `{code, message}`; any other is never waited on.
fn send_checked(
    send: SendFn,
    request: &Request,
    handler: &mut dyn ResponseHandler,
) -> anyhow::Result<()> {
    // Every request goes through here: the last check that it's https.
    require_https(request.url)?;
    // Ask for the bytes as stored. Platform clients otherwise ask for gzip
    // and decode it, and a decoded download fails its Content-Length check.
    let mut headers = vec![("Accept-Encoding", "identity")];
    headers.extend_from_slice(request.headers);
    let request = Request {
        headers: &headers,
        ..*request
    };
    let mut check = StatusCheck {
        inner: handler,
        error: None,
    };
    let result = send(&request, &mut check);
    match check.error {
        // The server answered with an error status; that's the failure,
        // whether or not its body arrived whole.
        Some(ErrorResponse { status, body }) => Err(NetworkError::Server {
            status,
            error: serde_json::from_slice(&body).ok(),
        }
        .into()),
        None => result,
    }
}

/// Error bodies are a short JSON object; read no more than this of one.
const MAX_ERROR_BODY_BYTES: usize = 16 * 1024;

struct ErrorResponse {
    status: u16,
    body: Vec<u8>,
}

struct StatusCheck<'a> {
    inner: &'a mut dyn ResponseHandler,
    /// Set when the status isn't 2xx and the body is JSON, which may be ours.
    error: Option<ErrorResponse>,
}

impl ResponseHandler for StatusCheck<'_> {
    fn on_response(&mut self, status: u16, headers: &[Header]) -> anyhow::Result<()> {
        if (200..300).contains(&status) {
            return self.inner.on_response(status, headers);
        }
        // Only our JSON body explains anything; stop at once for any other
        // (a load balancer's HTML page, a CDN's XML) rather than wait on it.
        let is_json =
            find_header(headers, "content-type").is_some_and(|v| v.starts_with("application/json"));
        if !is_json {
            return Err(NetworkError::Server {
                status,
                error: None,
            }
            .into());
        }
        self.error = Some(ErrorResponse {
            status,
            body: Vec::new(),
        });
        Ok(())
    }

    fn on_body(&mut self, data: &[u8]) -> anyhow::Result<()> {
        let Some(error) = &mut self.error else {
            return self.inner.on_body(data);
        };
        if error.body.len() + data.len() > MAX_ERROR_BODY_BYTES {
            // Too big to be ours: give up on it; send_checked reports the
            // status alone.
            error.body.clear();
            bail!("Error body exceeds {MAX_ERROR_BODY_BYTES} bytes");
        }
        error.body.extend_from_slice(data);
        Ok(())
    }
}

/// Collects a JSON response body in memory.
struct BufferHandler {
    body: Vec<u8>,
}

impl ResponseHandler for BufferHandler {
    fn on_response(&mut self, _status: u16, _headers: &[Header]) -> anyhow::Result<()> {
        Ok(())
    }

    fn on_body(&mut self, data: &[u8]) -> anyhow::Result<()> {
        if self.body.len() + data.len() > MAX_JSON_RESPONSE_BYTES {
            bail!("Response body exceeds {MAX_JSON_RESPONSE_BYTES} bytes");
        }
        self.body.extend_from_slice(data);
        Ok(())
    }
}

/// Streams a download into `dest`, appending only when the server sent the
/// range that was asked for.
struct DownloadHandler<'a> {
    dest: &'a Path,
    offset: u64,
    resume_validator: Option<String>,
    on_response: &'a mut dyn FnMut(&DownloadResponse) -> anyhow::Result<()>,
    file: Option<File>,
    expected_size: Option<u64>,
}

impl ResponseHandler for DownloadHandler<'_> {
    fn on_response(&mut self, status: u16, headers: &[Header]) -> anyhow::Result<()> {
        let dest = self.dest;
        let validator = if_range_validator(headers);
        let append = if status == 206 {
            let Some((start, end, size)) = parse_content_range(headers) else {
                return Err(anyhow::Error::new(RangeUnusable(
                    "Partial response without a usable Content-Range".to_string(),
                )));
            };
            // `Range: bytes=<offset>-` asks for everything from the offset
            // to the end of the object.
            if start != self.offset || size.is_some_and(|size| end + 1 != size) {
                return Err(anyhow::Error::new(RangeUnusable(format!(
                    "Asked for bytes {}- of the object, got {start}-{end}/{}",
                    self.offset,
                    size.map_or("*".to_string(), |s| s.to_string())
                ))));
            }
            self.expected_size = size;
            self.offset > 0
        } else {
            // 200: the whole object. A server that ignores Range, or an
            // If-Range that no longer matches, sends this: start over.
            self.expected_size =
                find_header(headers, "content-length").and_then(|v| v.parse::<u64>().ok());
            false
        };
        // Truncate an old file before recording the new size, so the record
        // never describes bytes from another response.
        self.file = Some(if append {
            let mut f = OpenOptions::new()
                .write(true)
                .open(dest)
                .with_file_context(FileOperation::WriteFile, dest)?;
            f.seek(SeekFrom::Start(self.offset))
                .with_file_context(FileOperation::WriteFile, dest)?;
            f
        } else {
            File::create(dest).with_file_context(FileOperation::CreateFile, dest)?
        });
        crate::crash_point::crash_point("download file opened");
        // Record what the server said before writing a byte, so a file that
        // reaches `expected_size` is known complete whatever happens next.
        (self.on_response)(&DownloadResponse {
            expected_size: self.expected_size,
            validator: validator.or_else(|| {
                if append {
                    self.resume_validator.clone()
                } else {
                    None
                }
            }),
        })?;
        Ok(())
    }

    fn on_body(&mut self, data: &[u8]) -> anyhow::Result<()> {
        let dest = self.dest;
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("Body arrived before response headers"))?;
        for piece in data.chunks(crate::crash_point::BODY_WRITE_SIZE) {
            file.write_all(piece)
                .with_file_context(FileOperation::WriteFile, dest)?;
            crate::crash_point::crash_point("download body written");
        }
        Ok(())
    }
}

/// A typed network-layer failure.
///
/// Preserving the failure as a concrete type (rather than a `bail!`-ed string)
/// lets the failure classifier in `updater.rs` distinguish "the server answered
/// with an error status" from "we never reached the server". This is internal
/// enabling work for the categorized-failure surface planned in the
/// `shorebird_code_push` v3 PRD (Change #7: sealed `Failed{category, code,
/// retryable}`). It is intentionally *not* exposed across the C ABI — the FFI
/// still flattens every failure to `SHOREBIRD_UPDATE_ERROR` today.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NetworkError {
    /// The server was reached but responded with a non-success HTTP status.
    /// `error` is the server's own explanation, when the body was ours.
    Server {
        status: u16,
        error: Option<ServerError>,
    },
    /// The request never reached the server (offline, DNS failure, connection
    /// refused), or the connection failed mid-response (the peer disconnected,
    /// a timeout).
    Transport,
    /// A success status whose body wasn't JSON, so something other than our
    /// server answered (a captive portal or a proxy).
    UnexpectedResponse,
}

/// The `{code, message}` body our server sends with an error status, such as
/// `patches_check_limit_exceeded` when an app is over its install limit.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct ServerError {
    pub code: String,
    pub message: String,
}

impl std::fmt::Display for NetworkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // These messages are not shown to end users — they surface only in logs
        // and the server-bound failure diagnostic event. They must stay generic
        // across all network operations (patch check, download, event report).
        match self {
            NetworkError::Server {
                status,
                error: Some(error),
            } => write!(f, "{} (status {status}): {}", error.code, error.message),
            // `POST /api/v1/patches/events` answers 429 with a `rate_limited`
            // body, which matches the arm above. What reaches here is a 429
            // with no body of ours, from infrastructure in front of the server
            // shedding load. `is_refused_event` counts neither as a refusal,
            // so a rate-limited event stays queued for a later flush.
            NetworkError::Server {
                status: 429,
                error: None,
            } => write!(f, "The server is busy (status 429); try again later."),
            NetworkError::Server {
                status,
                error: None,
            } => write!(f, "Request failed with status: {status}"),
            NetworkError::Transport => {
                write!(
                    f,
                    "Network request failed; the server could not be reached."
                )
            }
            NetworkError::UnexpectedResponse => write!(
                f,
                "The response was not from the Shorebird server; a captive portal or proxy may be answering in its place."
            ),
        }
    }
}

impl std::error::Error for NetworkError {}

/// Classifies a 2xx patch check body that didn't parse.
fn from_patch_check_body_error(error: serde_json::Error) -> anyhow::Error {
    match error.classify() {
        // Not JSON at all: something between the device and us (a captive
        // portal, a filtering proxy) answered, not our server.
        serde_json::error::Category::Syntax | serde_json::error::Category::Eof => {
            anyhow::Error::new(error).context(NetworkError::UnexpectedResponse)
        }
        // JSON, but not the shape we expect: our server's bug, not the network.
        serde_json::error::Category::Data => {
            anyhow::Error::new(error).context(crate::updater::UpdateError::BadServerResponse)
        }
        // Parsing an in-memory slice does no IO; kept for exhaustiveness.
        serde_json::error::Category::Io => anyhow::Error::new(error),
    }
}

/// Parses a 206's `Content-Range: bytes <start>-<end>/<size>` into its
/// first and last byte and, unless it is `*`, the object's size.
fn parse_content_range(headers: &[Header]) -> Option<(u64, u64, Option<u64>)> {
    let value = find_header(headers, "content-range")?.trim();
    let rest = value.strip_prefix("bytes ")?.trim();
    let (range, size) = rest.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let start = start.trim().parse::<u64>().ok()?;
    let end = end.trim().parse::<u64>().ok()?;
    let size = match size.trim() {
        "*" => None,
        size => Some(size.parse::<u64>().ok()?),
    };
    (start <= end).then_some((start, end, size))
}

/// The validator to send in `If-Range` when resuming this response: its
/// ETag if strong, else its `Last-Modified`. If-Range never takes a weak
/// ETag (RFC 9110 §13.1.5).
fn if_range_validator(headers: &[Header]) -> Option<String> {
    match find_header(headers, "etag").map(str::trim) {
        Some(etag) if !etag.starts_with("W/") => Some(etag.to_string()),
        _ => find_header(headers, "last-modified").map(|v| v.trim().to_string()),
    }
}

#[cfg(test)]
/// Panicking placeholder for tests that should never reach the download step.
pub const UNEXPECTED_DOWNLOAD: DownloadToPathFn = |_, _, _, _| panic!("unexpected download call");

#[cfg(test)]
/// Panicking placeholder for tests that should never reach the report step.
#[allow(dead_code)]
pub const UNEXPECTED_REPORT: ReportEventFn = |_, _| panic!("unexpected report event call");

#[cfg(test)]
/// Unit tests can call this to mock out the network calls. Use
/// `UNEXPECTED_DOWNLOAD` or `UNEXPECTED_REPORT` for hooks that should
/// not be called in a given test.
pub fn testing_set_network_hooks(
    patch_check_request_fn: PatchCheckRequestFn,
    download_to_path_fn: DownloadToPathFn,
    report_event_fn: ReportEventFn,
) {
    crate::config::with_config_mut(|maybe_config| match maybe_config {
        Some(config) => {
            config.network_hooks = NetworkHooks {
                patch_check_request_fn,
                download_to_path_fn,
                report_event_fn,
                report_crash_fn: report_crash_default,
            };
        }
        None => {
            panic!("testing_set_network_hooks called before config was initialized");
        }
    });
}

#[cfg(test)]
pub fn testing_set_report_crash_hook(report_crash_fn: ReportCrashFn) {
    crate::config::with_config_mut(|maybe_config| match maybe_config {
        Some(config) => {
            config.network_hooks.report_crash_fn = report_crash_fn;
        }
        None => {
            panic!("testing_set_report_crash_hook called before config was initialized");
        }
    });
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PatchAssetManifestRef {
    pub manifest_url: String,
    pub blob_base_url: String,
    pub hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash_signature: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Patch {
    /// Starts at 1 for each new release and increases monotonically.
    pub number: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash_signature: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_manifest: Option<PatchAssetManifestRef>,
}

impl Patch {
    pub fn code(number: usize, download_url: impl Into<String>, hash: impl Into<String>) -> Self {
        Self {
            number,
            hash: Some(hash.into()),
            download_url: Some(download_url.into()),
            hash_signature: None,
            asset_manifest: None,
        }
    }

    /// Every URL the offer asks the updater to fetch from.
    pub fn urls(&self) -> impl Iterator<Item = &str> {
        let manifest = self
            .asset_manifest
            .iter()
            .flat_map(|m| [m.manifest_url.as_str(), m.blob_base_url.as_str()]);
        self.download_url.as_deref().into_iter().chain(manifest)
    }
}

/// The request body for the patch check endpoint.
///
/// Any edits to this struct should be made carefully and in accordance
/// with our privacy policy, <https://shorebird.dev/privacy/>, and should
/// keep the list of what Shorebird collects up to date:
/// <https://docs.shorebird.dev/system/what-shorebird-collects/>
#[derive(Serialize)]
pub struct PatchCheckRequest {
    /// The Shorebird app_id built into the shorebird.yaml in the app.
    /// app_ids are unique to each app and are used to identify the app
    /// within Shorebird's system (similar to a bundle identifier).  They
    /// are not secret and are safe to share publicly.
    /// <https://docs.shorebird.dev/concepts>
    pub app_id: String,
    /// The Shorebird channel built into the shorebird.yaml in the app.
    /// This is not currently used, but intended for future use to allow
    /// staged rollouts of patches.
    pub channel: String,
    /// The release version from AndroidManifest.xml, Info.plist in the app.
    /// This is used to identify the version of the app that the client is
    /// running.  Patches are keyed to release versions and will only be
    /// offered to clients running the same release version. For an
    /// add-to-app module it is the version baked into shorebird.yaml.
    pub release_version: String,
    /// The host app's bundle identifier, when the engine knows it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_bundle_id: Option<String>,
    /// The host app's version, sent only when it differs from
    /// `release_version`. Absent means equal to `release_version`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_version: Option<String>,
    /// Platform (e.g. "android", "ios", "windows", "macos", "linux").
    pub platform: String,
    /// Architecture we're running (e.g. "aarch64", "x86", "x86_64").
    pub arch: String,
    /// The anonymous install identifier. A random UUID generated by Shorebird,
    /// per install rather than per device, and _not_ the device's UUID or any
    /// other identifier that has meaning outside of Shorebird.
    pub client_id: String,
    /// The number of the patch currently running on the device, if any.
    ///
    /// Supersedes the legacy `patch_number` field. `patch_number` is
    /// retained server-side for compatibility with older clients that still
    /// rely on its short-circuit response path; newer updaters populate
    /// this field instead.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_patch_number: Option<usize>,
}

/// Hand-written so `client_id` cannot reach a log through a `{:?}` render of
/// this struct. The field still serializes, since it is part of the patch
/// check payload the server counts installs from.
impl std::fmt::Debug for PatchCheckRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Destructured without `..` so a field added to this struct fails to
        // compile here rather than silently vanishing from the render.
        let Self {
            app_id,
            channel,
            release_version,
            host_bundle_id,
            host_version,
            platform,
            arch,
            client_id: _,
            current_patch_number,
        } = self;
        f.debug_struct("PatchCheckRequest")
            .field("app_id", app_id)
            .field("channel", channel)
            .field("release_version", release_version)
            .field("host_bundle_id", host_bundle_id)
            .field("host_version", host_version)
            .field("platform", platform)
            .field("arch", arch)
            .field("client_id", &"<redacted>")
            .field("current_patch_number", current_patch_number)
            .finish()
    }
}

impl PatchCheckRequest {
    pub fn new(
        config: &UpdateConfig,
        client_id: &str,
        current_patch_number: Option<usize>,
    ) -> PatchCheckRequest {
        PatchCheckRequest {
            app_id: config.app_id.clone(),
            channel: config.channel.clone(),
            release_version: config.release_version.clone(),
            host_bundle_id: config.host_bundle_id.clone(),
            host_version: config.reported_host_version(),
            platform: current_platform().to_string(),
            arch: current_arch().to_string(),
            client_id: client_id.to_string(),
            current_patch_number,
        }
    }

    /// The fields of this request that are safe to log, in the order
    /// troubleshooting asks users to read them off the line.
    ///
    /// Split out from the log call because `shorebird_info!` expands to
    /// `println!` under `cfg(test)`, so a test cannot assert what the macro
    /// emitted. Returning the line lets a test check that `client_id` is
    /// absent from it.
    fn log_line(&self) -> String {
        // Destructured without `..` so a field added to this struct fails to
        // compile here rather than silently vanishing from the line.
        let Self {
            app_id,
            channel,
            release_version,
            host_bundle_id,
            host_version,
            platform,
            arch,
            client_id: _,
            current_patch_number,
        } = self;
        let mut line =
            format!("app_id: {app_id}, channel: {channel}, release_version: {release_version}");
        if let Some(host_bundle_id) = host_bundle_id {
            line.push_str(&format!(", host_bundle_id: {host_bundle_id}"));
        }
        if let Some(host_version) = host_version {
            line.push_str(&format!(", host_version: {host_version}"));
        }
        line.push_str(&format!(
            ", platform: {platform}, arch: {arch}, current_patch_number: {current_patch_number:?}"
        ));
        line
    }
}

/// The request body for the create patch install event endpoint.
///
/// We may want to consider making this more generic if/when we add more events
/// using something like <https://github.com/dtolnay/typetag>.
#[derive(Debug, Serialize)]
pub struct CreatePatchEventRequest {
    pub(crate) event: PatchEvent,
}

/// Identifier-free crash report body for `POST /api/v1/patches/crashes`.
///
/// Intentionally carries no `client_id`, device name, or runtime strings.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CreateCrashReportRequest {
    pub app_id: String,
    pub release_version: String,
    pub patch_number: u32,
    pub platform: String,
    pub arch: String,
    pub dedup_hash: String,
    pub frames: Vec<CrashFramePayload>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exception_class_id: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<u64>,
}

impl CreateCrashReportRequest {
    /// Builds a crash report payload from a parsed `SBCR` v1 record.
    /// Returns `None` when the record has no frames in an image the server
    /// can symbolicate: the server refuses such a report, since a signal
    /// number alone tells a developer nothing to act on.
    pub fn from_record(config: &UpdateConfig, record: &CrashRecordV1) -> Option<Self> {
        let frames = record.frames();
        if frames.is_empty() {
            return None;
        }
        Some(Self {
            app_id: config.app_id.clone(),
            release_version: config.release_version.clone(),
            patch_number: record.patch_number,
            platform: current_platform().to_string(),
            arch: current_arch().to_string(),
            dedup_hash: record.dedup_hash(&config.release_version),
            frames,
            exception_class_id: record.exception_class_id_opt(),
            signal: record.signal_opt(),
            timestamp: record.timestamp_opt(),
        })
    }
}

/// A response from the server telling us the latest state of patches for this release.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct PatchCheckResponse {
    pub patch_available: bool,
    #[serde(default)]
    pub patch: Option<Patch>,

    /// A list of patch numbers that have been rolled back by app developers. These should be
    /// uninstalled from the device and not booted from.
    #[serde(default)]
    pub rolled_back_patch_numbers: Option<Vec<usize>>,
}

impl PatchCheckResponse {
    /// Returns the offered patch's asset manifest reference, if any.
    pub fn asset_manifest(&self) -> Option<&PatchAssetManifestRef> {
        self.patch
            .as_ref()
            .and_then(|patch| patch.asset_manifest.as_ref())
    }
}

/// Reports a patch event (e.g., install success/failure) to the server.
pub fn send_patch_event(event: PatchEvent, config: &UpdateConfig) -> anyhow::Result<()> {
    let request = CreatePatchEventRequest { event };

    let report_event_fn = config.network_hooks.report_event_fn;
    let url = &patches_events_url(&config.base_url);
    report_event_fn(url, request)
}

/// Uploads an identifier-free crash report to `POST /api/v1/patches/crashes`.
pub fn send_crash_report(
    request: CreateCrashReportRequest,
    config: &UpdateConfig,
) -> anyhow::Result<()> {
    let report_crash_fn = config.network_hooks.report_crash_fn;
    let url = patches_crashes_url(&config.base_url);
    report_crash_fn(&url, request)
}

/// Downloads the file at `url` to `path`, optionally resuming from byte offset
/// `resume_from`. Ensures the parent directory exists before downloading.
pub fn download_to_path(
    network_hooks: &NetworkHooks,
    url: &str,
    path: &Path,
    resume: Option<&Resume>,
    on_response: &mut dyn FnMut(&DownloadResponse) -> anyhow::Result<()>,
) -> anyhow::Result<DownloadResult> {
    shorebird_info!("Downloading patch from: {}", url);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_file_context(FileOperation::CreateDir, parent)?;
    }
    let download_hook = network_hooks.download_to_path_fn;
    let result = download_hook(url, path, resume, on_response)?;
    shorebird_info!(
        "Downloaded patch to: {:?} ({} bytes)",
        path,
        result.total_bytes
    );
    Ok(result)
}

#[cfg(test)]
mod tests {
    use crate::{network::PatchCheckResponse, time};

    use super::{patches_events_url, PatchEvent};
    use crate::events::EventType;

    #[test]
    fn check_patch_request_response_deserialization() {
        let data = r#"
    {
        "patch_available": true,
        "patch": {
            "number": 1,
            "download_url": "https://storage.googleapis.com/patch_artifacts/17a28ec1-00cf-452d-bdf9-dbb9acb78600/dlc.vmcode",
            "hash": "1234"
        }
    }"#;

        let response: PatchCheckResponse = serde_json::from_str(data).unwrap();

        assert!(response.patch_available);
        assert!(response.asset_manifest().is_none());
        assert!(response.patch.is_some());

        let patch = response.patch.unwrap();
        assert_eq!(patch.number, 1);
        assert_eq!(
            patch.download_url.as_deref(),
            Some("https://storage.googleapis.com/patch_artifacts/17a28ec1-00cf-452d-bdf9-dbb9acb78600/dlc.vmcode")
        );
        assert_eq!(patch.hash.as_deref(), Some("1234"));
        assert_eq!(patch.asset_manifest, None);
    }

    #[test]
    fn check_patch_response_deserializes_asset_manifest_and_code_optional_patch() {
        let code_hash = "a".repeat(64);
        let asset_hash = "b".repeat(64);
        let with_code_and_assets = serde_json::json!({
            "patch_available": true,
            "patch": {
                "number": 2,
                "download_url": "https://cdn.example.com/app/ios/arm64/2/dlc.vmcode",
                "hash": code_hash,
                "hash_signature": "code-sig",
                "asset_manifest": {
                    "manifest_url": "https://cdn.example.com/app/patches/2/manifest.json",
                    "blob_base_url": "https://cdn.example.com/app/patches/2/blobs",
                    "hash": asset_hash,
                    "hash_signature": "asset-sig"
                }
            }
        });
        let response: PatchCheckResponse = serde_json::from_value(with_code_and_assets).unwrap();
        assert_eq!(
            response.asset_manifest(),
            Some(&super::PatchAssetManifestRef {
                manifest_url: "https://cdn.example.com/app/patches/2/manifest.json".to_string(),
                blob_base_url: "https://cdn.example.com/app/patches/2/blobs".to_string(),
                hash: asset_hash.clone(),
                hash_signature: Some("asset-sig".to_string()),
            })
        );

        let assets_only = serde_json::json!({
            "patch_available": true,
            "patch": {
                "number": 3,
                "asset_manifest": {
                    "manifest_url": "https://cdn.example.com/app/patches/3/manifest.json",
                    "blob_base_url": "https://cdn.example.com/app/patches/3/blobs",
                    "hash": asset_hash
                }
            }
        });
        let response: PatchCheckResponse = serde_json::from_value(assets_only).unwrap();
        let patch = response.patch.as_ref().unwrap();
        assert_eq!(patch.number, 3);
        assert_eq!(patch.download_url, None);
        assert_eq!(patch.hash, None);
        assert_eq!(patch.hash_signature, None);
        assert!(response.asset_manifest().is_some());

        let round_trip = serde_json::to_value(&response).unwrap();
        assert!(round_trip["patch"].get("download_url").is_none());
        assert!(round_trip["patch"].get("hash").is_none());
        assert!(round_trip["patch"]["asset_manifest"]
            .get("hash_signature")
            .is_none());
    }

    #[test]
    fn patch_check_request_debug_masks_client_id() {
        let request = super::PatchCheckRequest {
            app_id: "app_id".to_string(),
            channel: "stable".to_string(),
            release_version: "1.0.0+1".to_string(),
            host_bundle_id: None,
            host_version: None,
            platform: "android".to_string(),
            arch: "aarch64".to_string(),
            client_id: "11111111-2222-3333-4444-555555555555".to_string(),
            current_patch_number: Some(3),
        };
        let debug = format!("{:?}", request);
        assert!(!debug.contains("11111111-2222-3333-4444-555555555555"));
        assert!(debug.contains("client_id: \"<redacted>\""));
        assert!(debug.contains("channel: \"stable\""));
    }

    #[test]
    fn patch_check_request_log_line_omits_client_id() {
        let request = super::PatchCheckRequest {
            app_id: "app_id".to_string(),
            channel: "stable".to_string(),
            release_version: "1.0.0+1".to_string(),
            host_bundle_id: None,
            host_version: None,
            platform: "android".to_string(),
            arch: "aarch64".to_string(),
            client_id: "11111111-2222-3333-4444-555555555555".to_string(),
            current_patch_number: Some(3),
        };
        // Pinned whole rather than by substring: the docs examples of this
        // line are matched to it character for character.
        assert_eq!(
            request.log_line(),
            "app_id: app_id, channel: stable, release_version: 1.0.0+1, platform: android, arch: aarch64, current_patch_number: Some(3)"
        );
        assert!(!request.log_line().contains("client_id"));
    }

    #[test]
    fn patch_check_request_serializes_client_id() {
        let request = super::PatchCheckRequest {
            app_id: "app_id".to_string(),
            channel: "stable".to_string(),
            release_version: "1.0.0+1".to_string(),
            host_bundle_id: None,
            host_version: None,
            platform: "android".to_string(),
            arch: "aarch64".to_string(),
            client_id: "11111111-2222-3333-4444-555555555555".to_string(),
            current_patch_number: Some(3),
        };
        let json_string = serde_json::to_string(&request).unwrap();
        assert_eq!(
            json_string,
            r#"{"app_id":"app_id","channel":"stable","release_version":"1.0.0+1","platform":"android","arch":"aarch64","client_id":"11111111-2222-3333-4444-555555555555","current_patch_number":3}"#
        );
    }

    #[test]
    fn patch_check_request_sends_host_fields_when_set() {
        let request = super::PatchCheckRequest {
            app_id: "app_id".to_string(),
            channel: "stable".to_string(),
            release_version: "module-7".to_string(),
            host_bundle_id: Some("com.example.host".to_string()),
            host_version: Some("2.0.0+5".to_string()),
            platform: "android".to_string(),
            arch: "aarch64".to_string(),
            client_id: "11111111-2222-3333-4444-555555555555".to_string(),
            current_patch_number: None,
        };
        assert_eq!(
            serde_json::to_string(&request).unwrap(),
            r#"{"app_id":"app_id","channel":"stable","release_version":"module-7","host_bundle_id":"com.example.host","host_version":"2.0.0+5","platform":"android","arch":"aarch64","client_id":"11111111-2222-3333-4444-555555555555"}"#
        );
        assert_eq!(
            request.log_line(),
            "app_id: app_id, channel: stable, release_version: module-7, host_bundle_id: com.example.host, host_version: 2.0.0+5, platform: android, arch: aarch64, current_patch_number: None"
        );
    }

    #[test]
    fn create_patch_install_event_request_serializes() {
        let event = PatchEvent {
            app_id: "app_id".to_string(),
            client_id: "client_id".to_string(),
            arch: "arch".to_string(),
            patch_number: 1,
            platform: "platform".to_string(),
            release_version: "release_version".to_string(),
            host_bundle_id: None,
            host_version: None,
            identifier: EventType::PatchInstallSuccess,
            timestamp: 1234,
            message: None,
            failure_category: None,
            event_id: None,
            kind: None,
        };
        let request = super::CreatePatchEventRequest { event };
        let json_string = serde_json::to_string(&request).unwrap();
        assert_eq!(
            json_string,
            r#"{"event":{"app_id":"app_id","arch":"arch","client_id":"client_id","type":"__patch_install__","patch_number":1,"platform":"platform","release_version":"release_version","timestamp":1234,"message":null}}"#
        )
    }

    #[test]
    fn create_patch_event_request_serializes_with_failure_category() {
        // Locks the wire key (`failure_category`) the server reads. When None,
        // the field is omitted entirely (see the other serialization tests).
        let event = PatchEvent {
            app_id: "app_id".to_string(),
            client_id: "client_id".to_string(),
            arch: "arch".to_string(),
            patch_number: 1,
            platform: "platform".to_string(),
            release_version: "release_version".to_string(),
            host_bundle_id: None,
            host_version: None,
            identifier: EventType::PatchUpdateFailure,
            timestamp: 1234,
            message: Some("update_failure: patch 1 failed (...)".to_string()),
            failure_category: Some("network".to_string()),
            event_id: None,
            kind: None,
        };
        let json_string = serde_json::to_string(&event).unwrap();
        assert!(
            json_string.contains(r#""failure_category":"network""#),
            "expected failure_category in: {json_string}"
        );
    }

    #[test]
    fn create_patch_install_event_request_serializes_with_message() {
        let event = PatchEvent {
            app_id: "app_id".to_string(),
            client_id: "client_id".to_string(),
            arch: "arch".to_string(),
            patch_number: 1,
            platform: "platform".to_string(),
            release_version: "release_version".to_string(),
            host_bundle_id: None,
            host_version: None,
            identifier: EventType::PatchInstallSuccess,
            timestamp: 1234,
            message: Some("hello".to_string()),
            failure_category: None,
            event_id: None,
            kind: None,
        };
        let request = super::CreatePatchEventRequest { event };
        let json_string = serde_json::to_string(&request).unwrap();
        assert_eq!(
            json_string,
            r#"{"event":{"app_id":"app_id","arch":"arch","client_id":"client_id","type":"__patch_install__","patch_number":1,"platform":"platform","release_version":"release_version","timestamp":1234,"message":"hello"}}"#
        )
    }

    // This confirms that the default network hooks throw an error in cfg(test).
    // In cfg(not(test)) they should be set to the default implementation
    // which makes real network calls.
    #[test]
    fn default_network_hooks_throws() {
        let network_hooks = super::NetworkHooks::default();
        let result = (network_hooks.patch_check_request_fn)(
            "",
            super::PatchCheckRequest {
                app_id: "".to_string(),
                channel: "".to_string(),
                release_version: "".to_string(),
                host_bundle_id: None,
                host_version: None,
                platform: "".to_string(),
                arch: "".to_string(),
                client_id: "".to_string(),
                current_patch_number: None,
            },
        );
        assert!(result.is_err());
        let result = (network_hooks.download_to_path_fn)(
            "",
            std::path::Path::new("/tmp/test"),
            None,
            &mut |_| Ok(()),
        );
        assert!(result.is_err());
    }

    #[test]
    fn network_hooks_debug() {
        let network_hooks = super::NetworkHooks::default();
        let debug = format!("{:?}", network_hooks);
        assert!(debug.contains("patch_check_request_fn"));
        assert!(debug.contains("download_to_path_fn"));
        assert!(debug.contains("report_event_fn"));
    }

    use super::{Header, NetworkError, SendFn};
    use crate::http::{engine_send, ureq_send};
    use std::io::{Read, Write};

    /// Both transports, so every network test runs each on every host. The
    /// engine one runs through the test engine callbacks.
    const TRANSPORTS: [(&str, SendFn); 2] = [("engine", engine_send), ("ureq", ureq_send)];

    fn headers(pairs: &[(&str, &str)]) -> Vec<Header> {
        pairs
            .iter()
            .map(|(name, value)| Header {
                name: name.to_string(),
                value: value.to_string(),
            })
            .collect()
    }

    #[test]
    fn parse_content_range_valid() {
        let headers = headers(&[("Content-Range", "bytes 100-199/1000")]);
        assert_eq!(
            super::parse_content_range(&headers),
            Some((100, 199, Some(1000)))
        );
    }

    #[test]
    fn parse_content_range_missing() {
        assert_eq!(super::parse_content_range(&headers(&[])), None);
    }

    #[test]
    fn parse_content_range_unknown_size() {
        let headers = headers(&[("content-range", "bytes 100-199/*")]);
        assert_eq!(super::parse_content_range(&headers), Some((100, 199, None)));
    }

    #[test]
    fn parse_content_range_malformed() {
        for value in [
            "100-199/1000",
            "bytes */1000",
            "bytes x-199/1000",
            "bytes 100-199/x",
            "bytes 199-100/1000",
        ] {
            let headers = headers(&[("Content-Range", value)]);
            assert_eq!(super::parse_content_range(&headers), None, "{value}");
        }
    }

    #[test]
    fn if_range_validator_never_weak() {
        let v = |h: &[(&str, &str)]| super::if_range_validator(&headers(h));
        assert_eq!(v(&[("ETag", "\"a\"")]), Some("\"a\"".to_string()));
        let date = "Wed, 21 Oct 2026 07:28:00 GMT";
        assert_eq!(
            v(&[("ETag", "W/\"a\""), ("Last-Modified", date)]),
            Some(date.to_string())
        );
        assert_eq!(v(&[("ETag", "W/\"a\"")]), None);
        assert_eq!(v(&[]), None);
    }

    /// Answers 200 with an 11-byte body and `Content-Length: 11`, delivers
    /// `delivered` of those bytes, then fails as a dropped connection does.
    fn send_then_drop(
        delivered: usize,
    ) -> impl Fn(&crate::http::Request, &mut dyn crate::http::ResponseHandler) -> anyhow::Result<()>
    {
        move |_request, handler| {
            handler.on_response(
                200,
                &headers(&[("Content-Length", "11"), ("ETag", "\"v1\"")]),
            )?;
            handler.on_body(&b"hello world"[..delivered])?;
            Err(NetworkError::Transport.into())
        }
    }

    // Way in #2: Apple's client reports "The network connection was lost"
    // when the connection drops after the last DATA frame but before the
    // server's end-of-stream. Every byte arrived, so the download is done.
    #[test]
    fn transport_error_after_last_byte_completes_the_download() {
        fn send(
            r: &crate::http::Request,
            h: &mut dyn crate::http::ResponseHandler,
        ) -> anyhow::Result<()> {
            send_then_drop(11)(r, h)
        }
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("patch");
        let mut seen = Vec::new();
        let result = super::download_to_path_with(send, "http://x/patch", &dest, None, &mut |r| {
            seen.push(r.clone());
            Ok(())
        })
        .unwrap();
        assert_eq!(result.total_bytes, 11);
        assert_eq!(result.content_length, Some(11));
        assert_eq!(std::fs::read(&dest).unwrap(), b"hello world");
        assert_eq!(
            seen,
            vec![super::DownloadResponse {
                expected_size: Some(11),
                validator: Some("\"v1\"".to_string()),
            }]
        );
    }

    #[test]
    fn transport_error_before_last_byte_is_an_error() {
        fn send(
            r: &crate::http::Request,
            h: &mut dyn crate::http::ResponseHandler,
        ) -> anyhow::Result<()> {
            send_then_drop(5)(r, h)
        }
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("patch");
        let err =
            super::download_to_path_with(send, "http://x/patch", &dest, None, &mut |_| Ok(()))
                .unwrap_err();
        assert_eq!(
            err.downcast_ref::<NetworkError>(),
            Some(&NetworkError::Transport)
        );
        assert_eq!(std::fs::read(&dest).unwrap(), b"hello");
    }

    #[test]
    fn only_https_urls_with_a_host_are_https() {
        for url in [
            "https://api.shorebird.dev",
            "https://cdn.example.com/app/patches/2/blobs",
            "HTTPS://example.com/patch",
            "HtTpS://example.com:443/p?q#f",
            "https://user@example.com/p",
            "https://[::1]:8443/p",
        ] {
            assert!(super::is_https_url(url), "{url} should be https");
        }
        for url in [
            "http://api.shorebird.dev",
            "HTTP://example.com",
            "ftp://example.com/patch",
            "file:///data/patch",
            "https-alt://example.com",
            "https:example.com",
            "https:/example.com",
            "https://",
            "https:///patch",
            "https://user@/patch",
            "https://:443/patch",
            " https://example.com",
            "//example.com/patch",
            "example.com/patch",
            "",
        ] {
            assert!(!super::is_https_url(url), "{url:?} should not be https");
        }
    }

    #[test]
    fn require_https_refuses_http_unless_this_build_allows_it() {
        // Unit tests allow http, as the `allow-http` feature does.
        assert_eq!(super::require_https("http://localhost:8080"), Ok(()));
        super::testing_with_https_required(|| {
            assert_eq!(super::require_https("https://example.com"), Ok(()));
            assert_eq!(
                super::require_https("http://10.0.2.2:8080"),
                Err(super::InsecureUrl("http://10.0.2.2:8080".to_string()))
            );
        });
        assert_eq!(super::require_https("http://localhost:8080"), Ok(()));
    }

    /// The last check, under every request: nothing is sent to a URL that
    /// isn't https, whichever path built it.
    #[test]
    fn no_request_is_sent_to_a_url_that_is_not_https() {
        fn send(
            r: &crate::http::Request,
            _: &mut dyn crate::http::ResponseHandler,
        ) -> anyhow::Result<()> {
            panic!("unexpected request to {}", r.url)
        }
        super::testing_with_https_required(|| {
            let err =
                super::report_event_with(send, "http://x/events", event_request()).unwrap_err();
            assert!(
                err.downcast_ref::<super::InsecureUrl>().is_some(),
                "{err:#}"
            );
            let err =
                super::patch_check_request_with(send, "http://x/check", patch_check_request())
                    .unwrap_err();
            assert!(
                err.downcast_ref::<super::InsecureUrl>().is_some(),
                "{err:#}"
            );
            let dir = tempfile::tempdir().unwrap();
            let dest = dir.path().join("patch");
            let err =
                super::download_to_path_with(send, "http://x/patch", &dest, None, &mut |_| Ok(()))
                    .unwrap_err();
            assert!(
                err.downcast_ref::<super::InsecureUrl>().is_some(),
                "{err:#}"
            );
            assert!(!dest.exists());
        });
    }

    // Rule 4: a 416 means the state is out of step with the server, even
    // one whose `bytes */N` matches the file: download from byte 0.
    #[test]
    fn resume_sends_range_and_if_range_and_any_416_downloads_again() {
        for (name, send) in TRANSPORTS {
            let mut server = mockito::Server::new();
            let ranged = server
                .mock("GET", "/patch")
                .match_header("range", "bytes=11-")
                .match_header("if-range", "\"v1\"")
                .with_status(416)
                .with_header("content-range", "bytes */11")
                .create();
            let whole = server
                .mock("GET", "/patch")
                .match_header("range", mockito::Matcher::Missing)
                .with_status(200)
                .with_body("HELLO WORLD")
                .create();
            let dir = tempfile::tempdir().unwrap();
            let dest = dir.path().join("patch");
            std::fs::write(&dest, "hello world").unwrap();
            let resume = super::Resume {
                offset: 11,
                validator: Some("\"v1\"".to_string()),
            };
            let result = super::download_to_path_with(
                send,
                &format!("{}/patch", server.url()),
                &dest,
                Some(&resume),
                &mut |_| Ok(()),
            )
            .unwrap();
            ranged.assert();
            whole.assert();
            assert_eq!(result.total_bytes, 11, "{name}");
            assert_eq!(std::fs::read(&dest).unwrap(), b"HELLO WORLD", "{name}");
        }
    }

    fn resume_at(offset: u64) -> Option<super::Resume> {
        (offset > 0).then_some(super::Resume {
            offset,
            validator: None,
        })
    }

    fn patch_check_request() -> super::PatchCheckRequest {
        super::PatchCheckRequest {
            app_id: "app_id".to_string(),
            channel: "stable".to_string(),
            release_version: "1.0.0+1".to_string(),
            host_bundle_id: None,
            host_version: None,
            platform: "android".to_string(),
            arch: "aarch64".to_string(),
            client_id: "client_id".to_string(),
            current_patch_number: None,
        }
    }

    fn event_request() -> super::CreatePatchEventRequest {
        super::CreatePatchEventRequest {
            event: PatchEvent {
                app_id: "app_id".to_string(),
                client_id: "client_id".to_string(),
                arch: "arch".to_string(),
                patch_number: 2,
                platform: "platform".to_string(),
                release_version: "release_version".to_string(),
                host_bundle_id: None,
                host_version: None,
                identifier: EventType::PatchInstallSuccess,
                timestamp: time::unix_timestamp(),
                message: None,
                failure_category: None,
                event_id: None,
                kind: None,
            },
        }
    }

    #[test]
    fn download_to_path_no_internet() {
        for (name, send) in TRANSPORTS {
            let dir = tempfile::tempdir().unwrap();
            let err = super::download_to_path_with(
                send,
                "http://asdfasdfasdfasdfasdf.asdfasdf/patch/1",
                &dir.path().join("patch"),
                None,
                &mut |_| Ok(()),
            )
            .unwrap_err();
            assert_eq!(
                err.to_string(),
                "Network request failed; the server could not be reached.",
                "{name}"
            );
        }
    }

    #[test]
    fn patch_check_posts_json_and_parses_response() {
        for (name, send) in TRANSPORTS {
            let mut server = mockito::Server::new();
            let mock = server
                .mock("POST", "/api/v1/patches/check")
                .match_header("content-type", "application/json; charset=utf-8")
                .match_body(mockito::Matcher::PartialJsonString(
                    r#"{"app_id":"app_id","channel":"stable"}"#.to_string(),
                ))
                .with_status(200)
                .with_body(r#"{"patch_available":false,"rolled_back_patch_numbers":[2]}"#)
                .create();
            let response = super::patch_check_request_with(
                send,
                &super::patches_check_url(&server.url()),
                patch_check_request(),
            )
            .unwrap();
            mock.assert();
            assert!(!response.patch_available, "{name}");
            assert_eq!(response.rolled_back_patch_numbers, Some(vec![2]), "{name}");
        }
    }

    #[test]
    fn error_status_is_a_server_error() {
        for (name, send) in TRANSPORTS {
            let mut server = mockito::Server::new();
            server
                .mock("POST", "/api/v1/patches/check")
                .with_status(500)
                .with_body("oops")
                .create();
            let err = super::patch_check_request_with(
                send,
                &super::patches_check_url(&server.url()),
                patch_check_request(),
            )
            .unwrap_err();
            assert_eq!(err.to_string(), "Request failed with status: 500", "{name}");
            assert_eq!(
                err.downcast_ref::<NetworkError>(),
                Some(&NetworkError::Server {
                    status: 500,
                    error: None
                }),
                "{name}"
            );
        }
    }

    /// Answers the patch check on a mock server with `status`, `content_type`
    /// and `body`, and returns the error the check fails with.
    fn patch_check_error(
        send: SendFn,
        status: usize,
        content_type: &str,
        body: impl AsRef<[u8]>,
    ) -> anyhow::Error {
        let mut server = mockito::Server::new();
        server
            .mock("POST", "/api/v1/patches/check")
            .with_status(status)
            .with_header("content-type", content_type)
            .with_body(body)
            .create();
        super::patch_check_request_with(
            send,
            &super::patches_check_url(&server.url()),
            patch_check_request(),
        )
        .unwrap_err()
    }

    #[test]
    fn patch_check_over_the_limit_keeps_the_servers_error() {
        // What the patch check answers when an app is over its install limit.
        let body = r#"{"code":"patches_check_limit_exceeded","message":"The number of installs for this app has exceeded the limit.","details":"app_id: abc"}"#;
        for (name, send) in TRANSPORTS {
            let err = patch_check_error(send, 403, "application/json", body);
            assert_eq!(
                err.downcast_ref::<NetworkError>(),
                Some(&NetworkError::Server {
                    status: 403,
                    error: Some(super::ServerError {
                        code: "patches_check_limit_exceeded".to_string(),
                        message: "The number of installs for this app has exceeded the limit."
                            .to_string(),
                    }),
                }),
                "{name}"
            );
            assert_eq!(
                err.to_string(),
                "patches_check_limit_exceeded (status 403): \
                 The number of installs for this app has exceeded the limit.",
                "{name}"
            );
        }
    }

    #[test]
    fn error_body_that_is_not_ours_is_ignored() {
        for (name, send) in TRANSPORTS {
            let err = patch_check_error(send, 502, "text/html", "<html>Bad Gateway</html>");
            assert_eq!(err.to_string(), "Request failed with status: 502", "{name}");
            // JSON, but not our shape.
            let err = patch_check_error(send, 500, "application/json", r#"{"error":"x"}"#);
            assert_eq!(err.to_string(), "Request failed with status: 500", "{name}");
        }
    }

    #[test]
    fn oversized_error_body_reports_the_status_alone() {
        for (name, send) in TRANSPORTS {
            let body = vec![b' '; super::MAX_ERROR_BODY_BYTES + 1];
            let err = patch_check_error(send, 503, "application/json", body);
            assert_eq!(
                err.downcast_ref::<NetworkError>(),
                Some(&NetworkError::Server {
                    status: 503,
                    error: None
                }),
                "{name}: {err:#}"
            );
        }
    }

    #[test]
    fn status_429_says_the_server_is_busy() {
        for (name, send) in TRANSPORTS {
            let err = patch_check_error(send, 429, "text/plain", "Too Many Requests");
            assert_eq!(
                err.to_string(),
                "The server is busy (status 429); try again later.",
                "{name}"
            );
        }
    }

    #[test]
    fn patch_check_answered_by_a_captive_portal_is_unexpected_response() {
        for (name, send) in TRANSPORTS {
            let mut server = mockito::Server::new();
            server
                .mock("POST", "/api/v1/patches/check")
                .with_status(200)
                .with_header("content-type", "text/html")
                .with_body("<html>Sign in to Wi-Fi</html>")
                .create();
            let err = super::patch_check_request_with(
                send,
                &super::patches_check_url(&server.url()),
                patch_check_request(),
            )
            .unwrap_err();
            assert_eq!(
                err.downcast_ref::<NetworkError>(),
                Some(&NetworkError::UnexpectedResponse),
                "{name}"
            );
            assert_eq!(
                crate::updater::classify_failure(&err),
                crate::updater::FailureCategory::Network,
                "{name}"
            );
        }
    }

    #[test]
    fn patch_check_with_json_of_the_wrong_shape_is_a_bad_server_response() {
        for (name, send) in TRANSPORTS {
            let mut server = mockito::Server::new();
            server
                .mock("POST", "/api/v1/patches/check")
                .with_status(200)
                .with_body(r#"{"patch_available":"yes"}"#)
                .create();
            let err = super::patch_check_request_with(
                send,
                &super::patches_check_url(&server.url()),
                patch_check_request(),
            )
            .unwrap_err();
            assert!(err.downcast_ref::<NetworkError>().is_none(), "{name}");
            assert_eq!(
                crate::updater::classify_failure(&err),
                crate::updater::FailureCategory::Server,
                "{name}"
            );
        }
    }

    #[test]
    fn download_writes_a_fresh_file() {
        for (name, send) in TRANSPORTS {
            let mut server = mockito::Server::new();
            server
                .mock("GET", "/patch")
                .with_status(200)
                .with_body("hello world")
                .create();
            let dir = tempfile::tempdir().unwrap();
            let dest = dir.path().join("patch");
            std::fs::write(&dest, "stale contents that are longer").unwrap();
            let result = super::download_to_path_with(
                send,
                &format!("{}/patch", server.url()),
                &dest,
                resume_at(0).as_ref(),
                &mut |_| Ok(()),
            )
            .unwrap();
            assert_eq!(std::fs::read(&dest).unwrap(), b"hello world", "{name}");
            assert_eq!(result.total_bytes, 11, "{name}");
            assert_eq!(result.content_length, Some(11), "{name}");
        }
    }

    #[test]
    fn download_resumes_on_206() {
        for (name, send) in TRANSPORTS {
            let mut server = mockito::Server::new();
            let mock = server
                .mock("GET", "/patch")
                .match_header("range", "bytes=6-")
                .match_header("accept-encoding", "identity")
                .with_status(206)
                .with_header("content-range", "bytes 6-10/11")
                .with_body("world")
                .create();
            let dir = tempfile::tempdir().unwrap();
            let dest = dir.path().join("patch");
            std::fs::write(&dest, "hello ").unwrap();
            let result = super::download_to_path_with(
                send,
                &format!("{}/patch", server.url()),
                &dest,
                resume_at(6).as_ref(),
                &mut |_| Ok(()),
            )
            .unwrap();
            mock.assert();
            assert_eq!(std::fs::read(&dest).unwrap(), b"hello world", "{name}");
            assert_eq!(result.total_bytes, 11, "{name}");
            assert_eq!(result.content_length, Some(11), "{name}");
        }
    }

    #[test]
    fn download_starts_over_when_server_ignores_range() {
        for (name, send) in TRANSPORTS {
            let mut server = mockito::Server::new();
            server
                .mock("GET", "/patch")
                .with_status(200)
                .with_body("hello world")
                .create();
            let dir = tempfile::tempdir().unwrap();
            let dest = dir.path().join("patch");
            std::fs::write(&dest, "hello ").unwrap();
            let result = super::download_to_path_with(
                send,
                &format!("{}/patch", server.url()),
                &dest,
                resume_at(6).as_ref(),
                &mut |_| Ok(()),
            )
            .unwrap();
            assert_eq!(std::fs::read(&dest).unwrap(), b"hello world", "{name}");
            assert_eq!(result.total_bytes, 11, "{name}");
        }
    }

    #[test]
    fn download_error_status_leaves_partial_file_alone() {
        for (name, send) in TRANSPORTS {
            let mut server = mockito::Server::new();
            server
                .mock("GET", "/patch")
                .with_status(503)
                .with_body("try later")
                .create();
            let dir = tempfile::tempdir().unwrap();
            let dest = dir.path().join("patch");
            std::fs::write(&dest, "hello ").unwrap();
            let err = super::download_to_path_with(
                send,
                &format!("{}/patch", server.url()),
                &dest,
                resume_at(6).as_ref(),
                &mut |_| Ok(()),
            )
            .unwrap_err();
            assert_eq!(
                err.downcast_ref::<NetworkError>(),
                Some(&NetworkError::Server {
                    status: 503,
                    error: None
                }),
                "{name}"
            );
            assert_eq!(std::fs::read(&dest).unwrap(), b"hello ", "{name}");
        }
    }

    #[test]
    fn download_json_error_body_is_not_written_to_the_file() {
        for (name, send) in TRANSPORTS {
            let mut server = mockito::Server::new();
            server
                .mock("GET", "/patch")
                .with_status(404)
                .with_header("content-type", "application/json")
                .with_body(r#"{"code":"not_found","message":"No such patch."}"#)
                .create();
            let dir = tempfile::tempdir().unwrap();
            let dest = dir.path().join("patch");
            std::fs::write(&dest, "hello ").unwrap();
            let err = super::download_to_path_with(
                send,
                &format!("{}/patch", server.url()),
                &dest,
                resume_at(6).as_ref(),
                &mut |_| Ok(()),
            )
            .unwrap_err();
            assert_eq!(
                err.to_string(),
                "not_found (status 404): No such patch.",
                "{name}"
            );
            assert_eq!(std::fs::read(&dest).unwrap(), b"hello ", "{name}");
        }
    }

    /// Serves one connection on a local port with `respond`, which gets the
    /// accepted stream once the request headers are read.
    fn serve_once(respond: fn(&mut std::net::TcpStream)) -> String {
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

    #[test]
    fn download_cut_off_mid_body_is_network_and_keeps_the_bytes() {
        for (name, send) in TRANSPORTS {
            let url = serve_once(|stream| {
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\npartial");
                // Dropping the stream closes the connection 93 bytes short.
            });
            let dir = tempfile::tempdir().unwrap();
            let dest = dir.path().join("patch");
            let err =
                super::download_to_path_with(send, &url, &dest, resume_at(0).as_ref(), &mut |_| {
                    Ok(())
                })
                .unwrap_err();
            assert_eq!(
                crate::updater::classify_failure(&err),
                crate::updater::FailureCategory::Network,
                "{name}: {err:#}"
            );
            // The bytes before the drop are kept, so the next attempt resumes.
            assert_eq!(std::fs::read(&dest).unwrap(), b"partial", "{name}");
        }
    }

    #[test]
    fn handler_error_is_returned_as_is() {
        struct FailingHandler;
        impl super::ResponseHandler for FailingHandler {
            fn on_response(&mut self, _: u16, _: &[Header]) -> anyhow::Result<()> {
                Ok(())
            }
            fn on_body(&mut self, _: &[u8]) -> anyhow::Result<()> {
                anyhow::bail!("disk full")
            }
        }
        for (name, send) in TRANSPORTS {
            let mut server = mockito::Server::new();
            server
                .mock("GET", "/patch")
                .with_status(200)
                .with_body("hello world")
                .create();
            let url = format!("{}/patch", server.url());
            let request = super::Request {
                method: "GET",
                url: &url,
                headers: &[],
                body: &[],
                timeout: None,
            };
            let err = send(&request, &mut FailingHandler).unwrap_err();
            assert_eq!(format!("{err:#}"), "disk full", "{name}");
        }
    }

    #[test]
    fn unanswered_request_times_out_as_network() {
        for (name, send) in TRANSPORTS {
            let url = serve_once(|_| std::thread::sleep(std::time::Duration::from_secs(5)));
            let request = super::Request {
                method: "POST",
                url: &url,
                headers: &[],
                body: b"{}",
                timeout: Some(std::time::Duration::from_millis(200)),
            };
            let mut buffer = super::BufferHandler { body: Vec::new() };
            let err = send(&request, &mut buffer).unwrap_err();
            assert_eq!(
                err.downcast_ref::<NetworkError>(),
                Some(&NetworkError::Transport),
                "{name}: {err:#}"
            );
        }
    }

    #[test]
    fn unreachable_host_keeps_its_cause() {
        let err = super::report_event_with(
            ureq_send,
            &patches_events_url("http://asdfasdfasdfasdfasdf.asdfasdf"),
            event_request(),
        )
        .unwrap_err();
        assert_eq!(
            err.downcast_ref::<NetworkError>(),
            Some(&NetworkError::Transport)
        );
        assert!(
            format!("{err:#}")
                .starts_with("Network request failed; the server could not be reached.: "),
            "{err:#}"
        );
    }

    #[test]
    fn oversized_json_response_is_rejected() {
        for (name, send) in TRANSPORTS {
            let mut server = mockito::Server::new();
            server
                .mock("POST", "/api/v1/patches/check")
                .with_status(200)
                .with_body(vec![b' '; super::MAX_JSON_RESPONSE_BYTES + 1])
                .create();
            let err = super::patch_check_request_with(
                send,
                &super::patches_check_url(&server.url()),
                patch_check_request(),
            )
            .unwrap_err();
            assert!(
                err.to_string().starts_with("Response body exceeds"),
                "{name}"
            );
        }
    }

    #[test]
    fn report_event_no_internet() {
        for (name, send) in TRANSPORTS {
            let err = super::report_event_with(
                send,
                // A host that doesn't exist fails the way being offline does.
                &patches_events_url("http://asdfasdfasdfasdfasdf.asdfasdf"),
                event_request(),
            )
            .unwrap_err();
            assert_eq!(
                err.to_string(),
                "Network request failed; the server could not be reached.",
                "{name}"
            );
        }
    }

    #[test]
    fn report_event_malformed_url_fails() {
        for (_, send) in TRANSPORTS {
            let result = super::report_event_with(
                send,
                &patches_events_url("does_not_exist"),
                event_request(),
            );
            assert!(result.is_err());
        }
    }

    #[test]
    fn patch_check_response_ignores_legacy_crash_reporting_enabled() {
        let response: PatchCheckResponse =
            serde_json::from_str(r#"{"patch_available": false, "crash_reporting_enabled": true}"#)
                .unwrap();
        assert!(!response.patch_available);
        assert_eq!(response.patch, None);
        assert_eq!(response.rolled_back_patch_numbers, None);
    }

    #[test]
    fn create_crash_report_request_serializes_without_client_id() {
        let req = super::CreateCrashReportRequest {
            app_id: "17a28ec1-00cf-452d-bdf9-dbb9acb78600".to_string(),
            release_version: "1.2.3+4".to_string(),
            patch_number: 2,
            platform: "ios".to_string(),
            arch: "aarch64".to_string(),
            dedup_hash: "a".repeat(64),
            frames: vec![crate::crash_reporting::CrashFramePayload {
                image_kind: crate::crash_reporting::CrashImageKind::Vmcode,
                pc_offset: 0x4008,
            }],
            exception_class_id: Some(42),
            signal: None,
            timestamp: Some(1_700_000_000),
        };
        let value = serde_json::to_value(&req).unwrap();
        let obj = value.as_object().unwrap();
        assert!(!obj.contains_key("client_id"));
        assert!(!obj.contains_key("signal"));
        assert_eq!(obj["app_id"], "17a28ec1-00cf-452d-bdf9-dbb9acb78600");
        assert_eq!(obj["release_version"], "1.2.3+4");
        assert_eq!(obj["patch_number"], 2);
        assert_eq!(obj["platform"], "ios");
        assert_eq!(obj["arch"], "aarch64");
        assert_eq!(obj["dedup_hash"], "a".repeat(64));
        assert_eq!(obj["exception_class_id"], 42);
        assert_eq!(obj["timestamp"], 1_700_000_000);
        assert_eq!(
            obj["frames"],
            serde_json::json!([{"image_kind": "vmcode", "pc_offset": 0x4008}])
        );
    }

    #[test]
    fn from_record_accepts_signal_only_record_and_rejects_empty_non_signal() {
        #[derive(Debug)]
        struct DummyFileProvider;
        impl crate::ExternalFileProvider for DummyFileProvider {
            fn open(&self) -> anyhow::Result<Box<dyn crate::ReadSeek>> {
                unimplemented!()
            }
        }
        let config = crate::config::UpdateConfig {
            storage_dir: std::path::PathBuf::new(),
            download_dir: std::path::PathBuf::new(),
            auto_update: true,
            crash_reporting: false,
            channel: "stable".to_string(),
            app_id: "17a28ec1-00cf-452d-bdf9-dbb9acb78600".to_string(),
            release_version: "1.0.0+1".to_string(),
            host_version: "1.0.0+1".to_string(),
            host_bundle_id: None,
            libapp_path: std::path::PathBuf::new(),
            base_url: "https://api.shorebird.dev".to_string(),
            network_hooks: crate::network::NetworkHooks::default(),
            file_provider: std::sync::Arc::new(DummyFileProvider),
            patch_public_key: None,
            patch_verification: crate::yaml::PatchVerificationMode::Strict,
        };
        let empty = crate::crash_reporting::CrashRecordV1 {
            patch_number: 1,
            exception_class_id: 0,
            signal: 0,
            frame_count: 0,
            image_kinds: [0; crate::crash_reporting::MAX_CRASH_FRAMES],
            pc_offsets: [0; crate::crash_reporting::MAX_CRASH_FRAMES],
            timestamp: 1_700_000_000,
        };
        assert!(super::CreateCrashReportRequest::from_record(&config, &empty).is_none());

        // A signal with no frames the server can symbolicate isn't sent:
        // the server refuses it.
        let sig_record = crate::crash_reporting::CrashRecordV1 {
            signal: 11,
            ..empty.clone()
        };
        assert!(super::CreateCrashReportRequest::from_record(&config, &sig_record).is_none());

        let mut image_kinds = [0; crate::crash_reporting::MAX_CRASH_FRAMES];
        let mut pc_offsets = [0; crate::crash_reporting::MAX_CRASH_FRAMES];
        image_kinds[0] = crate::crash_reporting::CrashImageKind::Engine as u8;
        pc_offsets[0] = 0x1234;
        let framed = crate::crash_reporting::CrashRecordV1 {
            frame_count: 1,
            image_kinds,
            pc_offsets,
            ..sig_record
        };
        let req = super::CreateCrashReportRequest::from_record(&config, &framed)
            .expect("a signal with frames builds a request");
        assert_eq!(req.signal, Some(11));
        assert_eq!(req.frames.len(), 1);
        assert_eq!(req.dedup_hash, framed.dedup_hash(&config.release_version));
    }

    #[test]
    fn report_crash_posts_to_patches_crashes_endpoint() {
        let req = super::CreateCrashReportRequest {
            app_id: "17a28ec1-00cf-452d-bdf9-dbb9acb78600".to_string(),
            release_version: "1.0.0+1".to_string(),
            patch_number: 0,
            platform: "android".to_string(),
            arch: "aarch64".to_string(),
            dedup_hash: "b".repeat(64),
            frames: vec![crate::crash_reporting::CrashFramePayload {
                image_kind: crate::crash_reporting::CrashImageKind::Release,
                pc_offset: 0x1000,
            }],
            exception_class_id: None,
            signal: None,
            timestamp: None,
        };
        for (name, send) in TRANSPORTS {
            for status in [204, 202] {
                let mut server = mockito::Server::new();
                let mock = server
                    .mock("POST", "/api/v1/patches/crashes")
                    .match_header("content-type", "application/json; charset=utf-8")
                    .match_body(mockito::Matcher::Json(serde_json::json!({
                        "app_id": "17a28ec1-00cf-452d-bdf9-dbb9acb78600",
                        "release_version": "1.0.0+1",
                        "patch_number": 0,
                        "platform": "android",
                        "arch": "aarch64",
                        "dedup_hash": "b".repeat(64),
                        "frames": [{"image_kind": "release", "pc_offset": 0x1000}],
                    })))
                    .with_status(status)
                    .create();
                super::report_crash_with(
                    send,
                    &super::patches_crashes_url(&server.url()),
                    req.clone(),
                )
                .unwrap_or_else(|e| panic!("{name} status {status}: {e}"));
                mock.assert();
            }
        }
    }
}
