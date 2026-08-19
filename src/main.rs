mod registry;
mod runtime;
mod store;

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};
use registry::{ImageReference, RegistryClient};
use runtime::{ContainerSpec, Runtime};
use store::{ContainerRecord, ImageRecord, Store};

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
    /// Pull an image from any Docker Registry v2 / OCI registry.
    Pull { image: String },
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
}

#[derive(Args, Debug, Clone)]
struct ContainerArgs {
    /// Run in background.
    #[arg(short = 'd', long)]
    detach: bool,
    /// Assign a name.
    #[arg(long)]
    name: Option<String>,
    /// Set environment variable (KEY=VALUE).
    #[arg(short = 'e', long = "env", value_name = "KEY=VALUE")]
    env: Vec<String>,
    /// Override image entrypoint.
    #[arg(long)]
    entrypoint: Option<String>,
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

fn run() -> Result<()> {
    let cli = Cli::parse();
    let store = Store::open()?;

    match cli.command {
        Command::Info => info(&store),
        Command::Pull { image } => pull(&store, &image),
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
    }
}

fn info(store: &Store) -> Result<()> {
    println!("Client: vbox {}", env!("CARGO_PKG_VERSION"));
    println!("OS: {}", std::env::consts::OS);
    println!("Arch: {}", std::env::consts::ARCH);
    println!("Data root: {}", store.root().display());
    println!("Runtime: {}", Runtime::description());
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
    let rootfs = store.prepare_rootfs(&image)?;
    let log_path = store.container_log_path(&name);
    let mut env = image.env.clone();
    env.extend(args.env);
    let mut record = ContainerRecord::new(
        &name,
        image.reference.clone(),
        image.digest.clone(),
        image.os.clone(),
        rootfs,
        command,
        env,
        image.workdir.clone(),
        log_path,
    );
    record.detach = args.detach;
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
        let child = Runtime::new(&record)?.spawn_detached()?;
        record.pid = Some(child.id());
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
        store.save_container(&record)?;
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
            record.status = "exited".into();
            record.pid = None;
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
    let pid = record
        .pid
        .with_context(|| "container has no running process")?;
    Runtime::stop_pid(pid)?;
    record.status = "exited".into();
    record.pid = None;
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
        Runtime::stop_pid(record.pid.context("running container has no pid")?)?;
    }
    store.remove_container(&record)?;
    println!("Removed {}", record.name);
    Ok(())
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
