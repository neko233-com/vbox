use crate::store::{ContainerRecord, ImageRecord};
use anyhow::{bail, Context, Result};
use std::fs::OpenOptions;
use std::process::{Child, Command, ExitStatus, Stdio};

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
        })
    }

    pub fn description() -> &'static str {
        if cfg!(target_os = "windows") {
            "native process runner (Windows); Linux images require Linux host"
        } else {
            "native process runner; Linux images use chroot when host matches"
        }
    }

    pub fn is_cross_os(&self) -> Result<bool> {
        let host_os = if cfg!(target_os = "windows") {
            "windows"
        } else if cfg!(target_os = "macos") {
            "darwin"
        } else {
            "linux"
        };
        Ok(!self.record.image_os.is_empty() && self.record.image_os != host_os)
    }

    pub fn spawn_detached(&self) -> Result<Child> {
        let mut command = self.build_command()?;
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.record.log_path)
            .with_context(|| format!("opening log {}", self.record.log_path.display()))?;
        let error_log = log.try_clone()?;
        command
            .stdin(Stdio::null())
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(error_log));
        command.spawn().context("starting detached container")
    }

    pub fn run_foreground(&self) -> Result<ExitStatus> {
        let mut command = self.build_command()?;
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
        command.status().context("running container")
    }

    pub fn stop_pid(pid: u32) -> Result<()> {
        #[cfg(windows)]
        {
            let status = Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .status()
                .context("running taskkill")?;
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

    fn build_command(&self) -> Result<Command> {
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
        Ok(command)
    }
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
