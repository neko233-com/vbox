use crate::store::{ImageRecord, LayerRecord, Store};
use anyhow::{bail, Context, Result};
use base64::Engine;
use reqwest::blocking::{Client, Response};
use reqwest::header::{ACCEPT, AUTHORIZATION, WWW_AUTHENTICATE};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::Duration;

const MANIFEST_ACCEPT: &str = "application/vnd.oci.image.index.v1+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.docker.distribution.manifest.v2+json";

#[derive(Debug, Clone)]
pub struct ImageReference {
    pub registry: String,
    pub repository: String,
    pub reference: String,
    pub display: String,
}

impl ImageReference {
    pub fn parse(input: &str) -> Result<Self> {
        let input = input.trim();
        if input.is_empty() {
            bail!("image reference cannot be empty");
        }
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
            let repository = parts.collect::<Vec<_>>().join("/");
            (first.to_owned(), repository)
        } else {
            let repository = if name.contains('/') {
                name
            } else {
                format!("library/{name}")
            };
            ("docker.io".into(), repository)
        };
        if repository.is_empty() {
            bail!("invalid image reference: {input}");
        }
        let display = if reference.starts_with("sha256:") {
            format!("{registry}/{repository}@{reference}")
        } else {
            format!("{registry}/{repository}:{reference}")
        };
        Ok(Self {
            registry,
            repository,
            reference,
            display,
        })
    }
}

/// A Docker/OCI target platform such as `linux/amd64`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Platform {
    pub os: String,
    pub architecture: String,
    pub variant: Option<String>,
}

impl Platform {
    pub fn parse(value: &str) -> Result<Self> {
        let parts: Vec<_> = value.split('/').map(str::trim).collect();
        if !(2..=3).contains(&parts.len()) || parts.iter().any(|part| part.is_empty()) {
            bail!("invalid platform `{value}`; expected os/architecture[/variant]");
        }
        Ok(Self {
            os: parts[0].to_ascii_lowercase(),
            architecture: parts[1].to_ascii_lowercase(),
            variant: parts.get(2).map(|part| part.to_ascii_lowercase()),
        })
    }

    pub fn host() -> Self {
        let os = match std::env::consts::OS {
            "macos" => "darwin",
            value => value,
        };
        let architecture = match std::env::consts::ARCH {
            "x86_64" => "amd64",
            "aarch64" => "arm64",
            value => value,
        };
        Self {
            os: os.to_owned(),
            architecture: architecture.to_owned(),
            variant: None,
        }
    }

    pub fn label(&self) -> String {
        match &self.variant {
            Some(variant) => format!("{}/{}/{}", self.os, self.architecture, variant),
            None => format!("{}/{}", self.os, self.architecture),
        }
    }

    fn matches_manifest(&self, entry: &Value) -> bool {
        let Some(platform) = entry.get("platform") else {
            return false;
        };
        if platform.get("os").and_then(Value::as_str) != Some(self.os.as_str())
            || platform.get("architecture").and_then(Value::as_str)
                != Some(self.architecture.as_str())
        {
            return false;
        }
        match self.variant.as_deref() {
            Some(variant) => platform.get("variant").and_then(Value::as_str) == Some(variant),
            None => true,
        }
    }

    pub(crate) fn matches_image(&self, os: &str, architecture: &str) -> bool {
        self.os == os && self.architecture == architecture
    }
}

pub struct RegistryClient {
    registry: String,
    client: Client,
    auth: Option<RegistryAuth>,
}

impl RegistryClient {
    pub fn new(registry: String) -> Self {
        let auth = load_registry_auth(&registry);
        Self {
            registry,
            client: Client::builder()
                .user_agent(concat!("vbox/", env!("CARGO_PKG_VERSION")))
                .connect_timeout(Duration::from_secs(45))
                .timeout(Duration::from_secs(30 * 60))
                .build()
                .expect("valid reqwest client"),
            auth,
        }
    }

    pub fn pull(&self, store: &Store, reference: &ImageReference) -> Result<ImageRecord> {
        self.pull_for_platform(store, reference, None)
    }

    pub fn pull_for_platform(
        &self,
        store: &Store,
        reference: &ImageReference,
        platform: Option<&Platform>,
    ) -> Result<ImageRecord> {
        let manifest_url = format!(
            "{}/v2/{}/manifests/{}",
            self.base_url(),
            reference.repository,
            reference.reference
        );
        let manifest_bytes = self
            .request(&manifest_url, Some(MANIFEST_ACCEPT))?
            .bytes()
            .context("reading image manifest")?;
        let manifest: Value = serde_json::from_slice(&manifest_bytes)?;
        let (manifest, manifest_digest) =
            self.resolve_manifest(&manifest, &manifest_url, platform)?;
        let config_digest = manifest
            .get("config")
            .and_then(|v| v.get("digest"))
            .and_then(Value::as_str)
            .context("manifest has no config digest")?
            .to_owned();
        let config_url = format!(
            "{}/blobs/{}",
            self.base_url_for(&reference.repository),
            config_digest
        );
        let config_bytes = self.request(&config_url, None)?.bytes()?;
        let config: ImageConfig =
            serde_json::from_slice(&config_bytes).context("parsing image config")?;
        if let Some(platform) = platform {
            if !platform.matches_image(&config.os, &config.architecture) {
                bail!(
                    "image platform mismatch: requested {}, got {}/{}",
                    platform.label(),
                    config.os,
                    config.architecture
                );
            }
        }

        let image_dir = store
            .root()
            .join("images")
            .join(Store::image_key(&reference.display));
        fs::create_dir_all(image_dir.join("layers"))?;
        let mut layers = Vec::new();
        for item in manifest
            .get("layers")
            .and_then(Value::as_array)
            .context("manifest has no layers")?
        {
            let digest = item
                .get("digest")
                .and_then(Value::as_str)
                .context("layer has no digest")?
                .to_owned();
            let media_type = item
                .get("mediaType")
                .and_then(Value::as_str)
                .unwrap_or("application/vnd.oci.image.layer.v1.tar")
                .to_owned();
            let size = item.get("size").and_then(Value::as_u64).unwrap_or_default();
            let blob = image_dir.join("layers").join(blob_name(&digest));
            if !blob.exists() {
                let url = format!(
                    "{}/blobs/{digest}",
                    self.base_url_for(&reference.repository)
                );
                self.download_blob(&url, &blob, &digest)?;
            }
            layers.push(LayerRecord {
                digest,
                media_type,
                size,
                blob,
            });
        }
        let size = layers.iter().map(|layer| layer.size).sum();
        let record = ImageRecord {
            reference: reference.display.clone(),
            digest: manifest_digest,
            os: config.os,
            architecture: config.architecture,
            config_digest,
            entrypoint: config.config.entrypoint.unwrap_or_default(),
            cmd: config.config.cmd.unwrap_or_default(),
            env: config.config.env.unwrap_or_default(),
            workdir: config.config.working_dir,
            user: config.config.user,
            layers,
            size,
            image_dir,
        };
        if !(cfg!(windows) && record.os == "linux") {
            store.prepare_rootfs(&record)?;
        }
        store.save_image(&record)?;
        Ok(record)
    }

    fn resolve_manifest(
        &self,
        manifest: &Value,
        manifest_url: &str,
        platform: Option<&Platform>,
    ) -> Result<(Value, String)> {
        let Some(entries) = manifest.get("manifests").and_then(Value::as_array) else {
            let digest = digest_json(manifest);
            return Ok((manifest.clone(), digest));
        };
        let requested = platform.cloned().unwrap_or_else(Platform::host);
        let matching = entries
            .iter()
            .find(|entry| requested.matches_manifest(entry));
        let selected = if platform.is_some() {
            matching.with_context(|| {
                format!(
                    "manifest list has no image for platform {}",
                    requested.label()
                )
            })?
        } else {
            matching
                .or_else(|| entries.first())
                .context("manifest list has no entries")?
        };
        let digest = selected
            .get("digest")
            .and_then(Value::as_str)
            .context("manifest list entry has no digest")?;
        let base = manifest_url
            .rsplit_once("/manifests/")
            .map(|v| v.0)
            .unwrap_or(manifest_url);
        let url = format!("{base}/manifests/{digest}");
        let bytes = self.request(&url, Some(MANIFEST_ACCEPT))?.bytes()?;
        Ok((serde_json::from_slice(&bytes)?, digest.to_owned()))
    }

    fn download_blob(&self, url: &str, path: &PathBuf, expected: &str) -> Result<()> {
        let temp = path.with_extension("download");
        let mut response = self.request(url, None)?;
        let mut file = File::create(&temp)?;
        let mut hasher = Sha256::new();
        let mut buffer = [0u8; 128 * 1024];
        loop {
            let count = response.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            hasher.update(&buffer[..count]);
            file.write_all(&buffer[..count])?;
        }
        file.flush()?;
        let actual = format!("sha256:{}", hex::encode(hasher.finalize()));
        if actual != expected {
            let _ = fs::remove_file(&temp);
            bail!("blob digest mismatch: expected {expected}, got {actual}");
        }
        fs::rename(temp, path)?;
        Ok(())
    }

    fn request(&self, url: &str, accept: Option<&str>) -> Result<Response> {
        let mut request = self.client.get(url);
        request = self.apply_auth(request);
        if let Some(value) = accept {
            request = request.header(ACCEPT, value);
        }
        let response = request.send()?;
        if response.status().is_success() {
            return Ok(response);
        }
        if response.status() != reqwest::StatusCode::UNAUTHORIZED {
            let status = response.status();
            let body = response.text().unwrap_or_default();
            bail!("registry request failed ({status}): {}", truncate(&body));
        }
        let challenge = response
            .headers()
            .get(WWW_AUTHENTICATE)
            .and_then(|v| v.to_str().ok())
            .context("registry returned 401 without WWW-Authenticate")?;
        let token = self.fetch_token(challenge)?;
        let mut retry = self
            .client
            .get(url)
            .header(AUTHORIZATION, format!("Bearer {token}"));
        if let Some(value) = accept {
            retry = retry.header(ACCEPT, value);
        }
        let response = retry.send()?;
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().unwrap_or_default();
            bail!(
                "authenticated registry request failed ({status}): {}",
                truncate(&body)
            );
        }
        Ok(response)
    }

    fn fetch_token(&self, challenge: &str) -> Result<String> {
        let mut parts = challenge.splitn(2, ' ');
        let scheme = parts.next().unwrap_or_default();
        if !scheme.eq_ignore_ascii_case("bearer") {
            bail!("unsupported registry auth scheme: {scheme}");
        }
        let params = parts.next().unwrap_or_default();
        let mut realm = None;
        let mut service = None;
        let mut scope = None;
        for item in params.split(',') {
            let Some((key, value)) = item.trim().split_once('=') else {
                continue;
            };
            let value = value.trim_matches('"');
            match key {
                "realm" => realm = Some(value.to_owned()),
                "service" => service = Some(value.to_owned()),
                "scope" => scope = Some(value.to_owned()),
                _ => {}
            }
        }
        let realm = realm.context("bearer challenge has no realm")?;
        let mut query = Vec::new();
        if let Some(service) = service {
            query.push(("service", service));
        }
        if let Some(scope) = scope {
            query.push(("scope", scope));
        }
        let mut request = self.client.get(realm).query(&query);
        if let Some(auth) = &self.auth {
            if let Some((username, password)) = &auth.basic {
                request = request.basic_auth(username, Some(password));
            }
        }
        let response: TokenResponse = request.send()?.error_for_status()?.json()?;
        response
            .token
            .or(response.access_token)
            .context("token response has no token")
    }

    fn apply_auth(
        &self,
        request: reqwest::blocking::RequestBuilder,
    ) -> reqwest::blocking::RequestBuilder {
        match &self.auth {
            Some(RegistryAuth {
                basic: Some((username, password)),
                ..
            }) => request.basic_auth(username, Some(password)),
            Some(RegistryAuth {
                identity_token: Some(token),
                ..
            }) => request.header(AUTHORIZATION, format!("Bearer {token}")),
            _ => request,
        }
    }

    fn base_url(&self) -> String {
        if self.registry == "docker.io" {
            "https://registry-1.docker.io".into()
        } else if self.registry.starts_with("http://") || self.registry.starts_with("https://") {
            self.registry.trim_end_matches('/').into()
        } else {
            format!("https://{}", self.registry)
        }
    }

    fn base_url_for(&self, repository: &str) -> String {
        format!("{}/v2/{}", self.base_url(), repository)
    }
}

#[derive(Debug, Clone, Default)]
struct RegistryAuth {
    basic: Option<(String, String)>,
    identity_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DockerConfig {
    #[serde(default)]
    auths: HashMap<String, DockerAuthEntry>,
}

#[derive(Debug, Deserialize)]
struct DockerAuthEntry {
    auth: Option<String>,
    identitytoken: Option<String>,
}

fn load_registry_auth(registry: &str) -> Option<RegistryAuth> {
    if let (Ok(username), Ok(password)) = (
        std::env::var("VBOX_REGISTRY_USERNAME"),
        std::env::var("VBOX_REGISTRY_PASSWORD"),
    ) {
        return Some(RegistryAuth {
            basic: Some((username, password)),
            identity_token: None,
        });
    }

    let config_path = dirs::home_dir()?.join(".docker").join("config.json");
    let bytes = fs::read(config_path).ok()?;
    let config: DockerConfig = serde_json::from_slice(&bytes).ok()?;
    config
        .auths
        .into_iter()
        .find(|(key, _)| registry_matches(key, registry))
        .and_then(|(_, entry)| {
            if let Some(encoded) = entry.auth {
                let decoded = base64::engine::general_purpose::STANDARD
                    .decode(encoded)
                    .ok()?;
                let value = String::from_utf8(decoded).ok()?;
                let (username, password) = value.split_once(':')?;
                return Some(RegistryAuth {
                    basic: Some((username.to_owned(), password.to_owned())),
                    identity_token: None,
                });
            }
            entry.identitytoken.map(|token| RegistryAuth {
                basic: None,
                identity_token: Some(token),
            })
        })
}

fn registry_matches(config_key: &str, registry: &str) -> bool {
    let host = config_key
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .split('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    host == registry
        || (registry == "docker.io"
            && ["index.docker.io", "registry-1.docker.io"].contains(&host.as_str()))
}

#[derive(Debug, Deserialize)]
struct ImageConfig {
    #[serde(default)]
    architecture: String,
    #[serde(default)]
    os: String,
    #[serde(default)]
    config: ImageConfigDetails,
}

#[derive(Debug, Default, Deserialize)]
struct ImageConfigDetails {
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

#[derive(Debug, Deserialize)]
struct TokenResponse {
    token: Option<String>,
    access_token: Option<String>,
}

fn blob_name(digest: &str) -> String {
    digest.replace(':', "_")
}

fn digest_json(value: &Value) -> String {
    let mut hasher = Sha256::new();
    hasher.update(serde_json::to_vec(value).unwrap_or_default());
    format!("sha256:{}", hex::encode(hasher.finalize()))
}

fn truncate(value: &str) -> String {
    let value = value.trim();
    if value.len() > 300 {
        format!("{}...", &value[..300])
    } else {
        value.into()
    }
}

#[cfg(test)]
mod tests {
    use super::{registry_matches, ImageReference, Platform};

    #[test]
    fn parses_docker_hub_short_name() {
        let value = ImageReference::parse("alpine").unwrap();
        assert_eq!(value.registry, "docker.io");
        assert_eq!(value.repository, "library/alpine");
        assert_eq!(value.reference, "latest");
    }

    #[test]
    fn parses_registry_port_and_tag() {
        let value = ImageReference::parse("localhost:5000/team/app:v1").unwrap();
        assert_eq!(value.registry, "localhost:5000");
        assert_eq!(value.repository, "team/app");
        assert_eq!(value.reference, "v1");
    }

    #[test]
    fn matches_docker_config_registry_aliases() {
        assert!(registry_matches("https://index.docker.io/v1/", "docker.io"));
        assert!(registry_matches("registry-1.docker.io", "docker.io"));
        assert!(!registry_matches("ghcr.io", "docker.io"));
    }

    #[test]
    fn parses_docker_platforms() {
        let value = Platform::parse("linux/amd64").unwrap();
        assert_eq!(value.label(), "linux/amd64");
        let value = Platform::parse("linux/arm64/v8").unwrap();
        assert_eq!(value.label(), "linux/arm64/v8");
        assert!(Platform::parse("linux").is_err());
        assert!(Platform::parse("linux/amd64/v8/extra").is_err());
    }
}
