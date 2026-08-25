mod builder;
mod compose;
mod control;
mod dockerfile;
mod registry;
mod runtime;
mod store;

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};
use registry::{ImageReference, RegistryClient};
use runtime::{ContainerSpec, Runtime};
use std::collections::{BTreeSet, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command as ProcessCommand, Stdio};
use std::time::{Duration, Instant};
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
    /// Print Docker-compatible client version information.
    Version,
    /// Print client and storage information.
    Info,
    /// Print an agent-friendly diagnostic report.
    Doctor {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Start the management server and containers with restart policies.
    Startup,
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
        /// Target Docker/OCI platform, for example linux/amd64.
        #[arg(long, value_name = "OS/ARCH[/VARIANT]")]
        platform: Option<String>,
        /// Set a Dockerfile build argument.
        #[arg(long = "build-arg", value_name = "KEY=VALUE")]
        build_arg: Vec<String>,
    },
    /// List local images.
    Images,
    /// Remove a local image.
    Rmi { image: String },
    /// Remove stopped containers and build cache without touching named volumes by default.
    System {
        #[command(subcommand)]
        command: SystemCommand,
    },
    /// Create a container without starting it.
    Create(ContainerArgs),
    /// Create and start a container.
    Run(ContainerArgs),
    /// List containers.
    Ps {
        #[arg(short, long)]
        all: bool,
        /// Print container IDs only.
        #[arg(short = 'q', long)]
        quiet: bool,
        /// Filter containers by name, status, ancestor image, or ID.
        #[arg(long = "filter")]
        filter: Vec<String>,
        /// Format output using common Docker placeholders.
        #[arg(long)]
        format: Option<String>,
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
    /// Manage a Compose project without Docker.
    Compose {
        /// Compose file path.
        #[arg(short = 'f', long = "file", default_value = "compose.yaml")]
        file: PathBuf,
        /// Project directory used to resolve the default Compose file and `.env`.
        #[arg(long = "project-directory")]
        project_directory: Option<PathBuf>,
        /// Project name used for generated container names.
        #[arg(short = 'p', long = "project-name")]
        project_name: Option<String>,
        /// Compose action, such as up, down, ps, logs, or build.
        action: String,
        /// Action options and service names.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Internal TCP port proxy used by the Windows WSL2 backend.
    #[command(name = "__proxy", hide = true)]
    Proxy {
        #[arg(long)]
        listen: String,
        #[arg(long)]
        connect: String,
    },
    /// Internal detached WSL runner used to isolate caller stdio handles.
    #[command(name = "__runner", hide = true)]
    Runner,
    /// Internal detached supervisor for restart-policy containers.
    #[command(name = "__supervisor", hide = true)]
    Supervisor {
        #[arg(long)]
        id: String,
    },
}

#[derive(Args, Debug, Clone)]
pub(crate) struct ContainerArgs {
    /// Run in background.
    #[arg(short = 'd', long)]
    pub(crate) detach: bool,
    /// Remove the container after it exits.
    #[arg(long = "rm")]
    pub(crate) auto_remove: bool,
    /// Restart policy, such as no, always, unless-stopped, or on-failure.
    #[arg(long = "restart")]
    pub(crate) restart: Option<String>,
    /// Assign a name.
    #[arg(long)]
    pub(crate) name: Option<String>,
    /// Set environment variable (KEY=VALUE).
    #[arg(short = 'e', long = "env", value_name = "KEY=VALUE")]
    pub(crate) env: Vec<String>,
    /// Set the working directory inside the container.
    #[arg(short = 'w', long = "workdir")]
    pub(crate) workdir: Option<String>,
    /// Publish host port to container port (HOST:CONTAINER).
    #[arg(short = 'p', long = "publish", value_name = "HOST:CONTAINER")]
    pub(crate) publish: Vec<String>,
    /// Bind a host directory into the container (HOST:CONTAINER[:ro]).
    #[arg(short = 'v', long = "volume", value_name = "HOST:CONTAINER[:ro]")]
    pub(crate) volume: Vec<String>,
    /// Override image entrypoint.
    #[arg(long)]
    pub(crate) entrypoint: Option<String>,
    #[arg(skip)]
    pub(crate) entrypoint_args: Option<Vec<String>>,
    /// Set the user used to run the container (USER, UID, or UID:GID).
    #[arg(short = 'u', long = "user")]
    pub(crate) user: Option<String>,
    /// Image reference, e.g. alpine:latest.
    pub(crate) image: String,
    /// Command and arguments after image.
    #[arg(required = false, trailing_var_arg = true)]
    pub(crate) command: Vec<String>,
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

#[derive(Subcommand, Debug)]
enum SystemCommand {
    /// Prune stopped containers and completed build cache.
    Prune {
        /// Apply the cleanup. Without this flag only a plan is printed.
        #[arg(short, long)]
        force: bool,
        /// Also remove images not referenced by any retained container.
        #[arg(short, long)]
        all: bool,
    },
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    if matches!(&cli.command, Command::Runner) {
        return runtime::run_detached_runner();
    }
    let store = Store::open()?;

    match cli.command {
        Command::Version => {
            println!("Client: vbox {}", env!("CARGO_PKG_VERSION"));
            println!("Server: vbox {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Command::Info => info(&store),
        Command::Doctor { json } => doctor(&store, json),
        Command::Startup => startup(&store),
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
            platform,
            build_arg,
        } => build_image_with_platform(
            &store,
            &context,
            &file,
            &tag,
            &build_arg,
            platform.as_deref(),
        ),
        Command::Images => list_images(&store),
        Command::Rmi { image } => remove_image(&store, &image),
        Command::System { command } => match command {
            SystemCommand::Prune { force, all } => system_prune(&store, force, all),
        },
        Command::Create(args) => create_container(&store, args, false).map(|record| {
            println!("{}", record.id);
        }),
        Command::Run(args) => create_container(&store, args, true).map(|_| ()),
        Command::Ps {
            all,
            quiet,
            filter,
            format,
        } => list_containers_with_options(&store, all, quiet, &filter, format.as_deref()),
        Command::Inspect { target } => inspect(&store, &target),
        Command::Start { name } => start_container(&store, &name),
        Command::Stop { name } => stop_container(&store, &name),
        Command::Exec { name, command } => exec_container(&store, &name, command),
        Command::Logs { name } => logs(&store, &name),
        Command::Rm { name, force } => remove_container(&store, &name, force),
        Command::Compose {
            file,
            project_directory,
            project_name,
            action,
            args,
        } => {
            let file = resolve_compose_file(&file, project_directory.as_deref());
            compose_project(&store, &file, project_name.as_deref(), &action, &args)
        }
        Command::Proxy { listen, connect } => runtime::run_proxy(&listen, &connect),
        Command::Runner => unreachable!("detached runner handled before opening the store"),
        Command::Supervisor { id } => supervise_container(&store, &id),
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
    runtime::configure_hidden_process(&mut command);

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

fn server_is_running(store: &Store) -> Result<bool> {
    Ok(read_server_pid(store)?
        .map(Runtime::pid_running)
        .unwrap_or(false))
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
        let mut command = ProcessCommand::new("taskkill");
        command.args(["/PID", &pid.to_string(), "/T", "/F"]);
        runtime::configure_hidden_process(&mut command);
        let output = command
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

pub(crate) fn create_container(
    store: &Store,
    args: ContainerArgs,
    start: bool,
) -> Result<ContainerRecord> {
    let image = ensure_image(store, &args.image)?;
    let name = args
        .name
        .unwrap_or_else(|| format!("vbox-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]));
    if store.find_container(&name)?.is_some() {
        bail!("container name already exists: {name}");
    }

    let entrypoint = args
        .entrypoint_args
        .or_else(|| args.entrypoint.map(|value| vec![value]));
    let command = ContainerSpec::resolve_command_parts(&image, entrypoint, args.command)?;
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
    record.restart_policy = args.restart;
    store.save_container(&record)?;
    if start {
        start_record(store, record)
    } else {
        Ok(record)
    }
}

pub(crate) fn start_container(store: &Store, name: &str) -> Result<()> {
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
        if record.auto_remove || restart_policy_enabled(&record) {
            record.status = "created".into();
            record.pid = None;
            record.proxy_pids.clear();
            store.save_container(&record)?;
            spawn_supervisor(store, &record.id)?;
            return wait_for_supervised_start(store, &record.id);
        }

        let spawned = Runtime::new(&record)?.spawn_detached()?;
        record.pid = Some(spawned.child.id());
        record.proxy_pids = spawned.proxy_pids;
        record.status = "running".into();
        record.exit_code = None;
        store.save_container(&record)?;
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

fn restart_policy_enabled(record: &ContainerRecord) -> bool {
    record
        .restart_policy
        .as_deref()
        .map(|value| !value.is_empty() && value != "no")
        .unwrap_or(false)
}

fn restart_after_exit(policy: &str, success: bool, attempts: u32) -> bool {
    if policy == "always" || policy == "unless-stopped" {
        return true;
    }
    if policy == "on-failure" {
        return !success;
    }
    if let Some(limit) = policy
        .strip_prefix("on-failure:")
        .and_then(|value| value.parse::<u32>().ok())
    {
        return !success && attempts < limit;
    }
    false
}

fn spawn_supervisor(store: &Store, id: &str) -> Result<()> {
    if let Some(pid) = store.read_supervisor_pid(id)? {
        if Runtime::pid_running(pid) {
            return Ok(());
        }
        let _ = store.clear_supervisor_pid(id);
    }
    let executable = std::env::current_exe().context("locating vbox supervisor")?;
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(store.root().join("supervisor.log"))?;
    let log_copy = log.try_clone()?;
    let mut command = ProcessCommand::new(executable);
    command
        .arg("__supervisor")
        .arg("--id")
        .arg(id)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_copy))
        .stderr(Stdio::from(log));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000008); // CREATE_NO_WINDOW | DETACHED_PROCESS
    }
    let child = command
        .spawn()
        .with_context(|| format!("starting supervisor for container {id}"))?;
    store.write_supervisor_pid(id, child.id())?;
    Ok(())
}

struct SupervisorLease<'a> {
    store: &'a Store,
    id: &'a str,
}

impl Drop for SupervisorLease<'_> {
    fn drop(&mut self) {
        let _ = self.store.clear_supervisor_pid(self.id);
    }
}

fn wait_for_supervised_start(store: &Store, id: &str) -> Result<ContainerRecord> {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let record = store
            .find_container(id)?
            .with_context(|| format!("container removed while starting: {id}"))?;
        if record.status == "running" {
            println!("{}", record.id);
            return Ok(record);
        }
        if record.status == "exited" {
            bail!("supervisor failed to start container {id}");
        }
        if Instant::now() >= deadline {
            bail!("timed out waiting for supervisor to start container {id}");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn supervise_container(store: &Store, id: &str) -> Result<()> {
    let _lease = SupervisorLease { store, id };
    let mut attempts = 0;
    let mut consecutive_failures = 0;
    loop {
        let Some(record) = store.find_container(id)? else {
            return Ok(());
        };
        if record.status == "stopped" {
            return Ok(());
        }

        eprintln!("supervisor {id}: starting attempt {attempts}");
        let run_started = Instant::now();
        let mut spawned = Runtime::new(&record)?.spawn_detached()?;
        let child_pid = spawned.child.id();
        let Some(current) = store.find_container(id)? else {
            let mut running = record.clone();
            running.status = "running".into();
            running.pid = Some(child_pid);
            running.proxy_pids = spawned.proxy_pids.clone();
            let _ = Runtime::stop_record(&running);
            return Ok(());
        };
        if current.status == "stopped" || current.id != record.id {
            let mut running = current;
            running.status = "running".into();
            running.pid = Some(child_pid);
            running.proxy_pids = spawned.proxy_pids.clone();
            let _ = Runtime::stop_record(&running);
            return Ok(());
        }
        let mut running = record.clone();
        running.status = "running".into();
        running.pid = Some(child_pid);
        running.proxy_pids = spawned.proxy_pids.clone();
        running.exit_code = None;
        store.save_container(&running)?;
        eprintln!("supervisor {id}: running pid {child_pid}");

        let status = spawned.child.wait()?;
        let run_duration = Instant::now().saturating_duration_since(run_started);
        eprintln!("supervisor {id}: pid {child_pid} exited with {status}");
        let Some(current) = store.find_container(id)? else {
            return Ok(());
        };
        if current.status != "running" || current.pid != Some(child_pid) {
            return Ok(());
        }

        // The WSL launcher can exit before a child started inside the rootfs
        // has finished. Clean the native process tree before recording exit or
        // restarting so ports and service processes cannot leak across runs.
        let _ = Runtime::stop_record(&current);
        let mut record = current;
        record.status = "exited".into();
        record.pid = None;
        record.proxy_pids.clear();
        record.exit_code = status.code();
        if record.auto_remove {
            Runtime::remove_record_storage(&record);
            store.remove_container(&record)?;
            return Ok(());
        }
        let policy = record.restart_policy.clone().unwrap_or_default();
        if !restart_after_exit(&policy, status.success(), attempts) {
            store.save_container(&record)?;
            return Ok(());
        }
        if run_duration < Duration::from_secs(10) {
            consecutive_failures += 1;
        } else {
            consecutive_failures = 0;
        }
        if consecutive_failures >= 5 {
            eprintln!(
                "supervisor {id}: stopping after {consecutive_failures} rapid failures; manual start is required"
            );
            store.save_container(&record)?;
            return Ok(());
        }
        attempts += 1;
        store.save_container(&record)?;
        let delay = (2_u64.saturating_pow(consecutive_failures.min(5))).min(60);
        std::thread::sleep(Duration::from_secs(delay));
    }
}

struct StartupLease<'a> {
    store: &'a Store,
}

impl Drop for StartupLease<'_> {
    fn drop(&mut self) {
        let _ = self.store.clear_startup_lock();
    }
}

fn startup(store: &Store) -> Result<()> {
    let current_pid = std::process::id();
    if !store.try_acquire_startup_lock(current_pid)? {
        if let Some(pid) = store.read_startup_pid()? {
            if !Runtime::pid_running(pid) {
                let _ = store.clear_startup_lock();
                if !store.try_acquire_startup_lock(current_pid)? {
                    println!("vbox startup already in progress");
                    return Ok(());
                }
            } else {
                println!("vbox startup already in progress");
                return Ok(());
            }
        } else {
            println!("vbox startup already in progress");
            return Ok(());
        }
    }
    let _lease = StartupLease { store };
    if !server_is_running(store)? {
        server_start(
            store,
            "127.0.0.1:8765",
            false,
            "127.0.0.1:2375",
            false,
            None,
            None,
        )?;
    }
    let mut started = 0;
    for record in store.list_containers()? {
        if !restart_policy_enabled(&record) || record.status == "stopped" {
            continue;
        }
        if let Some(pid) = store.read_supervisor_pid(&record.id)? {
            if Runtime::pid_running(pid) {
                continue;
            }
            let _ = store.clear_supervisor_pid(&record.id);
        }
        if record.status == "running" && record.pid.is_some() {
            if Runtime::pid_running(record.pid.unwrap()) {
                continue;
            }
            let mut stale = record.clone();
            let _ = Runtime::stop_record(&stale);
            stale.status = "created".into();
            stale.pid = None;
            stale.proxy_pids.clear();
            store.save_container(&stale)?;
        }
        start_container(store, &record.name)?;
        started += 1;
    }
    println!(
        "vbox startup complete ({} restart-policy container(s) started)",
        started
    );
    Ok(())
}

fn system_prune(store: &Store, force: bool, all: bool) -> Result<()> {
    let containers = store.list_containers()?;
    let removable: Vec<_> = containers
        .iter()
        .filter(|record| record.status != "running" && !restart_policy_enabled(record))
        .cloned()
        .collect();
    let build_count = fs::read_dir(store.root().join("build"))
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .filter(|entry| entry.path().is_dir())
                .count()
        })
        .unwrap_or(0);
    if !force {
        println!(
            "Would remove: {} stopped container(s), {} completed build cache directorie(s){}",
            removable.len(),
            build_count,
            if all { ", and unreferenced images" } else { "" }
        );
        println!("Pass --force to apply this cleanup.");
        return Ok(());
    }

    for record in &removable {
        if let Some(pid) = store.read_supervisor_pid(&record.id)? {
            let _ = Runtime::stop_pid(pid);
        }
        let _ = store.clear_supervisor_pid(&record.id);
        if record.status == "running" || record.pid.is_some() || !record.proxy_pids.is_empty() {
            let _ = Runtime::stop_record(record);
        }
        Runtime::remove_record_storage(record);
        store.remove_container(record)?;
    }
    let builds = store.prune_build_cache()?;
    let mut images_removed = 0;
    if all {
        let protected: HashSet<String> = store
            .list_containers()?
            .into_iter()
            .map(|record| record.image)
            .collect();
        for image in store.list_images()? {
            if !protected.contains(&image.reference) {
                store.remove_image(&image.reference)?;
                images_removed += 1;
            }
        }
    }
    println!(
        "Pruned {} stopped container(s), {} build cache directorie(s), {} image(s). Named volumes were preserved.",
        removable.len(),
        builds,
        images_removed
    );
    Ok(())
}

pub(crate) fn list_containers(store: &Store, all: bool) -> Result<()> {
    list_containers_with_options(store, all, false, &[], None)
}

fn list_containers_with_options(
    store: &Store,
    all: bool,
    quiet: bool,
    filters: &[String],
    format: Option<&str>,
) -> Result<()> {
    if !quiet && format.is_none() {
        println!("CONTAINER ID\tNAME\tIMAGE\tSTATUS\tCOMMAND");
    }
    for mut record in store.list_containers()? {
        if record.status == "running"
            && record.pid.is_some()
            && !Runtime::pid_running(record.pid.unwrap())
            && !restart_policy_enabled(&record)
        {
            Runtime::stop_record(&record)?;
            record.status = "exited".into();
            record.pid = None;
            record.proxy_pids.clear();
            store.save_container(&record)?;
        }
        if !(all || record.status == "running") || !matches_container_filters(&record, filters) {
            continue;
        }
        if quiet {
            println!("{}", &record.id[..12.min(record.id.len())]);
        } else if let Some(format) = format {
            println!("{}", format_container(&record, format));
        } else {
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

fn matches_container_filters(record: &ContainerRecord, filters: &[String]) -> bool {
    filters.iter().all(|filter| {
        let Some((key, value)) = filter.split_once('=') else {
            return false;
        };
        let value = value.trim_start_matches('/');
        match key {
            "name" => record
                .name
                .contains(value.trim_matches('^').trim_end_matches('$')),
            "status" => record.status == value,
            "ancestor" => record.image == value || record.image.starts_with(&format!("{value}:")),
            "id" => record.id.starts_with(value),
            _ => false,
        }
    })
}

fn format_container(record: &ContainerRecord, format: &str) -> String {
    format
        .replace("{{.ID}}", &record.id[..12.min(record.id.len())])
        .replace("{{.Image}}", &record.image)
        .replace("{{.Names}}", &record.name)
        .replace("{{.Status}}", &record.status)
        .replace("{{.Command}}", &record.command.join(" "))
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
    exec_container_with_options(store, name, command, &[], None, None)
}

fn exec_container_with_options(
    store: &Store,
    name: &str,
    command: Vec<String>,
    environment: &[String],
    workdir: Option<String>,
    user: Option<String>,
) -> Result<()> {
    if command.is_empty() {
        bail!("exec requires a command");
    }
    let mut record = store
        .find_container(name)?
        .with_context(|| format!("container not found: {name}"))?;
    if record.status != "running" {
        bail!("container is not running: {name}");
    }
    for value in environment {
        let key = value
            .split_once('=')
            .map(|(key, _)| key)
            .filter(|key| !key.is_empty())
            .with_context(|| format!("invalid exec environment variable: {value}"))?;
        record
            .env
            .retain(|item| !item.starts_with(&format!("{key}=")));
        record.env.push(value.clone());
    }
    if workdir.is_some() {
        record.workdir = workdir;
    }
    if user.is_some() {
        record.user = user;
    }
    let runtime = Runtime::new_with_command(&record, command)?;
    let status = runtime.run_foreground()?;
    if !status.success() {
        bail!("exec exited with status {}", status);
    }
    Ok(())
}

pub(crate) fn stop_container(store: &Store, name: &str) -> Result<()> {
    let mut record = store
        .find_container(name)?
        .with_context(|| format!("container not found: {name}"))?;
    let mut stopping = record.clone();
    stopping.status = "stopped".into();
    store.save_container(&stopping)?;
    if let Some(pid) = store.read_supervisor_pid(&record.id)? {
        let _ = Runtime::stop_pid(pid);
    }
    let _ = store.clear_supervisor_pid(&record.id);
    Runtime::stop_record(&record)?;
    record.status = "stopped".into();
    record.pid = None;
    record.proxy_pids.clear();
    store.save_container(&record)?;
    println!("Stopped {}", record.name);
    Ok(())
}

pub(crate) fn logs(store: &Store, name: &str) -> Result<()> {
    let record = store
        .find_container(name)?
        .with_context(|| format!("container not found: {name}"))?;
    if record.log_path.exists() {
        print!("{}", std::fs::read_to_string(record.log_path)?);
    }
    Ok(())
}

pub(crate) fn remove_container(store: &Store, name: &str, force: bool) -> Result<()> {
    let record = store
        .find_container(name)?
        .with_context(|| format!("container not found: {name}"))?;
    if record.status == "running" && !force {
        bail!("container is running; pass --force or run `vbox stop {name}`");
    }
    if record.status == "running" {
        let mut stopping = record.clone();
        stopping.status = "stopped".into();
        store.save_container(&stopping)?;
        Runtime::stop_record(&record)?;
    }
    if let Some(pid) = store.read_supervisor_pid(&record.id)? {
        let _ = Runtime::stop_pid(pid);
    }
    let _ = store.clear_supervisor_pid(&record.id);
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

pub(crate) fn build_image(
    store: &Store,
    context: &PathBuf,
    dockerfile: &PathBuf,
    tag: &str,
    build_args: &[String],
) -> Result<()> {
    build_image_with_platform(store, context, dockerfile, tag, build_args, None)
}

pub(crate) fn build_image_with_platform(
    store: &Store,
    context: &PathBuf,
    dockerfile: &PathBuf,
    tag: &str,
    build_args: &[String],
    platform: Option<&str>,
) -> Result<()> {
    let file = if dockerfile.is_absolute() {
        dockerfile.clone()
    } else {
        context.join(dockerfile)
    };
    let record = match platform {
        Some(platform) => {
            builder::build_with_platform(store, context, &file, tag, build_args, Some(platform))?
        }
        None => builder::build(store, context, &file, tag, build_args)?,
    };
    println!("Built {} ({})", record.reference, record.digest);
    println!("Layers: {}", record.layers.len());
    Ok(())
}

fn compose_project(
    store: &Store,
    file: &PathBuf,
    project_name: Option<&str>,
    action: &str,
    args: &[String],
) -> Result<()> {
    let project = compose::load(file, project_name)?;
    match action.to_ascii_lowercase().as_str() {
        "config" => {
            print!("{}", fs::read_to_string(file)?);
            Ok(())
        }
        "version" => {
            println!("Docker Compose compatibility: vbox {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "build" => compose_build(store, &project, args),
        "pull" => compose_pull(store, &project, args),
        "up" => compose_up(store, &project, args),
        "down" => compose_down(store, &project, args),
        "ps" => list_containers(store, true),
        "exec" => compose_exec(store, &project, args),
        "logs" => compose_logs(store, &project, args),
        "start" => compose_action(store, &project, args, start_container),
        "stop" => compose_action(store, &project, args, stop_container),
        "restart" => {
            compose_action(store, &project, args, stop_container)?;
            compose_action(store, &project, args, start_container)
        }
        other => bail!(
            "unsupported Compose action `{other}`; supported actions: build, config, down, exec, logs, pull, ps, restart, start, stop, up"
        ),
    }
}

fn compose_exec(store: &Store, project: &compose::ComposeProject, args: &[String]) -> Result<()> {
    let mut environment = Vec::new();
    let mut workdir = None;
    let mut user = None;
    let mut positionals = Vec::new();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "-T" | "--no-TTY" | "-i" | "--interactive" => index += 1,
            "-e" | "--env" => {
                let value = args
                    .get(index + 1)
                    .context("Compose exec --env requires KEY=VALUE")?;
                environment.push(value.clone());
                index += 2;
            }
            "-w" | "--workdir" => {
                workdir = Some(
                    args.get(index + 1)
                        .context("Compose exec --workdir requires a path")?
                        .clone(),
                );
                index += 2;
            }
            "-u" | "--user" => {
                user = Some(
                    args.get(index + 1)
                        .context("Compose exec --user requires a user")?
                        .clone(),
                );
                index += 2;
            }
            "--" => {
                positionals.extend(args[index + 1..].iter().cloned());
                break;
            }
            value if value.starts_with('-') => {
                bail!("unsupported Compose exec option `{value}`")
            }
            value => {
                positionals.push(value.to_owned());
                index += 1;
            }
        }
    }
    let service = positionals
        .first()
        .context("Compose exec requires a service and command")?;
    let command = positionals[1..].to_vec();
    let service = project
        .services
        .get(service)
        .context("Compose exec service not found")?;
    let container_name = compose_container_name(project, &positionals[0], service);
    exec_container_with_options(store, &container_name, command, &environment, workdir, user)
}

fn resolve_compose_file(file: &PathBuf, project_directory: Option<&std::path::Path>) -> PathBuf {
    let Some(project_directory) = project_directory else {
        return file.clone();
    };
    if file.is_absolute() {
        file.clone()
    } else {
        project_directory.join(file)
    }
}

fn compose_build(store: &Store, project: &compose::ComposeProject, args: &[String]) -> Result<()> {
    let selected = compose_selected_services(project, args);
    for name in selected {
        let service = &project.services[&name];
        let Some(build) = &service.build else {
            continue;
        };
        let image = service
            .image
            .clone()
            .unwrap_or_else(|| format!("{}-{}:latest", project.name, name));
        build_image(
            store,
            &build.context,
            &build.dockerfile,
            &image,
            &build.args,
        )?;
    }
    Ok(())
}

fn compose_pull(store: &Store, project: &compose::ComposeProject, args: &[String]) -> Result<()> {
    let selected = compose_selected_services(project, args);
    for name in selected {
        if let Some(image) = &project.services[&name].image {
            pull(store, image)?;
        }
    }
    Ok(())
}

fn compose_up(store: &Store, project: &compose::ComposeProject, args: &[String]) -> Result<()> {
    let force_recreate = compose_flag(args, &["--force-recreate"]);
    let build = compose_flag(args, &["--build"]);
    let order = compose_start_order(project, &compose_selected_services(project, args))?;
    for name in order {
        let service = &project.services[&name];
        let container_name = compose_container_name(project, &name, service);
        if let Some(existing) = store.find_container(&container_name)? {
            if force_recreate {
                remove_container(store, &container_name, true)?;
            } else if existing.status == "running" {
                println!("{container_name} is already running");
                continue;
            } else {
                start_container(store, &container_name)?;
                continue;
            }
        }
        let image = compose_image(store, project, &name, service, build)?;
        let volumes = compose_volume_args(store, project, service)?;
        let entrypoint_args = service.entrypoint.clone();
        let entrypoint = entrypoint_args
            .as_ref()
            .and_then(|values| values.first().cloned());
        let record = create_container(
            store,
            ContainerArgs {
                detach: true,
                auto_remove: false,
                restart: service.restart.clone(),
                name: Some(container_name.clone()),
                env: service.environment.clone(),
                workdir: service.workdir.clone(),
                publish: service
                    .ports
                    .iter()
                    .map(|value| normalize_compose_port(value))
                    .collect(),
                volume: volumes,
                entrypoint,
                entrypoint_args,
                user: service.user.clone(),
                image,
                command: service.command.clone(),
            },
            true,
        )?;
        println!("{name}: {}", record.id);
    }
    if !compose_flag(args, &["-d", "--detach"]) {
        eprintln!(
            "vbox: Compose up runs services detached; use `vbox compose logs` to follow output"
        );
    }
    Ok(())
}

fn compose_down(store: &Store, project: &compose::ComposeProject, args: &[String]) -> Result<()> {
    for name in project.services.keys() {
        let service = &project.services[name];
        let container_name = compose_container_name(project, name, service);
        if store.find_container(&container_name)?.is_some() {
            remove_container(store, &container_name, true)?;
        }
    }
    if compose_flag(args, &["-v", "--volumes"]) {
        for actual in project.volumes.values() {
            runtime::Runtime::remove_named_volume(&sanitize_compose_name(actual))?;
        }
    }
    Ok(())
}

fn compose_logs(store: &Store, project: &compose::ComposeProject, args: &[String]) -> Result<()> {
    let selected = compose_selected_services(project, args);
    for name in selected {
        let container_name = compose_container_name(project, &name, &project.services[&name]);
        if store.find_container(&container_name)?.is_some() {
            logs(store, &container_name)?;
        }
    }
    Ok(())
}

fn compose_action(
    store: &Store,
    project: &compose::ComposeProject,
    args: &[String],
    action: fn(&Store, &str) -> Result<()>,
) -> Result<()> {
    for name in compose_selected_services(project, args) {
        let container_name = compose_container_name(project, &name, &project.services[&name]);
        if store.find_container(&container_name)?.is_some() {
            action(store, &container_name)?;
        }
    }
    Ok(())
}

fn compose_image(
    store: &Store,
    project: &compose::ComposeProject,
    name: &str,
    service: &compose::ComposeService,
    build: bool,
) -> Result<String> {
    let image = service
        .image
        .clone()
        .unwrap_or_else(|| format!("{}-{}:latest", project.name, name));
    let exists = ImageReference::parse(&image)
        .ok()
        .and_then(|reference| store.find_image(&reference.display).ok().flatten())
        .is_some();
    if let Some(build_spec) = &service.build {
        if build || !exists {
            build_image(
                store,
                &build_spec.context,
                &build_spec.dockerfile,
                &image,
                &build_spec.args,
            )?;
        }
    }
    Ok(image)
}

fn compose_volume_args(
    _store: &Store,
    project: &compose::ComposeProject,
    service: &compose::ComposeService,
) -> Result<Vec<String>> {
    let mut result = Vec::new();
    for volume in &service.volumes {
        let host = if volume.named {
            let actual = project
                .volumes
                .get(&volume.source)
                .unwrap_or(&volume.source);
            PathBuf::from(format!("vbox-volume://{}", sanitize_compose_name(actual)))
        } else {
            let source = PathBuf::from(&volume.source);
            let source = if source.is_absolute() {
                source
            } else {
                project.directory.join(source)
            };
            let source = if cfg!(windows) && volume.source.starts_with('/') {
                _store
                    .root()
                    .join("compose-host")
                    .join(volume.source.trim_start_matches('/').replace('/', "_"))
            } else {
                source
            };
            if volume.source.ends_with(".sock") {
                if let Some(parent) = source.parent() {
                    fs::create_dir_all(parent)?;
                }
                if !source.exists() {
                    fs::File::create(&source)?;
                }
            } else {
                fs::create_dir_all(&source)?;
            }
            source
        };
        result.push(format!(
            "{}:{}{}",
            host.display(),
            volume.target,
            if volume.read_only { ":ro" } else { "" }
        ));
    }
    Ok(result)
}

fn normalize_compose_port(value: &str) -> String {
    let parts: Vec<&str> = value.split(':').collect();
    match parts.as_slice() {
        [container] => format!("{container}:{container}"),
        [host, container] => format!("{host}:{container}"),
        _ => format!("{}:{}", parts[parts.len() - 2], parts[parts.len() - 1]),
    }
}

fn compose_selected_services(project: &compose::ComposeProject, args: &[String]) -> Vec<String> {
    let selected = args
        .iter()
        .filter(|value| !value.starts_with('-') && !value.contains('='))
        .filter(|value| project.services.contains_key(*value))
        .cloned()
        .collect::<Vec<_>>();
    if selected.is_empty() {
        project.services.keys().cloned().collect()
    } else {
        selected
    }
}

fn compose_start_order(
    project: &compose::ComposeProject,
    selected: &[String],
) -> Result<Vec<String>> {
    fn visit(
        project: &compose::ComposeProject,
        name: &str,
        visiting: &mut BTreeSet<String>,
        visited: &mut BTreeSet<String>,
        order: &mut Vec<String>,
    ) -> Result<()> {
        if visited.contains(name) {
            return Ok(());
        }
        if !visiting.insert(name.to_owned()) {
            bail!("Compose depends_on cycle includes {name}");
        }
        let service = project
            .services
            .get(name)
            .with_context(|| format!("Compose service not found: {name}"))?;
        for dependency in &service.depends_on {
            visit(project, dependency, visiting, visited, order)?;
        }
        visiting.remove(name);
        visited.insert(name.to_owned());
        order.push(name.to_owned());
        Ok(())
    }

    let mut visiting = BTreeSet::new();
    let mut visited = BTreeSet::new();
    let mut order = Vec::new();
    for name in selected {
        visit(project, name, &mut visiting, &mut visited, &mut order)?;
    }
    Ok(order)
}

fn compose_container_name(
    project: &compose::ComposeProject,
    service_name: &str,
    service: &compose::ComposeService,
) -> String {
    service
        .container_name
        .clone()
        .unwrap_or_else(|| format!("{}-{}-1", project.name, service_name))
}

fn compose_flag(args: &[String], names: &[&str]) -> bool {
    args.iter().any(|value| names.contains(&value.as_str()))
}

fn sanitize_compose_name(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect::<String>()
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
    if host.is_empty()
        || container.is_empty()
        || (!std::path::Path::new(host).is_absolute() && !host.starts_with("vbox-volume://"))
    {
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
    use super::{normalize_compose_port, parse_volume_mapping, restart_after_exit};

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

    #[test]
    fn parses_vbox_named_volume_mapping() {
        let value = parse_volume_mapping("vbox-volume://gitsss-data:/data").unwrap();
        assert_eq!(value.host, "vbox-volume://gitsss-data");
        assert_eq!(value.container, "/data");
    }

    #[test]
    fn normalizes_compose_port_bindings() {
        assert_eq!(normalize_compose_port("127.0.0.1:8080:80"), "8080:80");
        assert_eq!(normalize_compose_port("8080:80"), "8080:80");
        assert_eq!(normalize_compose_port("80"), "80:80");
    }

    #[test]
    fn restart_policies_match_docker_semantics() {
        assert!(restart_after_exit("always", true, 0));
        assert!(restart_after_exit("unless-stopped", true, 0));
        assert!(restart_after_exit("on-failure", false, 0));
        assert!(!restart_after_exit("on-failure", true, 0));
        assert!(!restart_after_exit("no", false, 0));
    }
}
