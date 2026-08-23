use anyhow::{bail, Context, Result};
use serde_yaml::{Mapping, Value};
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub(crate) struct ComposeProject {
    pub name: String,
    pub services: BTreeMap<String, ComposeService>,
    pub volumes: BTreeMap<String, String>,
    pub directory: PathBuf,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ComposeService {
    pub image: Option<String>,
    pub build: Option<ComposeBuild>,
    pub container_name: Option<String>,
    pub environment: Vec<String>,
    pub ports: Vec<String>,
    pub volumes: Vec<ComposeVolume>,
    pub workdir: Option<String>,
    pub user: Option<String>,
    pub entrypoint: Option<Vec<String>>,
    pub command: Vec<String>,
    pub depends_on: Vec<String>,
    pub restart: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct ComposeBuild {
    pub context: PathBuf,
    pub dockerfile: PathBuf,
    pub args: Vec<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct ComposeVolume {
    pub source: String,
    pub target: String,
    pub read_only: bool,
    pub named: bool,
}

pub(crate) fn load(path: &Path, project_name: Option<&str>) -> Result<ComposeProject> {
    let directory = path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let text = fs::read_to_string(path)
        .with_context(|| format!("reading Compose file {}", path.display()))?;
    let variables = load_variables(&directory);
    parse_text(&interpolate(&text, &variables), &directory, project_name)
}

fn parse_text(text: &str, directory: &Path, project_name: Option<&str>) -> Result<ComposeProject> {
    let root: Value = serde_yaml::from_str(text).context("parsing Compose YAML")?;
    let root_map = root
        .as_mapping()
        .context("Compose document must be a mapping")?;
    let services_value = root_map
        .get(Value::String("services".into()))
        .context("Compose file has no services mapping")?;
    let services_map = services_value
        .as_mapping()
        .context("Compose services must be a mapping")?;
    let name = project_name
        .map(sanitize_name)
        .or_else(|| {
            scalar_string(
                root_map
                    .get(Value::String("name".into()))
                    .unwrap_or(&Value::Null),
            )
            .map(|value| sanitize_name(&value))
        })
        .unwrap_or_else(|| default_project_name(directory));

    let mut services = BTreeMap::new();
    for (service_name, value) in services_map {
        let service_name = service_name
            .as_str()
            .context("Compose service names must be strings")?;
        let map = value
            .as_mapping()
            .with_context(|| format!("Compose service {service_name} must be a mapping"))?;
        services.insert(service_name.to_owned(), parse_service(map, directory)?);
    }
    if services.is_empty() {
        bail!("Compose file has no services");
    }

    let mut volumes = BTreeMap::new();
    if let Some(value) = root_map.get(Value::String("volumes".into())) {
        let map = value
            .as_mapping()
            .context("Compose volumes must be a mapping")?;
        for (key, value) in map {
            let key = key
                .as_str()
                .context("Compose volume names must be strings")?;
            let actual = value
                .as_mapping()
                .and_then(|mapping| mapping.get(Value::String("name".into())))
                .and_then(scalar_string)
                .unwrap_or_else(|| key.to_owned());
            volumes.insert(key.to_owned(), actual);
        }
    }

    Ok(ComposeProject {
        name,
        services,
        volumes,
        directory: directory.to_path_buf(),
    })
}

fn parse_service(map: &Mapping, directory: &Path) -> Result<ComposeService> {
    let mut service = ComposeService::default();
    service.image = map
        .get(Value::String("image".into()))
        .and_then(scalar_string);
    service.container_name = map
        .get(Value::String("container_name".into()))
        .and_then(scalar_string);
    service.workdir = map
        .get(Value::String("working_dir".into()))
        .and_then(scalar_string);
    service.user = map
        .get(Value::String("user".into()))
        .and_then(scalar_string);
    service.environment = parse_environment(map.get(Value::String("environment".into())))?;
    service.ports = parse_string_list(map.get(Value::String("ports".into())))?;
    service.volumes = parse_volumes(map.get(Value::String("volumes".into())))?;
    service.entrypoint = parse_command(map.get(Value::String("entrypoint".into())))?;
    service.command = parse_command(map.get(Value::String("command".into())))?.unwrap_or_default();
    service.depends_on = parse_depends_on(map.get(Value::String("depends_on".into())))?;
    service.restart = map
        .get(Value::String("restart".into()))
        .and_then(scalar_string);
    service.build = parse_build(map.get(Value::String("build".into())), directory)?;
    if service.image.is_none() && service.build.is_none() {
        bail!("Compose service has neither image nor build");
    }
    Ok(service)
}

fn parse_build(value: Option<&Value>, directory: &Path) -> Result<Option<ComposeBuild>> {
    let Some(value) = value else { return Ok(None) };
    if let Some(context) = value.as_str() {
        return Ok(Some(ComposeBuild {
            context: resolve_path(directory, context),
            dockerfile: PathBuf::from("Dockerfile"),
            args: Vec::new(),
        }));
    }
    let map = value
        .as_mapping()
        .context("Compose build must be a path or mapping")?;
    let context = map
        .get(Value::String("context".into()))
        .and_then(scalar_string)
        .unwrap_or_else(|| ".".into());
    let dockerfile = map
        .get(Value::String("dockerfile".into()))
        .and_then(scalar_string)
        .unwrap_or_else(|| "Dockerfile".into());
    let args = parse_key_value_list(map.get(Value::String("args".into())))?;
    Ok(Some(ComposeBuild {
        context: resolve_path(directory, &context),
        dockerfile: PathBuf::from(dockerfile),
        args,
    }))
}

fn parse_environment(value: Option<&Value>) -> Result<Vec<String>> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    if let Some(map) = value.as_mapping() {
        let mut result = Vec::new();
        for (key, value) in map {
            let key = key
                .as_str()
                .context("Compose environment keys must be strings")?;
            let value = scalar_string(value).unwrap_or_default();
            result.push(format!("{key}={value}"));
        }
        return Ok(result);
    }
    value
        .as_sequence()
        .context("Compose environment must be a mapping or list")?
        .iter()
        .map(|value| {
            scalar_string(value).context("Compose environment list entries must be strings")
        })
        .collect()
}

fn parse_key_value_list(value: Option<&Value>) -> Result<Vec<String>> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    if let Some(map) = value.as_mapping() {
        let mut result = Vec::new();
        for (key, value) in map {
            let key = key
                .as_str()
                .context("Compose mapping keys must be strings")?;
            result.push(format!(
                "{key}={}",
                scalar_string(value).unwrap_or_default()
            ));
        }
        return Ok(result);
    }
    value
        .as_sequence()
        .context("Compose value must be a mapping or list")?
        .iter()
        .map(|value| scalar_string(value).context("Compose list entries must be strings"))
        .collect()
}

fn parse_string_list(value: Option<&Value>) -> Result<Vec<String>> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    if let Some(sequence) = value.as_sequence() {
        return sequence
            .iter()
            .map(|value| scalar_string(value).context("Compose list entries must be scalar values"))
            .collect();
    }
    Ok(vec![
        scalar_string(value).context("Compose value must be a scalar or list")?
    ])
}

fn parse_command(value: Option<&Value>) -> Result<Option<Vec<String>>> {
    let Some(value) = value else { return Ok(None) };
    if let Some(sequence) = value.as_sequence() {
        return Ok(Some(
            sequence
                .iter()
                .map(|value| {
                    scalar_string(value).context("Compose command entries must be strings")
                })
                .collect::<Result<Vec<_>>>()?,
        ));
    }
    let value = scalar_string(value).context("Compose command must be a string or list")?;
    Ok(Some(split_words(&value)))
}

fn parse_depends_on(value: Option<&Value>) -> Result<Vec<String>> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    if let Some(sequence) = value.as_sequence() {
        return sequence
            .iter()
            .map(|value| scalar_string(value).context("Compose dependency names must be strings"))
            .collect();
    }
    let map = value
        .as_mapping()
        .context("Compose depends_on must be a list or mapping")?;
    map.keys()
        .map(|value| scalar_string(value).context("Compose dependency names must be strings"))
        .collect()
}

fn parse_volumes(value: Option<&Value>) -> Result<Vec<ComposeVolume>> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let entries = value
        .as_sequence()
        .context("Compose volumes must be a list")?;
    entries
        .iter()
        .map(|value| {
            let value = scalar_string(value).context("Compose volume entries must be strings")?;
            let (value, read_only) = match value.rsplit_once(':') {
                Some((base, mode)) if mode == "ro" || mode == "rw" => (base, mode == "ro"),
                _ => (value.as_str(), false),
            };
            let (source, target) = split_volume(value)?;
            let named = !source.contains('/') && !source.contains('\\') && !source.contains(':');
            Ok(ComposeVolume {
                source,
                target,
                read_only,
                named,
            })
        })
        .collect()
}

fn split_volume(value: &str) -> Result<(String, String)> {
    let parts: Vec<&str> = value.split(':').collect();
    if parts.len() < 2 {
        bail!("invalid Compose volume {value}; expected SOURCE:TARGET");
    }
    if parts[0].len() == 1
        && parts[0]
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphabetic())
    {
        if parts.len() < 3 {
            bail!("invalid Windows Compose volume {value}; expected DRIVE:\\SOURCE:TARGET");
        }
        return Ok((format!("{}:{}", parts[0], parts[1]), parts[2..].join(":")));
    }
    let target = parts.last().unwrap().to_string();
    let source = parts[..parts.len() - 1].join(":");
    if source.is_empty() || target.is_empty() || !target.starts_with('/') {
        bail!("invalid Compose volume {value}; target must be an absolute path");
    }
    Ok((source, target))
}

fn load_variables(directory: &Path) -> BTreeMap<String, String> {
    let mut result: BTreeMap<String, String> = env::vars().collect();
    let path = directory.join(".env");
    let Ok(text) = fs::read_to_string(path) else {
        return result;
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        result
            .entry(key.trim().to_owned())
            .or_insert_with(|| value.trim().trim_matches(['"', '\'']).to_owned());
    }
    result
}

fn interpolate(text: &str, variables: &BTreeMap<String, String>) -> String {
    let mut output = String::with_capacity(text.len());
    let mut remaining = text;
    while let Some(start) = remaining.find("${") {
        output.push_str(&remaining[..start]);
        let after = &remaining[start + 2..];
        let Some(end) = after.find('}') else {
            output.push_str("${");
            remaining = after;
            break;
        };
        let expression = &after[..end];
        output.push_str(&resolve_variable(expression, variables));
        remaining = &after[end + 1..];
    }
    output.push_str(remaining);
    output
}

fn resolve_variable(expression: &str, variables: &BTreeMap<String, String>) -> String {
    for separator in [":-", "-"] {
        if let Some((key, default)) = expression.split_once(separator) {
            return variables
                .get(key)
                .filter(|value| separator == "-" || !value.is_empty())
                .cloned()
                .unwrap_or_else(|| default.to_owned());
        }
    }
    variables.get(expression).cloned().unwrap_or_default()
}

fn scalar_string(value: &Value) -> Option<String> {
    match value {
        Value::String(value) => Some(value.clone()),
        Value::Number(value) => Some(value.to_string()),
        Value::Bool(value) => Some(value.to_string()),
        Value::Null => None,
        Value::Sequence(_) | Value::Mapping(_) | Value::Tagged(_) => None,
    }
}

fn resolve_path(directory: &Path, value: &str) -> PathBuf {
    let path = Path::new(value);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        directory.join(path)
    }
}

fn split_words(value: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    let mut escaped = false;
    for ch in value.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
        } else if ch == '\\' && quote != Some('\'') {
            escaped = true;
        } else if Some(ch) == quote {
            quote = None;
        } else if quote.is_none() && (ch == '\'' || ch == '"') {
            quote = Some(ch);
        } else if quote.is_none() && ch.is_whitespace() {
            if !current.is_empty() {
                result.push(std::mem::take(&mut current));
            }
        } else {
            current.push(ch);
        }
    }
    if !current.is_empty() {
        result.push(current);
    }
    result
}

fn sanitize_name(value: &str) -> String {
    let mut result = value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect::<String>();
    if result.is_empty() {
        result.push_str("vbox");
    }
    result
}

fn default_project_name(directory: &Path) -> String {
    directory
        .file_name()
        .and_then(|value| value.to_str())
        .map(sanitize_name)
        .unwrap_or_else(|| "vbox".into())
}

#[cfg(test)]
mod tests {
    use super::parse_text;
    use std::path::Path;

    #[test]
    fn parses_compose_interpolation_and_common_service_fields() {
        let project = parse_text(
            r#"
services:
  app:
    image: example/app:latest
    container_name: app
    restart: unless-stopped
    environment:
      PORT: "3000"
    ports:
      - "127.0.0.1:8080:3000"
    volumes:
      - data:/data
      - ./config:/etc/app:ro
    depends_on:
      db:
        condition: service_started
volumes:
  data:
    name: custom-data
"#,
            Path::new("C:/project"),
            Some("demo"),
        )
        .unwrap();
        let app = project.services.get("app").unwrap();
        assert_eq!(project.name, "demo");
        assert_eq!(project.volumes["data"], "custom-data");
        assert_eq!(app.ports, vec!["127.0.0.1:8080:3000"]);
        assert_eq!(app.volumes[0].target, "/data");
        assert!(app.volumes[0].named);
        assert!(app.volumes[1].read_only);
        assert_eq!(app.depends_on, vec!["db"]);
        assert_eq!(app.restart.as_deref(), Some("unless-stopped"));
    }

    #[test]
    fn parses_windows_volume_paths() {
        let project = parse_text(
            "services:\n  app:\n    image: alpine\n    volumes:\n      - 'C:\\\\data:/data:ro'\n",
            Path::new("C:/project"),
            None,
        )
        .unwrap();
        let volume = &project.services["app"].volumes[0];
        assert_eq!(volume.source, "C:\\\\data");
        assert!(volume.read_only);
    }
}
