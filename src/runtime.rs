use crate::store::{ContainerRecord, ImageRecord};
use anyhow::{bail, Context, Result};
#[cfg(windows)]
use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::fs;
use std::fs::OpenOptions;
use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Output, Stdio};

#[derive(Debug, Clone)]
pub struct ContainerSpec;

impl ContainerSpec {
    pub fn resolve_command(
        image: &ImageRecord,
        entrypoint: Option<String>,
        command: Vec<String>,
    ) -> Result<Vec<String>> {
        let entrypoint = entrypoint
            .map(|value| vec![value])
            .unwrap_or_else(|| image.entrypoint.clone());
        let command = if command.is_empty() {
            image.cmd.clone()
        } else {
            command
        };
        let mut result = entrypoint;
        result.extend(command);
        if result.is_empty() {
            bail!("image has no entrypoint or command; pass a command after image");
        }
        Ok(result)
    }
}

pub struct Runtime<'a> {
    record: &'a ContainerRecord,
    command: Vec<String>,
    capture_output: bool,
    is_exec: bool,
}

pub struct SpawnedProcess {
    pub child: Child,
    pub proxy_pids: Vec<u32>,
}

struct BuiltCommand {
    command: Command,
    stdin_script: Option<String>,
}

impl<'a> Runtime<'a> {
    pub fn new(record: &'a ContainerRecord) -> Result<Self> {
        if record.command.is_empty() {
            bail!("container has no command");
        }
        Ok(Self {
            record,
            command: record.command.clone(),
            capture_output: record.detach,
            is_exec: false,
        })
    }

    pub fn new_with_command(record: &'a ContainerRecord, command: Vec<String>) -> Result<Self> {
        if command.is_empty() {
            bail!("command cannot be empty");
        }
        Ok(Self {
            record,
            command,
            capture_output: false,
            is_exec: true,
        })
    }

    pub fn description() -> &'static str {
        if cfg!(target_os = "windows") {
            "Windows-native process runner; optional WSL2 backend for Linux images"
        } else {
            "native process runner; Linux images use chroot when host matches"
        }
    }

    pub fn diagnostics() -> serde_json::Value {
        let mut report = serde_json::json!({
            "backend": Self::description(),
            "host_os": std::env::consts::OS,
            "host_arch": std::env::consts::ARCH,
        });
        #[cfg(windows)]
        {
            let status = Command::new("wsl.exe").arg("--status").output();
            let distros = Command::new("wsl.exe").args(["--list", "--quiet"]).output();
            let available = status
                .as_ref()
                .map(|value| value.status.success())
                .unwrap_or(false);
            let distro_text = distros
                .as_ref()
                .ok()
                .filter(|value| value.status.success())
                .map(|value| decode_wsl_output(&value.stdout))
                .unwrap_or_default();
            report["wsl2"] = serde_json::json!({
                "available": available,
                "managed_distro": "vbox-runtime",
                "distros": distro_text.lines().map(str::trim).filter(|line| !line.is_empty()).collect::<Vec<_>>(),
                "status": status.map(|value| decode_wsl_output(&value.stdout)).unwrap_or_default(),
            });
        }
        #[cfg(not(windows))]
        {
            report["wsl2"] = serde_json::json!({ "available": false, "distros": [] });
        }
        report
    }

    pub fn is_cross_os(&self) -> Result<bool> {
        #[cfg(windows)]
        if self.record.image_os == "linux" {
            let _ = wsl_distro()?;
            return Ok(false);
        }
        let host_os = if cfg!(target_os = "windows") {
            "windows"
        } else if cfg!(target_os = "macos") {
            "darwin"
        } else {
            "linux"
        };
        Ok(!self.record.image_os.is_empty() && self.record.image_os != host_os)
    }

    pub fn spawn_detached(&self) -> Result<SpawnedProcess> {
        let BuiltCommand {
            mut command,
            stdin_script,
        } = self.build_command()?;
        let proxy_pids = self.start_port_proxies()?;
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.record.log_path)
            .with_context(|| format!("opening log {}", self.record.log_path.display()))?;
        let error_log = log.try_clone()?;
        command
            .stdin(if stdin_script.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(error_log));
        match command.spawn() {
            Ok(mut child) => {
                if let Some(script) = stdin_script {
                    if let Some(mut stdin) = child.stdin.take() {
                        if let Err(error) = stdin.write_all(script.as_bytes()) {
                            let _ = child.kill();
                            let _ = child.wait();
                            Self::stop_pids(&proxy_pids);
                            return Err(error).context("writing WSL2 container launcher");
                        }
                    }
                }
                Ok(SpawnedProcess { child, proxy_pids })
            }
            Err(error) => {
                for pid in &proxy_pids {
                    let _ = Self::stop_pid(*pid);
                }
                Err(error).context("starting detached container")
            }
        }
    }

    pub fn run_foreground(&self) -> Result<ExitStatus> {
        let BuiltCommand {
            mut command,
            stdin_script,
        } = self.build_command()?;
        let proxy_pids = self.start_port_proxies()?;
        if self.capture_output {
            let log = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.record.log_path)?;
            let error_log = log.try_clone()?;
            command
                .stdout(Stdio::from(log))
                .stderr(Stdio::from(error_log));
        }
        command.stdin(if stdin_script.is_some() {
            Stdio::piped()
        } else {
            Stdio::inherit()
        });
        let result = command
            .spawn()
            .and_then(|mut child| {
                if let Some(script) = stdin_script {
                    if let Some(mut stdin) = child.stdin.take() {
                        if let Err(error) = stdin.write_all(script.as_bytes()) {
                            let _ = child.kill();
                            let _ = child.wait();
                            return Err(error);
                        }
                    }
                }
                child.wait()
            })
            .context("running container");
        for pid in proxy_pids {
            let _ = Self::stop_pid(pid);
        }
        result
    }

    pub fn stop_pid(pid: u32) -> Result<()> {
        #[cfg(windows)]
        {
            if !Self::pid_running(pid) {
                return Ok(());
            }
            let output = Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .output()
                .context("running taskkill")?;
            if !output.status.success() && Self::pid_running(pid) {
                bail!("taskkill failed for pid {pid}");
            }
        }
        #[cfg(unix)]
        {
            let status = Command::new("kill")
                .args(["-TERM", &pid.to_string()])
                .status()
                .context("running kill")?;
            if !status.success() {
                bail!("kill failed for pid {pid}");
            }
        }
        Ok(())
    }

    pub fn stop_record(record: &ContainerRecord) -> Result<()> {
        #[cfg(windows)]
        if record.image_os == "linux" {
            stop_wsl_process(record);
        }
        if let Some(pid) = record.pid {
            if Self::pid_running(pid) {
                let _ = Self::stop_pid(pid);
            }
        }
        Self::stop_pids(&record.proxy_pids);
        Ok(())
    }

    pub fn remove_record_storage(record: &ContainerRecord) {
        #[cfg(windows)]
        if record.image_os == "linux" {
            if let Ok(distro) = wsl_distro() {
                let path = format!("/var/lib/vbox/containers/{}", record.id);
                let _ = wsl_output(
                    &distro,
                    &["sh", "-c", &format!("rm -rf -- {}", sh_quote(&path))],
                );
            }
        }
    }

    pub fn stop_pids(pids: &[u32]) {
        for pid in pids {
            if Self::pid_running(*pid) {
                let _ = Self::stop_pid(*pid);
            }
        }
    }

    pub fn pid_running(pid: u32) -> bool {
        #[cfg(windows)]
        {
            let output = Command::new("tasklist")
                .args(["/FI", &format!("PID eq {pid}")])
                .output();
            return output
                .map(|value| String::from_utf8_lossy(&value.stdout).contains(&pid.to_string()))
                .unwrap_or(false);
        }
        #[cfg(unix)]
        {
            return Command::new("kill")
                .args(["-0", &pid.to_string()])
                .status()
                .map(|value| value.success())
                .unwrap_or(false);
        }
        #[allow(unreachable_code)]
        false
    }

    pub fn pid_matches_current_executable(pid: u32) -> bool {
        let Ok(expected) = std::env::current_exe() else {
            return false;
        };
        #[cfg(windows)]
        {
            let Some(expected_name) = expected.file_name().and_then(|value| value.to_str()) else {
                return false;
            };
            let output = Command::new("tasklist")
                .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
                .output();
            return output
                .map(|value| {
                    String::from_utf8_lossy(&value.stdout).lines().any(|line| {
                        let fields: Vec<_> = line
                            .split(',')
                            .map(|field| field.trim_matches('"'))
                            .collect();
                        fields.len() >= 2
                            && fields[0].eq_ignore_ascii_case(expected_name)
                            && fields[1].parse::<u32>().ok() == Some(pid)
                    })
                })
                .unwrap_or(false);
        }
        #[cfg(unix)]
        {
            let expected = fs::canonicalize(expected).ok();
            let actual = fs::read_link(format!("/proc/{pid}/exe"))
                .ok()
                .and_then(|path| fs::canonicalize(path).ok());
            if expected.is_some() && expected == actual {
                return true;
            }
            let expected_name = expected
                .as_deref()
                .and_then(Path::file_name)
                .and_then(|value| value.to_str());
            let output = Command::new("ps")
                .args(["-p", &pid.to_string(), "-o", "comm="])
                .output();
            return expected_name.is_some_and(|name| {
                output
                    .map(|value| {
                        String::from_utf8_lossy(&value.stdout)
                            .trim()
                            .rsplit(['/', '\\'])
                            .next()
                            .is_some_and(|actual| actual == name)
                    })
                    .unwrap_or(false)
            });
        }
        #[allow(unreachable_code)]
        false
    }

    fn build_command(&self) -> Result<BuiltCommand> {
        #[cfg(windows)]
        if self.record.image_os == "linux" {
            return self.build_wsl_command();
        }
        let executable = &self.command[0];
        let use_chroot = cfg!(unix) && self.record.image_os == "linux";
        let mut command = if use_chroot {
            let program = resolve_rootfs_program(&self.record.rootfs, executable);
            let mut command = Command::new("chroot");
            command.arg(&self.record.rootfs).arg(program);
            command.args(&self.command[1..]);
            command
        } else if cfg!(unix) && executable.starts_with('/') {
            let path = self.record.rootfs.join(executable.trim_start_matches('/'));
            if path.exists() {
                let mut command = Command::new(path);
                command.args(&self.command[1..]);
                command
            } else {
                let mut command = Command::new(executable);
                command.args(&self.command[1..]);
                command
            }
        } else {
            let mut command = Command::new(executable);
            command.args(&self.command[1..]);
            command
        };
        for item in &self.record.env {
            let Some((key, value)) = item.split_once('=') else {
                bail!("invalid environment variable: {item}");
            };
            command.env(key, value);
        }
        if let Some(workdir) = &self.record.workdir {
            let path = if cfg!(unix) && workdir.starts_with('/') {
                self.record.rootfs.join(workdir.trim_start_matches('/'))
            } else {
                self.record.rootfs.join(workdir)
            };
            if path.exists() {
                command.current_dir(path);
            }
        } else if self.record.rootfs.exists() {
            command.current_dir(&self.record.rootfs);
        }
        Ok(BuiltCommand {
            command,
            stdin_script: None,
        })
    }

    fn start_port_proxies(&self) -> Result<Vec<u32>> {
        if !(cfg!(windows) && self.record.image_os == "linux") {
            return Ok(Vec::new());
        }
        #[cfg(windows)]
        let wsl_ip = wsl_ip(&wsl_distro()?)?;
        let mut pids = Vec::new();
        for mapping in &self.record.ports {
            if mapping.host == mapping.container {
                continue;
            }
            #[cfg(windows)]
            let connect = format!("{wsl_ip}:{}", mapping.container);
            #[cfg(not(windows))]
            let connect = format!("127.0.0.1:{}", mapping.container);
            let executable = std::env::current_exe().context("locating vbox for port proxy")?;
            let child = Command::new(executable)
                .args([
                    "__proxy",
                    "--listen",
                    &format!("127.0.0.1:{}", mapping.host),
                    "--connect",
                    &connect,
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            let mut child = match child {
                Ok(child) => child,
                Err(error) => {
                    Self::stop_pids(&pids);
                    return Err(error).with_context(|| {
                        format!(
                            "starting port proxy for {}:{}",
                            mapping.host, mapping.container
                        )
                    });
                }
            };
            pids.push(child.id());
            // Keep proxy child detached from Rust ownership; PID persisted in container metadata.
            let _ = child.try_wait();
        }
        Ok(pids)
    }
}

pub fn run_proxy(listen: &str, connect: &str) -> Result<()> {
    let listener = TcpListener::bind(listen).with_context(|| format!("binding proxy {listen}"))?;
    for stream in listener.incoming() {
        let stream = stream.context("accepting port proxy connection")?;
        let connect = connect.to_owned();
        std::thread::spawn(move || {
            let _ = proxy_connection(stream, &connect);
        });
    }
    Ok(())
}

fn proxy_connection(mut incoming: TcpStream, connect: &str) -> Result<()> {
    let mut outgoing = TcpStream::connect(connect)
        .with_context(|| format!("connecting proxy target {connect}"))?;
    let mut incoming_reader = incoming.try_clone()?;
    let mut outgoing_writer = outgoing.try_clone()?;
    let upstream = std::thread::spawn(move || {
        let _ = std::io::copy(&mut incoming_reader, &mut outgoing_writer);
        let _ = outgoing_writer.shutdown(std::net::Shutdown::Write);
    });
    let _ = std::io::copy(&mut outgoing, &mut incoming);
    let _ = incoming.shutdown(std::net::Shutdown::Write);
    let _ = upstream.join();
    Ok(())
}

#[cfg(windows)]
impl<'a> Runtime<'a> {
    fn build_wsl_command(&self) -> Result<BuiltCommand> {
        let (distro, rootfs) = self.prepare_wsl_rootfs()?;
        let mut command = Command::new("wsl.exe");
        command.args(["-d", &distro, "--user", "root", "--cd", "/", "--", "env"]);
        let mut has_path = false;
        for item in &self.record.env {
            if item
                .split_once('=')
                .map(|(key, _)| key == "PATH")
                .unwrap_or(false)
            {
                has_path = true;
            }
            command.arg(item);
        }
        if !has_path {
            command.arg("PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin");
        }
        let mut invocation = String::new();
        if let Some(workdir) = &self.record.workdir {
            invocation.push_str("cd ");
            invocation.push_str(&sh_quote(workdir));
            invocation.push_str(" && ");
        }
        invocation.push_str("exec");
        for arg in &self.command {
            invocation.push(' ');
            invocation.push_str(&sh_quote(arg));
        }
        let container_dir = format!("/var/lib/vbox/containers/{}", self.record.id);
        let pid_file = format!("{container_dir}/pid");
        let script = if self.is_exec {
            format!(
                "exec chroot {root} /bin/sh -c {inner}\n",
                root = sh_quote(&rootfs),
                inner = sh_quote(&invocation),
            )
        } else {
            format!(
                "set -eu\nmkdir -p {dir}\nrm -f {pid}\n(chroot {root} /bin/sh -c {inner}) &\npid=$!\nprintf '%s\\n' \"$pid\" > {pid}\nwait \"$pid\"\n",
                dir = sh_quote(&container_dir),
                pid = sh_quote(&pid_file),
                root = sh_quote(&rootfs),
                inner = sh_quote(&invocation),
            )
        };
        command.args(["sh", "-s"]).stdin(Stdio::piped());
        Ok(BuiltCommand {
            command,
            stdin_script: Some(script),
        })
    }

    fn prepare_wsl_rootfs(&self) -> Result<(String, String)> {
        let distro = wsl_distro()?;
        let mount_root = wsl_mount_root(&distro)?;
        let image_id = safe_component(&self.record.image_digest);
        let image_root = format!("/var/lib/vbox/images/{image_id}/rootfs");
        let image_ready = format!("/var/lib/vbox/images/{image_id}/.ready");
        let container_root = format!("/var/lib/vbox/containers/{}/rootfs", self.record.id);
        let container_ready = format!("/var/lib/vbox/containers/{}/.ready", self.record.id);
        let mut script = String::from("set -eu\n");
        script.push_str(&format!(
            "image_root={}\nimage_ready={}\ncontainer_root={}\ncontainer_ready={}\nmkdir -p \"$image_root\" \"$container_root\"\n",
            sh_quote(&image_root),
            sh_quote(&image_ready),
            sh_quote(&container_root),
            sh_quote(&container_ready)
        ));
        script.push_str("process_whiteouts() {\n");
        script.push_str("  layer=$1\n  root=$2\n");
        script.push_str("  find \"$layer\" -type f -name '.wh..wh..opq' -exec sh -c '\n");
        script.push_str("    for marker do dir=\\${marker%/*}; find \"$dir\" -mindepth 1 -maxdepth 1 -exec rm -rf -- {} \\; ; rm -f -- \"$marker\"; done\n");
        script.push_str("  ' sh {} \\;\n");
        script.push_str(
            "  find \"$layer\" -type f -name '.wh.*' ! -name '.wh..wh..opq' -exec sh -c '\n",
        );
        script.push_str("    root=$1; layer=$2; shift 2; for marker do dir=\\${marker%/*}; base=\\${marker##*/}; name=\\${base#.wh.}; rel=\\${dir#\"$layer\"}; rel=\\${rel#/}; target=\"$root\"; [ -n \"$rel\" ] && target=\"$target/$rel\"; rm -rf -- \"$target/$name\"; rm -f -- \"$marker\"; done\n");
        script.push_str("  ' sh \"$root\" \"$layer\" {} \\;\n}\n");
        script.push_str("if [ ! -f \"$image_ready\" ]; then\n  rm -rf \"$image_root\"; mkdir -p \"$image_root\"\n");
        for layer in &self.record.image_layers {
            let blob = windows_to_wsl_path(&layer.blob, &mount_root)?;
            script.push_str("  layer=$(mktemp -d /tmp/vbox-layer.XXXXXX)\n");
            script.push_str(&format!("  blob={}\n", sh_quote(&blob)));
            script.push_str(&format!("  case {} in\n", sh_quote(&layer.media_type)));
            script.push_str("    *gzip*) gzip -dc \"$blob\" | tar -xpf - -C \"$layer\" ;;\n");
            script.push_str("    *zstd*) zstd -dc \"$blob\" | tar -xpf - -C \"$layer\" ;;\n");
            script.push_str("    *) tar -xpf \"$blob\" -C \"$layer\" ;;\n  esac\n");
            script.push_str("  process_whiteouts \"$layer\" \"$image_root\"\n  cp -a \"$layer/.\" \"$image_root/\"\n  rm -rf \"$layer\"\n");
        }
        script.push_str("  touch \"$image_ready\"\nfi\n");
        script.push_str("if [ ! -f \"$container_ready\" ]; then rm -rf \"$container_root\"; mkdir -p \"$container_root\"; cp -a \"$image_root/.\" \"$container_root/\"; touch \"$container_ready\"; fi\n");
        run_wsl_script(&distro, &script)?;
        Ok((distro, container_root))
    }
}

#[cfg(windows)]
fn stop_wsl_process(record: &ContainerRecord) {
    let Ok(distro) = wsl_distro() else { return };
    let pid_file = format!("/var/lib/vbox/containers/{}/pid", record.id);
    let legacy_pid_file = format!("/var/lib/vbox/containers/{}/rootfs/run/vbox.pid", record.id);
    let script = format!(
        "pid_file={0}; [ -s \"$pid_file\" ] || pid_file={1}; if [ -s \"$pid_file\" ]; then pid=$(cat \"$pid_file\"); kill -TERM \"$pid\" 2>/dev/null || true; sleep 1; kill -KILL \"$pid\" 2>/dev/null || true; rm -f -- \"$pid_file\"; fi",
        sh_quote(&pid_file),
        sh_quote(&legacy_pid_file),
    );
    let _ = run_wsl_script(&distro, &script);
}

#[cfg(windows)]
fn wsl_distro() -> Result<String> {
    if let Ok(value) = std::env::var("VBOX_WSL_DISTRO") {
        if !value.trim().is_empty() {
            return Ok(value);
        }
    }
    let output = Command::new("wsl.exe")
        .args(["--list", "--quiet"])
        .output()
        .context("checking WSL2 distributions")?;
    if !output.status.success() {
        bail!("WSL2 unavailable; install/enable WSL2 or use Windows-native images");
    }
    let distros = decode_wsl_output(&output.stdout);
    if let Some(managed) = distros
        .lines()
        .map(str::trim)
        .find(|value| *value == "vbox-runtime")
    {
        return Ok(managed.to_owned());
    }
    install_managed_wsl_distro()?;
    Ok("vbox-runtime".into())
}

#[cfg(windows)]
fn install_managed_wsl_distro() -> Result<()> {
    const DISTRO: &str = "vbox-runtime";
    const ALPINE_RELEASE: &str = "v3.24";
    let archive = match std::env::consts::ARCH {
        "x86_64" => "alpine-minirootfs-3.24.1-x86_64.tar.gz",
        "aarch64" => "alpine-minirootfs-3.24.1-aarch64.tar.gz",
        architecture => {
            bail!("managed WSL2 runtime does not support Windows architecture {architecture}")
        }
    };
    let base = dirs::data_local_dir()
        .context("cannot resolve Windows local application data directory")?
        .join("vbox")
        .join("runtime");
    std::fs::create_dir_all(&base)?;
    let archive_path = base.join(archive);
    let url = format!(
        "https://dl-cdn.alpinelinux.org/alpine/{ALPINE_RELEASE}/releases/{}/{}",
        if std::env::consts::ARCH == "aarch64" {
            "aarch64"
        } else {
            "x86_64"
        },
        archive
    );
    if !archive_path.exists() {
        let client = reqwest::blocking::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(15))
            .timeout(std::time::Duration::from_secs(10 * 60))
            .user_agent(concat!("vbox/", env!("CARGO_PKG_VERSION")))
            .build()?;
        let response = client
            .get(&url)
            .send()
            .context("downloading managed Linux runtime")?
            .error_for_status()?;
        let temp = archive_path.with_extension("download");
        std::fs::write(&temp, response.bytes()?)?;
        if archive_path.exists() {
            std::fs::remove_file(&archive_path)?;
        }
        std::fs::rename(temp, &archive_path)?;
    }
    let expected = reqwest::blocking::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(15))
        .timeout(std::time::Duration::from_secs(60))
        .user_agent(concat!("vbox/", env!("CARGO_PKG_VERSION")))
        .build()?
        .get(format!("{url}.sha256"))
        .send()?
        .error_for_status()?
        .text()?;
    let expected = expected
        .split_whitespace()
        .next()
        .context("managed runtime checksum is empty")?;
    let mut file = std::fs::File::open(&archive_path)?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher)?;
    let actual = hex::encode(hasher.finalize());
    if !actual.eq_ignore_ascii_case(expected) {
        bail!(
            "managed Linux runtime checksum mismatch; delete {} and retry",
            archive_path.display()
        );
    }
    let distro_dir = base.join("distro");
    std::fs::create_dir_all(&distro_dir)?;
    let status = Command::new("wsl.exe")
        .args([
            "--import",
            DISTRO,
            &distro_dir.to_string_lossy(),
            &archive_path.to_string_lossy(),
            "--version",
            "2",
        ])
        .status()
        .context("importing managed WSL2 runtime")?;
    if !status.success() {
        bail!("managed WSL2 runtime import failed");
    }
    Ok(())
}

#[cfg(windows)]
fn wsl_mount_root(distro: &str) -> Result<String> {
    let output = wsl_output(
        distro,
        &[
            "sh",
            "-c",
            "if [ -d /mnt/host/c ]; then printf /mnt/host; else printf /mnt; fi",
        ],
    )?;
    Ok(decode_wsl_output(&output.stdout).trim().to_owned())
}

#[cfg(windows)]
fn wsl_ip(distro: &str) -> Result<String> {
    let output = wsl_output(distro, &["ip", "-4", "addr", "show", "eth0"])?;
    let text = decode_wsl_output(&output.stdout);
    text.lines()
        .find_map(|line| {
            let value = line.trim().strip_prefix("inet ")?;
            Some(value.split('/').next()?.to_owned())
        })
        .context("managed WSL2 runtime has no eth0 IPv4 address")
}

#[cfg(windows)]
fn wsl_output(distro: &str, args: &[&str]) -> Result<Output> {
    let output = Command::new("wsl.exe")
        .args(["-d", distro, "--user", "root", "--"])
        .args(args)
        .output()
        .with_context(|| format!("running command in WSL2 distro {distro}"))?;
    if !output.status.success() {
        bail!(
            "WSL2 command failed: {}",
            decode_wsl_output(&output.stderr).trim()
        );
    }
    Ok(output)
}

#[cfg(windows)]
fn run_wsl_script(distro: &str, script: &str) -> Result<()> {
    let mut child = Command::new("wsl.exe")
        .args(["-d", distro, "--user", "root", "--", "sh", "-s"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("starting WSL2 script in {distro}"))?;
    child
        .stdin
        .take()
        .context("opening WSL2 script stdin")?
        .write_all(script.as_bytes())?;
    let output = child.wait_with_output()?;
    if !output.status.success() {
        bail!(
            "WSL2 rootfs setup failed: {}",
            decode_wsl_output(&output.stderr).trim()
        );
    }
    Ok(())
}

#[cfg(windows)]
fn windows_to_wsl_path(path: &Path, mount_root: &str) -> Result<String> {
    let raw = path.to_string_lossy().replace('\\', "/");
    let bytes = raw.as_bytes();
    if bytes.len() < 3 || bytes[1] != b':' {
        bail!("cannot map Windows path into WSL2: {raw}");
    }
    let drive = (bytes[0] as char).to_ascii_lowercase();
    Ok(format!(
        "{mount_root}/{drive}/{}",
        raw[3..].trim_start_matches('/')
    ))
}

#[cfg(windows)]
fn decode_wsl_output(bytes: &[u8]) -> String {
    if bytes.len() >= 2 && bytes.chunks_exact(2).any(|pair| pair[1] == 0) {
        let units = bytes
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]));
        return String::from_utf16_lossy(&units.collect::<Vec<_>>());
    }
    String::from_utf8_lossy(bytes).into_owned()
}

#[cfg(windows)]
fn safe_component(value: &str) -> String {
    value
        .chars()
        .map(|value| {
            if value.is_ascii_alphanumeric() {
                value
            } else {
                '-'
            }
        })
        .collect()
}

#[cfg(windows)]
fn sh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

fn resolve_rootfs_program(rootfs: &std::path::Path, executable: &str) -> String {
    if executable.starts_with('/') {
        return executable.to_owned();
    }
    for directory in ["bin", "usr/bin", "sbin", "usr/sbin"] {
        if rootfs.join(directory).join(executable).exists() {
            return format!("/{directory}/{executable}");
        }
    }
    executable.to_owned()
}

#[cfg(test)]
mod tests {
    use super::ContainerSpec;
    use crate::store::ImageRecord;
    use std::path::PathBuf;

    fn image() -> ImageRecord {
        ImageRecord {
            reference: "local/test:latest".into(),
            digest: "sha256:test".into(),
            os: "linux".into(),
            architecture: "amd64".into(),
            config_digest: "sha256:config".into(),
            entrypoint: vec!["/bin/sh".into()],
            cmd: vec!["-c".into(), "echo ok".into()],
            env: vec![],
            workdir: None,
            layers: vec![],
            size: 0,
            image_dir: PathBuf::from("."),
        }
    }

    #[test]
    fn command_keeps_entrypoint_when_command_overridden() {
        let result = ContainerSpec::resolve_command(&image(), None, vec!["echo".into()]).unwrap();
        assert_eq!(result, vec!["/bin/sh", "echo"]);
    }
}
