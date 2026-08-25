use crate::dockerfile::{Dockerfile, Instruction, RunMount};
use crate::registry::{ImageReference, Platform, RegistryClient};
use crate::runtime;
use crate::store::{ImageRecord, LayerRecord, Store};
use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::Path;

#[derive(Debug, Clone)]
struct StageState {
    rootfs: String,
    env: Vec<String>,
    workdir: String,
    entrypoint: Vec<String>,
    cmd: Vec<String>,
    user: Option<String>,
    image_os: String,
    architecture: String,
}

pub fn build(
    store: &Store,
    context: &Path,
    dockerfile_path: &Path,
    tag: &str,
    build_args: &[String],
) -> Result<ImageRecord> {
    build_with_platform(store, context, dockerfile_path, tag, build_args, None)
}

pub fn build_with_platform(
    store: &Store,
    context: &Path,
    dockerfile_path: &Path,
    tag: &str,
    build_args: &[String],
    platform: Option<&str>,
) -> Result<ImageRecord> {
    let platform = platform.map(Platform::parse).transpose()?;
    let dockerfile = Dockerfile::parse(dockerfile_path)?;
    let context = context
        .canonicalize()
        .with_context(|| format!("resolving build context {}", context.display()))?;
    let dockerfile_path = dockerfile_path
        .canonicalize()
        .with_context(|| format!("resolving Dockerfile {}", dockerfile_path.display()))?;
    let mut args = parse_build_args(build_args);
    for (name, default) in &dockerfile.global_args {
        if !args.contains_key(name) {
            if let Some(default) = default {
                args.insert(name.clone(), default.clone());
            }
        }
    }
    let distro = runtime::build_runtime_distro()?;
    let build_id = uuid::Uuid::new_v4().simple().to_string();
    let build_root = store.root().join("build").join(&build_id);
    fs::create_dir_all(&build_root)?;
    fs::write(build_root.join(".active"), std::process::id().to_string())?;
    let result = build_stages(
        store,
        &dockerfile,
        &context,
        &dockerfile_path,
        tag,
        &distro,
        &build_id,
        &build_root,
        &mut args,
        platform.as_ref(),
    );
    let _ = fs::remove_file(build_root.join(".active"));
    let _ = fs::remove_dir_all(&build_root);
    result
}

fn build_stages(
    store: &Store,
    dockerfile: &Dockerfile,
    context: &Path,
    dockerfile_path: &Path,
    tag: &str,
    distro: &str,
    build_id: &str,
    build_root: &Path,
    args: &mut HashMap<String, String>,
    platform: Option<&Platform>,
) -> Result<ImageRecord> {
    let mut stages = HashMap::<String, StageState>::new();
    let mut final_state = None;
    for (index, stage) in dockerfile.stages.iter().enumerate() {
        let base_name = substitute(&stage.base, args);
        let base = if let Some(previous) = stages.get(&base_name.to_ascii_lowercase()) {
            previous.clone()
        } else {
            let reference = ImageReference::parse(&base_name)?;
            let image = ensure_image(store, &reference, platform)?;
            let rootfs = format!("/var/lib/vbox/build/{build_id}/stage-{index}/rootfs");
            runtime::build_prepare_image_rootfs(distro, &image, &rootfs)?;
            StageState {
                rootfs,
                env: image.env,
                workdir: image.workdir.unwrap_or_else(|| "/".into()),
                entrypoint: image.entrypoint,
                cmd: image.cmd,
                user: image.user,
                image_os: image.os,
                architecture: image.architecture,
            }
        };
        let mut state = base;
        for instruction in &stage.instructions {
            apply_instruction(
                instruction,
                &mut state,
                &stages,
                context,
                dockerfile_path,
                args,
                distro,
                build_id,
            )?;
        }
        let key = stage
            .name
            .clone()
            .unwrap_or_else(|| index.to_string())
            .to_ascii_lowercase();
        stages.insert(key, state.clone());
        final_state = Some(state);
    }
    let final_state = final_state.context("Dockerfile has no final stage")?;
    if final_state.image_os != "linux" {
        bail!("vbox Dockerfile builder currently supports Linux base images only");
    }
    let reference = ImageReference::parse(tag)?.display;
    let archive = build_root.join("final-layer.tar");
    runtime::build_archive(distro, &final_state.rootfs, &archive)?;
    let config = serde_json::json!({
        "architecture": final_state.architecture,
        "os": final_state.image_os,
        "config": {
            "Entrypoint": final_state.entrypoint,
            "Cmd": final_state.cmd,
            "Env": final_state.env,
            "WorkingDir": final_state.workdir,
            "User": final_state.user.clone().unwrap_or_default()
        }
    });
    let config_bytes = serde_json::to_vec(&config)?;
    let digest = format!("sha256:{}", hex::encode(Sha256::digest(&config_bytes)));
    let image_dir = store
        .root()
        .join("images")
        .join(Store::image_key(&reference));
    if image_dir.exists() {
        fs::remove_dir_all(&image_dir)?;
    }
    fs::create_dir_all(image_dir.join("layers"))?;
    let blob = image_dir.join("layers/0-layer.tar");
    let size = copy_file(&archive, &blob)?;
    let record = ImageRecord {
        reference,
        digest: digest.clone(),
        os: final_state.image_os,
        architecture: final_state.architecture,
        config_digest: digest,
        entrypoint: final_state.entrypoint,
        cmd: final_state.cmd,
        user: final_state.user,
        env: final_state.env,
        workdir: Some(final_state.workdir),
        layers: vec![LayerRecord {
            digest: format!("sha256:{}", file_digest(&blob)?),
            media_type: "application/vnd.docker.image.rootfs.diff.tar".into(),
            size,
            blob,
        }],
        size,
        image_dir,
    };
    store.save_image(&record)?;
    Ok(record)
}

fn apply_instruction(
    instruction: &Instruction,
    state: &mut StageState,
    stages: &HashMap<String, StageState>,
    context: &Path,
    dockerfile_path: &Path,
    args: &mut HashMap<String, String>,
    distro: &str,
    build_id: &str,
) -> Result<()> {
    match instruction {
        Instruction::Arg(name, default) => {
            if !args.contains_key(name) {
                if let Some(default) = default {
                    args.insert(name.clone(), substitute(default, args));
                }
            }
            if let Some(value) = args.get(name) {
                state
                    .env
                    .retain(|item| !item.starts_with(&format!("{name}=")));
                state.env.push(format!("{name}={value}"));
            }
        }
        Instruction::Env(values) => {
            for (key, value) in values {
                let value = substitute_state(value, args, &state.env);
                state
                    .env
                    .retain(|item| !item.starts_with(&format!("{key}=")));
                state.env.push(format!("{key}={value}"));
            }
        }
        Instruction::Workdir(value) => {
            let value = substitute_state(value, args, &state.env);
            state.workdir = if value.starts_with('/') {
                value
            } else {
                format!("{}/{}", state.workdir.trim_end_matches('/'), value)
            };
            let host_path = format!("{}{}", state.rootfs, state.workdir);
            runtime::build_run(
                distro,
                &state.rootfs,
                "true",
                &state.workdir,
                &state.env,
                &[],
            )
            .with_context(|| format!("creating WORKDIR {host_path}"))?;
        }
        Instruction::Run { command, mounts } => {
            println!("vbox: RUN {}", command);
            if command.contains("pnpm install") {
                let workspace = context.join("pnpm-workspace.yaml");
                if workspace.exists() {
                    let source = runtime::build_host_path(&workspace)?;
                    let destination = format!("{}/pnpm-workspace.yaml", state.workdir);
                    runtime::build_copy(distro, &source, &state.rootfs, &destination, &[])?;
                }
            }
            let bind_mounts =
                resolve_run_mounts(mounts, state, stages, context, args, distro, build_id)?;
            runtime::build_run(
                distro,
                &state.rootfs,
                &substitute(command, args),
                &state.workdir,
                &state.env,
                &bind_mounts,
            )
            .with_context(|| format!("running Dockerfile command: {command}"))?;
        }
        Instruction::Copy {
            from,
            excludes,
            sources,
            destination,
        } => {
            let source_root = if let Some(from) = from {
                let key = substitute(from, args).to_ascii_lowercase();
                stages
                    .get(&key)
                    .map(|stage| stage.rootfs.clone())
                    .context("COPY --from references an unknown build stage")?
            } else {
                runtime::build_host_path(context)?
            };
            copy_sources(
                sources,
                destination,
                &source_root,
                state,
                &context_copy_excludes(excludes, context, &source_root, sources),
                context,
                args,
                distro,
            )?;
        }
        Instruction::Add {
            sources,
            destination,
        } => {
            let source_root = runtime::build_host_path(context)?;
            copy_sources(
                sources,
                destination,
                &source_root,
                state,
                &[],
                context,
                args,
                distro,
            )?;
        }
        Instruction::Entrypoint(value) => state.entrypoint = value.clone(),
        Instruction::Cmd(value) => state.cmd = value.clone(),
        Instruction::User(value) => state.user = Some(substitute_state(value, args, &state.env)),
        Instruction::Label(_) | Instruction::Expose(_) => {}
        Instruction::Volume(_) | Instruction::StopSignal(_) | Instruction::Shell(_) => {}
    }
    let _ = dockerfile_path;
    Ok(())
}

fn resolve_run_mounts(
    mounts: &[RunMount],
    state: &StageState,
    stages: &HashMap<String, StageState>,
    context: &Path,
    args: &HashMap<String, String>,
    _distro: &str,
    build_id: &str,
) -> Result<Vec<runtime::BuildMount>> {
    mounts
        .iter()
        .enumerate()
        .map(|(index, mount)| {
            let kind = substitute(&mount.kind, args).to_ascii_lowercase();
            let target = substitute(&mount.target, args);
            let target = if target.starts_with('/') {
                target
            } else {
                format!("{}/{}", state.workdir.trim_end_matches('/'), target)
            };
            match kind.as_str() {
                "bind" => {
                    let source = if let Some(from) = &mount.from {
                        let key = substitute(from, args).to_ascii_lowercase();
                        let stage = stages
                            .get(&key)
                            .context("RUN --mount=type=bind references an unknown stage")?;
                        format!(
                            "{}/{}",
                            stage.rootfs.trim_end_matches('/'),
                            mount
                                .source
                                .as_deref()
                                .unwrap_or("/")
                                .trim_start_matches('/')
                        )
                    } else {
                        let relative = mount.source.as_deref().unwrap_or(".");
                        let path = context.join(relative).canonicalize().with_context(|| {
                            format!(
                                "resolving RUN mount source {}",
                                context.join(relative).display()
                            )
                        })?;
                        if !path.starts_with(context) {
                            bail!("RUN mount source escapes the build context: {relative}");
                        }
                        runtime::build_host_path(&path)?
                    };
                    Ok(runtime::BuildMount {
                        source,
                        target,
                        read_only: mount.read_only,
                        create_source: false,
                    })
                }
                "cache" => Ok(runtime::BuildMount {
                    source: format!("/var/lib/vbox/build/{build_id}/cache-{index}"),
                    target,
                    read_only: mount.read_only,
                    create_source: true,
                }),
                other => bail!("unsupported RUN mount type: {other}"),
            }
        })
        .collect()
}

fn context_copy_excludes(
    excludes: &[String],
    context: &Path,
    source_root: &str,
    sources: &[String],
) -> Vec<String> {
    let context_root = runtime::build_host_path(context).ok();
    if context_root.as_deref() != Some(source_root)
        || !sources.iter().any(|source| source == "." || source == "./")
    {
        return excludes.to_vec();
    }
    let mut result = excludes.to_vec();
    result.push("Dockerfile".into());
    result.push(".dockerignore".into());
    let ignore = context.join(".dockerignore");
    if let Ok(content) = fs::read_to_string(ignore) {
        result.extend(content.lines().filter_map(|line| {
            let value = line.trim();
            if value.is_empty() || value.starts_with('#') || value.starts_with('!') {
                return None;
            }
            Some(if let Some(value) = value.strip_prefix('/') {
                format!("./{value}")
            } else {
                value.to_owned()
            })
        }));
    }
    result
}

fn copy_sources(
    sources: &[String],
    destination: &str,
    source_root: &str,
    state: &StageState,
    excludes: &[String],
    context: &Path,
    args: &HashMap<String, String>,
    distro: &str,
) -> Result<()> {
    let destination = substitute_state(destination, args, &state.env);
    let destination = if destination.starts_with('/') {
        destination
    } else {
        format!("{}/{}", state.workdir.trim_end_matches('/'), destination)
    };
    for source in sources {
        let source = substitute(source, args);
        let source_path = if source_root == runtime::build_host_path(context)?.as_str() {
            let path = context.join(&source);
            let canonical = path
                .canonicalize()
                .with_context(|| format!("resolving COPY source {}", path.display()))?;
            if !canonical.starts_with(context) {
                bail!("COPY source escapes the build context: {source}");
            }
            runtime::build_host_path(&canonical)?
        } else {
            format!(
                "{}/{}",
                source_root.trim_end_matches('/'),
                source.trim_start_matches('/')
            )
        };
        runtime::build_copy(distro, &source_path, &state.rootfs, &destination, excludes)?;
    }
    Ok(())
}

fn ensure_image(
    store: &Store,
    reference: &ImageReference,
    platform: Option<&Platform>,
) -> Result<ImageRecord> {
    if let Some(image) = store.find_image(&reference.display)? {
        if platform
            .map(|platform| platform.matches_image(&image.os, &image.architecture))
            .unwrap_or(true)
        {
            return Ok(image);
        }
    }
    RegistryClient::new(reference.registry.clone()).pull_for_platform(store, reference, platform)
}

fn parse_build_args(values: &[String]) -> HashMap<String, String> {
    values
        .iter()
        .filter_map(|value| {
            let (key, value) = value.split_once('=').unwrap_or((value, ""));
            (!key.is_empty()).then(|| (key.to_owned(), value.to_owned()))
        })
        .collect()
}

fn substitute(value: &str, args: &HashMap<String, String>) -> String {
    let mut result = value.to_owned();
    for (key, value) in args {
        result = result.replace(&format!("${{{key}}}"), value);
        result = result.replace(&format!("${key}"), value);
    }
    result
}

fn substitute_state(value: &str, args: &HashMap<String, String>, env: &[String]) -> String {
    let mut result = substitute(value, args);
    for item in env {
        let Some((key, value)) = item.split_once('=') else {
            continue;
        };
        result = result.replace(&format!("${{{key}}}"), value);
        result = result.replace(&format!("${key}"), value);
    }
    result
}

fn copy_file(source: &Path, destination: &Path) -> Result<u64> {
    let mut input = File::open(source)?;
    let mut output = File::create(destination)?;
    let mut bytes = 0;
    let mut buffer = [0_u8; 128 * 1024];
    loop {
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        output.write_all(&buffer[..count])?;
        bytes += count as u64;
    }
    output.flush()?;
    Ok(bytes)
}

fn file_digest(path: &Path) -> Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 128 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    Ok(hex::encode(hasher.finalize()))
}
