use crate::store::{ImageRecord, LayerRecord, Store};
use anyhow::{bail, Context, Result};
use reqwest::blocking::{Client, Response};
use reqwest::header::{ACCEPT, AUTHORIZATION, WWW_AUTHENTICATE};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::PathBuf;

const MANIFEST_ACCEPT: &str = "application/vnd.oci.image.index.v1+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.docker.distribution.manifest.v2+json";
const MAX_JSON_RESPONSE: u64 = 16 * 1024 * 1024;
const MAX_LAYER_BYTES: u64 = 16 * 1024 * 1024 * 1024;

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

pub struct RegistryClient {
    registry: String,
    client: Client,
}

impl RegistryClient {
    pub fn new(registry: String) -> Self {
        Self {
            registry,
            client: Client::builder()
                .user_agent(concat!("vbox/", env!("CARGO_PKG_VERSION")))
                .connect_timeout(std::time::Duration::from_secs(15))
                .timeout(std::time::Duration::from_secs(10 * 60))
                .build()
                .expect("valid reqwest client"),
        }
    }

    pub fn pull(&self, store: &Store, reference: &ImageReference) -> Result<ImageRecord> {
        let manifest_url = format!(
            "{}/v2/{}/manifests/{}",
            self.base_url(),
            reference.repository,
            reference.reference
        );
        let manifest_bytes = read_limited(
            self.request(&manifest_url, Some(MANIFEST_ACCEPT))?,
            MAX_JSON_RESPONSE,
        )
        .context("reading image manifest")?;
        let (manifest, manifest_digest) =
            self.resolve_manifest(&manifest_bytes, &manifest_url, &reference.reference)?;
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
        let config_bytes = read_limited(self.request(&config_url, None)?, MAX_JSON_RESPONSE)?;
        verify_digest(&config_bytes, &config_digest)?;
        let config: ImageConfig =
            serde_json::from_slice(&config_bytes).context("parsing image config")?;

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
            if !blob.exists() || !verify_file_digest(&blob, &digest)? {
                if blob.exists() {
                    fs::remove_file(&blob)?;
                }
                let url = format!(
                    "{}/blobs/{digest}",
                    self.base_url_for(&reference.repository)
                );
                self.download_blob(&url, &blob, &digest, size)?;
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
        manifest_bytes: &[u8],
        manifest_url: &str,
        requested_reference: &str,
    ) -> Result<(Value, String)> {
        let manifest: Value = serde_json::from_slice(manifest_bytes)?;
        if requested_reference.starts_with("sha256:") {
            verify_digest(manifest_bytes, requested_reference)?;
        }
        let Some(entries) = manifest.get("manifests").and_then(Value::as_array) else {
            let digest = digest_bytes(manifest_bytes);
            if requested_reference.starts_with("sha256:") && requested_reference != digest {
                bail!("manifest digest mismatch: expected {requested_reference}, got {digest}");
            }
            return Ok((manifest.clone(), digest));
        };
        let host_os = if cfg!(windows) {
            "linux"
        } else {
            match std::env::consts::OS {
                "macos" => "darwin",
                value => value,
            }
        };
        let host_arch = match std::env::consts::ARCH {
            "x86_64" => "amd64",
            "aarch64" => "arm64",
            value => value,
        };
        let selected = entries
            .iter()
            .find(|entry| {
                entry
                    .get("platform")
                    .and_then(|v| v.get("os"))
                    .and_then(Value::as_str)
                    == Some(host_os)
                    && entry
                        .get("platform")
                        .and_then(|v| v.get("architecture"))
                        .and_then(Value::as_str)
                        == Some(host_arch)
            })
            .context("manifest list has no compatible host platform")?;
        let digest = selected
            .get("digest")
            .and_then(Value::as_str)
            .context("manifest list entry has no digest")?;
        let base = manifest_url
            .rsplit_once("/manifests/")
            .map(|v| v.0)
            .unwrap_or(manifest_url);
        let url = format!("{base}/manifests/{digest}");
        let bytes = read_limited(
            self.request(&url, Some(MANIFEST_ACCEPT))?,
            MAX_JSON_RESPONSE,
        )?;
        verify_digest(&bytes, digest)?;
        Ok((serde_json::from_slice(&bytes)?, digest.to_owned()))
    }

    fn download_blob(
        &self,
        url: &str,
        path: &PathBuf,
        expected: &str,
        expected_size: u64,
    ) -> Result<()> {
        let temp = path.with_extension("download");
        let mut response = self.request(url, None)?;
        if response
            .content_length()
            .is_some_and(|length| length > MAX_LAYER_BYTES)
        {
            bail!("layer is too large to download: {expected}");
        }
        let mut file = File::create(&temp)?;
        let mut hasher = Sha256::new();
        let mut buffer = [0u8; 128 * 1024];
        let mut total = 0_u64;
        loop {
            let count = response.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            total = total.saturating_add(count as u64);
            if total > MAX_LAYER_BYTES {
                let _ = fs::remove_file(&temp);
                bail!("layer is too large to download: {expected}");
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
        if expected_size != 0 && total != expected_size {
            let _ = fs::remove_file(&temp);
            bail!("blob size mismatch: expected {expected_size}, got {total}");
        }
        fs::rename(temp, path)?;
        Ok(())
    }

    fn request(&self, url: &str, accept: Option<&str>) -> Result<Response> {
        let mut request = self.client.get(url);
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
        let response = self
            .client
            .get(realm)
            .query(&query)
            .send()?
            .error_for_status()?
            .bytes()?;
        let response: TokenResponse =
            serde_json::from_slice(&response).context("parsing registry token response")?;
        response
            .token
            .or(response.access_token)
            .context("token response has no token")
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
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    token: Option<String>,
    access_token: Option<String>,
}

fn blob_name(digest: &str) -> String {
    digest.replace(':', "_")
}

fn digest_bytes(value: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(value);
    format!("sha256:{}", hex::encode(hasher.finalize()))
}

fn verify_digest(bytes: &[u8], expected: &str) -> Result<()> {
    let actual = digest_bytes(bytes);
    if actual != expected {
        bail!("digest mismatch: expected {expected}, got {actual}");
    }
    Ok(())
}

fn verify_file_digest(path: &PathBuf, expected: &str) -> Result<bool> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 128 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    Ok(format!("sha256:{}", hex::encode(hasher.finalize())) == expected)
}

fn truncate(value: &str) -> String {
    let value = value.trim();
    if value.len() > 300 {
        format!("{}...", &value[..300])
    } else {
        value.into()
    }
}

fn read_limited(mut response: Response, limit: u64) -> Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|length| length > limit)
    {
        bail!("registry response exceeds the {limit} byte limit");
    }
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 128 * 1024];
    let mut total = 0_u64;
    loop {
        let count = response.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        total = total.saturating_add(count as u64);
        if total > limit {
            bail!("registry response exceeds the {limit} byte limit");
        }
        bytes.extend_from_slice(&buffer[..count]);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::ImageReference;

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
}
