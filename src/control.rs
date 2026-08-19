use crate::runtime::Runtime;
use crate::store::Store;
use anyhow::{bail, Context, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::Sha256;
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

type HmacSha256 = Hmac<Sha256>;
const JWT_TTL_SECONDS: u64 = 30 * 24 * 60 * 60;
const MAX_ACTIVE_CONNECTIONS: usize = 64;
const MAX_REQUEST_HEADERS: usize = 64 * 1024;
const MAX_REQUEST_BODY: usize = 8 * 1024 * 1024;
const MAX_REQUEST_PATH: usize = 8 * 1024;
const MAX_LOG_RESPONSE: u64 = 4 * 1024 * 1024;
const MAX_LOGIN_FAILURES_PER_MINUTE: usize = 10;

#[derive(Clone)]
struct Auth {
    enabled: bool,
    password: Option<String>,
    secret: Vec<u8>,
    login_limiter: Arc<Mutex<LoginLimiter>>,
}

#[derive(Default)]
struct LoginLimiter {
    failures: HashMap<IpAddr, VecDeque<Instant>>,
}

pub fn serve(
    store: Store,
    bind: &str,
    require_auth: bool,
    allow_insecure_http: bool,
    password: Option<String>,
    jwt_secret: Option<String>,
) -> Result<()> {
    let external = !is_loopback(bind);
    if external && !require_auth {
        bail!("refusing unauthenticated external management API; use --auth with 0.0.0.0")
    }
    if external && !allow_insecure_http {
        bail!("refusing plaintext external management API; put vbox behind HTTPS or explicitly use --insecure-http on a trusted network")
    }
    let password = if require_auth {
        Some(
            password
                .or_else(|| std::env::var("VBOX_ADMIN_PASSWORD").ok())
                .context("--auth requires --password or VBOX_ADMIN_PASSWORD")?,
        )
    } else {
        None
    };
    let secret = jwt_secret
        .or_else(|| std::env::var("VBOX_JWT_SECRET").ok())
        .unwrap_or_else(|| {
            // Never derive the signing key from the login password.  A fresh
            // per-process key keeps the simple password-only setup usable,
            // while preventing an offline password guess from becoming a JWT
            // forgery.  Production deployments should set VBOX_JWT_SECRET to
            // keep sessions valid across restarts.
            format!(
                "vbox-ephemeral-{}-{}",
                uuid::Uuid::new_v4(),
                uuid::Uuid::new_v4()
            )
        });
    if require_auth {
        let password = password.as_deref().unwrap_or_default();
        if password.len() < 12 {
            bail!("management password must be at least 12 characters when --auth is enabled");
        }
        if secret.len() < 32 {
            bail!("JWT secret must be at least 32 characters when --auth is enabled");
        }
    }
    let auth = Auth {
        enabled: require_auth,
        password,
        secret: secret.into_bytes(),
        login_limiter: Arc::new(Mutex::new(LoginLimiter::default())),
    };
    let listener =
        TcpListener::bind(bind).with_context(|| format!("binding management API at {bind}"))?;
    println!("vbox management: http://{bind}/");
    if auth.enabled {
        println!("vbox management auth: password + HS256 JWT (30 days)");
    } else {
        println!("vbox management auth: disabled (local-only default)");
    }
    let active = Arc::new(AtomicUsize::new(0));
    for stream in listener.incoming() {
        match stream {
            Ok(mut stream) => {
                if !try_acquire_connection(&active) {
                    let _ = respond_json(
                        &mut stream,
                        503,
                        json!({ "error": "management API is busy" }),
                    );
                    continue;
                }
                let peer = stream.peer_addr().ok().map(|value| value.ip());
                let store = store.clone();
                let auth = auth.clone();
                let active = active.clone();
                std::thread::spawn(move || {
                    let _guard = ConnectionGuard(active);
                    if let Err(error) = handle_connection(&mut stream, &store, &auth, peer) {
                        eprintln!("vbox management: {error:#}");
                    }
                });
            }
            Err(error) => eprintln!("vbox management accept: {error}"),
        }
    }
    Ok(())
}

struct ConnectionGuard(Arc<AtomicUsize>);

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn try_acquire_connection(active: &AtomicUsize) -> bool {
    let mut current = active.load(Ordering::Acquire);
    loop {
        if current >= MAX_ACTIVE_CONNECTIONS {
            return false;
        }
        match active.compare_exchange_weak(
            current,
            current + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return true,
            Err(value) => current = value,
        }
    }
}

fn handle_connection(
    stream: &mut TcpStream,
    store: &Store,
    auth: &Auth,
    peer: Option<IpAddr>,
) -> Result<()> {
    stream.set_read_timeout(Some(std::time::Duration::from_secs(10)))?;
    if let Err(error) = handle_connection_inner(stream, store, auth, peer) {
        eprintln!("vbox management request: {error:#}");
        respond_json(
            stream,
            500,
            json!({ "error": "internal management API error" }),
        )?;
    }
    Ok(())
}

fn handle_connection_inner(
    stream: &mut TcpStream,
    store: &Store,
    auth: &Auth,
    peer: Option<IpAddr>,
) -> Result<()> {
    let request = read_request(stream)?;
    if !origin_allowed(&request) {
        return respond_json(
            stream,
            403,
            json!({ "error": "cross-origin request rejected" }),
        );
    }
    let public = matches!(
        request.path.as_str(),
        "/" | "/api/v1/health" | "/api/v1/auth/login" | "/openapi.json"
    );
    if auth.enabled && !public && !authorized(&request.headers, auth) {
        return respond_json(stream, 401, json!({ "error": "unauthorized" }));
    }
    if request.path == "/" && request.method == "GET" {
        return respond(
            stream,
            200,
            "text/html; charset=utf-8",
            include_str!("../web/index.html"),
        );
    }
    if request.path == "/api/v1/auth/login" && request.method == "POST" {
        return login(stream, &request.body, auth, peer);
    }
    if (request.path == "/openapi.json" || request.path == "/api/v1/agent/tools")
        && request.method == "GET"
    {
        return respond_json(stream, 200, api_schema());
    }
    if request.path == "/api/v1/health" && request.method == "GET" {
        return respond_json(stream, 200, json!({ "ok": true, "service": "vbox" }));
    }
    api_request(stream, store, &request)
}

fn api_request(stream: &mut TcpStream, store: &Store, request: &Request) -> Result<()> {
    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/api/v1/doctor") => {
            let images = store.list_images()?;
            let containers = store.list_containers()?;
            respond_json(
                stream,
                200,
                json!({
                    "client": { "name": "vbox", "version": env!("CARGO_PKG_VERSION") },
                    "host": { "os": std::env::consts::OS, "arch": std::env::consts::ARCH },
                    "data_root": store.root(),
                    "runtime": Runtime::diagnostics(),
                    "counts": { "images": images.len(), "containers": containers.len() },
                }),
            )
        }
        ("GET", "/api/v1/images") => respond_json(stream, 200, json!(store.list_images()?)),
        ("POST", "/api/v1/images/rm") => remove_image(stream, request),
        ("GET", "/api/v1/containers") => respond_json(stream, 200, json!(store.list_containers()?)),
        ("POST", "/api/v1/containers/run") => run_container(stream, request),
        _ => container_action(stream, store, request),
    }
}

fn remove_image(stream: &mut TcpStream, request: &Request) -> Result<()> {
    let body: Value =
        serde_json::from_slice(&request.body).context("invalid image removal JSON")?;
    let image = body
        .get("image")
        .and_then(Value::as_str)
        .context("image is required")?;
    let output = run_vbox_command(&["rmi", image]);
    respond_json(stream, if output["ok"] == true { 200 } else { 400 }, output)
}

fn container_action(stream: &mut TcpStream, store: &Store, request: &Request) -> Result<()> {
    let Some(rest) = request.path.strip_prefix("/api/v1/containers/") else {
        return respond_json(stream, 404, json!({ "error": "not found" }));
    };
    let mut parts = rest.split('/');
    let name = parts.next().unwrap_or_default();
    let action = parts.next().unwrap_or_default();
    if name.is_empty() || action.is_empty() || parts.next().is_some() {
        return respond_json(stream, 400, json!({ "error": "invalid container path" }));
    }
    let Some(record) = store.find_container(name)? else {
        return respond_json(stream, 404, json!({ "error": "container not found" }));
    };
    match (request.method.as_str(), action) {
        ("GET", "logs") => {
            let body = read_log_tail(&record.log_path)?;
            respond(stream, 200, "text/plain; charset=utf-8", &body)
        }
        ("POST", "stop") | ("POST", "start") | ("POST", "rm") => {
            let output = run_vbox_command(&[action, name]);
            respond_json(stream, if output["ok"] == true { 200 } else { 400 }, output)
        }
        _ => respond_json(
            stream,
            404,
            json!({ "error": "unsupported container action" }),
        ),
    }
}

fn run_container(stream: &mut TcpStream, request: &Request) -> Result<()> {
    let body: Value = serde_json::from_slice(&request.body).context("invalid run JSON")?;
    if body.get("detach").and_then(Value::as_bool) == Some(false) {
        return respond_json(
            stream,
            400,
            json!({ "error": "management API requires detach=true; use the CLI for foreground runs" }),
        );
    }
    let image = body
        .get("image")
        .and_then(Value::as_str)
        .context("image is required")?;
    let mut args = vec!["run".to_string()];
    if body.get("detach").and_then(Value::as_bool).unwrap_or(true) {
        args.push("--detach".into());
    }
    if let Some(name) = body.get("name").and_then(Value::as_str) {
        args.extend(["--name".into(), name.into()]);
    }
    if let Some(ports) = body.get("publish").and_then(Value::as_array) {
        for port in ports.iter().filter_map(Value::as_str) {
            args.extend(["--publish".into(), port.into()]);
        }
    }
    args.push(image.into());
    if let Some(command) = body.get("command").and_then(Value::as_array) {
        args.extend(command.iter().filter_map(Value::as_str).map(str::to_owned));
    }
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let output = run_vbox_command(&refs);
    respond_json(stream, if output["ok"] == true { 200 } else { 400 }, output)
}

fn run_vbox_command(args: &[&str]) -> Value {
    let executable = match std::env::current_exe() {
        Ok(path) => path,
        Err(error) => return json!({ "ok": false, "error": error.to_string() }),
    };
    match Command::new(executable).args(args).output() {
        Ok(output) => json!({
            "ok": output.status.success(),
            "status": output.status.code(),
            "stdout": String::from_utf8_lossy(&output.stdout),
            "stderr": String::from_utf8_lossy(&output.stderr),
        }),
        Err(error) => json!({ "ok": false, "error": error.to_string() }),
    }
}

fn login(stream: &mut TcpStream, body: &[u8], auth: &Auth, peer: Option<IpAddr>) -> Result<()> {
    if !auth.enabled {
        return respond_json(
            stream,
            200,
            json!({ "auth": false, "message": "local auth disabled" }),
        );
    }
    let supplied = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|value| {
            value
                .get("password")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
    let mut limiter = auth
        .login_limiter
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    limiter.prune();
    let key = peer.unwrap_or(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED));
    let failures = limiter.failures.entry(key).or_default();
    if failures.len() >= MAX_LOGIN_FAILURES_PER_MINUTE {
        return respond_json(
            stream,
            429,
            json!({ "error": "too many login attempts; retry later" }),
        );
    }
    if !constant_time_eq(
        supplied.as_deref().unwrap_or("").as_bytes(),
        auth.password.as_deref().unwrap_or("").as_bytes(),
    ) {
        failures.push_back(Instant::now());
        return respond_json(stream, 401, json!({ "error": "invalid password" }));
    }
    limiter.failures.remove(&key);
    drop(limiter);
    let now = unix_now();
    let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT"}"#);
    let payload = URL_SAFE_NO_PAD.encode(
        json!({ "sub": "vbox-admin", "iat": now, "exp": now + JWT_TTL_SECONDS }).to_string(),
    );
    let signed = format!("{header}.{payload}");
    let token = format!("{signed}.{}", sign(&signed, &auth.secret));
    respond_json(
        stream,
        200,
        json!({ "access_token": token, "token_type": "Bearer", "expires_in": JWT_TTL_SECONDS }),
    )
}

fn authorized(headers: &HashMap<String, String>, auth: &Auth) -> bool {
    let Some(value) = headers.get("authorization") else {
        return false;
    };
    let Some(token) = value.strip_prefix("Bearer ") else {
        return false;
    };
    if token.len() > 4096 {
        return false;
    }
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3
        || !constant_time_eq(
            sign(&format!("{}.{}", parts[0], parts[1]), &auth.secret).as_bytes(),
            parts[2].as_bytes(),
        )
    {
        return false;
    }
    let header_valid = URL_SAFE_NO_PAD
        .decode(parts[0])
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .map(|header| {
            header.get("alg").and_then(Value::as_str) == Some("HS256")
                && header.get("typ").and_then(Value::as_str) == Some("JWT")
        })
        .unwrap_or(false);
    if !header_valid {
        return false;
    }
    let now = unix_now();
    URL_SAFE_NO_PAD
        .decode(parts[1])
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .map(|payload| {
            let issued = payload.get("iat").and_then(Value::as_u64);
            let expires = payload.get("exp").and_then(Value::as_u64);
            payload.get("sub").and_then(Value::as_str) == Some("vbox-admin")
                && issued.is_some_and(|value| value <= now.saturating_add(60))
                && expires.is_some_and(|value| value > now && value <= now + JWT_TTL_SECONDS + 60)
        })
        .unwrap_or(false)
}

fn sign(input: &str, secret: &[u8]) -> String {
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC accepts any key length");
    mac.update(input.as_bytes());
    URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    let mut diff = u8::from(left.len() != right.len());
    for index in 0..left.len().max(right.len()) {
        diff |= left.get(index).copied().unwrap_or(0) ^ right.get(index).copied().unwrap_or(0);
    }
    diff == 0
}

pub fn agent_schema() -> Value {
    json!({
        "name": "vbox-agent-api",
        "version": env!("CARGO_PKG_VERSION"),
        "auth": { "type": "Bearer JWT", "ttl_seconds": JWT_TTL_SECONDS, "default": "disabled on loopback" },
        "tools": [
            { "name": "doctor", "method": "GET", "path": "/api/v1/doctor" },
            { "name": "images", "method": "GET", "path": "/api/v1/images" },
            { "name": "containers", "method": "GET", "path": "/api/v1/containers" },
            { "name": "run", "method": "POST", "path": "/api/v1/containers/run" },
            { "name": "logs", "method": "GET", "path": "/api/v1/containers/{name}/logs" },
            { "name": "start", "method": "POST", "path": "/api/v1/containers/{name}/start" },
            { "name": "stop", "method": "POST", "path": "/api/v1/containers/{name}/stop" },
            { "name": "rm", "method": "POST", "path": "/api/v1/containers/{name}/rm" }
        ]
    })
}

fn api_schema() -> Value {
    agent_schema()
}

struct Request {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

fn read_request(stream: &mut TcpStream) -> Result<Request> {
    let mut bytes = Vec::new();
    let header_end;
    loop {
        let mut chunk = [0_u8; 4096];
        let count = stream.read(&mut chunk)?;
        if count == 0 {
            bail!("client closed request before headers")
        }
        bytes.extend_from_slice(&chunk[..count]);
        if let Some(position) = bytes.windows(4).position(|value| value == b"\r\n\r\n") {
            header_end = position;
            break;
        }
        if bytes.len() > MAX_REQUEST_HEADERS {
            bail!("request headers too large")
        }
    }
    let header_text =
        String::from_utf8(bytes[..header_end].to_vec()).context("request headers are not UTF-8")?;
    let mut lines = header_text.lines();
    let request_line = lines.next().context("missing request line")?;
    let mut request_parts = request_line.split_whitespace();
    let method = request_parts
        .next()
        .context("missing HTTP method")?
        .to_owned();
    let raw_path = request_parts.next().context("missing request target")?;
    let version = request_parts.next().context("missing HTTP version")?;
    if request_parts.next().is_some() || !matches!(version, "HTTP/1.0" | "HTTP/1.1") {
        bail!("unsupported HTTP request line")
    }
    if method.len() > 16 || !method.bytes().all(|byte| byte.is_ascii_uppercase()) {
        bail!("invalid HTTP method")
    }
    if raw_path.len() > MAX_REQUEST_PATH || !raw_path.starts_with('/') {
        bail!("invalid request target")
    }
    let path = raw_path.split('?').next().unwrap_or(raw_path).to_owned();
    let mut headers = HashMap::new();
    for line in lines {
        let (key, value) = line.split_once(':').context("malformed HTTP header")?;
        let key = key.trim().to_ascii_lowercase();
        if key.is_empty()
            || !key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            bail!("invalid HTTP header name")
        }
        if headers
            .insert(key.clone(), value.trim().to_owned())
            .is_some()
        {
            bail!("duplicate HTTP header: {key}")
        }
    }
    if headers
        .get("transfer-encoding")
        .is_some_and(|value| !value.eq_ignore_ascii_case("identity"))
    {
        bail!("transfer-encoding is not supported")
    }
    let content_length = headers
        .get("content-length")
        .map(|value| value.parse::<usize>().context("invalid content-length"))
        .transpose()?
        .unwrap_or(0);
    if content_length > MAX_REQUEST_BODY {
        bail!("request body too large")
    }
    let body_start = header_end + 4;
    let body_end = body_start
        .checked_add(content_length)
        .context("request body length overflow")?;
    while bytes.len() < body_end {
        let mut chunk = [0_u8; 4096];
        let count = stream.read(&mut chunk)?;
        if count == 0 {
            bail!("client closed request before body completed")
        }
        bytes.extend_from_slice(&chunk[..count]);
    }
    let body = bytes[body_start..body_end].to_vec();
    Ok(Request {
        method,
        path,
        headers,
        body,
    })
}

fn respond_json(stream: &mut TcpStream, status: u16, body: Value) -> Result<()> {
    let text = serde_json::to_string_pretty(&body)?;
    respond(stream, status, "application/json; charset=utf-8", &text)
}

fn respond(stream: &mut TcpStream, status: u16, content_type: &str, body: &str) -> Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        429 => "Too Many Requests",
        503 => "Service Unavailable",
        _ => "Error",
    };
    write!(stream, "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\n\r\n{body}", body.len())?;
    stream.flush()?;
    Ok(())
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn is_loopback(bind: &str) -> bool {
    bind.to_socket_addrs()
        .map(|addresses| {
            addresses
                .into_iter()
                .all(|address| address.ip().is_loopback())
        })
        .unwrap_or(false)
}

fn origin_allowed(request: &Request) -> bool {
    if request.method != "POST" {
        return true;
    }
    let Some(origin) = request.headers.get("origin") else {
        return true;
    };
    let Some(host) = request.headers.get("host") else {
        return false;
    };
    origin == &format!("http://{host}") || origin == &format!("https://{host}")
}

impl LoginLimiter {
    fn prune(&mut self) {
        let cutoff = Instant::now() - Duration::from_secs(60);
        for failures in self.failures.values_mut() {
            while failures.front().is_some_and(|value| *value < cutoff) {
                failures.pop_front();
            }
        }
        self.failures.retain(|_, failures| !failures.is_empty());
        if self.failures.len() > 1024 {
            self.failures.clear();
        }
    }
}

fn read_log_tail(path: &std::path::Path) -> Result<String> {
    if !path.exists() {
        return Ok(String::new());
    }
    let mut file = std::fs::File::open(path)?;
    let length = file.metadata()?.len();
    if length > MAX_LOG_RESPONSE {
        file.seek(SeekFrom::Start(length - MAX_LOG_RESPONSE))?;
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_auth() -> Auth {
        Auth {
            enabled: true,
            password: Some("correct horse battery staple".into()),
            secret: b"test-secret-that-is-long-enough-for-hmac".to_vec(),
            login_limiter: Arc::new(Mutex::new(LoginLimiter::default())),
        }
    }

    fn test_token(auth: &Auth, algorithm: &str) -> String {
        let now = unix_now();
        let header = URL_SAFE_NO_PAD.encode(json!({ "alg": algorithm, "typ": "JWT" }).to_string());
        let payload = URL_SAFE_NO_PAD.encode(
            json!({ "sub": "vbox-admin", "iat": now, "exp": now + JWT_TTL_SECONDS }).to_string(),
        );
        let signed = format!("{header}.{payload}");
        format!("Bearer {signed}.{}", sign(&signed, &auth.secret))
    }

    #[test]
    fn authorized_requires_hs256_jwt_claims() {
        let auth = test_auth();
        let mut headers = HashMap::new();
        headers.insert("authorization".into(), test_token(&auth, "HS256"));
        assert!(authorized(&headers, &auth));
        headers.insert("authorization".into(), test_token(&auth, "none"));
        assert!(!authorized(&headers, &auth));
    }

    #[test]
    fn request_limit_is_enforced_without_unbounded_active_threads() {
        let active = AtomicUsize::new(0);
        for _ in 0..MAX_ACTIVE_CONNECTIONS {
            assert!(try_acquire_connection(&active));
        }
        assert!(!try_acquire_connection(&active));
        assert_eq!(active.load(Ordering::Acquire), MAX_ACTIVE_CONNECTIONS);
    }

    #[test]
    fn log_endpoint_returns_only_recent_tail() {
        let path = std::env::temp_dir().join(format!("vbox-test-{}.log", uuid::Uuid::new_v4()));
        let content = vec![b'x'; (MAX_LOG_RESPONSE + 10) as usize];
        std::fs::write(&path, content).unwrap();
        let tail = read_log_tail(&path).unwrap();
        assert_eq!(tail.len(), MAX_LOG_RESPONSE as usize);
        std::fs::remove_file(path).unwrap();
    }
}
