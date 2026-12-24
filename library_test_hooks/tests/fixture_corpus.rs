//! Replays the language-neutral fixture corpus in `fixtures/` against the
//! updater's C API. The format is documented in `fixtures/README.md`; any
//! other implementation of the updater (the C++ port) is expected to pass the
//! same files through its own runner.
//!
//! Everything here goes through the production C symbols plus
//! `testing_reset_config` (a process restart, as far as updater state is
//! concerned). The updater talks to a scripted HTTP server on 127.0.0.1.
//!
//! Set `FIXTURE_FILTER=<substring>` to run only matching cases.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::{CStr, CString};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::raw::c_char;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use updater::c_api::{dart, engine};

const DEFAULT_RELEASE_VERSION: &str = "1.0.0+1";
const DEFAULT_YAML: &str = "app_id: fixture-app-id\nbase_url: {{server}}\n";
/// How long a step may take to deliver the requests it is expected to make.
/// Some requests (event reports) are sent from a background thread after the
/// C call returns.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// How long to listen for stray requests once a case has finished. Requests
/// that arrive after that are still caught: see `LATE_REQUESTS`.
const QUIET_PERIOD: Duration = Duration::from_millis(200);
/// How long to wait, after the last case, for requests to closed servers.
const LATE_REQUEST_GRACE: Duration = Duration::from_secs(1);

/// Requests that reached a case's server after the case had finished (for
/// example an event report from a background thread that started late). Each
/// case's server keeps listening for the rest of the run so these are never
/// lost; the corpus fails if any arrive.
static LATE_REQUESTS: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn fixtures_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("fixtures")
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

// ---------------------------------------------------------------------------
// Matching
// ---------------------------------------------------------------------------

fn host_platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "linux"
    }
}

fn host_arch() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "aarch64"
    } else if cfg!(target_arch = "x86") {
        "x86"
    } else if cfg!(target_arch = "arm") {
        "arm"
    } else {
        "x86_64"
    }
}

fn is_uuid(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    parts.iter().map(|p| p.len()).collect::<Vec<_>>() == [8, 4, 4, 4, 12]
        && parts
            .iter()
            .all(|p| p.chars().all(|c| c.is_ascii_hexdigit()))
}

/// Compares `actual` against `expected`, where strings in `expected` of the
/// form `<...>` are matchers (see fixtures/README.md). Objects must have
/// exactly the same keys; arrays the same length.
fn match_json(expected: &Value, actual: &Value, at: &str) -> Result<(), String> {
    if let Value::String(e) = expected {
        let looks_like_matcher = ["<prefix:", "<contains:"].iter().any(|m| e.starts_with(m));
        if looks_like_matcher && !e.ends_with('>') {
            return Err(format!("{at}: matcher {e:?} is missing its closing '>'"));
        }
        if e.starts_with('<') && e.ends_with('>') {
            let inner = &e[1..e.len() - 1];
            let ok = match inner {
                "any" => true,
                "number" => actual.is_u64() || actual.is_i64(),
                "string" => actual.is_string(),
                "uuid" => actual.as_str().is_some_and(is_uuid),
                "platform" => actual.as_str() == Some(host_platform()),
                "arch" => actual.as_str() == Some(host_arch()),
                _ => match inner.split_once(':') {
                    Some(("prefix", p)) => actual.as_str().is_some_and(|s| s.starts_with(p)),
                    Some(("contains", p)) => actual.as_str().is_some_and(|s| s.contains(p)),
                    _ => return Err(format!("{at}: unknown matcher {e}")),
                },
            };
            return if ok {
                Ok(())
            } else {
                Err(format!("{at}: expected {e}, got {actual}"))
            };
        }
    }
    match (expected, actual) {
        (Value::Object(e), Value::Object(a)) => {
            for key in e.keys() {
                if !a.contains_key(key) {
                    return Err(format!("{at}: missing key \"{key}\" in {actual}"));
                }
            }
            for key in a.keys() {
                if !e.contains_key(key) {
                    return Err(format!("{at}: unexpected key \"{key}\" in {actual}"));
                }
            }
            for (key, ev) in e {
                match_json(ev, &a[key], &format!("{at}.{key}"))?;
            }
            Ok(())
        }
        (Value::Array(e), Value::Array(a)) => {
            if e.len() != a.len() {
                return Err(format!(
                    "{at}: expected {} elements, got {}: {actual}",
                    e.len(),
                    a.len()
                ));
            }
            for (i, (ev, av)) in e.iter().zip(a).enumerate() {
                match_json(ev, av, &format!("{at}[{i}]"))?;
            }
            Ok(())
        }
        _ if expected == actual => Ok(()),
        _ => Err(format!("{at}: expected {expected}, got {actual}")),
    }
}

/// Replaces `{{name}}` placeholders in every string of `value`.
fn substitute(value: &mut Value, vars: &[(&str, String)]) {
    match value {
        Value::String(s) => {
            for (name, replacement) in vars {
                *s = s.replace(&format!("{{{{{name}}}}}"), replacement);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|v| substitute(v, vars)),
        Value::Object(map) => map.values_mut().for_each(|v| substitute(v, vars)),
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Scripted HTTP server
// ---------------------------------------------------------------------------

struct Exchange {
    request: Value,
    response: Value,
}

#[derive(Default)]
struct ServerState {
    queue: VecDeque<Exchange>,
    /// Requests currently being handled; a step is not done until these are.
    in_flight: usize,
    errors: Vec<String>,
    /// Set when the case has finished; later requests go to `LATE_REQUESTS`.
    closed: bool,
    /// Requests whose response is `hold`: how many have arrived, and how
    /// many of those a `release` has let through.
    holds_seen: usize,
    holds_released: usize,
    /// Set once the runner gives up on a background call: every hold, even
    /// one that arrives later, is answered at once.
    release_all: bool,
}

struct FakeServer {
    port: u16,
    state: Arc<(Mutex<ServerState>, Condvar)>,
}

struct Request {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

fn read_request(stream: &mut TcpStream) -> std::io::Result<Request> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let path = parts.next().unwrap_or_default().to_string();
    let mut headers = BTreeMap::new();
    loop {
        line.clear();
        reader.read_line(&mut line)?;
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let mut body = Vec::new();
    if let Some(len) = headers.get("content-length") {
        body.resize(len.parse().unwrap_or(0), 0);
        reader.read_exact(&mut body)?;
    } else if headers
        .get("transfer-encoding")
        .is_some_and(|v| v.eq_ignore_ascii_case("chunked"))
    {
        loop {
            line.clear();
            reader.read_line(&mut line)?;
            let size = usize::from_str_radix(line.trim(), 16).unwrap_or(0);
            let mut chunk = vec![0; size + 2];
            reader.read_exact(&mut chunk)?;
            if size == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..size]);
        }
    }
    Ok(Request {
        method,
        path,
        headers,
        body,
    })
}

fn match_request(expected: &Value, request: &Request) -> Result<(), String> {
    let method = expected["method"].as_str().unwrap_or("GET");
    if method != request.method || expected["path"].as_str() != Some(request.path.as_str()) {
        return Err(format!(
            "expected {method} {}, got {} {}",
            expected["path"], request.method, request.path
        ));
    }
    if let Some(headers) = expected.get("headers").and_then(Value::as_object) {
        for (name, value) in headers {
            let actual = request.headers.get(&name.to_ascii_lowercase());
            match (value, actual) {
                (Value::Null, None) => {}
                (Value::String(e), Some(a)) if e == a => {}
                _ => {
                    return Err(format!(
                        "{} {}: header {name}: expected {value}, got {actual:?}",
                        request.method, request.path
                    ))
                }
            }
        }
    }
    if let Some(expected_json) = expected.get("json") {
        let actual: Value = serde_json::from_slice(&request.body).map_err(|e| {
            format!(
                "{} {}: body is not JSON ({e}): {}",
                request.method,
                request.path,
                String::from_utf8_lossy(&request.body)
            )
        })?;
        match_json(expected_json, &actual, "body")
            .map_err(|e| format!("{} {}: {e}", request.method, request.path))?;
    }
    Ok(())
}

fn reason_phrase(status: u64) -> &'static str {
    match status {
        200 => "OK",
        206 => "Partial Content",
        404 => "Not Found",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

fn write_response(stream: &mut TcpStream, response: &Value) -> std::io::Result<()> {
    if response["drop_connection"].as_bool() == Some(true) {
        return Ok(());
    }
    let status = response["status"].as_u64().unwrap_or(200);
    let mut headers: Vec<(String, String)> = Vec::new();
    let body: Vec<u8> = if let Some(json) = response.get("json") {
        headers.push(("Content-Type".into(), "application/json".into()));
        serde_json::to_vec(json).unwrap()
    } else if let Some(text) = response["text"].as_str() {
        text.as_bytes().to_vec()
    } else if let Some(file) = response.get("body") {
        read_file_spec(file)
    } else {
        Vec::new()
    };
    if let Some(extra) = response.get("headers").and_then(Value::as_object) {
        for (name, value) in extra {
            headers.push((name.clone(), value.as_str().unwrap_or_default().to_string()));
        }
    }
    let unterminated_chunked = response["chunked_without_end"].as_bool() == Some(true);
    if unterminated_chunked {
        headers.push(("Transfer-Encoding".into(), "chunked".into()));
    } else {
        headers.push(("Content-Length".into(), body.len().to_string()));
    }
    headers.push(("Connection".into(), "close".into()));
    let mut head = format!("HTTP/1.1 {status} {}\r\n", reason_phrase(status));
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    if unterminated_chunked {
        // Every body byte in one chunk, then close before the final empty
        // chunk: the client has the whole body, then a transport error.
        if !body.is_empty() {
            stream.write_all(format!("{:x}\r\n", body.len()).as_bytes())?;
            stream.write_all(&body)?;
            stream.write_all(b"\r\n")?;
        }
        return stream.flush();
    }
    let send = response["close_after_bytes"]
        .as_u64()
        .map_or(body.len(), |n| (n as usize).min(body.len()));
    stream.write_all(&body[..send])?;
    stream.flush()
}

impl FakeServer {
    fn start(name: &str) -> FakeServer {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new((Mutex::new(ServerState::default()), Condvar::new()));
        let thread_state = state.clone();
        let case_name = name.to_string();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let state = thread_state.clone();
                let case_name = case_name.clone();
                // Taking `in_flight` before the request is parsed would race
                // with `wait_idle`; take it once a connection exists.
                state.0.lock().unwrap().in_flight += 1;
                std::thread::spawn(move || {
                    let response = match read_request(&mut stream) {
                        Ok(request) => {
                            let mut guard = state.0.lock().unwrap();
                            if guard.closed {
                                LATE_REQUESTS.lock().unwrap().push(format!(
                                    "{case_name}: request after the case finished: {} {} {}",
                                    request.method,
                                    request.path,
                                    String::from_utf8_lossy(&request.body)
                                ));
                            }
                            match guard.queue.pop_front() {
                                Some(exchange) => {
                                    match match_request(&exchange.request, &request) {
                                        Ok(()) if exchange.response["hold"] == true => {
                                            // Answer only once a later step
                                            // releases it, or the runner has
                                            // given up on holding.
                                            let ticket = guard.holds_seen;
                                            guard.holds_seen += 1;
                                            if guard.release_all {
                                                guard.holds_released = guard.holds_seen;
                                            }
                                            state.1.notify_all();
                                            while guard.holds_released <= ticket {
                                                guard = state.1.wait(guard).unwrap();
                                            }
                                            Some(exchange.response)
                                        }
                                        Ok(()) => Some(exchange.response),
                                        Err(e) => {
                                            guard.errors.push(e);
                                            None
                                        }
                                    }
                                }
                                None => {
                                    guard.errors.push(format!(
                                        "unexpected request: {} {} {}",
                                        request.method,
                                        request.path,
                                        String::from_utf8_lossy(&request.body)
                                    ));
                                    None
                                }
                            }
                        }
                        Err(_) => None,
                    };
                    let response = response.unwrap_or_else(
                        || json!({"status": 500, "text": "fixture runner: request did not match"}),
                    );
                    let _ = write_response(&mut stream, &response);
                    let _ = stream.shutdown(Shutdown::Both);
                    let (lock, cvar) = &*state;
                    lock.lock().unwrap().in_flight -= 1;
                    cvar.notify_all();
                });
            }
        });
        FakeServer { port, state }
    }

    /// Marks the case finished. The listener stays up so a late request is
    /// recorded instead of refused.
    fn close(&self) {
        self.state.0.lock().unwrap().closed = true;
        self.release_all_holds();
    }

    fn holds_seen(&self) -> usize {
        self.state.0.lock().unwrap().holds_seen
    }

    /// Waits until more than `seen` held requests have arrived, or until
    /// `gave_up` returns true (checked every 10 ms), or the timeout. Returns
    /// whether the hold was reached.
    fn wait_for_hold(&self, seen: usize, timeout: Duration, gave_up: impl Fn() -> bool) -> bool {
        let (lock, cvar) = &*self.state;
        let deadline = Instant::now() + timeout;
        let mut guard = lock.lock().unwrap();
        while guard.holds_seen <= seen {
            if Instant::now() >= deadline || gave_up() {
                return false;
            }
            guard = cvar
                .wait_timeout(guard, Duration::from_millis(10))
                .unwrap()
                .0;
        }
        true
    }

    /// Lets every held request that has arrived get its response.
    fn release_holds(&self) {
        let mut guard = self.state.0.lock().unwrap();
        guard.holds_released = guard.holds_seen;
        self.state.1.notify_all();
    }

    /// Like `release_holds`, and a held request that arrives later is
    /// answered at once: for giving up on a background call that may not
    /// have reached its hold yet.
    fn release_all_holds(&self) {
        let mut guard = self.state.0.lock().unwrap();
        guard.release_all = true;
        guard.holds_released = guard.holds_seen;
        self.state.1.notify_all();
    }

    fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn enqueue(&self, exchanges: &[Value]) {
        let mut guard = self.state.0.lock().unwrap();
        for e in exchanges {
            guard.queue.push_back(Exchange {
                request: e["request"].clone(),
                response: e["response"].clone(),
            });
        }
    }

    /// Waits for every queued exchange to be consumed and every connection to
    /// finish (except those held for a background call), then returns (and
    /// clears) the errors seen so far.
    fn wait_idle(&self, timeout: Duration) -> Vec<String> {
        let (lock, cvar) = &*self.state;
        let deadline = Instant::now() + timeout;
        let mut guard = lock.lock().unwrap();
        while !(guard.queue.is_empty()
            && guard.in_flight == guard.holds_seen - guard.holds_released)
        {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            guard = cvar.wait_timeout(guard, deadline - now).unwrap().0;
        }
        let mut errors = std::mem::take(&mut guard.errors);
        if !guard.queue.is_empty() {
            let missing: Vec<String> = guard
                .queue
                .drain(..)
                .map(|e| format!("{} {}", e.request["method"], e.request["path"]))
                .collect();
            errors.push(format!("expected requests never arrived: {missing:?}"));
        }
        errors
    }
}

// ---------------------------------------------------------------------------
// Files
// ---------------------------------------------------------------------------

/// Bytes described by a file spec: `{"json": ...}`, `{"text": "..."}`, or
/// `{"file": "<path under fixtures/>", "offset": n, "length": n}`.
fn read_file_spec(spec: &Value) -> Vec<u8> {
    if let Some(json) = spec.get("json") {
        return serde_json::to_vec_pretty(json).unwrap();
    }
    if let Some(text) = spec["text"].as_str() {
        return text.as_bytes().to_vec();
    }
    let rel = spec["file"]
        .as_str()
        .unwrap_or_else(|| panic!("bad file spec {spec}"));
    let bytes = std::fs::read(fixtures_root().join(rel))
        .unwrap_or_else(|e| panic!("reading fixture file {rel}: {e}"));
    let offset = spec["offset"].as_u64().unwrap_or(0) as usize;
    let end = spec["length"]
        .as_u64()
        .map_or(bytes.len(), |n| offset + n as usize);
    bytes[offset..end].to_vec()
}

fn write_files(root: &Path, files: &Map<String, Value>) {
    for (rel, spec) in files {
        let path = root.join(rel);
        if spec["delete"].as_bool() == Some(true) {
            if path.is_dir() {
                std::fs::remove_dir_all(&path).unwrap();
            } else if path.exists() {
                std::fs::remove_file(&path).unwrap();
            }
            continue;
        }
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, read_file_spec(spec)).unwrap();
    }
}

fn check_files(root: &Path, files: &Map<String, Value>) -> Vec<String> {
    let mut errors = Vec::new();
    for (rel, spec) in files {
        let path = root.join(rel);
        if spec["absent"].as_bool() == Some(true) {
            if path.exists() {
                errors.push(format!("{rel}: expected absent, but it exists"));
            }
            continue;
        }
        if !path.exists() {
            errors.push(format!("{rel}: expected to exist, but it is absent"));
            continue;
        }
        if spec["exists"].as_bool() == Some(true) {
            continue;
        }
        let bytes = std::fs::read(&path).unwrap();
        if let Some(expected) = spec.get("json") {
            match serde_json::from_slice::<Value>(&bytes) {
                Ok(actual) => {
                    if let Err(e) = match_json(expected, &actual, rel) {
                        errors.push(e);
                    }
                }
                Err(e) => errors.push(format!(
                    "{rel}: not JSON ({e}): {}",
                    String::from_utf8_lossy(&bytes)
                )),
            }
        }
        if let Some(text) = spec["text"].as_str() {
            if bytes != text.as_bytes() {
                errors.push(format!(
                    "{rel}: expected text {text:?}, got {:?}",
                    String::from_utf8_lossy(&bytes)
                ));
            }
        }
        if let Some(size) = spec["size"].as_u64() {
            if bytes.len() as u64 != size {
                errors.push(format!("{rel}: expected {size} bytes, got {}", bytes.len()));
            }
        }
        if let Some(same_as) = spec.get("same_as") {
            let expected = read_file_spec(same_as);
            if bytes != expected {
                errors.push(format!(
                    "{rel}: contents differ from {same_as} (sha256 {} vs {})",
                    sha256_hex(&bytes),
                    sha256_hex(&expected)
                ));
            }
        }
    }
    errors
}

/// Every regular file under `root`, plus every empty directory (with a
/// trailing `/`), as sorted `/`-separated relative paths.
fn list_tree(root: &Path) -> Vec<String> {
    fn walk(dir: &Path, root: &Path, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let rel = path.strip_prefix(root).unwrap();
            let parts: Vec<String> = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect();
            let rel = parts.join("/");
            if path.is_dir() {
                let before = out.len();
                walk(&path, root, out);
                if out.len() == before {
                    out.push(format!("{rel}/"));
                }
            } else {
                out.push(rel);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}

// ---------------------------------------------------------------------------
// The engine's side of the C API
// ---------------------------------------------------------------------------

/// The patch base the engine serves through `FileCallbacks` (used on Apple
/// platforms; elsewhere the updater reads `original_libapp_paths[0]`, which
/// holds the same bytes).
static BASE_BYTES: Mutex<Vec<u8>> = Mutex::new(Vec::new());

extern "C" fn base_open() -> *mut libc::c_void {
    let bytes = BASE_BYTES.lock().unwrap().clone();
    Box::into_raw(Box::new(std::io::Cursor::new(bytes))) as *mut libc::c_void
}

extern "C" fn base_read(handle: *mut libc::c_void, buffer: *mut u8, count: usize) -> usize {
    let cursor = unsafe { &mut *(handle as *mut std::io::Cursor<Vec<u8>>) };
    let out = unsafe { std::slice::from_raw_parts_mut(buffer, count) };
    cursor.read(out).unwrap_or(0)
}

extern "C" fn base_seek(handle: *mut libc::c_void, offset: i64, whence: i32) -> i64 {
    let cursor = unsafe { &mut *(handle as *mut std::io::Cursor<Vec<u8>>) };
    let pos = match whence {
        libc::SEEK_SET if offset >= 0 => SeekFrom::Start(offset as u64),
        libc::SEEK_CUR => SeekFrom::Current(offset),
        libc::SEEK_END => SeekFrom::End(offset),
        _ => return -1,
    };
    cursor.seek(pos).map(|p| p as i64).unwrap_or(-1)
}

extern "C" fn base_close(handle: *mut libc::c_void) {
    drop(unsafe { Box::from_raw(handle as *mut std::io::Cursor<Vec<u8>>) });
}

fn c_string(s: &str) -> CString {
    CString::new(s).unwrap()
}

fn optional_channel(step: &Value) -> Option<CString> {
    step["channel"].as_str().map(c_string)
}

fn channel_ptr(channel: &Option<CString>) -> *const c_char {
    channel.as_ref().map_or(std::ptr::null(), |c| c.as_ptr())
}

#[derive(Clone)]
struct CaseEnv {
    root: PathBuf,
    libapp: PathBuf,
    server_url: String,
}

fn call_init(env: &CaseEnv, step: &Value, case: &Value) -> Value {
    let release_version = step["release_version"]
        .as_str()
        .unwrap_or(DEFAULT_RELEASE_VERSION);
    let yaml = step["yaml"]
        .as_str()
        .or(case["yaml"].as_str())
        .unwrap_or(DEFAULT_YAML);
    let release_version = c_string(release_version);
    let host_bundle_id = step["host_bundle_id"].as_str().map(c_string);
    let yaml = c_string(&yaml.replace("{{server}}", &env.server_url));
    let storage = c_string(env.root.join("storage").to_str().unwrap());
    let cache = c_string(env.root.join("cache").to_str().unwrap());
    let libapp = c_string(env.libapp.to_str().unwrap());
    let libapp_paths = [libapp.as_ptr()];
    let params = engine::AppParameters {
        release_version: release_version.as_ptr(),
        original_libapp_paths: libapp_paths.as_ptr(),
        original_libapp_paths_size: 1,
        app_storage_dir: storage.as_ptr(),
        code_cache_dir: cache.as_ptr(),
        host_bundle_id: host_bundle_id
            .as_ref()
            .map_or(std::ptr::null(), |id| id.as_ptr()),
    };
    let callbacks = engine::FileCallbacks {
        open: base_open,
        read: base_read,
        seek: base_seek,
        close: base_close,
    };
    // The engine registers its HTTP client and signature verifier before
    // init; stand in for it with the test ones.
    let engine_callbacks = updater::testing_engine_callbacks();
    unsafe { engine::shorebird_set_engine_callbacks(&engine_callbacks) };
    Value::Bool(engine::shorebird_init(&params, callbacks, yaml.as_ptr()))
}

/// The `patch` a `*_for_patch` step names (0: the base release).
fn step_patch(step: &Value) -> usize {
    step["patch"].as_u64().expect("checked by check_case") as usize
}

/// Runs one step's call and returns what it produced, or `None` for calls
/// with no result.
fn run_call(env: &CaseEnv, step: &Value, case: &Value) -> Result<Option<Value>, String> {
    let call = step["call"].as_str().unwrap_or_default();
    Ok(match call {
        "init" => Some(call_init(env, step, case)),
        "restart" => {
            updater::testing_reset_config();
            None
        }
        "crash" => {
            // SIGSEGV: what the signal handler records, then the process is
            // gone.
            updater::testing_record_fatal_signal(11);
            updater::testing_reset_config();
            None
        }
        "report_launch_start" => {
            engine::shorebird_report_launch_start();
            None
        }
        "report_launch_success" => {
            engine::shorebird_report_launch_success();
            None
        }
        "report_launch_failure" => {
            engine::shorebird_report_launch_failure();
            None
        }
        "report_launch_paused" => {
            engine::shorebird_report_launch_paused();
            None
        }
        "report_launch_resumed" => {
            engine::shorebird_report_launch_resumed();
            None
        }
        "report_launch_start_for_patch" => {
            engine::shorebird_report_launch_start_for_patch(step_patch(step));
            None
        }
        "report_launch_paused_for_patch" => {
            engine::shorebird_report_launch_paused_for_patch(step_patch(step));
            None
        }
        "report_launch_resumed_for_patch" => {
            engine::shorebird_report_launch_resumed_for_patch(step_patch(step));
            None
        }
        "report_launch_success_for_patch" => {
            engine::shorebird_report_launch_success_for_patch(step_patch(step));
            None
        }
        "report_launch_failure_for_patch" => {
            engine::shorebird_report_launch_failure_for_patch(step_patch(step));
            None
        }
        "validate_next_boot_patch" => {
            engine::shorebird_validate_next_boot_patch();
            None
        }
        "should_auto_update" => Some(Value::Bool(engine::shorebird_should_auto_update())),
        "next_boot_patch_path" => {
            let ptr = engine::shorebird_next_boot_patch_path();
            if ptr.is_null() {
                Some(Value::Null)
            } else {
                let path = unsafe { CStr::from_ptr(ptr) }
                    .to_string_lossy()
                    .into_owned();
                unsafe { engine::shorebird_free_string(ptr) };
                // Report it relative to the case root, `/`-separated.
                let rel = Path::new(&path)
                    .strip_prefix(&env.root)
                    .map_err(|_| format!("next_boot_patch_path {path} is outside the case root"))?;
                let parts: Vec<String> = rel
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect();
                Some(Value::String(parts.join("/")))
            }
        }
        "next_boot_patch_number" => Some(json!(dart::shorebird_next_boot_patch_number())),
        "current_boot_patch_number" => Some(json!(dart::shorebird_current_boot_patch_number())),
        "check_for_downloadable_update" => {
            let channel = optional_channel(step);
            Some(Value::Bool(dart::shorebird_check_for_downloadable_update(
                channel_ptr(&channel),
            )))
        }
        "update" => {
            let channel = optional_channel(step);
            let result = dart::shorebird_update_with_result(channel_ptr(&channel));
            let (status, message) = unsafe {
                let r = &*result;
                let message = if r.message.is_null() {
                    Value::Null
                } else {
                    Value::String(CStr::from_ptr(r.message).to_string_lossy().into_owned())
                };
                (r.status, message)
            };
            unsafe { dart::shorebird_free_update_result(result as *mut dart::UpdateResult) };
            Some(json!({"status": status, "message": message}))
        }
        "" => None, // A step that only writes or checks files.
        other => return Err(format!("unknown call \"{other}\"")),
    })
}

// ---------------------------------------------------------------------------
// Case validation: every key must be one the format defines, so a typo fails
// the case instead of silently skipping an assertion.
// ---------------------------------------------------------------------------

/// Calls whose result can be compared with `expect`.
const CALLS_WITH_RESULT: &[&str] = &[
    "init",
    "should_auto_update",
    "next_boot_patch_number",
    "current_boot_patch_number",
    "next_boot_patch_path",
    "check_for_downloadable_update",
    "update",
    "await",
];
const CALLS_WITHOUT_RESULT: &[&str] = &[
    "restart",
    "crash",
    "report_launch_start",
    "report_launch_success",
    "report_launch_failure",
    "report_launch_paused",
    "report_launch_resumed",
    "report_launch_start_for_patch",
    "report_launch_paused_for_patch",
    "report_launch_resumed_for_patch",
    "report_launch_success_for_patch",
    "report_launch_failure_for_patch",
    "validate_next_boot_patch",
];

fn check_keys(value: &Value, allowed: &[&str], at: &str, problems: &mut Vec<String>) {
    match value.as_object() {
        Some(map) => {
            for key in map.keys() {
                if !allowed.contains(&key.as_str()) {
                    problems.push(format!(
                        "{at}: unknown key \"{key}\" (allowed: {allowed:?})"
                    ));
                }
            }
        }
        None => problems.push(format!("{at}: expected an object, got {value}")),
    }
}

fn check_file_spec(spec: &Value, at: &str, problems: &mut Vec<String>) {
    check_keys(
        spec,
        &["json", "text", "file", "offset", "length", "delete"],
        at,
        problems,
    );
}

fn validate_case(case: &Value) -> Vec<String> {
    let mut problems = Vec::new();
    let p = &mut problems;
    check_keys(
        case,
        &["description", "yaml", "base", "files", "steps"],
        "case",
        p,
    );
    if let Some(base) = case.get("base") {
        check_file_spec(base, "base", p);
    }
    for (path, spec) in case["files"].as_object().into_iter().flatten() {
        check_file_spec(spec, &format!("files.{path}"), p);
    }
    let Some(steps) = case["steps"].as_array() else {
        p.push("case: steps must be a list".to_string());
        return problems;
    };
    for (i, step) in steps.iter().enumerate() {
        let at = format!("step {i}");
        check_keys(
            step,
            &[
                "call",
                "channel",
                "release_version",
                "host_bundle_id",
                "yaml",
                "patch",
                "write_files",
                "http",
                "expect",
                "expect_files",
                "expect_tree",
                "background",
            ],
            &at,
            p,
        );
        let call = step["call"].as_str().unwrap_or_default();
        if call.ends_with("_for_patch") != step["patch"].is_u64() {
            p.push(format!(
                "{at}: `patch` (a number, 0 for the base release) goes with, and only with, a *_for_patch call"
            ));
        }
        if call == "await" {
            check_keys(
                step,
                &[
                    "call",
                    "write_files",
                    "http",
                    "expect",
                    "expect_files",
                    "expect_tree",
                ],
                &at,
                p,
            );
        }
        let has_result = CALLS_WITH_RESULT.contains(&call);
        let background = step.get("background").is_some();
        let holds: Vec<usize> = step["http"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
            .filter(|(_, e)| e["response"].get("hold").is_some())
            .map(|(j, _)| j)
            .collect();
        let http_len = step["http"].as_array().map_or(0, Vec::len);
        if background {
            if step["background"] != true {
                p.push(format!("{at}: background must be true"));
            }
            if call.is_empty() || call == "await" || call == "restart" || call == "crash" {
                p.push(format!("{at}: \"{call}\" cannot run in the background"));
            }
            if step.get("expect").is_some() {
                p.push(format!(
                    "{at}: a background call's result is checked by its await step"
                ));
            }
            if holds != [http_len.saturating_sub(1)] || http_len == 0 {
                p.push(format!(
                    "{at}: a background step's last exchange, and only that one, must hold"
                ));
            }
        } else if !holds.is_empty() {
            p.push(format!("{at}: only a background step's exchange may hold"));
        }
        for (j, exchange) in step["http"].as_array().into_iter().flatten().enumerate() {
            if let Some(hold) = exchange["response"].get("hold") {
                if hold != true {
                    p.push(format!("{at}.http[{j}].response: hold must be true"));
                }
            }
        }
        if !has_result && !CALLS_WITHOUT_RESULT.contains(&call) && !call.is_empty() {
            p.push(format!("{at}: unknown call \"{call}\""));
        }
        if step.get("expect").is_some() && !has_result {
            p.push(format!("{at}: \"{call}\" has no result to expect"));
        }
        for (path, spec) in step["write_files"].as_object().into_iter().flatten() {
            check_file_spec(spec, &format!("{at}.write_files.{path}"), p);
        }
        for (j, exchange) in step["http"].as_array().into_iter().flatten().enumerate() {
            let at = format!("{at}.http[{j}]");
            check_keys(exchange, &["request", "response"], &at, p);
            check_keys(
                &exchange["request"],
                &["method", "path", "headers", "json"],
                &format!("{at}.request"),
                p,
            );
            let response = &exchange["response"];
            check_keys(
                response,
                &[
                    "status",
                    "json",
                    "text",
                    "body",
                    "headers",
                    "close_after_bytes",
                    "chunked_without_end",
                    "drop_connection",
                    "hold",
                ],
                &format!("{at}.response"),
                p,
            );
            if let Some(body) = response.get("body") {
                check_file_spec(body, &format!("{at}.response.body"), p);
            }
            for name in response["headers"]
                .as_object()
                .into_iter()
                .flatten()
                .map(|h| h.0)
            {
                if name.eq_ignore_ascii_case("content-length") {
                    p.push(format!(
                        "{at}.response: Content-Length is set by the server"
                    ));
                }
            }
        }
        for (path, spec) in step["expect_files"].as_object().into_iter().flatten() {
            let at = format!("{at}.expect_files.{path}");
            check_keys(
                spec,
                &["absent", "exists", "json", "text", "size", "same_as"],
                &at,
                p,
            );
            if let Some(same_as) = spec.get("same_as") {
                check_file_spec(same_as, &format!("{at}.same_as"), p);
            }
        }
    }
    problems
}

fn run_case(name: &str, mut case: Value) -> Result<(), Vec<String>> {
    let problems = validate_case(&case);
    if !problems.is_empty() {
        return Err(problems);
    }

    let tmp = tempfile::TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let server = FakeServer::start(name);
    let public_key = std::fs::read_to_string(fixtures_root().join("keys/fixture_public_key.b64"))
        .unwrap()
        .trim()
        .to_string();
    substitute(
        &mut case,
        &[("server", server.base_url()), ("public_key", public_key)],
    );

    let base = case
        .get("base")
        .map(read_file_spec)
        .unwrap_or_else(|| b"base release libapp".to_vec());
    let libapp = root.join("app").join("libapp.so");
    std::fs::create_dir_all(libapp.parent().unwrap()).unwrap();
    std::fs::write(&libapp, &base).unwrap();
    *BASE_BYTES.lock().unwrap() = base;
    let env = CaseEnv {
        root: root.clone(),
        libapp,
        server_url: server.base_url(),
    };

    if let Some(files) = case.get("files").and_then(Value::as_object) {
        write_files(&root, files);
    }

    updater::testing_reset_config();
    let mut errors = Vec::new();
    // The call started by a `background` step, until its `await`.
    let mut background: Option<std::thread::JoinHandle<Result<Option<Value>, String>>> = None;
    let steps = case["steps"].as_array().cloned().unwrap_or_default();
    for (i, step) in steps.iter().enumerate() {
        let label = format!(
            "step {i} ({})",
            step["call"].as_str().unwrap_or("files only")
        );
        if let Some(files) = step.get("write_files").and_then(Value::as_object) {
            write_files(&root, files);
        }
        if let Some(http) = step.get("http").and_then(Value::as_array) {
            server.enqueue(http);
        }
        let result = if step["call"] == "await" {
            match background.take() {
                // The held request must be one the call itself sends: if it
                // came from another thread (an event flush), the call has
                // already returned and the case tested no overlap.
                Some(handle) if handle.is_finished() => {
                    server.release_all_holds();
                    let _ = handle.join();
                    Err(
                        "the background call returned before its held response was released: \
                         the held request must be one the call itself sends"
                            .to_string(),
                    )
                }
                Some(handle) => {
                    server.release_holds();
                    handle
                        .join()
                        .unwrap_or_else(|_| Err("background call panicked".to_string()))
                }
                None => Err("await with no background call running".to_string()),
            }
        } else if step["background"] == true {
            if background.is_some() {
                Err("a background call is already running".to_string())
            } else {
                let seen = server.holds_seen();
                let (env, step, case) = (env.clone(), step.clone(), case.clone());
                let handle = std::thread::spawn(move || run_call(&env, &step, &case));
                if server.wait_for_hold(seen, REQUEST_TIMEOUT, || handle.is_finished()) {
                    background = Some(handle);
                    Ok(None)
                } else {
                    server.release_all_holds();
                    let returned = handle.join();
                    Err(format!(
                        "the background call never reached its held request (it returned {returned:?})"
                    ))
                }
            }
        } else if background.is_some() {
            // A call that waits for the background one would wait for ever
            // (its held request is only released by `await`): give up on it.
            let (env, step, case) = (env.clone(), step.clone(), case.clone());
            let handle = std::thread::spawn(move || run_call(&env, &step, &case));
            let deadline = Instant::now() + REQUEST_TIMEOUT;
            while !handle.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            let timed_out = !handle.is_finished();
            if timed_out {
                server.release_all_holds();
            }
            match handle.join() {
                Ok(Ok(result)) if !timed_out => Ok(result),
                Ok(Ok(_)) => Err(format!(
                    "the call did not return within {REQUEST_TIMEOUT:?}: it waited for the background call"
                )),
                Ok(Err(e)) => Err(e),
                Err(_) => Err("call panicked".to_string()),
            }
        } else {
            run_call(&env, step, &case)
        };
        match result {
            Ok(Some(actual)) => {
                if let Some(expected) = step.get("expect") {
                    if let Err(e) = match_json(expected, &actual, "result") {
                        errors.push(format!("{label}: {e}"));
                    }
                }
            }
            Ok(None) => {}
            Err(e) => errors.push(format!("{label}: {e}")),
        }
        for e in server.wait_idle(REQUEST_TIMEOUT) {
            errors.push(format!("{label}: {e}"));
        }
        // An event flush removes what the server took from the queue after
        // its last request; let it finish before reading the state file.
        updater::testing_wait_for_event_flushes();
        if let Some(files) = step.get("expect_files").and_then(Value::as_object) {
            for e in check_files(&root, files) {
                errors.push(format!("{label}: {e}"));
            }
        }
        if let Some(tree) = step.get("expect_tree") {
            let actual = Value::from(list_tree(&root));
            if let Err(e) = match_json(tree, &actual, "tree") {
                errors.push(format!("{label}: {e}"));
            }
        }
        if !errors.is_empty() {
            break;
        }
    }
    if let Some(handle) = background.take() {
        server.release_all_holds();
        let _ = handle.join();
        if errors.is_empty() {
            errors.push("a background call was never awaited".to_string());
        }
    }
    std::thread::sleep(QUIET_PERIOD);
    for e in server.wait_idle(Duration::ZERO) {
        errors.push(format!("after last step: {e}"));
    }
    server.close();
    updater::testing_reset_config();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// Turns each `fixtures/bipatch/<name>/` triple into a case: the server
/// offers `patch.bin`, the base release is `base.bin`, and the installed
/// patch must equal `new.bin`.
fn bipatch_case(dir: &Path) -> Value {
    let name = dir.file_name().unwrap().to_string_lossy().into_owned();
    let new = std::fs::read(dir.join("new.bin")).unwrap();
    let rel = |f: &str| format!("bipatch/{name}/{f}");
    json!({
        "description": format!("bipatch golden {name}"),
        "base": {"file": rel("base.bin")},
        "files": {
            "storage/state.json": {"json": {
                "client_id": "00000000-0000-4000-8000-000000000001",
                "release_version": DEFAULT_RELEASE_VERSION,
                "queued_events": []
            }}
        },
        "steps": [
            {"call": "init", "expect": true},
            {
                "call": "update",
                "http": [
                    {
                        "request": {"method": "POST", "path": "/api/v1/patches/check"},
                        "response": {"status": 200, "json": {
                            "patch_available": true,
                            "patch": {
                                "number": 1,
                                "hash": sha256_hex(&new),
                                "download_url": "{{server}}/patch.bin"
                            }
                        }}
                    },
                    {
                        "request": {"method": "GET", "path": "/patch.bin"},
                        "response": {"status": 200, "body": {"file": rel("patch.bin")}}
                    },
                    {
                        "request": {"method": "POST", "path": "/api/v1/patches/events"},
                        "response": {"status": 200, "text": ""}
                    }
                ],
                "expect": {"status": 1, "message": "Update installed"},
                "expect_files": {
                    "storage/patches/1/dlc.vmcode": {"same_as": {"file": rel("new.bin")}}
                }
            }
        ]
    })
}

fn collect_cases(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_cases(&path, out);
        } else if path.extension().is_some_and(|e| e == "json") {
            out.push(path);
        }
    }
}

/// One test for the whole corpus: the updater's config is process-global, so
/// cases must run one after another.
#[test]
fn fixture_corpus() {
    let root = fixtures_root();
    let filter = std::env::var("FIXTURE_FILTER").unwrap_or_default();
    let mut failures = Vec::new();
    let mut ran = 0;

    let mut case_files = Vec::new();
    collect_cases(&root.join("cases"), &mut case_files);
    for path in case_files {
        let name = path
            .strip_prefix(&root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        if !name.contains(&filter) {
            continue;
        }
        ran += 1;
        let raw = std::fs::read_to_string(&path).unwrap();
        let result = match serde_json::from_str(&raw) {
            Ok(case) => run_case(&name, case),
            Err(e) => Err(vec![format!("invalid JSON: {e}")]),
        };
        if let Err(errors) = result {
            failures.push(format!("{name}:\n    {}", errors.join("\n    ")));
        }
    }

    let mut golden_dirs: Vec<PathBuf> = std::fs::read_dir(root.join("bipatch"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    golden_dirs.sort();
    for dir in golden_dirs {
        let name = format!("bipatch/{}", dir.file_name().unwrap().to_string_lossy());
        if !name.contains(&filter) {
            continue;
        }
        ran += 1;
        if let Err(errors) = run_case(&name, bipatch_case(&dir)) {
            failures.push(format!("{name}:\n    {}", errors.join("\n    ")));
        }
    }

    std::thread::sleep(LATE_REQUEST_GRACE);
    failures.extend(LATE_REQUESTS.lock().unwrap().drain(..));

    assert!(ran > 0, "no fixture cases matched filter {filter:?}");
    assert!(
        failures.is_empty(),
        "{} of {ran} fixture cases failed:\n{}",
        failures.len(),
        failures.join("\n")
    );
    eprintln!("{ran} fixture cases passed");
}
