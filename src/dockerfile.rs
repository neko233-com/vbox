use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone)]
pub struct Dockerfile {
    pub global_args: Vec<(String, Option<String>)>,
    pub stages: Vec<Stage>,
}

#[derive(Debug, Clone)]
pub struct Stage {
    pub name: Option<String>,
    pub base: String,
    pub instructions: Vec<Instruction>,
}

#[derive(Debug, Clone)]
pub struct RunMount {
    pub kind: String,
    pub source: Option<String>,
    pub target: String,
    pub from: Option<String>,
    pub read_only: bool,
}

#[derive(Debug, Clone)]
pub enum Instruction {
    Arg(String, Option<String>),
    Env(Vec<(String, String)>),
    Workdir(String),
    Run {
        command: String,
        mounts: Vec<RunMount>,
    },
    Copy {
        from: Option<String>,
        excludes: Vec<String>,
        sources: Vec<String>,
        destination: String,
    },
    Add {
        sources: Vec<String>,
        destination: String,
    },
    Entrypoint(Vec<String>),
    Cmd(Vec<String>),
    User(String),
    Label(Vec<(String, String)>),
    Expose(Vec<String>),
    Volume(Vec<String>),
    StopSignal(String),
    Shell(Vec<String>),
}

impl Dockerfile {
    pub fn parse(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path)
            .with_context(|| format!("reading Dockerfile {}", path.display()))?;
        Self::parse_text(&text)
    }

    pub fn parse_text(text: &str) -> Result<Self> {
        let lines = logical_lines(text)?;
        let mut global_args = Vec::new();
        let mut stages = Vec::new();
        for line in lines {
            let (keyword, value) = split_instruction(&line)?;
            if keyword == "ARG" && stages.is_empty() {
                global_args.push(parse_arg(&value)?);
                continue;
            }
            if keyword == "FROM" {
                let (base, name) = parse_from(&value)?;
                stages.push(Stage {
                    name,
                    base,
                    instructions: Vec::new(),
                });
                continue;
            }
            let stage = stages
                .last_mut()
                .context("Dockerfile instruction appears before FROM")?;
            stage
                .instructions
                .push(parse_instruction(&keyword, &value)?);
        }
        if stages.is_empty() {
            bail!("Dockerfile has no FROM instruction");
        }
        Ok(Self {
            global_args,
            stages,
        })
    }
}

fn logical_lines(text: &str) -> Result<Vec<String>> {
    let mut lines = Vec::new();
    let mut current = String::new();
    for raw in text.lines() {
        let line = raw.trim_end();
        if current.is_empty() && (line.trim().is_empty() || line.trim_start().starts_with('#')) {
            continue;
        }
        let continued = line.ends_with('\\');
        let part = if continued {
            line[..line.len() - 1].trim_end()
        } else {
            line
        };
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(part.trim_start());
        if !continued {
            lines.push(current.trim().to_owned());
            current.clear();
        }
    }
    if !current.is_empty() {
        bail!("Dockerfile ends with a continuation line");
    }
    Ok(lines)
}

fn split_instruction(line: &str) -> Result<(String, String)> {
    let (keyword, value) = line
        .split_once(char::is_whitespace)
        .context("Dockerfile instruction has no value")?;
    Ok((keyword.to_ascii_uppercase(), value.trim().to_owned()))
}

fn parse_instruction(keyword: &str, value: &str) -> Result<Instruction> {
    match keyword {
        "ARG" => {
            let (name, default) = parse_arg(value)?;
            Ok(Instruction::Arg(name, default))
        }
        "ENV" => Ok(Instruction::Env(parse_key_values(value)?)),
        "WORKDIR" => Ok(Instruction::Workdir(unquote(value))),
        "RUN" => parse_run(value),
        "COPY" => parse_copy(value, false),
        "ADD" => parse_copy(value, true),
        "ENTRYPOINT" => Ok(Instruction::Entrypoint(parse_json_or_shell(value)?)),
        "CMD" => Ok(Instruction::Cmd(parse_json_or_shell(value)?)),
        "USER" => Ok(Instruction::User(unquote(value))),
        "LABEL" => Ok(Instruction::Label(parse_key_values(value)?)),
        "EXPOSE" => Ok(Instruction::Expose(shell_words(value)?)),
        "VOLUME" => Ok(Instruction::Volume(parse_json_or_shell(value)?)),
        "STOPSIGNAL" => Ok(Instruction::StopSignal(unquote(value))),
        "SHELL" => Ok(Instruction::Shell(parse_json_or_shell(value)?)),
        "ONBUILD" | "HEALTHCHECK" => bail!("unsupported Dockerfile instruction: {keyword}"),
        _ => bail!("unknown Dockerfile instruction: {keyword}"),
    }
}

fn parse_from(value: &str) -> Result<(String, Option<String>)> {
    let tokens = shell_words(value)?;
    let mut values = tokens.into_iter();
    let mut base = None;
    let mut name = None;
    while let Some(token) = values.next() {
        if token == "AS" {
            name = values.next();
            break;
        }
        if token.starts_with("--") {
            continue;
        }
        base = Some(token);
    }
    Ok((base.context("FROM is missing an image")?, name))
}

fn parse_arg(value: &str) -> Result<(String, Option<String>)> {
    let (name, default) = value.split_once('=').unwrap_or((value, ""));
    let name = name.trim();
    if name.is_empty() {
        bail!("ARG name is empty");
    }
    Ok((
        name.to_owned(),
        (!default.is_empty()).then(|| unquote(default.trim())),
    ))
}

fn parse_copy(value: &str, add: bool) -> Result<Instruction> {
    let tokens = shell_words(value)?;
    let mut from = None;
    let mut excludes = Vec::new();
    let mut position = 0;
    while position < tokens.len() && tokens[position].starts_with("--") {
        let option = &tokens[position];
        if let Some(value) = option.strip_prefix("--from=") {
            from = Some(value.to_owned());
        } else if let Some(value) = option.strip_prefix("--exclude=") {
            excludes.push(value.to_owned());
        }
        position += 1;
    }
    if tokens.len() - position < 2 {
        bail!("COPY/ADD requires a source and destination");
    }
    let mut paths = tokens[position..].to_vec();
    let destination = paths.pop().context("COPY destination is missing")?;
    if add {
        Ok(Instruction::Add {
            sources: paths,
            destination,
        })
    } else {
        Ok(Instruction::Copy {
            from,
            excludes,
            sources: paths,
            destination,
        })
    }
}

fn parse_run(value: &str) -> Result<Instruction> {
    let mut rest = value.trim();
    let mut mounts = Vec::new();
    while rest.starts_with("--") {
        let (option, next) = rest
            .split_once(char::is_whitespace)
            .context("RUN option is missing a command")?;
        if let Some(spec) = option.strip_prefix("--mount=") {
            mounts.push(parse_run_mount(spec)?);
        } else if !option.starts_with("--network=") && !option.starts_with("--security=") {
            bail!("unsupported RUN option: {option}");
        }
        rest = next.trim_start();
    }
    if rest.is_empty() {
        bail!("RUN command is empty");
    }
    Ok(Instruction::Run {
        command: rest.to_owned(),
        mounts,
    })
}

fn parse_run_mount(value: &str) -> Result<RunMount> {
    let mut kind = "bind".to_owned();
    let mut source = None;
    let mut target = None;
    let mut from = None;
    let mut read_only = false;
    for item in value.split(',') {
        let (key, value) = item.split_once('=').unwrap_or((item, ""));
        match key {
            "type" => kind = unquote(value),
            "source" | "src" => source = Some(unquote(value)),
            "target" | "dst" | "destination" => target = Some(unquote(value)),
            "from" => from = Some(unquote(value)),
            "ro" | "readonly" => read_only = true,
            "rw" => read_only = false,
            _ => {}
        }
    }
    let target = target.context("RUN --mount is missing target")?;
    Ok(RunMount {
        kind,
        source,
        target,
        from,
        read_only,
    })
}

fn parse_key_values(value: &str) -> Result<Vec<(String, String)>> {
    let tokens = shell_words(value)?;
    let mut values = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        let token = &tokens[index];
        if let Some((key, value)) = token.split_once('=') {
            values.push((key.to_owned(), value.to_owned()));
            index += 1;
        } else if index + 1 < tokens.len() {
            values.push((token.clone(), tokens[index + 1].clone()));
            index += 2;
        } else {
            bail!("key/value instruction is missing a value for {token}");
        }
    }
    Ok(values)
}

fn parse_json_or_shell(value: &str) -> Result<Vec<String>> {
    let value = value.trim();
    if value.starts_with('[') {
        let parsed: Value = serde_json::from_str(value).context("invalid JSON array")?;
        return parsed
            .as_array()
            .context("Dockerfile JSON form must be an array")?
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_owned)
                    .context("Dockerfile JSON array values must be strings")
            })
            .collect();
    }
    Ok(vec!["/bin/sh".into(), "-c".into(), unquote(value)])
}

fn shell_words(value: &str) -> Result<Vec<String>> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    let mut escaped = false;
    for character in value.chars() {
        if escaped {
            current.push(character);
            escaped = false;
        } else if character == '\\' && quote != Some('\'') {
            escaped = true;
        } else if let Some(active) = quote {
            if character == active {
                quote = None;
            } else {
                current.push(character);
            }
        } else if character == '\'' || character == '"' {
            quote = Some(character);
        } else if character.is_whitespace() {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
        } else {
            current.push(character);
        }
    }
    if escaped || quote.is_some() {
        bail!("unterminated quote or escape in Dockerfile value");
    }
    if !current.is_empty() {
        words.push(current);
    }
    Ok(words)
}

fn unquote(value: &str) -> String {
    let value = value.trim();
    if value.len() >= 2
        && ((value.starts_with('"') && value.ends_with('"'))
            || (value.starts_with('\'') && value.ends_with('\'')))
    {
        value[1..value.len() - 1].to_owned()
    } else {
        value.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::{Dockerfile, Instruction};

    #[test]
    fn parses_multistage_buildkit_dockerfile() {
        let dockerfile = Dockerfile::parse_text(
            r#"
                ARG BASE=node:latest
                FROM --platform=$BUILDPLATFORM ${BASE} AS build
                ARG VERSION=dev
                WORKDIR /src
                COPY --exclude=.git/ package.json pnpm-lock.yaml ./
                RUN --mount=type=cache,target=/root/.cache echo ok
                COPY --from=build /src/out /app/out
                ENTRYPOINT ["/app/bin"]
                CMD ["serve"]
            "#,
        )
        .unwrap();
        assert_eq!(dockerfile.global_args.len(), 1);
        assert_eq!(dockerfile.stages.len(), 1);
        assert_eq!(dockerfile.stages[0].name.as_deref(), Some("build"));
        assert!(dockerfile.stages[0]
            .instructions
            .iter()
            .any(|instruction| matches!(
                instruction,
                Instruction::Run { command, mounts }
                    if command == "echo ok" && mounts[0].kind == "cache"
            )));
    }
}
