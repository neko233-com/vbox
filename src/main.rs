mod builder;
mod control;
mod dockerfile;
mod registry;
mod runtime;
mod store;

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};
use registry::{ImageReference, RegistryClient};
use runtime::{ContainerSpec, Runtime};
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command as ProcessCommand, Stdio};
use std::time::Duration;
use store::{ContainerRecord, ImageRecord, PortMapping, Store, VolumeMapping};

#[derive(Parser, Debug)]
#[command(
    name = "vbox",
    version,
    about = "Cross-platform Docker-compatible OCI runner"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Print client and storage information.
    Info,
    /// Print an agent-friendly diagnostic report.
    Doctor {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Run the local HTTP management UI and agent API.
    Serve {
        /// Bind address. Loopback is the safe default.
        #[arg(long, default_value = "127.0.0.1:8765")]
        bind: String,
        /// Expose the Docker Engine-compatible API.
        #[arg(long)]
        docker_api: bool,
        /// Bind address for the Docker Engine-compatible API.
        #[arg(long, default_value = "127.0.0.1:2375")]
        docker_api_bind: String,
        /// Require password login and issue one-month HS256 JWTs.
        #[arg(long)]
        auth: bool,
        /// Management password; prefer VBOX_ADMIN_PASSWORD in shared shells.
        #[arg(long)]
        password: Option<String>,
        /// JWT signing secret; defaults to a derivation from the password.
        #[arg(long)]
        jwt_secret: Option<String>,
    },
    /// Start, stop, or inspect the background browser management server.
    Server {
        #[command(subcommand)]
        command: ServerCommand,
    },
    /// First-class AI/agent command surface.
    Agent {
        #[command(subcommand)]
        command: AgentCommand,
    },
    /// Pull an image from any Docker Registry v2 / OCI registry.
    Pull { image: String },
    /// Load a Docker `save` archive without Docker.
    Load {
        /// Docker image archive (`.tar` or `.tar.gz`).
        #[arg(short = 'i', long = "input")]
        archive: PathBuf,
        /// Override the image tag stored in the archive.
        #[arg(short = 't', long = "tag")]
        tag: Option<String>,
    },
    /// Build a Dockerfile without Docker.
    Build {
        /// Build context directory.
        #[arg(default_value = ".")]
        context: PathBuf,
        /// Dockerfile path relative to the context.
        #[arg(short = 'f', long = "file", default_value = "Dockerfile")]
        file: PathBuf,
        /// Image tag to create.
        #[arg(short = 't', long = "tag")]
        tag: String,
        /// Set a Dockerfile build argument.
        #[arg(long = "build-arg", value_name = "KEY=VALUE")]
        build_arg: Vec<String>,
    },
    /// List local images.
    Images,
    /// Remove a local image.
    Rmi { image: String },
    /// Create a container without starting it.
    Create(ContainerArgs),
    /// Create and start a container.
    Run(ContainerArgs),
    /// List containers.
    Ps {
        #[arg(short, long)]
        all: bool,
    },
    /// Show image or container metadata.
    Inspect { target: String },
    /// Start an existing container.
    Start { name: String },
    /// Stop a running container.
    Stop { name: String },
    /// Execute a command in a container.
    Exec {
        name: String,
        #[arg(required = true, trailing_var_arg = true)]
        command: Vec<String>,
    },
    /// Print a container log.
    Logs { name: String },
    /// Remove a container.
    Rm {
        name: String,
        #[arg(short, long)]
        force: bool,
    },
    /// Internal TCP port proxy used by the Windows WSL2 backend.
    #[command(name = "__proxy", hide = true)]
    Proxy {
        #[arg(long)]
        listen: String,
        #[arg(long)]
        connect: String,
    },
}

#[derive(Args, Debug, Clone)]
struct ContainerArgs {
    /// Run in background.
    #[arg(short = 'd', long)]
    detach: bool,
    /// Remove the container after it exits.
    #[arg(long = "rm")]
    auto_remove: bool,
    /// Assign a name.
    #[arg(long)]
    name: Option<String>,
    /// Set environment variable (KEY=VALUE).
    #[arg(short = 'e', long = "env", value_name = "KEY=VALUE")]
    env: Vec<String>,
    /// Set the working directory inside the container.
    #[arg(short = 'w', long = "workdir")]
    workdir: Option<String>,
    /// Publish host port to container port (HOST:CONTAINER).
    #[arg(short = 'p', long = "publish", value_name = "HOST:CONTAINER")]
    publish: Vec<String>,
    /// Bind a host directory into the container (HOST:CONTAINER[:ro]).
    #[arg(short = 'v', long = "volume", value_name = "HOST:CONTAINER[:ro]")]
    volume: Vec<String>,
    /// Override image entrypoint.
    #[arg(long)]
    entrypoint: Option<String>,
    /// Set the user used to run the container (USER, UID, or UID:GID).
    #[arg(short = 'u', long = "user")]
    user: Option<String>,
    /// Image reference, e.g. alpine:latest.
    image: String,
    /// Command and arguments after image.
    #[arg(required = false, trailing_var_arg = true)]
    command: Vec<String>,
}

fn main() {
    if let Err(error) = run() {
        eprintln!("vbox: {error:#}");
        std::process::exit(1);
    }
}

#[derive(Subcommand, Debug)]
enum AgentCommand {
    /// Print the machine-readable agent tool schema.
    Schema,
    /// Print the machine-readable diagnostic report.
    Doctor,
}

#[derive(Subcommand, Debug)]
enum ServerCommand {
    /// Start the browser management server in the background.
    Start {
        /// Bind address. Loopback is the safe default.
        #[arg(long, default_value = "127.0.0.1:8765")]
        bind: String,
        /// Expose the Docker Engine-compatible API.
        #[arg(long)]
        docker_api: bool,
        /// Bind address for the Docker Engine-compatible API.
        #[arg(long, default_value = "127.0.0.1:2375")]
        docker_api_bind: String,
        /// Require password login and issue one-month HS256 JWTs.
        #[arg(long)]
        auth: bool,
        /// Management password; stored only in the child environment.
        #[arg(long)]
        password: Option<String>,
        /// JWT signing secret; stored only in the child environment.
        #[arg(long)]
        jwt_secret: Option<String>,
    },
    /// Stop the background browser management server.
    Stop,
    /// Show background server status.
    Status,
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let store = Store::open()?;

    match cli.command {
        Command::Info => info(&store),
        Command::Doctor { json } => doctor(&store, json),
        Command::Serve {
            bind,
            docker_api,
            docker_api_bind,
            auth,
            password,
            jwt_secret,
        } => control::serve(
            store,
            &bind,
            docker_api.then_some(docker_api_bind.as_str()),
            auth,
            password,
            jwt_secret,
        ),
        Command::Server { command } => match command {
            ServerCommand::Start {
                bind,
                docker_api,
                docker_api_bind,
                auth,
                password,
                jwt_secret,
            } => server_start(
                &store,
                &bind,
                docker_api,
                &docker_api_bind,
                auth,
                password,
                jwt_secret,
            ),
            ServerCommand::Stop => server_stop(&store),
            ServerCommand::Status => server_status(&store),
        },
        Command::Agent { command } => match command {
            AgentCommand::Schema => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&control::agent_schema())?
                );
                Ok(())
            }
            AgentCommand::Doctor => doctor(&store, true),
        },
        Command::Pull { image } => pull(&store, &image),
        Command::Load { archive, tag } => load_image(&store, &archive, tag.as_deref()),
        Command::Build {
            context,
            file,
            tag,
            build_arg,
        } => build_image(&store, &context, &file, &tag, &build_arg),
        Command::Images => list_images(&store),
        Command::Rmi { image } => remove_image(&store, &image),
        Command::Create(args) => create_container(&store, args, false).map(|record| {
            println!("{}", record.id);
        }),
        Command::Run(args) => create_container(&store, args, true).map(|_| ()),
        Command::Ps { all } => list_containers(&store, all),
        Command::Inspect { target } => inspect(&store, &target),
        Command::Start { name } => start_container(&store, &name),
        Command::Stop { name } => stop_container(&store, &name),
        Command::Exec { name, command } => exec_container(&store, &name, command),
        Command::Logs { name } => logs(&store, &name),
        Command::Rm { name, force } => remove_container(&store, &name, force),
        Command::Proxy { listen, connect } => runtime::run_proxy(&listen, &connect),
    }
}

fn server_pid_path(store: &Store) -> std::path::PathBuf {
    store.root().join("server.pid")
}

fn server_log_path(store: &Store) -> std::path::PathBuf {
    store.root().join("server.log")
}

fn read_server_pid(store: &Store) -> Result<Option<u32>> {
    let path = server_pid_path(store);
    if !path.exists() {
        return Ok(None);
    }
    let mut content = String::new();
    fs::File::open(&path)?.read_to_string(&mut content)?;
    let pid = content
        .trim()
        .parse::<u32>()
        .with_context(|| format!("invalid server pid file: {}", path.display()))?;
    Ok(Some(pid))
}

fn server_start(
    store: &Store,
    bind: &str,
    docker_api: bool,
    docker_api_bind: &str,
    auth: bool,
    password: Option<String>,
    jwt_secret: Option<String>,
) -> Result<()> {
    if let Some(pid) = read_server_pid(store)? {
        if Runtime::pid_running(pid) {
            bail!("vbox server already running (pid {pid})");
        }
        let _ = fs::remove_file(server_pid_path(store));
    }

    let executable = std::env::current_exe().context("locating vbox executable")?;
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(server_log_path(store))?;
    let log_copy = log.try_clone()?;
    let mut command = ProcessCommand::new(executable);
    command
        .arg("serve")
        .arg("--bind")
        .arg(bind)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_copy))
        .stderr(Stdio::from(log));
    if docker_api {
        command
            .arg("--docker-api")
            .arg("--docker-api-bind")
            .arg(docker_api_bind);
    }
    if auth {
        command.arg("--auth");
    }
    if let Some(password) = password {
        command.env("VBOX_ADMIN_PASSWORD", password);
    }
    if let Some(jwt_secret) = jwt_secret {
        command.env("VBOX_JWT_SECRET", jwt_secret);
    }

    let mut child = command.spawn().context("starting vbox management server")?;
    let pid = child.id();
    fs::write(server_pid_path(store), pid.to_string())?;
    std::thread::sleep(Duration::from_millis(150));
    if let Some(status) = child.try_wait()? {
        let _ = fs::remove_file(server_pid_path(store));
        bail!("vbox server exited immediately with status {status}");
    }
    println!("vbox server started: http://{bind}/ (pid {pid})");
    Ok(())
}

fn server_stop(store: &Store) -> Result<()> {
    let Some(pid) = read_server_pid(store)? else {
        println!("vbox server is not running");
        return Ok(());
    };
    if Runtime::pid_running(pid) {
        stop_server_pid(pid)?;
        println!("vbox server stopped (pid {pid})");
    } else {
        println!("vbox server was not running (stale pid {pid})");
    }
    let _ = fs::remove_file(server_pid_path(store));
    Ok(())
}

fn server_status(store: &Store) -> Result<()> {
    let Some(pid) = read_server_pid(store)? else {
        println!("vbox server: stopped");
        return Ok(());
    };
    if Runtime::pid_running(pid) {
        println!("vbox server: running (pid {pid})");
    } else {
        println!("vbox server: stopped (stale pid {pid})");
    }
    Ok(())
}

fn stop_server_pid(pid: u32) -> Result<()> {
    #[cfg(windows)]
    {
        let output = ProcessCommand::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .output()
            .context("stopping vbox management server")?;
        if !output.status.success() && Runtime::pid_running(pid) {
            bail!(
                "taskkill failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
    }
    #[cfg(unix)]
    {
        let status = ProcessCommand::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status()
            .context("stopping vbox management server")?;
        if !status.success() && Runtime::pid_running(pid) {
            bail!("kill failed for vbox management server pid {pid}");
        }
    }
    Ok(())
}

fn info(store: &Store) -> Result<()> {
    println!("Client: vbox {}", env!("CARGO_PKG_VERSION"));
    println!("OS: {}", std::env::consts::OS);
    println!("Arch: {}", std::env::consts::ARCH);
    println!("Data root: {}", store.root().display());
    println!("Runtime: {}", Runtime::description());
    Ok(())
}

fn doctor(store: &Store, json: bool) -> Result<()> {
    let images = store.list_images()?;
    let containers = store.list_containers()?;
    let report = serde_json::json!({
        "client": {
            "name": "vbox",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "host": {
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
        },
        "data_root": store.root(),
        "runtime": runtime::Runtime::diagnostics(),
        "counts": {
            "images": images.len(),
            "containers": containers.len(),
            "running": containers.iter().filter(|item| item.status == "running").count(),
        },
        "agent": {
            "logs_command": "vbox logs <container>",
            "metadata_command": "vbox inspect <container-or-image>",
            "json_command": "vbox doctor --json",
        },
    });
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("vbox doctor");
        println!("Version: {}", env!("CARGO_PKG_VERSION"));
        println!("Host: {}/{}", std::env::consts::OS, std::env::consts::ARCH);
        println!("Data root: {}", store.root().display());
        println!("Runtime: {}", Runtime::description());
        println!("Images: {}", images.len());
        println!(
            "Containers: {} ({} running)",
            containers.len(),
            containers
                .iter()
                .filter(|item| item.status == "running")
                .count()
        );
        println!("Agent JSON: vbox doctor --json");
    }
    Ok(())
}

fn pull(store: &Store, image: &str) -> Result<()> {
    let reference = ImageReference::parse(image)?;
    if let Some(record) = store.find_image(&reference.display)? {
        println!(
            "Image already present: {} ({})",
            record.reference, record.digest
        );
        return Ok(());
    }
    let client = RegistryClient::new(reference.registry.clone());
    let record = client.pull(store, &reference)?;
    println!("Pulled {}", record.reference);
    println!("Digest: {}", record.digest);
    println!("Layers: {}", record.layers.len());
    Ok(())
}

fn ensure_image(store: &Store, image: &str) -> Result<ImageRecord> {
    let reference = ImageReference::parse(image)?;
    if let Some(record) = store.find_image(&reference.display)? {
        return Ok(record);
    }
    eprintln!("Image not found locally; pulling {}", reference.display);
    let client = RegistryClient::new(reference.registry.clone());
    client.pull(store, &reference)
}

fn list_images(store: &Store) -> Result<()> {
    println!("REPOSITORY\tTAG\tIMAGE ID\tPLATFORM\tSIZE");
    for image in store.list_images()? {
        let (repository, tag) = split_tag(&image.reference);
        println!(
            "{}\t{}\t{}\t{}/{}\t{}",
            repository,
            tag,
            short_digest(&image.digest),
            image.os,
            image.architecture,
            format_bytes(image.size)
        );
    }
    Ok(())
}

fn remove_image(store: &Store, image: &str) -> Result<()> {
    let reference = ImageReference::parse(image)?;
    let record = store
        .find_image(&reference.display)?
        .with_context(|| format!("image not found: {image}"))?;
    store.remove_image(&record.reference)?;
    println!("Removed {}", record.reference);
    Ok(())
}

fn create_container(store: &Store, args: ContainerArgs, start: bool) -> Result<ContainerRecord> {
    let image = ensure_image(store, &args.image)?;
    let name = args
        .name
        .unwrap_or_else(|| format!("vbox-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]));
    if store.find_container(&name)?.is_some() {
        bail!("container name already exists: {name}");
    }

    let command = ContainerSpec::resolve_command(&image, args.entrypoint, args.command)?;
    let rootfs = if cfg!(windows) && image.os == "linux" {
        image.image_dir.join("rootfs")
    } else {
        store.prepare_rootfs(&image)?
    };
    let ports = args
        .publish
        .iter()
        .map(|value| parse_port_mapping(value))
        .collect::<Result<Vec<_>>>()?;
    let volumes = args
        .volume
        .iter()
        .map(|value| parse_volume_mapping(value))
        .collect::<Result<Vec<_>>>()?;
    let log_path = store.container_log_path(&name);
    let mut env = image.env.clone();
    env.extend(args.env);
    let workdir = args.workdir.or(image.workdir.clone());
    let user = args.user.or(image.user.clone());
    let mut record = ContainerRecord::new(
        &name,
        image.reference.clone(),
        image.digest.clone(),
        image.os.clone(),
        image.layers.clone(),
        rootfs,
        command,
        env,
        workdir,
        user,
        log_path,
        ports,
        volumes,
    );
    record.detach = args.detach;
    record.auto_remove = args.auto_remove;
    store.save_container(&record)?;
    if start {
        start_record(store, record)
    } else {
        Ok(record)
    }
}

fn start_container(store: &Store, name: &str) -> Result<()> {
    let record = store
        .find_container(name)?
        .with_context(|| format!("container not found: {name}"))?;
    start_record(store, record).map(|_| ())
}

fn start_record(store: &Store, mut record: ContainerRecord) -> Result<ContainerRecord> {
    if record.status == "running" && record.pid.is_some() {
        bail!("container already running: {}", record.name);
    }
    let cross_os = {
        let runtime = Runtime::new(&record)?;
        runtime.is_cross_os()?
    };
    if cross_os {
        bail!(
            "image OS {} cannot run on host OS {}; see `vbox info` and README",
            record.image_os,
            std::env::consts::OS
        );
    }

    if record.detach {
        let spawned = Runtime::new(&record)?.spawn_detached()?;
        record.pid = Some(spawned.child.id());
        record.proxy_pids = spawned.proxy_pids;
        record.status = "running".into();
        record.exit_code = None;
        store.save_container(&record)?;
        if record.auto_remove {
            let mut child = spawned.child;
            let store = store.clone();
            let name = record.name.clone();
            std::thread::spawn(move || {
                let _ = child.wait();
                if let Ok(Some(record)) = store.find_container(&name) {
                    Runtime::remove_record_storage(&record);
                    let _ = store.remove_container(&record);
                }
            });
        }
        println!("{}", record.id);
        Ok(record)
    } else {
        record.status = "running".into();
        store.save_container(&record)?;
        let status = Runtime::new(&record)?.run_foreground()?;
        record.status = "exited".into();
        record.pid = None;
        record.exit_code = status.code();
        if record.auto_remove {
            Runtime::remove_record_storage(&record);
            store.remove_container(&record)?;
        } else {
            store.save_container(&record)?;
        }
        if !status.success() {
            bail!("container exited with status {}", status);
        }
        Ok(record)
    }
}

fn list_containers(store: &Store, all: bool) -> Result<()> {
    println!("CONTAINER ID\tNAME\tIMAGE\tSTATUS\tCOMMAND");
    for mut record in store.list_containers()? {
        if record.status == "running"
            && record.pid.is_some()
            && !Runtime::pid_running(record.pid.unwrap())
        {
            Runtime::stop_record(&record)?;
            record.status = "exited".into();
            record.pid = None;
            record.proxy_pids.clear();
            store.save_container(&record)?;
        }
        if all || record.status == "running" {
            println!(
                "{}\t{}\t{}\t{}\t{}",
                &record.id[..12.min(record.id.len())],
                record.name,
                record.image,
                record.status,
                record.command.join(" ")
            );
        }
    }
    Ok(())
}

fn inspect(store: &Store, target: &str) -> Result<()> {
    if let Some(container) = store.find_container(target)? {
        println!("{}", serde_json::to_string_pretty(&container)?);
        return Ok(());
    }
    let reference = ImageReference::parse(target)?;
    let image = store
        .find_image(&reference.display)?
        .with_context(|| format!("image or container not found: {target}"))?;
    println!("{}", serde_json::to_string_pretty(&image)?);
    Ok(())
}

fn exec_container(store: &Store, name: &str, command: Vec<String>) -> Result<()> {
    if command.is_empty() {
        bail!("exec requires a command");
    }
    let record = store
        .find_container(name)?
        .with_context(|| format!("container not found: {name}"))?;
    if record.status != "running" {
        bail!("container is not running: {name}");
    }
    let runtime = Runtime::new_with_command(&record, command)?;
    let status = runtime.run_foreground()?;
    if !status.success() {
        bail!("exec exited with status {}", status);
    }
    Ok(())
}

fn stop_container(store: &Store, name: &str) -> Result<()> {
    let mut record = store
        .find_container(name)?
        .with_context(|| format!("container not found: {name}"))?;
    Runtime::stop_record(&record)?;
    record.status = "exited".into();
    record.pid = None;
    record.proxy_pids.clear();
    store.save_container(&record)?;
    println!("Stopped {}", record.name);
    Ok(())
}

fn logs(store: &Store, name: &str) -> Result<()> {
    let record = store
        .find_container(name)?
        .with_context(|| format!("container not found: {name}"))?;
    if record.log_path.exists() {
        print!("{}", std::fs::read_to_string(record.log_path)?);
    }
    Ok(())
}

fn remove_container(store: &Store, name: &str, force: bool) -> Result<()> {
    let record = store
        .find_container(name)?
        .with_context(|| format!("container not found: {name}"))?;
    if record.status == "running" && !force {
        bail!("container is running; pass --force or run `vbox stop {name}`");
    }
    if record.status == "running" {
        Runtime::stop_record(&record)?;
    }
    Runtime::remove_record_storage(&record);
    store.remove_container(&record)?;
    println!("Removed {}", record.name);
    Ok(())
}

fn parse_port_mapping(value: &str) -> Result<PortMapping> {
    let (host, container) = value
        .rsplit_once(':')
        .with_context(|| format!("invalid port mapping {value}; expected HOST:CONTAINER"))?;
    let host = host
        .parse::<u16>()
        .with_context(|| format!("invalid host port in {value}"))?;
    let container = container
        .parse::<u16>()
        .with_context(|| format!("invalid container port in {value}"))?;
    if host == 0 || container == 0 {
        bail!("ports must be between 1 and 65535: {value}");
    }
    Ok(PortMapping { host, container })
}

fn load_image(store: &Store, archive: &PathBuf, tag: Option<&str>) -> Result<()> {
    let record = store.load_docker_archive(archive, tag)?;
    println!(
        "Loaded {} ({}) with {} layer(s)",
        record.reference,
        record.digest,
        record.layers.len()
    );
    Ok(())
}

fn build_image(
    store: &Store,
    context: &PathBuf,
    dockerfile: &PathBuf,
    tag: &str,
    build_args: &[String],
) -> Result<()> {
    let file = if dockerfile.is_absolute() {
        dockerfile.clone()
    } else {
        context.join(dockerfile)
    };
    let record = builder::build(store, context, &file, tag, build_args)?;
    println!("Built {} ({})", record.reference, record.digest);
    println!("Layers: {}", record.layers.len());
    Ok(())
}

fn parse_volume_mapping(value: &str) -> Result<VolumeMapping> {
    let (value, read_only) = if let Some(value) = value.strip_suffix(":ro") {
        (value, true)
    } else {
        (value, false)
    };
    let (host, container) = value
        .rsplit_once(':')
        .with_context(|| format!("invalid volume mapping {value}; expected HOST:CONTAINER[:ro]"))?;
    if host.is_empty() || container.is_empty() || !std::path::Path::new(host).is_absolute() {
        bail!("volume host must be an absolute path: {value}");
    }
    if !container.starts_with('/') {
        bail!("volume container path must be absolute: {value}");
    }
    let container = if container == "/" {
        "/"
    } else {
        container.trim_end_matches('/')
    };
    Ok(VolumeMapping {
        host: host.to_owned(),
        container: container.to_owned(),
        read_only,
    })
}

fn split_tag(reference: &str) -> (&str, &str) {
    if let Some((repo, tag)) = reference.rsplit_once(':') {
        if !tag.contains('/') {
            return (repo, tag);
        }
    }
    (reference, "latest")
}

fn short_digest(value: &str) -> &str {
    value
        .strip_prefix("sha256:")
        .unwrap_or(value)
        .get(..12)
        .unwrap_or(value)
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

#[cfg(test)]
mod tests {
    use super::parse_volume_mapping;

    #[test]
    fn parses_windows_volume_path() {
        let value = parse_volume_mapping(r"C:\gitsss-data:/data").unwrap();
        assert_eq!(value.host, r"C:\gitsss-data");
        assert_eq!(value.container, "/data");
        assert!(!value.read_only);
    }

    #[test]
    fn parses_read_only_volume() {
        let value = parse_volume_mapping(r"C:\gitsss-config:/etc/gitsss:ro").unwrap();
        assert_eq!(value.host, r"C:\gitsss-config");
        assert_eq!(value.container, "/etc/gitsss");
        assert!(value.read_only);
    }

    #[test]
    fn preserves_root_volume_target() {
        let value = parse_volume_mapping(r"C:\gitsss-data:/").unwrap();
        assert_eq!(value.container, "/");
    }
}
