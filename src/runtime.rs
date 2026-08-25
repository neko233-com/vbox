#[cfg(windows)]
use crate::store::LayerRecord;
use crate::store::{ContainerRecord, ImageRecord};
use anyhow::{bail, Context, Result};
#[cfg(windows)]
use sha2::{Digest, Sha256};
use std::fs::OpenOptions;
#[cfg(windows)]
use std::io::Read;
use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Output, Stdio};

#[cfg(windows)]
pub(crate) fn configure_hidden_process(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    command.creation_flags(0x08000000); // CREATE_NO_WINDOW
}

#[cfg(not(windows))]
pub(crate) fn configure_hidden_process(_command: &mut Command) {}

#[derive(Debug, Clone)]
pub struct ContainerSpec;

impl ContainerSpec {
    pub fn resolve_command(
        image: &ImageRecord,
        entrypoint: Option<String>,
        command: Vec<String>,
    ) -> Result<Vec<String>> {
        Self::resolve_command_parts(image, entrypoint.map(|value| vec![value]), command)
    }

    pub fn resolve_command_parts(
        image: &ImageRecord,
        entrypoint: Option<Vec<String>>,
        command: Vec<String>,
    ) -> Result<Vec<String>> {
        let entrypoint = entrypoint.unwrap_or_else(|| image.entrypoint.clone());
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

#[cfg(windows)]
#[derive(serde::Serialize, serde::Deserialize)]
struct DetachedRunnerPayload {
    program: String,
    args: Vec<String>,
    stdin_script: String,
}

#[cfg(windows)]
pub fn run_detached_runner() -> Result<()> {
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input)?;
    let payload: DetachedRunnerPayload =
        serde_json::from_str(&input).context("invalid detached WSL runner payload")?;
    let mut command = Command::new(&payload.program);
    command
        .args(&payload.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    configure_hidden_process(&mut command);
    let mut child = command.spawn().context("starting detached WSL runner")?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(payload.stdin_script.as_bytes())?;
    }
    let status = child.wait()?;
    if !status.success() {
        bail!("detached WSL runner exited with status {status}");
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn run_detached_runner() -> Result<()> {
    bail!("detached WSL runner is only available on Windows")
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
            let mut status_command = Command::new("wsl.exe");
            status_command.arg("--status");
            configure_hidden_process(&mut status_command);
            let status = status_command.output();
            let mut distros_command = Command::new("wsl.exe");
            distros_command.args(["--list", "--quiet"]);
            configure_hidden_process(&mut distros_command);
            let distros = distros_command.output();
            let status_text = status.as_ref().map(wsl_status_text).unwrap_or_default();
            let available = status
                .as_ref()
                .map(|value| wsl_status_is_ready(value.status.success(), &status_text))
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
                "status": status_text,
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

        #[cfg(windows)]
        if self.record.image_os == "linux" {
            let proxy_pids = self.start_port_proxies()?;
            let _ = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.record.log_path)
                .with_context(|| format!("opening log {}", self.record.log_path.display()))?;
            let program = command.get_program().to_string_lossy().into_owned();
            let args = command
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect();
            let payload = DetachedRunnerPayload {
                program,
                args,
                stdin_script: stdin_script.unwrap_or_default(),
            };
            let payload = serde_json::to_vec(&payload)?;
            let executable = std::env::current_exe().context("locating vbox detached runner")?;
            use std::os::windows::process::CommandExt;
            let mut runner = Command::new(executable)
                .arg("__runner")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(0x08000008) // CREATE_NO_WINDOW | DETACHED_PROCESS
                .spawn()
                .context("starting vbox detached runner")?;
            if let Some(mut stdin) = runner.stdin.take() {
                if let Err(error) = stdin.write_all(&payload) {
                    let _ = Self::stop_pids(&proxy_pids);
                    return Err(error).context("sending detached WSL runner payload");
                }
            }
            return Ok(SpawnedProcess {
                child: runner,
                proxy_pids,
            });
        }
        let proxy_pids = self.start_port_proxies()?;
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.record.log_path)
            .with_context(|| format!("opening log {}", self.record.log_path.display()))?;
        let error_log = log.try_clone()?;
        command.stdin(if stdin_script.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        });
        #[cfg(windows)]
        if self.record.image_os == "linux" {
            // The WSL broker remains alive for the container lifetime. Its
            // stdout/stderr are redirected by the launcher script below so a
            // caller capturing `vbox run --detach` is not held open.
            command.stdout(Stdio::null()).stderr(Stdio::null());
        } else {
            command
                .stdout(Stdio::from(log))
                .stderr(Stdio::from(error_log));
        }
        #[cfg(not(windows))]
        command
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(error_log));
        match command.spawn() {
            Ok(mut child) => {
                if let Some(script) = stdin_script {
                    if let Some(mut stdin) = child.stdin.take() {
                        stdin
                            .write_all(script.as_bytes())
                            .context("writing WSL2 container launcher")?;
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
                        stdin.write_all(script.as_bytes())?;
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
            let mut command = Command::new("taskkill");
            command.args(["/PID", &pid.to_string(), "/T", "/F"]);
            configure_hidden_process(&mut command);
            let status = command.status().context("running taskkill")?;
            if !status.success() {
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

    pub fn remove_named_volume(name: &str) -> Result<()> {
        if name.is_empty()
            || !name
                .chars()
                .all(|value| value.is_ascii_alphanumeric() || value == '-' || value == '_')
        {
            bail!("invalid vbox named volume: {name}");
        }
        #[cfg(windows)]
        {
            let distro = wsl_distro()?;
            let path = format!("/var/lib/vbox/volumes/{name}");
            wsl_output(
                &distro,
                &["sh", "-c", &format!("rm -rf -- {}", sh_quote(&path))],
            )?;
        }
        #[cfg(not(windows))]
        let _ = name;
        Ok(())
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
            let mut command = Command::new("tasklist");
            command.args(["/FI", &format!("PID eq {pid}")]);
            configure_hidden_process(&mut command);
            let output = command.output();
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
        // The running container already owns its host port proxies. Starting
        // a second set for `docker exec` can bind-fail and, on Windows, make
        // cleanup target the live container's proxy process tree.
        if self.is_exec || !(cfg!(windows) && self.record.image_os == "linux") {
            return Ok(Vec::new());
        }
        #[cfg(windows)]
        let wsl_ip = wsl_ip(&wsl_distro()?)?;
        let mut pids = Vec::new();
        for mapping in &self.record.ports {
            #[cfg(windows)]
            let connect = format!("{wsl_ip}:{}", mapping.container);
            #[cfg(not(windows))]
            let connect = format!("127.0.0.1:{}", mapping.container);
            let executable = std::env::current_exe().context("locating vbox for port proxy")?;
            let mut command = Command::new(executable);
            command
                .args([
                    "__proxy",
                    "--listen",
                    &format!("127.0.0.1:{}", mapping.host),
                    "--connect",
                    &connect,
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            configure_hidden_process(&mut command);
            let mut child = command.spawn().with_context(|| {
                format!(
                    "starting port proxy for {}:{}",
                    mapping.host, mapping.container
                )
            })?;
            pids.push(child.id());
            // Keep proxy child detached from Rust ownership; PID persisted in container metadata.
            let _ = child.try_wait();
        }
        Ok(pids)
    }
}

#[cfg(windows)]
pub(crate) fn build_runtime_distro() -> Result<String> {
    wsl_distro()
}

#[cfg(not(windows))]
pub(crate) fn build_runtime_distro() -> Result<String> {
    bail!("Dockerfile builds currently require the native Linux runtime or WSL2")
}

#[cfg(windows)]
pub(crate) fn build_host_path(path: &Path) -> Result<String> {
    let distro = wsl_distro()?;
    windows_to_wsl_path(path, &wsl_mount_root(&distro)?)
}

#[cfg(not(windows))]
pub(crate) fn build_host_path(path: &Path) -> Result<String> {
    Ok(path.to_string_lossy().into_owned())
}

#[cfg(windows)]
pub(crate) fn build_prepare_image_rootfs(
    distro: &str,
    image: &ImageRecord,
    destination: &str,
) -> Result<()> {
    let mount_root = wsl_mount_root(distro)?;
    let mut script = String::from("set -eu\n");
    script.push_str(&format!(
        "root={}\nrm -rf -- \"$root\"\nmkdir -p \"$root\"\n",
        sh_quote(destination)
    ));
    script.push_str("process_whiteouts() {\n");
    script.push_str("  layer=$1; root=$2\n");
    script.push_str("  find \"$layer\" -type f -name '.wh..wh..opq' -exec sh -c 'for marker do dir=\\${marker%/*}; find \"$dir\" -mindepth 1 -maxdepth 1 -exec rm -rf -- {} \\; ; rm -f -- \"$marker\"; done' sh {} \\;\n");
    script.push_str("  find \"$layer\" -type f -name '.wh.*' ! -name '.wh..wh..opq' -exec sh -c 'root=$1; layer=$2; shift 2; for marker do dir=\\${marker%/*}; base=\\${marker##*/}; name=\\${base#.wh.}; rel=\\${dir#\"$layer\"}; rel=\\${rel#/}; target=\"$root\"; [ -n \"$rel\" ] && target=\"$target/$rel\"; rm -rf -- \"$target/$name\"; rm -f -- \"$marker\"; done' sh \"$root\" \"$layer\" {} \\;\n");
    script.push_str("}\n");
    for layer in &image.layers {
        let blob = windows_to_wsl_path(&layer.blob, &mount_root)?;
        script.push_str("layer=$(mktemp -d /tmp/vbox-build-layer.XXXXXX)\n");
        script.push_str(&format!("blob={}\n", sh_quote(&blob)));
        script.push_str(&format!(
            "case {} in *gzip*) gzip -dc \"$blob\" | tar -xpf - -C \"$layer\" ;; *zstd*) zstd -dc \"$blob\" | tar -xpf - -C \"$layer\" ;; *) tar -xpf \"$blob\" -C \"$layer\" ;; esac\n",
            sh_quote(&layer.media_type)
        ));
        script.push_str("process_whiteouts \"$layer\" \"$root\"\ncp -a \"$layer/.\" \"$root/\"\nrm -rf -- \"$layer\"\n");
    }
    run_wsl_script(distro, &script)
}

#[cfg(not(windows))]
pub(crate) fn build_prepare_image_rootfs(
    _distro: &str,
    _image: &ImageRecord,
    _destination: &str,
) -> Result<()> {
    bail!("Dockerfile builds currently require WSL2 on this platform")
}

#[cfg(windows)]
pub(crate) fn build_copy(
    distro: &str,
    source: &str,
    rootfs: &str,
    destination: &str,
    excludes: &[String],
) -> Result<()> {
    let target = format!("{}{}", rootfs.trim_end_matches('/'), destination);
    let mut script = format!(
        "set -eu\nsrc={}\ntarget={}\n",
        sh_quote(source),
        sh_quote(&target)
    );
    if excludes.is_empty() {
        script.push_str(
            "if [ -d \"$src\" ]; then mkdir -p \"$target\"; cp -a \"$src/.\" \"$target/\"; \
             elif [ -d \"$target\" ]; then cp -a \"$src\" \"$target/\"; \
             else case \"$target\" in */|*/.) mkdir -p \"$target\"; cp -a \"$src\" \"$target/\" ;; \
             *) mkdir -p \"$(dirname \"$target\")\"; cp -a \"$src\" \"$target\" ;; esac; fi\n",
        );
    } else {
        script.push_str("mkdir -p \"$target\"\n");
        script.push_str("tar -C \"$src\"");
        for exclude in excludes {
            script.push_str(&format!(" --exclude={}", sh_quote(exclude)));
        }
        script.push_str(" -cf - . | tar -C \"$target\" -xpf -\n");
    }
    run_wsl_script(distro, &script)
}

#[cfg(not(windows))]
pub(crate) fn build_copy(
    _distro: &str,
    _source: &str,
    _rootfs: &str,
    _destination: &str,
    _excludes: &[String],
) -> Result<()> {
    bail!("Dockerfile builds currently require WSL2 on this platform")
}

#[derive(Debug, Clone)]
pub(crate) struct BuildMount {
    pub source: String,
    pub target: String,
    pub read_only: bool,
    pub create_source: bool,
}

#[cfg(windows)]
pub(crate) fn build_run(
    distro: &str,
    rootfs: &str,
    command: &str,
    workdir: &str,
    env: &[String],
    bind_mounts: &[BuildMount],
) -> Result<()> {
    let mut script = String::from("set -eu\n");
    script.push_str(&format!("root={}\n", sh_quote(rootfs)));
    let network_target = format!("{rootfs}/etc/resolv.conf");
    let network_backup = format!("{rootfs}/etc/.vbox-resolv-backup");
    let network_link = format!("{rootfs}/etc/.vbox-resolv-link");
    let dev_target = format!("{rootfs}/dev");
    script.push_str("cleanup() {\n");
    script.push_str(&format!(
        "  umount -l -- {} 2>/dev/null || true\n  rm -f -- {}\n  if [ -f {} ]; then mv -- {} {}; elif [ -f {} ]; then link=$(cat {}); ln -s \"$link\" {}; fi\n",
        sh_quote(&network_target),
        sh_quote(&network_target),
        sh_quote(&network_backup),
        sh_quote(&network_backup),
        sh_quote(&network_target),
        sh_quote(&network_link),
        sh_quote(&network_link),
        sh_quote(&network_target),
    ));
    script.push_str(&format!(
        "  umount -l -- {} 2>/dev/null || true\n",
        sh_quote(&format!("{rootfs}/proc"))
    ));
    script.push_str(&format!(
        "  umount -R -l -- {} 2>/dev/null || true\n",
        sh_quote(&dev_target)
    ));
    for mount in bind_mounts {
        let target = format!("{}{}", rootfs.trim_end_matches('/'), mount.target);
        script.push_str(&format!(
            "  umount -l -- {} 2>/dev/null || true\n",
            sh_quote(&target)
        ));
    }
    script.push_str("  :\n}\ntrap cleanup EXIT\n");
    script.push_str(&format!(
        "mkdir -p {}\nif [ -L {} ]; then readlink {} > {}; elif [ -f {} ]; then cp -a {} {}; fi\nrm -f {}\n: > {}\nmount --bind /etc/resolv.conf {}\n",
        sh_quote(&format!("{rootfs}/etc")),
        sh_quote(&network_target),
        sh_quote(&network_target),
        sh_quote(&network_link),
        sh_quote(&network_target),
        sh_quote(&network_target),
        sh_quote(&network_backup),
        sh_quote(&network_target),
        sh_quote(&network_target),
        sh_quote(&network_target),
    ));
    script.push_str(&format!(
        "mkdir -p {}\nmount -t proc proc {}\n",
        sh_quote(&format!("{rootfs}/proc")),
        sh_quote(&format!("{rootfs}/proc"))
    ));
    script.push_str(&format!(
        "mkdir -p {}\nmount --rbind /dev {}\nmount --make-rslave {}\n",
        sh_quote(&dev_target),
        sh_quote(&dev_target),
        sh_quote(&dev_target)
    ));
    for mount in bind_mounts {
        let target = format!("{}{}", rootfs.trim_end_matches('/'), mount.target);
        if mount.create_source {
            script.push_str(&format!("mkdir -p {}\n", sh_quote(&mount.source)));
        }
        script.push_str(&format!(
            "mkdir -p {}\nmount --bind {} {}\n",
            sh_quote(&target),
            sh_quote(&mount.source),
            sh_quote(&target)
        ));
        if mount.read_only {
            script.push_str(&format!("mount -o remount,bind,ro {}\n", sh_quote(&target)));
        }
    }
    script.push_str(&format!(
        "mkdir -p {}\n",
        sh_quote(&format!("{}{}", rootfs.trim_end_matches('/'), workdir))
    ));
    let mut inner = format!("cd {}", sh_quote(workdir));
    for value in env {
        let Some((key, value)) = value.split_once('=') else {
            bail!("invalid build environment variable: {value}");
        };
        inner.push_str(&format!(" && export {}={}", key, sh_quote(value)));
    }
    inner.push_str(" && ");
    inner.push_str(command);
    script.push_str(&format!(
        "chroot {} /bin/sh -c {}\n",
        sh_quote(rootfs),
        sh_quote(&inner)
    ));
    run_wsl_script(distro, &script)
        .with_context(|| format!("executing Dockerfile RUN command: {command}"))
}

#[cfg(not(windows))]
pub(crate) fn build_run(
    _distro: &str,
    _rootfs: &str,
    _command: &str,
    _workdir: &str,
    _env: &[String],
    _bind_mounts: &[BuildMount],
) -> Result<()> {
    bail!("Dockerfile builds currently require WSL2 on this platform")
}

#[cfg(windows)]
pub(crate) fn build_archive(distro: &str, rootfs: &str, archive: &Path) -> Result<()> {
    let mount_root = wsl_mount_root(distro)?;
    let archive = windows_to_wsl_path(archive, &mount_root)?;
    let script = format!(
        "set -eu\nmkdir -p $(dirname {})\ntar --numeric-owner -C {} -cf {} .\n",
        sh_quote(&archive),
        sh_quote(rootfs),
        sh_quote(&archive)
    );
    run_wsl_script(distro, &script)
}

#[cfg(not(windows))]
pub(crate) fn build_archive(_distro: &str, _rootfs: &str, _archive: &Path) -> Result<()> {
    bail!("Dockerfile builds currently require WSL2 on this platform")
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
        let distro = wsl_distro()?;
        let mount_root = wsl_mount_root(&distro)?;
        let rootfs = if self.is_exec {
            // `exec` targets an already-running container. Preparing or
            // replacing its rootfs would race its live mount namespace.
            format!("/var/lib/vbox/containers/{}/rootfs", self.record.id)
        } else {
            self.prepare_wsl_rootfs()?.1
        };
        let mut command = Command::new("wsl.exe");
        configure_hidden_process(&mut command);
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
        let log_path = windows_to_wsl_path(&self.record.log_path, &mount_root)?;
        let mut volume_setup = String::new();
        let mut volume_cleanup = String::new();
        // An exec shares the live container rootfs and its mount namespace in
        // the managed WSL distro. Re-mounting device or volume paths here can
        // race the running container and leaves busy mounts behind.
        if !self.is_exec && !self.record.volumes.is_empty() {
            for volume in &self.record.volumes {
                let (host, host_setup) =
                    if let Some(name) = volume.host.strip_prefix("vbox-volume://") {
                        if name.is_empty()
                            || !name.chars().all(|value| {
                                value.is_ascii_alphanumeric() || value == '-' || value == '_'
                            })
                        {
                            bail!("invalid vbox named volume: {}", volume.host);
                        }
                        (
                            format!("/var/lib/vbox/volumes/{name}"),
                            format!(
                                "mkdir -p {}\n",
                                sh_quote(&format!("/var/lib/vbox/volumes/{name}"))
                            ),
                        )
                    } else {
                        (
                            windows_to_wsl_path(Path::new(&volume.host), &mount_root)?,
                            String::new(),
                        )
                    };
                let target = format!("{}{container}", rootfs, container = volume.container);
                volume_setup.push_str(&format!(
                    "{host_setup}if [ -d {host} ]; then mkdir -p {target}; else mkdir -p $(dirname {target}); touch {target}; fi\nmount --bind {host} {target}\n",
                    host_setup = host_setup,
                    host = sh_quote(&host),
                    target = sh_quote(&target),
                ));
                if volume.read_only {
                    volume_setup.push_str(&format!(
                        "mount -o remount,bind,ro {target}\n",
                        target = sh_quote(&target),
                    ));
                }
                volume_cleanup.push_str(&format!(
                    "  umount -l -- {target} 2>/dev/null || true\n",
                    target = sh_quote(&target),
                ));
            }
        }
        let proc_target = format!("{rootfs}/proc");
        let dev_target = format!("{rootfs}/dev");
        let (runtime_setup, runtime_cleanup) = if self.is_exec {
            (String::new(), String::new())
        } else {
            (
                format!(
                    "mkdir -p {proc} {dev}/pts {dev}/shm\nmount -t proc proc {proc}\nfor device in null zero random urandom tty; do rm -rf {dev}/$device; touch {dev}/$device; mount --bind /dev/$device {dev}/$device; done\nrm -rf {dev}/pts; mkdir -p {dev}/pts; mount --bind /dev/pts {dev}/pts\nrm -rf {dev}/shm; mkdir -p {dev}/shm; mount -t tmpfs tmpfs {dev}/shm\nrm -rf {dev}/ptmx; ln -s pts/ptmx {dev}/ptmx\n",
                    proc = sh_quote(&proc_target),
                    dev = sh_quote(&dev_target),
                ),
                format!(
                    "cleanup() {{\n  umount -l -- {dev}/shm 2>/dev/null || true\n  umount -l -- {dev}/pts 2>/dev/null || true\n  for device in null zero random urandom tty; do umount -l -- {dev}/$device 2>/dev/null || true; done\n  umount -l -- {proc} 2>/dev/null || true\n{volume_cleanup}}}\ntrap cleanup EXIT\n",
                    proc = sh_quote(&proc_target),
                    dev = sh_quote(&dev_target),
                    volume_cleanup = volume_cleanup
                ),
            )
        };
        let command_prefix = if self.record.volumes.is_empty() || !self.is_exec {
            "exec"
        } else {
            ""
        };
        let invocation = invocation.replacen("exec", command_prefix, 1);
        let user_setup = if let Some(user) = &self.record.user {
            format!(
                "requested_user={}\nrun_user=${{requested_user%%:*}}\n",
                sh_quote(user)
            )
        } else {
            "requested_user=\nrun_user=\n".into()
        };
        let run_container = format!(
            "run_container() {{ if [ -n \"$run_user\" ]; then chroot {} /bin/su -mp -s /bin/sh -c \"$1\" \"$run_user\"; else chroot {} /bin/sh -c \"$1\"; fi; }}\n",
            sh_quote(&rootfs),
            sh_quote(&rootfs)
        );
        let script = if self.is_exec {
            format!(
                "set -eu\n{runtime_setup}{runtime_cleanup}{volume_setup}{user_setup}{run_container}run_container {inner}\n",
                inner = sh_quote(&invocation),
                volume_setup = volume_setup,
                runtime_setup = runtime_setup,
                runtime_cleanup = runtime_cleanup,
                user_setup = user_setup,
                run_container = run_container,
            )
        } else {
            let log_redirect = if self.capture_output {
                format!(" > {} 2>&1", sh_quote(&log_path))
            } else {
                String::new()
            };
            format!(
                "set -eu\n{runtime_setup}{runtime_cleanup}{volume_setup}{user_setup}{run_container}mkdir -p {dir}\nrm -f {pid}\n(run_container {inner}){log_redirect} &\npid=$!\nprintf '%s\\n' \"$pid\" > {pid}\nwait \"$pid\"\n",
                dir = sh_quote(&container_dir),
                pid = sh_quote(&pid_file),
                inner = sh_quote(&invocation),
                log_redirect = log_redirect,
                volume_setup = volume_setup,
                runtime_setup = runtime_setup,
                runtime_cleanup = runtime_cleanup,
                user_setup = user_setup,
                run_container = run_container,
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
        let image_id = safe_component(&image_rootfs_cache_key(
            &self.record.image_digest,
            &self.record.image_layers,
        ));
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
    let script = wsl_process_cleanup_script(&record.id, &pid_file, &legacy_pid_file);
    if let Err(error) = run_wsl_script(&distro, &script) {
        eprintln!(
            "warning: failed to stop WSL2 container {}: {error:#}",
            record.id
        );
    }
}

#[cfg(windows)]
fn wsl_process_cleanup_script(container_id: &str, pid_file: &str, legacy_pid_file: &str) -> String {
    let container_dir = format!("/var/lib/vbox/containers/{container_id}");
    format!(
        "kill_tree() {{ local signal=$1 target=$2 child; children=$(pgrep -P \"$target\" 2>/dev/null || true); for child in $children; do kill_tree \"$signal\" \"$child\"; done; kill -$signal \"$target\" 2>/dev/null || true; }}; kill_by_cwd() {{ local signal=$1 proc pid cwd; for proc in /proc/[0-9]*; do pid=${{proc#/proc/}}; [ \"$pid\" = \"$$\" ] && continue; cwd=$(readlink \"$proc/cwd\" 2>/dev/null || true); case \"$cwd\" in {dir}|{dir}/*|{dir}*' (deleted)') kill_tree \"$signal\" \"$pid\" ;; esac; done; }}; pid_file={pid}; [ -s \"$pid_file\" ] || pid_file={legacy}; if [ -s \"$pid_file\" ]; then pid=$(cat \"$pid_file\"); case \"$pid\" in ''|*[!0-9]*) ;; *) kill_tree TERM \"$pid\"; esac; fi; kill_by_cwd TERM; sleep 1; if [ -s \"$pid_file\" ]; then pid=$(cat \"$pid_file\"); case \"$pid\" in ''|*[!0-9]*) ;; *) kill_tree KILL \"$pid\"; esac; fi; kill_by_cwd KILL; rm -f -- \"$pid_file\"",
        dir = sh_quote(&container_dir),
        pid = sh_quote(pid_file),
        legacy = sh_quote(legacy_pid_file),
    )
}

#[cfg(windows)]
fn wsl_distro() -> Result<String> {
    if let Ok(value) = std::env::var("VBOX_WSL_DISTRO") {
        if !value.trim().is_empty() {
            return Ok(value);
        }
    }
    let mut status_command = Command::new("wsl.exe");
    status_command.arg("--status");
    configure_hidden_process(&mut status_command);
    let status = status_command.output().context("checking WSL2 status")?;
    let status_text = wsl_status_text(&status);
    if !wsl_status_is_ready(status.status.success(), &status_text) {
        bail!(
            "WSL2 is not ready; reboot Windows after enabling WSL2/VirtualMachinePlatform or use Windows-native images. Status: {}",
            status_text.trim()
        );
    }
    let mut list_command = Command::new("wsl.exe");
    list_command.args(["--list", "--quiet"]);
    configure_hidden_process(&mut list_command);
    let output = list_command
        .output()
        .context("checking WSL2 distributions")?;
    if !output.status.success() {
        bail!(
            "WSL2 distributions are unavailable; install/enable WSL2 or use Windows-native images"
        );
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
fn wsl_status_text(output: &Output) -> String {
    let stdout = decode_wsl_output(&output.stdout);
    let stderr = decode_wsl_output(&output.stderr);
    if stderr.trim().is_empty() {
        stdout
    } else if stdout.trim().is_empty() {
        stderr
    } else {
        format!("{stdout}\n{stderr}")
    }
}

#[cfg(windows)]
fn wsl_status_is_ready(success: bool, status: &str) -> bool {
    if !success {
        return false;
    }
    let status = status.to_ascii_lowercase();
    ![
        "wsl2 could not start",
        "wsl2 cannot start",
        "wsl2 is not running",
        "virtualization is not enabled",
        "virtual machine platform",
        "wsl2 无法启动",
        "未启用虚拟化",
    ]
    .iter()
    .any(|marker| status.contains(marker))
}

#[cfg(windows)]
fn install_managed_wsl_distro() -> Result<()> {
    const DISTRO: &str = "vbox-runtime";
    const ARCHIVE: &str = "alpine-minirootfs-3.24.1-x86_64.tar.gz";
    let base = dirs::data_local_dir()
        .context("cannot resolve Windows local application data directory")?
        .join("vbox")
        .join("runtime");
    std::fs::create_dir_all(&base)?;
    let archive_path = base.join(ARCHIVE);
    let url =
        format!("https://dl-cdn.alpinelinux.org/alpine/latest-stable/releases/x86_64/{ARCHIVE}");
    if !archive_path.exists() {
        let response = reqwest::blocking::get(&url)
            .context("downloading managed Linux runtime")?
            .error_for_status()?;
        std::fs::write(&archive_path, response.bytes()?)?;
    }
    let expected = reqwest::blocking::get(format!("{url}.sha256"))?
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
    if actual != expected {
        bail!(
            "managed Linux runtime checksum mismatch; delete {} and retry",
            archive_path.display()
        );
    }
    let distro_dir = base.join("distro");
    std::fs::create_dir_all(&distro_dir)?;
    let mut import_command = Command::new("wsl.exe");
    import_command.args([
        "--import",
        DISTRO,
        &distro_dir.to_string_lossy(),
        &archive_path.to_string_lossy(),
        "--version",
        "2",
    ]);
    configure_hidden_process(&mut import_command);
    let status = import_command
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
    let mut command = Command::new("wsl.exe");
    command
        .args(["-d", distro, "--user", "root", "--"])
        .args(args);
    configure_hidden_process(&mut command);
    let output = command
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
    // WSL can briefly lose the service socket while a large build is under load.
    const MAX_ATTEMPTS: usize = 6;
    for attempt in 0..MAX_ATTEMPTS {
        let mut command = Command::new("wsl.exe");
        command
            .args(["-d", distro, "--user", "root", "--", "sh", "-s"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        configure_hidden_process(&mut command);
        let mut child = command
            .spawn()
            .with_context(|| format!("starting WSL2 script in {distro}"))?;
        child
            .stdin
            .take()
            .context("opening WSL2 script stdin")?
            .write_all(script.as_bytes())?;
        let output = child.wait_with_output()?;
        if output.status.success() {
            return Ok(());
        }
        if attempt + 1 < MAX_ATTEMPTS && is_transient_wsl_service_error(&output.stderr) {
            let delay = 2_u64 << attempt.min(4);
            std::thread::sleep(std::time::Duration::from_secs(delay));
            continue;
        }
        bail!(
            "WSL2 rootfs setup failed: {}{}",
            decode_wsl_output(&output.stderr).trim(),
            if output.stdout.is_empty() {
                String::new()
            } else {
                format!("\n{}", decode_wsl_output(&output.stdout).trim())
            }
        );
    }
    unreachable!("the WSL2 script retry loop always returns or fails")
}

#[cfg(windows)]
fn is_transient_wsl_service_error(stderr: &[u8]) -> bool {
    let message = decode_wsl_output(stderr);
    message.contains("Wsl/Service/0x8007274c")
}

#[cfg(windows)]
fn windows_to_wsl_path(path: &Path, mount_root: &str) -> Result<String> {
    let raw = path
        .to_string_lossy()
        .replace('\\', "/")
        .trim_start_matches("//?/")
        .to_owned();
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
fn image_rootfs_cache_key(image_digest: &str, layers: &[LayerRecord]) -> String {
    let mut key = image_digest.to_owned();
    for layer in layers {
        key.push(':');
        key.push_str(&layer.digest);
    }
    key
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
            user: None,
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

    #[cfg(windows)]
    #[test]
    fn reports_wsl_not_ready_when_virtualization_is_pending() {
        assert!(!super::wsl_status_is_ready(
            true,
            "WSL2 cannot start because virtualization is not enabled"
        ));
        assert!(!super::wsl_status_is_ready(
            true,
            "WSL2 无法启动，因为此计算机上未启用虚拟化"
        ));
    }

    #[cfg(windows)]
    #[test]
    fn accepts_ready_wsl_status() {
        assert!(super::wsl_status_is_ready(true, "Default Version: 2"));
    }

    #[cfg(windows)]
    #[test]
    fn cleanup_script_catches_daemonized_processes() {
        let script = super::wsl_process_cleanup_script(
            "container-id",
            "/var/lib/vbox/containers/container-id/pid",
            "/var/lib/vbox/containers/container-id/rootfs/run/vbox.pid",
        );
        assert!(script.contains("kill_by_cwd"));
        assert!(script.contains("/var/lib/vbox/containers/container-id"));
        assert!(script.contains("(deleted)"));
        assert!(script.contains("kill_by_cwd KILL"));
    }

    #[cfg(windows)]
    #[test]
    fn retries_only_transient_wsl_service_disconnects() {
        assert!(super::is_transient_wsl_service_error(
            b"Wsl/Service/0x8007274c"
        ));
        assert!(!super::is_transient_wsl_service_error(
            b"command exited with status 1"
        ));
    }

    #[cfg(windows)]
    #[test]
    fn image_rootfs_cache_key_includes_layer_content() {
        let first = super::LayerRecord {
            digest: "sha256:first".into(),
            media_type: "application/vnd.docker.image.rootfs.diff.tar".into(),
            size: 1,
            blob: PathBuf::from("first"),
        };
        let second = super::LayerRecord {
            digest: "sha256:second".into(),
            media_type: first.media_type.clone(),
            size: 2,
            blob: PathBuf::from("second"),
        };

        assert_ne!(
            super::image_rootfs_cache_key("sha256:config", &[first]),
            super::image_rootfs_cache_key("sha256:config", &[second])
        );
    }
}
