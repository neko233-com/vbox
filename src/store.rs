use anyhow::{bail, Context, Result};
use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use tar::Archive;

#[derive(Debug, Clone)]
pub struct Store {
    root: PathBuf,
    images_dir: PathBuf,
    containers_dir: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageRecord {
    pub reference: String,
    pub digest: String,
    pub os: String,
    pub architecture: String,
    pub config_digest: String,
    pub entrypoint: Vec<String>,
    pub cmd: Vec<String>,
    pub env: Vec<String>,
    pub workdir: Option<String>,
    #[serde(default)]
    pub user: Option<String>,
    pub layers: Vec<LayerRecord>,
    pub size: u64,
    pub image_dir: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LayerRecord {
    pub digest: String,
    pub media_type: String,
    pub size: u64,
    pub blob: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContainerRecord {
    pub id: String,
    pub name: String,
    pub image: String,
    pub image_digest: String,
    #[serde(default)]
    pub image_os: String,
    #[serde(default)]
    pub image_layers: Vec<LayerRecord>,
    pub rootfs: PathBuf,
    pub command: Vec<String>,
    pub env: Vec<String>,
    pub workdir: Option<String>,
    #[serde(default)]
    pub user: Option<String>,
    pub status: String,
    pub pid: Option<u32>,
    pub exit_code: Option<i32>,
    pub detach: bool,
    #[serde(default)]
    pub auto_remove: bool,
    #[serde(default)]
    pub restart_policy: Option<String>,
    #[serde(default)]
    pub ports: Vec<PortMapping>,
    #[serde(default)]
    pub volumes: Vec<VolumeMapping>,
    #[serde(default)]
    pub proxy_pids: Vec<u32>,
    pub log_path: PathBuf,
    pub created_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PortMapping {
    pub host: u16,
    pub container: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VolumeMapping {
    pub host: String,
    pub container: String,
    #[serde(default)]
    pub read_only: bool,
}

impl Store {
    pub fn open() -> Result<Self> {
        let root = data_root().join("vbox");
        let store = Self {
            images_dir: root.join("images"),
            containers_dir: root.join("containers"),
            root,
        };
        fs::create_dir_all(&store.images_dir)?;
        fs::create_dir_all(&store.containers_dir)?;
        Ok(store)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn supervisor_pid_path(&self, id: &str) -> PathBuf {
        self.root.join("supervisors").join(format!("{id}.pid"))
    }

    pub fn read_supervisor_pid(&self, id: &str) -> Result<Option<u32>> {
        let path = self.supervisor_pid_path(id);
        if !path.exists() {
            return Ok(None);
        }
        let value = fs::read_to_string(&path)?.trim().parse::<u32>().ok();
        Ok(value)
    }

    pub fn write_supervisor_pid(&self, id: &str, pid: u32) -> Result<()> {
        let directory = self.root.join("supervisors");
        fs::create_dir_all(directory)?;
        fs::write(self.supervisor_pid_path(id), pid.to_string())?;
        Ok(())
    }

    pub fn clear_supervisor_pid(&self, id: &str) -> Result<()> {
        let path = self.supervisor_pid_path(id);
        if path.exists() {
            fs::remove_file(path)?;
        }
        Ok(())
    }

    pub fn startup_lock_path(&self) -> PathBuf {
        self.root.join("startup.lock")
    }

    pub fn try_acquire_startup_lock(&self, pid: u32) -> Result<bool> {
        let path = self.startup_lock_path();
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(_) => {
                if let Err(error) = fs::write(&path, pid.to_string()) {
                    let _ = fs::remove_file(&path);
                    return Err(error.into());
                }
                Ok(true)
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    pub fn read_startup_pid(&self) -> Result<Option<u32>> {
        let path = self.startup_lock_path();
        if !path.exists() {
            return Ok(None);
        }
        Ok(fs::read_to_string(path)?.trim().parse::<u32>().ok())
    }

    pub fn clear_startup_lock(&self) -> Result<()> {
        let path = self.startup_lock_path();
        if path.exists() {
            fs::remove_file(path)?;
        }
        Ok(())
    }

    pub fn prune_build_cache(&self) -> Result<usize> {
        let build_dir = self.root.join("build");
        if !build_dir.exists() {
            return Ok(0);
        }
        let mut removed = 0;
        for entry in fs::read_dir(build_dir)? {
            let path = entry?.path();
            if !path.is_dir() {
                continue;
            }
            let active = path.join(".active");
            if active.exists() {
                let pid = fs::read_to_string(&active)
                    .ok()
                    .and_then(|value| value.trim().parse::<u32>().ok());
                if pid
                    .map(crate::runtime::Runtime::pid_running)
                    .unwrap_or(true)
                {
                    continue;
                }
            }
            fs::remove_dir_all(path)?;
            removed += 1;
        }
        Ok(removed)
    }

    pub fn image_key(reference: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(reference.as_bytes());
        hex::encode(hasher.finalize())
    }

    pub fn find_image(&self, reference: &str) -> Result<Option<ImageRecord>> {
        let path = self
            .images_dir
            .join(format!("{}.json", Self::image_key(reference)));
        if !path.exists() {
            return Ok(None);
        }
        Ok(Some(read_json(&path)?))
    }

    pub fn list_images(&self) -> Result<Vec<ImageRecord>> {
        let mut images: Vec<ImageRecord> = Vec::new();
        for entry in fs::read_dir(&self.images_dir)? {
            let path = entry?.path();
            if path.extension().and_then(|v| v.to_str()) == Some("json") {
                images.push(read_json(&path)?);
            }
        }
        images.sort_by(|a, b| a.reference.cmp(&b.reference));
        Ok(images)
    }

    pub fn save_image(&self, record: &ImageRecord) -> Result<()> {
        write_json(
            &self
                .images_dir
                .join(format!("{}.json", Self::image_key(&record.reference))),
            record,
        )
    }

    pub fn remove_image(&self, reference: &str) -> Result<()> {
        let path = self
            .images_dir
            .join(format!("{}.json", Self::image_key(reference)));
        if path.exists() {
            let record: ImageRecord = read_json(&path)?;
            if record.image_dir.exists() {
                fs::remove_dir_all(record.image_dir)?;
            }
            fs::remove_file(path)?;
        }
        Ok(())
    }

    pub fn prepare_rootfs(&self, image: &ImageRecord) -> Result<PathBuf> {
        let rootfs = image.image_dir.join("rootfs");
        let marker = image.image_dir.join("rootfs.ready");
        if marker.exists() {
            return Ok(rootfs);
        }
        if rootfs.exists() {
            fs::remove_dir_all(&rootfs)?;
        }
        fs::create_dir_all(&rootfs)?;
        for layer in &image.layers {
            extract_layer(&layer.blob, &layer.media_type, &rootfs)
                .with_context(|| format!("extracting layer {}", layer.digest))?;
        }
        File::create(marker)?;
        Ok(rootfs)
    }

    pub fn load_docker_archive(
        &self,
        archive: &Path,
        requested_reference: Option<&str>,
    ) -> Result<ImageRecord> {
        let temp =
            std::env::temp_dir().join(format!("vbox-load-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&temp)?;
        let result = self.load_docker_archive_from_dir(&temp, archive, requested_reference);
        let _ = fs::remove_dir_all(&temp);
        result
    }

    fn load_docker_archive_from_dir(
        &self,
        temp: &Path,
        archive: &Path,
        requested_reference: Option<&str>,
    ) -> Result<ImageRecord> {
        extract_archive(archive, temp).context("extracting Docker image archive")?;
        let manifest: Vec<DockerArchiveManifestEntry> =
            serde_json::from_slice(&fs::read(temp.join("manifest.json"))?)
                .context("parsing Docker image manifest")?;
        let entry = select_archive_entry(&manifest, requested_reference)?;
        let reference = normalize_reference(
            requested_reference
                .or_else(|| entry.repo_tags.first().map(String::as_str))
                .context("Docker image archive has no repository tag; pass an explicit tag")?,
        );
        let config_path = safe_archive_path(temp, &entry.config)?;
        let config_bytes = fs::read(&config_path)?;
        let config: DockerArchiveConfig =
            serde_json::from_slice(&config_bytes).context("parsing Docker image config")?;
        let image_dir = self.images_dir.join(Store::image_key(&reference));
        let staging_dir = self
            .images_dir
            .join(format!(".load-{}", uuid::Uuid::new_v4().simple()));
        let result = (|| {
            fs::create_dir_all(staging_dir.join("layers"))?;
            let mut layers = Vec::new();
            for (index, layer) in entry.layers.iter().enumerate() {
                let source = safe_archive_path(temp, layer)?;
                let blob = staging_dir
                    .join("layers")
                    .join(format!("{index}-layer.tar"));
                let (digest, size) = copy_layer(&source, &blob)?;
                layers.push(LayerRecord {
                    digest,
                    media_type: "application/vnd.docker.image.rootfs.diff.tar".into(),
                    size,
                    blob,
                });
            }
            let size = layers.iter().map(|layer| layer.size).sum();
            let mut record = ImageRecord {
                reference,
                digest: format!("sha256:{}", hex::encode(Sha256::digest(&config_bytes))),
                os: config.os,
                architecture: config.architecture,
                config_digest: format!("sha256:{}", hex::encode(Sha256::digest(&config_bytes))),
                entrypoint: config.config.entrypoint.unwrap_or_default(),
                cmd: config.config.cmd.unwrap_or_default(),
                env: config.config.env.unwrap_or_default(),
                workdir: config.config.working_dir.filter(|value| !value.is_empty()),
                user: config.config.user.filter(|value| !value.is_empty()),
                layers,
                size,
                image_dir: staging_dir.clone(),
            };
            if !(cfg!(windows) && record.os == "linux") {
                self.prepare_rootfs(&record)?;
            }
            if image_dir.exists() {
                fs::remove_dir_all(&image_dir)?;
            }
            fs::rename(&staging_dir, &image_dir)?;
            for layer in &mut record.layers {
                let file_name = layer
                    .blob
                    .file_name()
                    .context("staged image layer has no file name")?;
                layer.blob = image_dir.join("layers").join(file_name);
            }
            record.image_dir = image_dir;
            self.save_image(&record)?;
            Ok(record)
        })();
        if result.is_err() {
            let _ = fs::remove_dir_all(&staging_dir);
        }
        result
    }

    pub fn container_log_path(&self, name: &str) -> PathBuf {
        self.containers_dir.join(format!("{}.log", safe_name(name)))
    }

    pub fn save_container(&self, record: &ContainerRecord) -> Result<()> {
        write_json(
            &self.containers_dir.join(format!("{}.json", record.id)),
            record,
        )
    }

    pub fn list_containers(&self) -> Result<Vec<ContainerRecord>> {
        let mut containers: Vec<ContainerRecord> = Vec::new();
        for entry in fs::read_dir(&self.containers_dir)? {
            let path = entry?.path();
            if path.extension().and_then(|v| v.to_str()) == Some("json") {
                containers.push(read_json(&path)?);
            }
        }
        containers.sort_by_key(|b| std::cmp::Reverse(b.created_at));
        Ok(containers)
    }

    pub fn find_container(&self, target: &str) -> Result<Option<ContainerRecord>> {
        for record in self.list_containers()? {
            if record.name == target || record.id == target || record.id.starts_with(target) {
                return Ok(Some(record));
            }
        }
        Ok(None)
    }

    pub fn remove_container(&self, record: &ContainerRecord) -> Result<()> {
        let path = self.containers_dir.join(format!("{}.json", record.id));
        if path.exists() {
            fs::remove_file(path)?;
        }
        if record.log_path.exists() {
            fs::remove_file(&record.log_path)?;
        }
        Ok(())
    }
}

impl ContainerRecord {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        name: &str,
        image: String,
        image_digest: String,
        image_os: String,
        image_layers: Vec<LayerRecord>,
        rootfs: PathBuf,
        command: Vec<String>,
        env: Vec<String>,
        workdir: Option<String>,
        user: Option<String>,
        log_path: PathBuf,
        ports: Vec<PortMapping>,
        volumes: Vec<VolumeMapping>,
    ) -> Self {
        Self {
            id: uuid::Uuid::new_v4().simple().to_string(),
            name: name.to_owned(),
            image,
            image_digest,
            image_os,
            image_layers,
            rootfs,
            command,
            env,
            workdir,
            user,
            status: "created".into(),
            pid: None,
            exit_code: None,
            detach: false,
            auto_remove: false,
            restart_policy: None,
            ports,
            volumes,
            proxy_pids: Vec::new(),
            log_path,
            created_at: now(),
        }
    }
}

fn data_root() -> PathBuf {
    if let Ok(path) = std::env::var("VBOX_DATA_ROOT") {
        if !path.trim().is_empty() {
            return PathBuf::from(path);
        }
    }
    if let Some(path) = dirs::data_local_dir() {
        return path;
    }
    if let Some(path) = dirs::home_dir() {
        return path.join(".local").join("share");
    }
    PathBuf::from(".")
}

fn safe_name(value: &str) -> String {
    value
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let temp = path.with_extension("tmp");
    fs::write(&temp, serde_json::to_vec_pretty(value)?)?;
    if path.exists() {
        fs::remove_file(path)?;
    }
    fs::rename(temp, path)?;
    Ok(())
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Debug, Deserialize)]
struct DockerArchiveManifestEntry {
    #[serde(rename = "Config")]
    config: String,
    #[serde(rename = "RepoTags", default)]
    repo_tags: Vec<String>,
    #[serde(rename = "Layers")]
    layers: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct DockerArchiveConfig {
    #[serde(default)]
    architecture: String,
    #[serde(default)]
    os: String,
    #[serde(default)]
    config: DockerArchiveConfigDetails,
}

#[derive(Debug, Default, Deserialize)]
struct DockerArchiveConfigDetails {
    #[serde(rename = "Entrypoint")]
    entrypoint: Option<Vec<String>>,
    #[serde(rename = "Cmd")]
    cmd: Option<Vec<String>>,
    #[serde(rename = "Env")]
    env: Option<Vec<String>>,
    #[serde(rename = "WorkingDir")]
    working_dir: Option<String>,
    #[serde(rename = "User")]
    user: Option<String>,
}

fn extract_archive(archive: &Path, destination: &Path) -> Result<()> {
    let file = File::open(archive)?;
    if is_gzip(archive)? {
        extract_archive_entries(GzDecoder::new(file), destination)
    } else {
        extract_archive_entries(file, destination)
    }
}

fn extract_archive_entries<R: Read>(reader: R, destination: &Path) -> Result<()> {
    let mut archive = Archive::new(reader);
    for item in archive.entries()? {
        let mut entry = item?;
        let relative = entry.path()?.into_owned();
        validate_relative(&relative)?;
        entry.unpack_in(destination)?;
    }
    Ok(())
}

fn safe_archive_path(root: &Path, relative: &str) -> Result<PathBuf> {
    let relative = Path::new(relative);
    validate_relative(relative)?;
    Ok(root.join(relative))
}

fn select_archive_entry<'a>(
    entries: &'a [DockerArchiveManifestEntry],
    requested_reference: Option<&str>,
) -> Result<&'a DockerArchiveManifestEntry> {
    if let Some(requested) = requested_reference {
        if let Some(entry) = entries.iter().find(|entry| {
            entry
                .repo_tags
                .iter()
                .any(|tag| normalize_reference(tag) == normalize_reference(requested))
        }) {
            return Ok(entry);
        }
        if entries.len() != 1 {
            bail!("requested image tag is not present in the archive: {requested}");
        }
    }
    entries
        .first()
        .context("Docker image archive has no manifest entries")
}

fn normalize_reference(input: &str) -> String {
    let input = input.trim();
    let (name, reference) = if let Some((name, digest)) = input.split_once('@') {
        (name.to_owned(), digest.to_owned())
    } else if let Some((name, tag)) = input.rsplit_once(':') {
        if tag.contains('/') {
            (input.to_owned(), "latest".into())
        } else {
            (name.to_owned(), tag.to_owned())
        }
    } else {
        (input.to_owned(), "latest".into())
    };
    let mut parts = name.split('/');
    let first = parts.next().unwrap_or_default();
    let has_registry = first == "localhost" || first.contains('.') || first.contains(':');
    let (registry, repository) = if has_registry {
        (first.to_owned(), parts.collect::<Vec<_>>().join("/"))
    } else if name.contains('/') {
        ("docker.io".into(), name)
    } else {
        ("docker.io".into(), format!("library/{name}"))
    };
    if reference.starts_with("sha256:") {
        format!("{registry}/{repository}@{reference}")
    } else {
        format!("{registry}/{repository}:{reference}")
    }
}

fn copy_layer(source: &Path, destination: &Path) -> Result<(String, u64)> {
    let mut input = File::open(source)?;
    let mut output = File::create(destination)?;
    let mut hasher = Sha256::new();
    let mut size = 0u64;
    let mut buffer = [0u8; 128 * 1024];
    loop {
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
        output.write_all(&buffer[..count])?;
        size += count as u64;
    }
    output.flush()?;
    Ok((format!("sha256:{}", hex::encode(hasher.finalize())), size))
}

fn extract_layer(path: &Path, media_type: &str, rootfs: &Path) -> Result<()> {
    let file = File::open(path)?;
    let kind = media_type.to_ascii_lowercase();
    if kind.contains("gzip") || is_gzip(path)? {
        let decoder = GzDecoder::new(file);
        extract_tar(decoder, rootfs)
    } else if kind.contains("zstd") || is_zstd(path)? {
        let decoder = zstd::stream::read::Decoder::new(file)?;
        extract_tar(decoder, rootfs)
    } else {
        extract_tar(file, rootfs)
    }
}

fn is_gzip(path: &Path) -> Result<bool> {
    let mut file = File::open(path)?;
    let mut bytes = [0u8; 2];
    file.read_exact(&mut bytes).ok();
    Ok(bytes == [0x1f, 0x8b])
}

fn is_zstd(path: &Path) -> Result<bool> {
    let mut file = File::open(path)?;
    let mut bytes = [0u8; 4];
    file.read_exact(&mut bytes).ok();
    Ok(bytes == [0x28, 0xb5, 0x2f, 0xfd])
}

fn extract_tar<R: Read>(reader: R, rootfs: &Path) -> Result<()> {
    let mut archive = Archive::new(reader);
    let mut hard_links = Vec::new();
    for item in archive.entries()? {
        let mut entry = item?;
        let relative = entry.path()?.into_owned();
        validate_relative(&relative)?;
        let Some(name) = relative.file_name().and_then(|v| v.to_str()) else {
            continue;
        };
        let parent = relative.parent().unwrap_or_else(|| Path::new(""));
        if name == ".wh..wh..opq" {
            let target = rootfs.join(parent);
            if target.exists() {
                for child in fs::read_dir(target)? {
                    let child = child?.path();
                    if child.is_dir() {
                        fs::remove_dir_all(child)?;
                    } else {
                        fs::remove_file(child)?;
                    }
                }
            }
            continue;
        }
        if let Some(whiteout) = name.strip_prefix(".wh.") {
            let target = rootfs.join(parent).join(whiteout);
            if target.is_dir() {
                fs::remove_dir_all(target)?;
            } else if target.exists() {
                fs::remove_file(target)?;
            }
            continue;
        }
        let target = rootfs.join(&relative);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        if entry.header().entry_type().is_hard_link() {
            let link = entry
                .link_name()?
                .context("hard link entry has no target")?
                .into_owned();
            validate_relative(&link)?;
            hard_links.push((
                target,
                relative
                    .parent()
                    .unwrap_or_else(|| Path::new(""))
                    .to_owned(),
                link,
            ));
            continue;
        }
        entry.unpack(&target)?;
    }
    resolve_hard_links(rootfs, hard_links)?;
    Ok(())
}

fn resolve_hard_links(rootfs: &Path, mut pending: Vec<(PathBuf, PathBuf, PathBuf)>) -> Result<()> {
    while !pending.is_empty() {
        let mut unresolved = Vec::new();
        let mut resolved = 0usize;
        for (target, parent, link) in pending {
            let candidates = [rootfs.join(&link), rootfs.join(&parent).join(&link)];
            let Some(source) = candidates.iter().find(|path| path.exists()) else {
                unresolved.push((target, parent, link));
                continue;
            };
            if target.exists() {
                if target.is_dir() {
                    fs::remove_dir_all(&target)?;
                } else {
                    fs::remove_file(&target)?;
                }
            }
            if fs::hard_link(source, &target).is_err() {
                fs::copy(source, &target)
                    .with_context(|| format!("copying hard link {}", source.display()))?;
            }
            resolved += 1;
        }
        if resolved == 0 {
            let (target, _, link) = unresolved
                .first()
                .context("empty hard link resolution queue")?;
            bail!(
                "hard link target not found: {} -> {}",
                target.display(),
                link.display()
            );
        }
        pending = unresolved;
    }
    Ok(())
}

fn validate_relative(path: &Path) -> Result<()> {
    if path.is_absolute() {
        bail!("unsafe absolute path in image layer: {}", path.display());
    }
    for component in path.components() {
        if matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        ) {
            bail!("unsafe path in image layer: {}", path.display());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::Store;
    use serde_json::json;
    use std::fs::{self, File};
    use std::path::PathBuf;
    use tar::Builder;

    fn test_store(root: PathBuf) -> Store {
        Store {
            images_dir: root.join("images"),
            containers_dir: root.join("containers"),
            root,
        }
    }

    #[test]
    fn loads_docker_save_archive() {
        let root =
            std::env::temp_dir().join(format!("vbox-store-test-{}", uuid::Uuid::new_v4().simple()));
        let source = root.join("source");
        fs::create_dir_all(source.join("layer1")).unwrap();
        fs::create_dir_all(root.join("images")).unwrap();
        fs::create_dir_all(root.join("containers")).unwrap();

        let layer_path = source.join("layer1/layer.tar");
        let mut layer = Builder::new(File::create(&layer_path).unwrap());
        let mut header = tar::Header::new_gnu();
        header.set_path("hello.txt").unwrap();
        header.set_size(5);
        header.set_mode(0o644);
        header.set_cksum();
        layer.append(&header, &b"hello"[..]).unwrap();
        layer.finish().unwrap();

        fs::write(
            source.join("config.json"),
            serde_json::to_vec(&json!({
                "architecture": "amd64",
                "os": "linux",
                "config": {
                    "Entrypoint": ["/bin/sh"],
                    "Cmd": ["-c", "echo ok"],
                    "Env": ["PATH=/bin"]
                }
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(
            source.join("manifest.json"),
            serde_json::to_vec(&json!([{
                "Config": "config.json",
                "RepoTags": ["demo/demo:latest"],
                "Layers": ["layer1/layer.tar"]
            }]))
            .unwrap(),
        )
        .unwrap();

        let archive_path = root.join("image.tar");
        let mut archive = Builder::new(File::create(&archive_path).unwrap());
        archive
            .append_path_with_name(source.join("manifest.json"), "manifest.json")
            .unwrap();
        archive
            .append_path_with_name(source.join("config.json"), "config.json")
            .unwrap();
        archive
            .append_path_with_name(source.join("layer1/layer.tar"), "layer1/layer.tar")
            .unwrap();
        archive.finish().unwrap();

        let store = test_store(root.clone());
        let record = store.load_docker_archive(&archive_path, None).unwrap();
        assert_eq!(record.reference, "docker.io/demo/demo:latest");
        assert_eq!(record.os, "linux");
        assert_eq!(record.layers.len(), 1);
        assert_eq!(record.size, record.layers[0].size);
        assert!(record.layers[0].blob.exists());
        assert!(store.find_image(&record.reference).unwrap().is_some());

        fs::write(
            source.join("manifest-broken.json"),
            serde_json::to_vec(&json!([{
                "Config": "config.json",
                "RepoTags": ["demo/demo:latest"],
                "Layers": ["missing/layer.tar"]
            }]))
            .unwrap(),
        )
        .unwrap();
        let broken_archive_path = root.join("broken-image.tar");
        let mut broken_archive = Builder::new(File::create(&broken_archive_path).unwrap());
        broken_archive
            .append_path_with_name(source.join("manifest-broken.json"), "manifest.json")
            .unwrap();
        broken_archive
            .append_path_with_name(source.join("config.json"), "config.json")
            .unwrap();
        broken_archive.finish().unwrap();
        assert!(store
            .load_docker_archive(&broken_archive_path, None)
            .is_err());
        let preserved = store.find_image(&record.reference).unwrap().unwrap();
        assert!(preserved.layers[0].blob.exists());

        fs::remove_dir_all(root).unwrap();
    }
}
