use crate::registry::ImageReference;
use crate::runtime::Runtime;
use crate::store::Store;
use anyhow::{bail, Context, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use flate2::read::GzDecoder;
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::{Cursor, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};
use tar::Archive;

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
    docker_api_bind: Option<&str>,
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
    if let Some(docker_api_bind) = docker_api_bind {
        if docker_api_bind == bind {
            bail!("management API and Docker API cannot use the same bind address");
        }
        if !is_loopback(docker_api_bind) && !require_auth {
            bail!("refusing unauthenticated external Docker API; use --auth");
        }
        let docker_listener = TcpListener::bind(docker_api_bind)
            .with_context(|| format!("binding Docker API at {docker_api_bind}"))?;
        let docker_store = store.clone();
        let docker_auth = auth.clone();
        std::thread::spawn(move || {
            for stream in docker_listener.incoming() {
                match stream {
                    Ok(stream) => {
                        let store = docker_store.clone();
                        let auth = docker_auth.clone();
                        std::thread::spawn(move || {
                            if let Err(error) = handle_connection(stream, &store, &auth, true) {
                                eprintln!("vbox Docker API: {error:#}");
                            }
                        });
                    }
                    Err(error) => eprintln!("vbox Docker API accept: {error}"),
                }
            }
        });
        println!("vbox Docker API: http://{docker_api_bind}/");
    }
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
                    if let Err(error) = handle_connection(stream, &store, &auth, false) {
                        eprintln!("vbox management: {error:#}");
                    }
                });
            }
            Err(error) => eprintln!("vbox management accept: {error}"),
        }
    }
    Ok(())
}

fn handle_connection(
    mut stream: TcpStream,
    store: &Store,
    auth: &Auth,
    docker_api: bool,
) -> Result<()> {
    stream.set_read_timeout(Some(std::time::Duration::from_secs(10)))?;
    let request = read_request(&mut stream)?;
    if docker_api {
        return docker_api_request(&mut stream, store, &request, auth);
    }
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

fn docker_api_request(
    stream: &mut TcpStream,
    store: &Store,
    request: &Request,
    auth: &Auth,
) -> Result<()> {
    if auth.enabled && !authorized(&request.headers, auth) {
        return respond_json(stream, 401, json!({ "message": "unauthorized" }));
    }
    let path = docker_api_path(&request.path);
    match (request.method.as_str(), path.as_str()) {
        ("GET", "/_ping") | ("HEAD", "/_ping") => {
            respond(stream, 200, "text/plain; charset=utf-8", "OK")
        }
        ("GET", "/version") => respond_json(
            stream,
            200,
            json!({
                "ApiVersion": "1.45",
                "MinAPIVersion": "1.24",
                "Version": env!("CARGO_PKG_VERSION"),
                "GitCommit": "vbox",
                "GoVersion": "n/a",
                "Os": std::env::consts::OS,
                "Arch": std::env::consts::ARCH,
                "KernelVersion": "vbox-managed-runtime",
                "BuildTime": "unknown"
            }),
        ),
        ("GET", "/info") => docker_info(stream, store),
        ("GET", "/images/json") => docker_images(stream, store),
        ("POST", "/images/create") => docker_pull(stream, request),
        ("POST", "/images/load") => docker_load(stream, store, request),
        ("POST", "/build") => docker_build(stream, store, request),
        ("GET", "/containers/json") => docker_containers(stream, store, request),
        ("POST", "/containers/create") => docker_create(stream, store, request),
        ("GET", "/volumes") => docker_volumes(stream, store),
        ("POST", "/volumes/create") => docker_volume_create(stream, store, request),
        ("GET", "/networks") => docker_networks(stream, store),
        ("POST", "/networks/create") => docker_network_create(stream, store, request),
        ("GET", "/events") => respond_json(stream, 200, json!([])),
        _ if path.starts_with("/images/") => docker_image_action(stream, store, request, &path),
        _ if path.starts_with("/containers/") => {
            docker_container_action(stream, store, request, &path)
        }
        _ if path.starts_with("/exec/") => docker_exec_action(stream, store, request, &path),
        _ if path.starts_with("/volumes/") => docker_volume_action(stream, store, request, &path),
        _ if path.starts_with("/networks/") => docker_network_action(stream, store, request, &path),
        _ => respond_json(
            stream,
            404,
            json!({ "message": format!("Docker API route not implemented: {} {}", request.method, path) }),
        ),
    }
}

fn docker_api_path(path: &str) -> String {
    let mut parts = path.split('/');
    if parts.next() != Some("") {
        return path.to_owned();
    }
    if let Some(version) = parts.next() {
        if version.starts_with('v') && version.contains('.') {
            return format!("/{}", parts.collect::<Vec<_>>().join("/"));
        }
    }
    path.to_owned()
}

fn docker_info(stream: &mut TcpStream, store: &Store) -> Result<()> {
    let images = store.list_images()?;
    let containers = store.list_containers()?;
    respond_json(
        stream,
        200,
        json!({
            "ID": "vbox",
            "Containers": containers.len(),
            "ContainersRunning": containers.iter().filter(|item| item.status == "running").count(),
            "ContainersPaused": 0,
            "ContainersStopped": containers.iter().filter(|item| item.status != "running").count(),
            "Images": images.len(),
            "Driver": "vbox",
            "DockerRootDir": store.root(),
            "OperatingSystem": format!("vbox on {}", std::env::consts::OS),
            "OSType": std::env::consts::OS,
            "Architecture": std::env::consts::ARCH,
            "Name": "vbox",
            "ServerVersion": env!("CARGO_PKG_VERSION"),
            "SecurityOptions": [],
            "Warnings": []
        }),
    )
}

fn docker_images(stream: &mut TcpStream, store: &Store) -> Result<()> {
    let images = store
        .list_images()?
        .into_iter()
        .map(|image| docker_image_summary(&image))
        .collect::<Vec<_>>();
    respond_json(stream, 200, json!(images))
}

fn docker_image_action(
    stream: &mut TcpStream,
    store: &Store,
    request: &Request,
    path: &str,
) -> Result<()> {
    let target = path.trim_start_matches("/images/");
    if target.is_empty() {
        return respond_json(stream, 400, json!({ "message": "image name is required" }));
    }
    if target == "prune" && request.method == "POST" {
        return respond_json(
            stream,
            200,
            json!({ "ImagesDeleted": [], "SpaceReclaimed": 0 }),
        );
    }
    let target = percent_decode(target);
    match request.method.as_str() {
        "GET" if target.ends_with("/json") => {
            let reference = target.trim_end_matches("/json");
            let image = find_image(store, reference)?;
            match image {
                Some(image) => respond_json(stream, 200, docker_image_inspect(&image)),
                None => respond_json(stream, 404, json!({ "message": "No such image" })),
            }
        }
        "DELETE" => {
            let Some(image) = find_image(store, &target)? else {
                return respond_json(stream, 404, json!({ "message": "No such image" }));
            };
            store.remove_image(&image.reference)?;
            respond_json(
                stream,
                200,
                json!({ "Untagged": image.reference, "Deleted": image.digest }),
            )
        }
        _ => respond_json(
            stream,
            404,
            json!({ "message": "unsupported image action" }),
        ),
    }
}

fn docker_pull(stream: &mut TcpStream, request: &Request) -> Result<()> {
    let Some(from_image) = request.query.get("fromImage") else {
        return respond_json(stream, 400, json!({ "message": "fromImage is required" }));
    };
    let image = request
        .query
        .get("tag")
        .filter(|tag| !tag.is_empty())
        .map(|tag| format!("{from_image}:{tag}"))
        .unwrap_or_else(|| from_image.clone());
    let args = ["pull", image.as_str()];
    let output = run_vbox_command(&args);
    if output["ok"] == true {
        respond(
            stream,
            200,
            "application/json",
            "{\"status\":\"Pull complete\"}\n",
        )
    } else {
        respond_json(stream, 500, json!({ "message": output["stderr"] }))
    }
}

fn docker_load(stream: &mut TcpStream, store: &Store, request: &Request) -> Result<()> {
    if request.body.is_empty() {
        return respond_json(stream, 400, json!({ "message": "image archive is empty" }));
    }
    let archive =
        std::env::temp_dir().join(format!("vbox-docker-load-{}.tar", uuid::Uuid::new_v4()));
    fs::write(&archive, &request.body)?;
    let result = store.load_docker_archive(&archive, None);
    let _ = fs::remove_file(&archive);
    match result {
        Ok(image) => respond(
            stream,
            200,
            "application/json",
            &format!("{{\"stream\":\"Loaded {}\\n\"}}\n", image.reference),
        ),
        Err(error) => respond_json(
            stream,
            500,
            json!({ "message": format!("image load failed: {error:#}") }),
        ),
    }
}

fn docker_build(stream: &mut TcpStream, store: &Store, request: &Request) -> Result<()> {
    let tag = request
        .query
        .get("t")
        .or_else(|| request.query.get("tag"))
        .filter(|value| !value.is_empty())
        .context("build tag is required (use ?t=repository:tag)")?;
    if request.body.is_empty() {
        return respond_json(stream, 400, json!({ "message": "build context is empty" }));
    }
    let context = std::env::temp_dir().join(format!("vbox-docker-build-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&context)?;
    let result = (|| -> Result<crate::store::ImageRecord> {
        if request.body.starts_with(&[0x1f, 0x8b]) {
            extract_build_context(GzDecoder::new(Cursor::new(&request.body)), &context)?;
        } else {
            extract_build_context(Cursor::new(&request.body), &context)?;
        }
        let dockerfile = request
            .query
            .get("dockerfile")
            .map(|value| percent_decode(value))
            .unwrap_or_else(|| "Dockerfile".into());
        let dockerfile = safe_context_path(&context, &dockerfile)?;
        let build_args = request
            .query
            .get("buildargs")
            .and_then(|value| serde_json::from_str::<Value>(value).ok())
            .and_then(|value| value.as_object().cloned())
            .map(|values| {
                values
                    .into_iter()
                    .filter_map(|(key, value)| value.as_str().map(|value| format!("{key}={value}")))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let platform = request.query.get("platform").map(String::as_str);
        crate::builder::build_with_platform(
            store,
            &context,
            &dockerfile,
            tag,
            &build_args,
            platform,
        )
    })();
    let _ = fs::remove_dir_all(&context);
    match result {
        Ok(image) => respond(
            stream,
            200,
            "application/json",
            &format!(
                "{{\"stream\":\"Successfully built {}\\n\"}}\n",
                image.reference
            ),
        ),
        Err(error) => respond_json(
            stream,
            500,
            json!({ "message": format!("build failed: {error:#}") }),
        ),
    }
}

fn extract_build_context<R: Read>(reader: R, destination: &Path) -> Result<()> {
    let mut archive = Archive::new(reader);
    for item in archive.entries()? {
        let mut entry = item?;
        let path = entry.path()?.into_owned();
        let relative = path.strip_prefix("./").unwrap_or(&path);
        if relative == Path::new(".") || relative.as_os_str().is_empty() {
            continue;
        }
        let relative = safe_context_relative(relative)?;
        entry.unpack(destination.join(relative))?;
    }
    Ok(())
}

fn safe_context_path(root: &Path, value: &str) -> Result<PathBuf> {
    let relative = safe_context_relative(Path::new(value))?;
    let path = root.join(relative);
    if !path.exists() {
        bail!("Dockerfile not found in build context: {value}");
    }
    Ok(path)
}

fn safe_context_relative(path: &Path) -> Result<PathBuf> {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::Normal(value) => result.push(value),
            std::path::Component::CurDir => {}
            _ => bail!("build context path escapes the context: {}", path.display()),
        }
    }
    if result.as_os_str().is_empty() {
        bail!("build context path is empty");
    }
    Ok(result)
}

fn docker_containers(stream: &mut TcpStream, store: &Store, request: &Request) -> Result<()> {
    let all = request
        .query
        .get("all")
        .map(|value| value == "1" || value.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let containers = store
        .list_containers()?
        .into_iter()
        .filter(|container| all || container.status == "running")
        .map(|container| docker_container_summary(&container))
        .collect::<Vec<_>>();
    respond_json(stream, 200, json!(containers))
}

fn docker_volumes(stream: &mut TcpStream, store: &Store) -> Result<()> {
    let root = store.root().join("volumes");
    let mut volumes = Vec::new();
    if root.exists() {
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            if entry.path().is_dir() {
                let name = entry.file_name().to_string_lossy().into_owned();
                volumes.push(docker_volume_value(store, &name));
            }
        }
    }
    respond_json(stream, 200, json!({ "Volumes": volumes, "Warnings": [] }))
}

fn docker_volume_create(stream: &mut TcpStream, store: &Store, request: &Request) -> Result<()> {
    let body: Value = serde_json::from_slice(&request.body).unwrap_or_else(|_| json!({}));
    let name = body
        .get("Name")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("vbox-{}", uuid::Uuid::new_v4().simple()));
    let root = store.root().join("volumes").join(safe_component(&name));
    fs::create_dir_all(&root)?;
    respond_json(stream, 201, docker_volume_value(store, &name))
}

fn docker_volume_action(
    stream: &mut TcpStream,
    store: &Store,
    request: &Request,
    path: &str,
) -> Result<()> {
    let name = percent_decode(path.trim_start_matches("/volumes/"));
    let root = store.root().join("volumes").join(safe_component(&name));
    match request.method.as_str() {
        "GET" if root.is_dir() => respond_json(stream, 200, docker_volume_value(store, &name)),
        "DELETE" if root.is_dir() => {
            fs::remove_dir(&root).map_err(|error| {
                anyhow::anyhow!("volume is not empty or cannot be removed: {error}")
            })?;
            respond(stream, 204, "text/plain", "")
        }
        _ => respond_json(stream, 404, json!({ "message": "No such volume" })),
    }
}

fn docker_volume_value(store: &Store, name: &str) -> Value {
    json!({
        "Name": name,
        "Driver": "local",
        "Mountpoint": store.root().join("volumes").join(safe_component(name)),
        "Scope": "local",
        "Options": null,
        "Labels": null
    })
}

fn docker_networks(stream: &mut TcpStream, store: &Store) -> Result<()> {
    let root = store.root().join("networks");
    let mut networks = Vec::new();
    if root.exists() {
        for entry in fs::read_dir(root)? {
            let path = entry?.path();
            if path.extension().and_then(|value| value.to_str()) == Some("json") {
                networks.push(serde_json::from_slice::<Value>(&fs::read(path)?)?);
            }
        }
    }
    respond_json(stream, 200, json!(networks))
}

fn docker_network_create(stream: &mut TcpStream, store: &Store, request: &Request) -> Result<()> {
    let body: Value = serde_json::from_slice(&request.body).unwrap_or_else(|_| json!({}));
    let name = body
        .get("Name")
        .and_then(Value::as_str)
        .context("Name is required")?;
    let id = format!("sha256:{}", hex::encode(Sha256::digest(name.as_bytes())));
    let value = docker_network_value(&id, name);
    let root = store.root().join("networks");
    fs::create_dir_all(&root)?;
    fs::write(
        root.join(format!("{}.json", safe_component(name))),
        serde_json::to_vec_pretty(&value)?,
    )?;
    respond_json(
        stream,
        201,
        json!({ "Id": id, "Warning": "vbox provides API-compatible local network metadata; container network isolation is runtime-dependent" }),
    )
}

fn docker_network_action(
    stream: &mut TcpStream,
    store: &Store,
    request: &Request,
    path: &str,
) -> Result<()> {
    let path_without_prefix = path.trim_start_matches("/networks/");
    let (name, action) = path_without_prefix
        .rsplit_once('/')
        .map(|(name, action)| (name, action))
        .unwrap_or((path_without_prefix, ""));
    let name = percent_decode(name);
    let root = store.root().join("networks");
    let file = root.join(format!("{}.json", safe_component(&name)));
    match request.method.as_str() {
        "GET" if action.is_empty() && file.exists() => {
            respond_json(stream, 200, serde_json::from_slice(&fs::read(file)?)?)
        }
        "DELETE" if action.is_empty() && file.exists() => {
            fs::remove_file(file)?;
            respond(stream, 204, "text/plain", "")
        }
        "POST" if matches!(action, "connect" | "disconnect") => {
            respond_json(stream, 200, json!({}))
        }
        _ => respond_json(stream, 404, json!({ "message": "No such network" })),
    }
}

fn docker_network_value(id: &str, name: &str) -> Value {
    json!({
        "Name": name,
        "Id": id,
        "Created": "1970-01-01T00:00:00Z",
        "Scope": "local",
        "Driver": "bridge",
        "EnableIPv6": false,
        "IPAM": { "Driver": "default", "Options": null, "Config": [] },
        "Internal": false,
        "Attachable": true,
        "Ingress": false,
        "ConfigOnly": false,
        "Containers": {},
        "Options": {},
        "Labels": {}
    })
}

fn docker_create(stream: &mut TcpStream, store: &Store, request: &Request) -> Result<()> {
    let body: Value =
        serde_json::from_slice(&request.body).context("invalid Docker container configuration")?;
    let image = body
        .get("Image")
        .and_then(Value::as_str)
        .context("Image is required")?;
    let mut args = vec!["create".to_owned(), "--detach".to_owned()];
    if let Some(name) = request.query.get("name") {
        args.extend(["--name".into(), name.clone()]);
    }
    for value in json_strings(&body, "Env") {
        args.extend(["--env".into(), value]);
    }
    if let Some(workdir) = body.get("WorkingDir").and_then(Value::as_str) {
        if !workdir.is_empty() {
            args.extend(["--workdir".into(), workdir.to_owned()]);
        }
    }
    if let Some(user) = body.get("User").and_then(Value::as_str) {
        if !user.is_empty() {
            args.extend(["--user".into(), user.to_owned()]);
        }
    }
    if let Some(entrypoint) = body.get("Entrypoint").and_then(Value::as_array) {
        if let Some(value) = entrypoint.first().and_then(Value::as_str) {
            args.extend(["--entrypoint".into(), value.to_owned()]);
        }
    }
    let host_config = body.get("HostConfig").unwrap_or(&Value::Null);
    for bind in json_strings(host_config, "Binds") {
        args.extend(["--volume".into(), normalize_docker_bind(store, &bind)?]);
    }
    if let Some(port_bindings) = host_config.get("PortBindings").and_then(Value::as_object) {
        for (container, bindings) in port_bindings {
            let container_port = container.split('/').next().unwrap_or(container);
            if let Some(binding) = bindings.as_array().and_then(|values| values.first()) {
                let host_port = binding
                    .get("HostPort")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .unwrap_or(container_port);
                args.extend(["--publish".into(), format!("{host_port}:{container_port}")]);
            }
        }
    }
    args.push(image.to_owned());
    args.extend(json_strings(&body, "Cmd"));
    let output = run_vbox_command_owned(&args);
    if output["ok"] != true {
        return respond_json(stream, 400, json!({ "message": output["stderr"] }));
    }
    let id = output["stdout"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_owned();
    respond_json(stream, 201, json!({ "Id": id, "Warnings": [] }))
}

fn docker_container_action(
    stream: &mut TcpStream,
    store: &Store,
    request: &Request,
    path: &str,
) -> Result<()> {
    let mut parts = path.trim_start_matches("/containers/").split('/');
    let target = percent_decode(parts.next().unwrap_or_default());
    let action = parts.next().unwrap_or_default();
    let Some(container) = store.find_container(&target)? else {
        return respond_json(stream, 404, json!({ "message": "No such container" }));
    };
    match (request.method.as_str(), action) {
        ("GET", "json") => respond_json(stream, 200, docker_container_inspect(&container)),
        ("POST", "exec") => docker_exec_create(stream, store, request, &target),
        ("GET", "logs") => {
            let body = if container.log_path.exists() {
                fs::read_to_string(container.log_path)?
            } else {
                String::new()
            };
            respond(stream, 200, "text/plain; charset=utf-8", &body)
        }
        ("POST", "start") => docker_container_command(stream, "start", &target, 204),
        ("POST", "stop") | ("POST", "kill") => {
            docker_container_command(stream, "stop", &target, 204)
        }
        ("POST", "restart") => {
            let stopped = run_vbox_command(&["stop", &target]);
            if stopped["ok"] != true && container.status == "running" {
                return respond_json(stream, 500, json!({ "message": stopped["stderr"] }));
            }
            docker_container_command(stream, "start", &target, 204)
        }
        ("POST", "wait") => respond_json(
            stream,
            200,
            json!({ "StatusCode": container.exit_code.unwrap_or(0) }),
        ),
        ("POST", "attach") => {
            let body = if container.log_path.exists() {
                fs::read_to_string(container.log_path)?
            } else {
                String::new()
            };
            respond(stream, 200, "application/vnd.docker.raw-stream", &body)
        }
        ("DELETE", "") => {
            let output = run_vbox_command(&["rm", &target, "--force"]);
            if output["ok"] == true {
                respond(stream, 204, "text/plain", "")
            } else {
                respond_json(stream, 409, json!({ "message": output["stderr"] }))
            }
        }
        _ => respond_json(
            stream,
            404,
            json!({ "message": "unsupported container action" }),
        ),
    }
}

fn docker_exec_create(
    stream: &mut TcpStream,
    store: &Store,
    request: &Request,
    container: &str,
) -> Result<()> {
    let body: Value =
        serde_json::from_slice(&request.body).context("invalid exec configuration")?;
    let command = json_strings(&body, "Cmd");
    if command.is_empty() {
        return respond_json(stream, 400, json!({ "message": "Cmd is required" }));
    }
    let Some(record) = store.find_container(container)? else {
        return respond_json(stream, 404, json!({ "message": "No such container" }));
    };
    let id = uuid::Uuid::new_v4().simple().to_string();
    let root = store.root().join("exec");
    fs::create_dir_all(&root)?;
    fs::write(
        root.join(format!("{id}.json")),
        serde_json::to_vec(&json!({ "container": record.name, "command": command }))?,
    )?;
    respond_json(stream, 201, json!({ "Id": id }))
}

fn docker_exec_action(
    stream: &mut TcpStream,
    store: &Store,
    request: &Request,
    path: &str,
) -> Result<()> {
    let mut parts = path.trim_start_matches("/exec/").split('/');
    let id = percent_decode(parts.next().unwrap_or_default());
    let action = parts.next().unwrap_or_default();
    let file = store
        .root()
        .join("exec")
        .join(format!("{}.json", safe_component(&id)));
    if !file.exists() {
        return respond_json(stream, 404, json!({ "message": "No such exec instance" }));
    }
    let body: Value = serde_json::from_slice(&fs::read(&file)?)?;
    match (request.method.as_str(), action) {
        ("GET", "json") => respond_json(
            stream,
            200,
            json!({ "ID": id, "Running": false, "ExitCode": 0, "Pid": 0 }),
        ),
        ("POST", "start") => {
            let container = body
                .get("container")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let command = json_strings(&body, "command");
            let mut args = vec!["exec".to_owned(), container.to_owned()];
            args.extend(command);
            let output = run_vbox_command_owned(&args);
            let text = format!(
                "{}{}",
                output["stdout"].as_str().unwrap_or_default(),
                output["stderr"].as_str().unwrap_or_default()
            );
            respond(
                stream,
                if output["ok"] == true { 200 } else { 409 },
                "application/vnd.docker.raw-stream",
                &text,
            )
        }
        _ => respond_json(stream, 404, json!({ "message": "unsupported exec action" })),
    }
}

fn docker_container_command(
    stream: &mut TcpStream,
    action: &str,
    target: &str,
    success_status: u16,
) -> Result<()> {
    let output = run_vbox_command(&[action, target]);
    if output["ok"] == true {
        respond(stream, success_status, "text/plain", "")
    } else {
        respond_json(stream, 409, json!({ "message": output["stderr"] }))
    }
}

fn docker_image_summary(image: &crate::store::ImageRecord) -> Value {
    json!({
        "Id": image.digest,
        "ParentId": "",
        "RepoTags": [image.reference],
        "RepoDigests": [format!("{}@{}", image.reference, image.digest)],
        "Created": 0,
        "Size": image.size,
        "VirtualSize": image.size,
        "SharedSize": -1,
        "Labels": null,
        "Containers": -1,
        "Architecture": image.architecture,
        "Os": image.os
    })
}

fn docker_image_inspect(image: &crate::store::ImageRecord) -> Value {
    json!({
        "Id": image.digest,
        "RepoTags": [image.reference],
        "RepoDigests": [format!("{}@{}", image.reference, image.digest)],
        "Created": "1970-01-01T00:00:00Z",
        "ContainerConfig": { "Entrypoint": image.entrypoint, "Cmd": image.cmd, "Env": image.env, "WorkingDir": image.workdir, "User": image.user },
        "Config": { "Entrypoint": image.entrypoint, "Cmd": image.cmd, "Env": image.env, "WorkingDir": image.workdir, "User": image.user },
        "Architecture": image.architecture,
        "Os": image.os,
        "Size": image.size,
        "VirtualSize": image.size,
        "RootFS": { "Type": "layers", "Layers": image.layers.iter().map(|layer| json!(layer.digest)).collect::<Vec<_>>() }
    })
}

fn docker_container_summary(container: &crate::store::ContainerRecord) -> Value {
    json!({
        "Id": container.id,
        "Names": [format!("/{}", container.name)],
        "Image": container.image,
        "ImageID": container.image_digest,
        "Command": container.command.join(" "),
        "Created": container.created_at,
        "State": container.status,
        "Status": container.status,
        "Ports": container.ports.iter().map(|port| json!({ "PrivatePort": port.container, "PublicPort": port.host, "Type": "tcp" })).collect::<Vec<_>>(),
        "Mounts": container.volumes.iter().map(|volume| json!({ "Type": "bind", "Source": volume.host, "Destination": volume.container, "Mode": if volume.read_only { "ro" } else { "rw" }, "RW": !volume.read_only })).collect::<Vec<_>>(),
        "Labels": {},
        "Networks": {}
    })
}

fn docker_container_inspect(container: &crate::store::ContainerRecord) -> Value {
    json!({
        "Id": container.id,
        "Name": format!("/{}", container.name),
        "Path": container.command.first().cloned().unwrap_or_default(),
        "Args": container.command.iter().skip(1).cloned().collect::<Vec<_>>(),
        "State": { "Status": container.status, "Running": container.status == "running", "Paused": false, "ExitCode": container.exit_code.unwrap_or(0), "Pid": container.pid.unwrap_or(0) },
        "Image": container.image_digest,
        "Config": { "Image": container.image, "Cmd": container.command, "Env": container.env, "WorkingDir": container.workdir, "User": container.user },
        "HostConfig": { "Binds": container.volumes.iter().map(|volume| format!("{}:{}{}", volume.host, volume.container, if volume.read_only { ":ro" } else { "" })).collect::<Vec<_>>() },
        "Mounts": container.volumes.iter().map(|volume| json!({ "Type": "bind", "Source": volume.host, "Destination": volume.container, "RW": !volume.read_only })).collect::<Vec<_>>(),
        "NetworkSettings": { "Ports": container.ports.iter().map(|port| (format!("{}/tcp", port.container), json!([{ "HostIp": "127.0.0.1", "HostPort": port.host.to_string() }]))).collect::<serde_json::Map<_,_>>() }
    })
}

fn find_image(store: &Store, target: &str) -> Result<Option<crate::store::ImageRecord>> {
    let reference = ImageReference::parse(target)?;
    store.find_image(&reference.display)
}

fn json_strings(value: &Value, key: &str) -> Vec<String> {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn normalize_docker_bind(store: &Store, bind: &str) -> Result<String> {
    let parts = bind.split(':').collect::<Vec<_>>();
    if parts.len() < 2 {
        bail!("invalid Docker bind mount: {bind}");
    }
    if parts[0].contains('/') || parts[0].contains('\\') || parts[0].contains('.') {
        return Ok(bind.to_owned());
    }
    let volume = safe_component(parts[0]);
    let root = store.root().join("volumes").join(&volume);
    fs::create_dir_all(&root)?;
    let mut normalized = format!("{}:{}", root.display(), parts[1]);
    if parts.get(2) == Some(&"ro") {
        normalized.push_str(":ro");
    }
    Ok(normalized)
}

fn run_vbox_command_owned(args: &[String]) -> Value {
    let executable = match std::env::current_exe() {
        Ok(path) => path,
        Err(error) => return json!({ "ok": false, "error": error.to_string() }),
    };
    let mut command = Command::new(executable);
    command.args(args);
    crate::runtime::configure_hidden_process(&mut command);
    match command.output() {
        Ok(output) => json!({
            "ok": output.status.success(),
            "status": output.status.code(),
            "stdout": String::from_utf8_lossy(&output.stdout),
            "stderr": String::from_utf8_lossy(&output.stderr),
        }),
        Err(error) => json!({ "ok": false, "error": error.to_string() }),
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
    if let Some(env) = body.get("env").and_then(Value::as_array) {
        for value in env.iter().filter_map(Value::as_str) {
            args.extend(["--env".into(), value.into()]);
        }
    }
    if let Some(ports) = body.get("publish").and_then(Value::as_array) {
        for port in ports.iter().filter_map(Value::as_str) {
            args.extend(["--publish".into(), port.into()]);
        }
    }
    if let Some(volumes) = body.get("volume").and_then(Value::as_array) {
        for volume in volumes.iter().filter_map(Value::as_str) {
            args.extend(["--volume".into(), volume.into()]);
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
    let mut command = Command::new(executable);
    command.args(args);
    crate::runtime::configure_hidden_process(&mut command);
    match command.output() {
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
    query: HashMap<String, String>,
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
    let (path, query) = match raw_path.split_once('?') {
        Some((path, query)) => (path.to_owned(), parse_query(query)),
        None => (raw_path.to_owned(), HashMap::new()),
    };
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
    let mut body = bytes.split_off(body_start);
    if headers
        .get("transfer-encoding")
        .map(|value| value.eq_ignore_ascii_case("chunked"))
        .unwrap_or(false)
    {
        body = decode_chunked_body(stream, &mut body)?;
    } else {
        while body.len() < content_length {
            let mut chunk = [0_u8; 4096];
            let count = stream.read(&mut chunk)?;
            if count == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..count]);
        }
        body.truncate(content_length);
    }
    Ok(Request {
        method,
        path,
        query,
        headers,
        body,
    })
}

fn decode_chunked_body(stream: &mut TcpStream, buffer: &mut Vec<u8>) -> Result<Vec<u8>> {
    let mut decoded = Vec::new();
    loop {
        let line_end = loop {
            if let Some(position) = buffer.windows(2).position(|value| value == b"\r\n") {
                break position;
            }
            let mut chunk = [0_u8; 4096];
            let count = stream.read(&mut chunk)?;
            if count == 0 {
                bail!("client closed chunked request before the body was complete");
            }
            buffer.extend_from_slice(&chunk[..count]);
        };
        let size_text = String::from_utf8(buffer[..line_end].to_vec())?;
        let size_text = size_text.split(';').next().unwrap_or_default().trim();
        let size = usize::from_str_radix(size_text, 16).context("invalid HTTP chunk size")?;
        buffer.drain(..line_end + 2);
        if size == 0 {
            return Ok(decoded);
        }
        while buffer.len() < size + 2 {
            let mut chunk = [0_u8; 4096];
            let count = stream.read(&mut chunk)?;
            if count == 0 {
                bail!("client closed chunked request before the chunk was complete");
            }
            buffer.extend_from_slice(&chunk[..count]);
        }
        decoded.extend_from_slice(&buffer[..size]);
        buffer.drain(..size + 2);
    }
}

fn respond_json(stream: &mut TcpStream, status: u16, body: Value) -> Result<()> {
    let text = serde_json::to_string_pretty(&body)?;
    respond(stream, status, "application/json; charset=utf-8", &text)
}

fn respond(stream: &mut TcpStream, status: u16, content_type: &str, body: &str) -> Result<()> {
    let reason = match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        409 => "Conflict",
        500 => "Internal Server Error",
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

fn parse_query(query: &str) -> HashMap<String, String> {
    query
        .split('&')
        .filter(|part| !part.is_empty())
        .filter_map(|part| {
            let (key, value) = part.split_once('=').unwrap_or((part, ""));
            Some((percent_decode(key), percent_decode(value)))
        })
        .collect()
}

fn percent_decode(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let high = hex_value(bytes[index + 1]);
            let low = hex_value(bytes[index + 2]);
            if let (Some(high), Some(low)) = (high, low) {
                output.push((high << 4 | low) as char);
                index += 3;
                continue;
            }
        }
        output.push(if bytes[index] == b'+' {
            ' '
        } else {
            bytes[index] as char
        });
        index += 1;
    }
    output
}

fn hex_value(value: u8) -> Option<u8> {
    match value {
        b'0'..=b'9' => Some(value - b'0'),
        b'a'..=b'f' => Some(value - b'a' + 10),
        b'A'..=b'F' => Some(value - b'A' + 10),
        _ => None,
    }
}

fn safe_component(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.') {
                character
            } else {
                '_'
            }
        })
        .collect()
}
