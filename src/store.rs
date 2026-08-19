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
    pub status: String,
    pub pid: Option<u32>,
    pub exit_code: Option<i32>,
    pub detach: bool,
    #[serde(default)]
    pub ports: Vec<PortMapping>,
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
        let record: ImageRecord = read_json(&path)?;
        self.validate_image_record(&record)?;
        Ok(Some(record))
    }

    pub fn list_images(&self) -> Result<Vec<ImageRecord>> {
        let mut images: Vec<ImageRecord> = Vec::new();
        for entry in fs::read_dir(&self.images_dir)? {
            let path = entry?.path();
            if path.extension().and_then(|v| v.to_str()) == Some("json") {
                let record: ImageRecord = read_json(&path)?;
                self.validate_image_record(&record)?;
                images.push(record);
            }
        }
        images.sort_by(|a, b| a.reference.cmp(&b.reference));
        Ok(images)
    }

    pub fn save_image(&self, record: &ImageRecord) -> Result<()> {
        self.validate_image_record(record)?;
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
            self.validate_image_record(&record)?;
            if record.image_dir.exists() {
                fs::remove_dir_all(record.image_dir)?;
            }
            fs::remove_file(path)?;
        }
        Ok(())
    }

    pub fn prepare_rootfs(&self, image: &ImageRecord) -> Result<PathBuf> {
        self.validate_image_record(image)?;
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

    pub fn container_log_path(&self, id: &str) -> PathBuf {
        self.containers_dir.join(format!("{}.log", safe_name(id)))
    }

    pub fn save_container(&self, record: &ContainerRecord) -> Result<()> {
        self.validate_container_record(record)?;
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
                let record: ContainerRecord = read_json(&path)?;
                self.validate_container_record(&record)?;
                containers.push(record);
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
        self.validate_container_record(record)?;
        let path = self.containers_dir.join(format!("{}.json", record.id));
        if path.exists() {
            fs::remove_file(path)?;
        }
        if record.log_path.exists() {
            fs::remove_file(&record.log_path)?;
        }
        Ok(())
    }

    pub fn validate_image_record(&self, record: &ImageRecord) -> Result<()> {
        let expected_dir = self.images_dir.join(Self::image_key(&record.reference));
        if record.image_dir != expected_dir {
            bail!("image metadata points outside the vbox image store");
        }
        for layer in &record.layers {
            let expected_blob = expected_dir
                .join("layers")
                .join(safe_blob_name(&layer.digest));
            if layer.blob != expected_blob {
                bail!("image layer metadata points outside the vbox image store");
            }
        }
        Ok(())
    }

    pub fn validate_container_record(&self, record: &ContainerRecord) -> Result<()> {
        if record.id.len() != 32 || !record.id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            bail!("invalid container id in metadata");
        }
        let expected_log = self.container_log_path(&record.id);
        let legacy_log = self.container_log_path(&record.name);
        if record.log_path != expected_log && record.log_path != legacy_log {
            bail!("container log metadata points outside the vbox store");
        }
        let expected_image_dir = self.images_dir.join(Self::image_key(&record.image));
        let expected_rootfs = expected_image_dir.join("rootfs");
        let expected_wsl_rootfs =
            PathBuf::from(format!("/var/lib/vbox/containers/{}/rootfs", record.id));
        if record.rootfs != expected_rootfs
            && !(cfg!(windows)
                && record.image_os == "linux"
                && record.rootfs == expected_wsl_rootfs)
        {
            bail!("container rootfs metadata points outside the vbox store");
        }
        for layer in &record.image_layers {
            let expected_blob = expected_image_dir
                .join("layers")
                .join(safe_blob_name(&layer.digest));
            if layer.blob != expected_blob {
                bail!("container layer metadata points outside the vbox image store");
            }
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
        log_path: PathBuf,
        ports: Vec<PortMapping>,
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
            status: "created".into(),
            pid: None,
            exit_code: None,
            detach: false,
            ports,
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

fn safe_blob_name(value: &str) -> String {
    value.replace(':', "_")
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let temp = path.with_file_name(format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("state"),
        uuid::Uuid::new_v4().simple()
    ));
    let bytes = serde_json::to_vec_pretty(value)?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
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
        if entry.header().entry_type().is_symlink() {
            let link = entry
                .link_name()?
                .context("symbolic link entry has no target")?
                .into_owned();
            validate_relative(&link)?;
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
