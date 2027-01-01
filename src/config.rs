//! `config.yml`: the models, how to start them, and the agents.

use crate::paths;
use serde::{Deserialize, Deserializer};
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

pub const TEMPLATE: &str = include_str!("template.yml");
pub const AGENTS: [&str; 3] = ["hermes", "claude", "agy"];

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "default_name")]
    pub name: String,
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default = "yes")]
    pub require_api_key: bool,
    #[serde(default, deserialize_with = "or_default")]
    pub path: Vec<String>,
    #[serde(default = "default_cooldown")]
    pub cooldown_seconds: u64,
    #[serde(default = "default_start_timeout")]
    pub start_timeout_seconds: u64,
    #[serde(default = "default_grace")]
    pub stop_grace_seconds: u64,
    #[serde(default, deserialize_with = "or_default")]
    pub models: Vec<Model>,
    #[serde(default, deserialize_with = "or_default")]
    pub agents: BTreeMap<String, Agent>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
pub enum Engine {
    #[serde(rename = "splash")]
    Splash,
    #[serde(rename = "llama.cpp", alias = "llama-server")]
    Llama,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Model {
    pub name: String,
    /// Without a command the server is started elsewhere, for example on another computer.
    pub command: Option<String>,
    #[serde(default = "local_host")]
    pub host: String,
    pub port: u16,
    #[serde(default = "default_ready")]
    pub ready: String,
    pub engine: Option<Engine>,
    #[serde(default)]
    pub text_only: bool,
    #[serde(default)]
    pub keep_host: bool,
    pub cancel: Option<String>,
    pub folder: Option<String>,
    #[serde(default, deserialize_with = "or_default")]
    pub env: Env,
    #[serde(default, deserialize_with = "or_default")]
    pub helpers: Vec<Helper>,
}

/// Another program a model needs. Started before it and stopped with it.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Helper {
    pub name: String,
    pub command: String,
    pub port: u16,
    #[serde(default = "default_ready")]
    pub ready: String,
    pub folder: Option<String>,
    #[serde(default, deserialize_with = "or_default")]
    pub env: Env,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Agent {
    pub command: Option<String>,
    /// The agent's own folder with its settings, sign-in and conversations.
    #[serde(alias = "data")]
    pub home: Option<String>,
    #[serde(default, deserialize_with = "or_default")]
    pub env: Env,
}

/// Environment variables; `null` removes one that onipa inherited.
pub type Env = BTreeMap<String, Option<EnvValue>>;

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum EnvValue {
    Text(String),
    Flag(bool),
    Integer(i64),
    Number(f64),
}

impl EnvValue {
    pub fn text(&self) -> String {
        match self {
            Self::Text(value) => value.clone(),
            Self::Flag(value) => value.to_string(),
            Self::Integer(value) => value.to_string(),
            Self::Number(value) => value.to_string(),
        }
    }
}

fn default_name() -> String { "onipa".into() }
fn default_host() -> String { "0.0.0.0".into() }
fn local_host() -> String { "127.0.0.1".into() }
fn default_ready() -> String { "/health".into() }
fn default_port() -> u16 { 9901 }
fn default_cooldown() -> u64 { 5 }
fn default_start_timeout() -> u64 { 600 }
fn default_grace() -> u64 { 20 }
fn yes() -> bool { true }

/// An empty `models:` is null in YAML; treat it as an empty list.
fn or_default<'de, D: Deserializer<'de>, T: Default + Deserialize<'de>>(source: D) -> Result<T, D::Error> {
    Ok(Option::deserialize(source)?.unwrap_or_default())
}

impl Config {
    pub fn load() -> Result<Self, String> {
        let path = paths::config();
        let text = std::fs::read_to_string(&path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => format!("There is no {} yet. Create it with onipa --config", path.display()),
            _ => format!("{}: {e}", path.display()),
        })?;
        Self::parse(&text).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let config: Self = serde_norway::from_str(text).map_err(|e| e.to_string())?;
        let mut names = HashSet::new();
        for model in &config.models {
            if !names.insert(model.name.to_lowercase()) {
                return Err(format!("the model name {} is used twice", model.name));
            }
            let bad = |name: &str| name.is_empty() || name.contains(['/', ' ']);
            if let Some(name) = model.helpers.iter().map(|h| &h.name).chain([&model.name]).find(|n| bad(n)) {
                return Err(format!("the name {name:?} must not be empty or contain spaces or slashes"));
            }
            if model.command.is_none() && !model.helpers.is_empty() {
                return Err(format!("{}: helpers need a model with a command", model.name));
            }
            for command in model.command.iter().chain(model.helpers.iter().map(|h| &h.command)) {
                words(command).map_err(|e| format!("{}: {e}", model.name))?;
            }
        }
        for (name, agent) in &config.agents {
            if !AGENTS.contains(&name.as_str()) {
                return Err(format!("unknown agent {name}; onipa knows {}", AGENTS.join(", ")));
            }
            words(agent.command.as_deref().unwrap_or(name)).map_err(|e| format!("{name}: {e}"))?;
        }
        Ok(config)
    }

    pub fn model(&self, name: &str) -> Option<&Model> {
        self.models.iter().find(|m| m.name.eq_ignore_ascii_case(name))
    }

    pub fn names(&self) -> Vec<&str> {
        self.models.iter().map(|m| m.name.as_str()).collect()
    }

    /// The folders of `path:` in front of the inherited PATH.
    pub fn search_path(&self) -> String {
        let inherited = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin:/usr/sbin:/sbin".into());
        let mut folders: Vec<String> = self.path.iter().map(|p| expand(p, &inherited)).collect();
        folders.push(inherited);
        folders.join(":")
    }
}

/// Split a command like a shell does. No shell runs, so `|`, `>` and `*` mean nothing.
pub fn words(command: &str) -> Result<Vec<String>, String> {
    let words = shell_words::split(command).map_err(|_| "the quotes in the command do not match".to_string())?;
    if words.is_empty() { Err("the command is empty".into()) } else { Ok(words) }
}

/// Replace a leading `~`, `$NAME` and `${NAME}`. Unknown names stay as they are.
pub fn expand(text: &str, search_path: &str) -> String {
    let home = paths::home().to_string_lossy().into_owned();
    let mut text = text.to_string();
    if text == "~" || text.starts_with("~/") {
        text.replace_range(..1, &home);
    } else if let Some(at) = text.find("=~/") {
        text.replace_range(at + 1..at + 2, &home); // --folder=~/models
    }
    let pattern = regex::Regex::new(r"\$(?:\{(\w+)\}|(\w+))").expect("valid pattern");
    pattern
        .replace_all(&text, |found: &regex::Captures| {
            let name = found.get(1).or(found.get(2)).map_or("", |m| m.as_str());
            if name == "PATH" { search_path.to_string() } else { std::env::var(name).unwrap_or_else(|_| found[0].to_string()) }
        })
        .into_owned()
}

pub fn expand_path(text: &str) -> PathBuf {
    PathBuf::from(expand(text, ""))
}

/// A command ready to run, with its folder and environment.
pub fn prepare(command: &str, folder: Option<&str>, env: &Env, search_path: &str) -> Result<std::process::Command, String> {
    let words: Vec<String> = words(command)?.iter().map(|w| expand(w, search_path)).collect();
    let mut changes: Vec<(&String, Option<String>)> =
        env.iter().map(|(k, v)| (k, v.as_ref().map(|v| expand(&v.text(), search_path)))).collect();
    let path = match changes.iter().position(|(k, _)| *k == "PATH") {
        Some(at) => changes.swap_remove(at).1.unwrap_or_default(),
        None => search_path.to_string(),
    };
    let program = find_program(&words[0], &path).ok_or_else(|| format!("{} was not found", words[0]))?;
    let mut prepared = std::process::Command::new(program);
    prepared.args(&words[1..]).env("PATH", path);
    prepared.current_dir(folder.map_or_else(paths::home, expand_path));
    for (name, value) in changes {
        match value {
            Some(value) => prepared.env(name, value),
            None => prepared.env_remove(name),
        };
    }
    Ok(prepared)
}

pub fn set_port(port: u16) -> Result<(), String> {
    if port == 0 {
        return Err("Port must be between 1 and 65535.".into());
    }
    let path = paths::config();
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut replaced = false;
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        if !replaced && line == trimmed && trimmed.starts_with("port:") {
            let comment = line
                .find('#')
                .map(|idx| format!(" {}", line[idx..].trim_end()))
                .unwrap_or_default();
            out.push(format!("port: {port}{comment}"));
            replaced = true;
        } else {
            out.push(line.to_string());
        }
    }
    if !replaced {
        out.push(format!("port: {port}"));
    }
    let mut updated = out.join("\n");
    updated.push('\n');
    let parsed = Config::parse(&updated)?;
    if parsed.port != port {
        return Err(format!("Could not update port in {}.", path.display()));
    }
    std::fs::write(&path, updated).map_err(|e| format!("{}: {e}", path.display()))
}

pub fn find_program(name: &str, search_path: &str) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let runnable = |path: &PathBuf| path.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
        if name.contains('/') {
            return Some(PathBuf::from(name)).filter(runnable);
        }
        search_path.split(':').filter(|f| !f.is_empty()).map(|f| PathBuf::from(f).join(name)).find(runnable)
    }
    #[cfg(windows)]
    {
        let is_file = |path: &PathBuf| path.metadata().is_ok_and(|m| m.is_file());
        let candidates = |base: PathBuf| -> Option<PathBuf> {
            if is_file(&base) {
                return Some(base);
            }
            if base.extension().is_none() {
                for ext in ["exe", "cmd", "bat"] {
                    let with_ext = base.with_extension(ext);
                    if is_file(&with_ext) {
                        return Some(with_ext);
                    }
                }
            }
            None
        };
        if name.contains('/') || name.contains('\\') {
            return candidates(PathBuf::from(name));
        }
        std::env::split_paths(search_path).find_map(|dir| candidates(dir.join(name)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_is_valid() {
        let config = Config::parse(TEMPLATE).unwrap();
        assert!(config.models.is_empty() && config.agents.is_empty() && config.require_api_key);
    }

    #[test]
    fn mistakes_are_explained() {
        for (text, expected) in [
            ("models: [{name: a, port: 1}, {name: A, port: 2}]", "used twice"),
            ("models: [{name: a, port: 1, comand: x}]", "comand"),
            ("models: [{name: a, port: 1, command: 'x \"y'}]", "quotes"),
            ("agents: {codex: {}}", "unknown agent"),
        ] {
            assert!(Config::parse(text).unwrap_err().contains(expected), "{text}");
        }
    }

    #[test]
    fn commands_expand_without_a_shell() {
        let env = Env::from([("A".into(), Some(EnvValue::Integer(1))), ("HOME".into(), None)]);
        let command = prepare("/bin/echo ~/x --dir=~/y \"$NOPE_X z\" 'a b'", None, &env, "/bin").unwrap();
        let home = paths::home().display().to_string();
        let args: Vec<_> = command.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(args, [format!("{home}/x"), format!("--dir={home}/y"), "$NOPE_X z".into(), "a b".into()]);
        assert!(command.get_envs().any(|(k, v)| k == "HOME" && v.is_none()));
    }
}
