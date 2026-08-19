use crate::runtime::Runtime;
use crate::store::Store;
use anyhow::{bail, Context, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

type HmacSha256 = Hmac<Sha256>;
const JWT_TTL_SECONDS: u64 = 30 * 24 * 60 * 60;

#[derive(Clone)]
struct Auth {
    enabled: bool,
    password: Option<String>,
    secret: Vec<u8>,
}

pub fn serve(
    store: Store,
    bind: &str,
    require_auth: bool,
    password: Option<String>,
    jwt_secret: Option<String>,
) -> Result<()> {
    let external = !is_loopback(bind);
    if external && !require_auth {
        bail!("refusing unauthenticated external management API; use --auth with 0.0.0.0")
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
            let password = password.as_deref().unwrap_or("local-only-vbox");
            hex::encode(Sha256::digest(format!("vbox-jwt:{password}").as_bytes()))
        });
    let auth = Auth {
        enabled: require_auth,
        password,
        secret: secret.into_bytes(),
    };
    let listener =
        TcpListener::bind(bind).with_context(|| format!("binding management API at {bind}"))?;
    println!("vbox management: http://{bind}/");
    if auth.enabled {
        println!("vbox management auth: password + HS256 JWT (30 days)");
    } else {
        println!("vbox management auth: disabled (local-only default)");
    }
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let store = store.clone();
                let auth = auth.clone();
                std::thread::spawn(move || {
                    if let Err(error) = handle_connection(stream, &store, &auth) {
                        eprintln!("vbox management: {error:#}");
                    }
                });
            }
            Err(error) => eprintln!("vbox management accept: {error}"),
        }
    }
    Ok(())
}

fn handle_connection(mut stream: TcpStream, store: &Store, auth: &Auth) -> Result<()> {
    stream.set_read_timeout(Some(std::time::Duration::from_secs(10)))?;
    let request = read_request(&mut stream)?;
    let public = matches!(
        request.path.as_str(),
        "/" | "/api/v1/health" | "/api/v1/auth/login" | "/openapi.json"
    );
    if auth.enabled && !public && !authorized(&request.headers, auth) {
        return respond_json(&mut stream, 401, json!({ "error": "unauthorized" }));
    }
    if request.path == "/" && request.method == "GET" {
        return respond(
            &mut stream,
            200,
            "text/html; charset=utf-8",
            include_str!("../web/index.html"),
        );
    }
    if request.path == "/api/v1/auth/login" && request.method == "POST" {
        return login(&mut stream, &request.body, auth);
    }
    if request.path == "/openapi.json" || request.path == "/api/v1/agent/tools" {
        return respond_json(&mut stream, 200, api_schema());
    }
    if request.path == "/api/v1/health" {
        return respond_json(&mut stream, 200, json!({ "ok": true, "service": "vbox" }));
    }
    api_request(&mut stream, store, &request)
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
            let body = if record.log_path.exists() {
                std::fs::read_to_string(record.log_path)?
            } else {
                String::new()
            };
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

fn login(stream: &mut TcpStream, body: &[u8], auth: &Auth) -> Result<()> {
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
    if !constant_time_eq(
        supplied.as_deref().unwrap_or("").as_bytes(),
        auth.password.as_deref().unwrap_or("").as_bytes(),
    ) {
        return respond_json(stream, 401, json!({ "error": "invalid password" }));
    }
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
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3
        || !constant_time_eq(
            sign(&format!("{}.{}", parts[0], parts[1]), &auth.secret).as_bytes(),
            parts[2].as_bytes(),
        )
    {
        return false;
    }
    URL_SAFE_NO_PAD
        .decode(parts[1])
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|payload| payload.get("exp").and_then(Value::as_u64))
        .map(|exp| exp >= unix_now())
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
        if bytes.len() > 64 * 1024 {
            bail!("request headers too large")
        }
    }
    let header_text =
        String::from_utf8(bytes[..header_end].to_vec()).context("request headers are not UTF-8")?;
    let mut lines = header_text.lines();
    let request_line = lines.next().context("missing request line")?;
    let mut request_parts = request_line.split_whitespace();
    let method = request_parts.next().unwrap_or_default().to_owned();
    let raw_path = request_parts.next().unwrap_or_default();
    let path = raw_path.split('?').next().unwrap_or(raw_path).to_owned();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((key, value)) = line.split_once(':') {
            headers.insert(key.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    let content_length = headers
        .get("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    let body_start = header_end + 4;
    while bytes.len() < body_start + content_length {
        let mut chunk = [0_u8; 4096];
        let count = stream.read(&mut chunk)?;
        if count == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..count]);
    }
    let body = bytes
        .get(body_start..body_start + content_length)
        .unwrap_or_default()
        .to_vec();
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
        404 => "Not Found",
        _ => "Error",
    };
    write!(stream, "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())?;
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
    bind.starts_with("127.0.0.1:") || bind.starts_with("localhost:") || bind.starts_with("[::1]:")
}
