//! `onipa --add-local-model`: asks about a model and adds it to config.yml.

use crate::config::{self, Config, Engine, Env, Model};
use crate::{install, paths, service};
use std::fs;
use std::io::{BufRead, Write};
use std::path::Path;

const CANCELLED: &str = "Cancelled. Nothing was changed.";

struct Entry {
    name: String,
    port: u16,
    ready: String,
    /// None: the server is started elsewhere.
    command: Option<String>,
    host: Option<String>,
    engine: Option<Engine>,
    text_only: bool,
    helpers: Vec<Entry>,
}

// ---- questions -----------------------------------------------------------

fn read_line() -> Result<String, String> {
    let mut line = String::new();
    match std::io::stdin().lock().read_line(&mut line) {
        Ok(size) if size > 0 => Ok(line.trim().to_string()),
        _ => Err(format!("\n{CANCELLED}")),
    }
}

/// Ask until `check` accepts the answer. Enter alone takes the default, if there is one.
fn ask<T>(question: &str, default: Option<&str>, check: impl Fn(&str) -> Result<T, String>) -> Result<T, String> {
    loop {
        print!("{question}{}: ", default.map(|d| format!(" [{d}]")).unwrap_or_default());
        let _ = std::io::stdout().flush();
        let mut answer = read_line()?;
        while answer.ends_with('\\') { // a command pasted over several lines
            answer.pop();
            answer = format!("{} {}", answer.trim_end(), read_line()?);
        }
        if answer.is_empty() {
            answer = default.unwrap_or("").into();
        }
        match check(&answer) {
            Ok(value) => return Ok(value),
            Err(problem) => println!("  {problem}"),
        }
    }
}

fn confirm(question: &str, default: bool) -> Result<bool, String> {
    ask(question, Some(if default { "Y/n" } else { "y/N" }), |answer| match answer.to_lowercase().as_str() {
        "y" | "yes" => Ok(true),
        "n" | "no" => Ok(false),
        "y/n" => Ok(default), // Enter
        _ => Err("Please answer y or n.".into()),
    })
}

fn ask_name(question: &str, default: Option<&str>, taken: &[&str]) -> Result<String, String> {
    ask(question, default, |name| {
        if name.is_empty() || name.contains(['/', ' ']) {
            return Err("It must not be empty or contain spaces or slashes.".into());
        }
        if taken.iter().any(|t| t.eq_ignore_ascii_case(name)) {
            return Err(format!("There is already one called {name}."));
        }
        Ok(name.to_string())
    })
}

fn ask_command(question: &str, search_path: &str) -> Result<String, String> {
    loop {
        let command = ask(question, None, check_command)?;
        match config::prepare(&command, None, &Env::new(), search_path) {
            Ok(_) => return Ok(command),
            Err(problem) => {
                println!("  {problem} on this computer.");
                if confirm("  Use this command anyway?", false)? {
                    return Ok(command);
                }
            }
        }
    }
}

/// Commands run without a shell, so what only a shell understands is refused.
fn check_command(command: &str) -> Result<String, String> {
    let words = config::words(command)?;
    if words[0].contains('=') {
        return Err(format!("To set variables, start the command with env, such as: env {} ...", words[0]));
    }
    if words.iter().any(|w| ["|", "||", "&", "&&", ";", ">", ">>", "<", "2>&1"].contains(&w.as_str())) {
        return Err("Pipes, redirects and && need a shell. Write it as: sh -c \"...\"".into());
    }
    Ok(command.to_string())
}

fn ask_port(question: &str, default: Option<u16>, taken: &[u16]) -> Result<u16, String> {
    ask(question, default.map(|p| p.to_string()).as_deref(), |answer| match answer.parse::<u16>() {
        Ok(port) if port > 0 && !taken.contains(&port) => Ok(port),
        Ok(port) if port > 0 => Err(format!("Port {port} is already used by onipa or another part of this model.")),
        _ => Err("Please enter a number from 1 to 65535.".into()),
    })
}

fn ask_ready(default: &str) -> Result<String, String> {
    ask("Path that answers 200 once it is ready", Some(default), |path| {
        if path.starts_with('/') && !path.contains(char::is_whitespace) { Ok(path.to_string()) } else { Err("It must start with /, such as /health.".into()) }
    })
}

/// The value of the first of these flags in a command, as `--flag value` or `--flag=value`.
fn flag(command: &str, names: &[&str]) -> Option<String> {
    let words = config::words(command).ok()?;
    words.iter().enumerate().find_map(|(at, word)| {
        names.iter().find_map(|name| match word.strip_prefix(name)? {
            "" => words.get(at + 1).cloned(),
            rest => rest.strip_prefix('=').map(str::to_string),
        })
    })
}

fn port_in(command: &str) -> Option<u16> {
    flag(command, &["--port", "--listen-port"])?.parse().ok()
}

fn engine_of(command: &str) -> Option<Engine> {
    let words = config::words(command).ok()?;
    let runs = |program: &str| words.iter().any(|w| w.rsplit('/').next() == Some(program));
    if runs("llama-server") {
        Some(Engine::Llama)
    } else if runs("splash") {
        Some(Engine::Splash)
    } else {
        None
    }
}

fn ask_model(config: &Config) -> Result<Entry, String> {
    let path = config.search_path();
    println!("This adds a model to {}.\nPress Enter to accept a [default], Ctrl+C to cancel.\n", paths::config().display());
    let here = confirm("Should onipa start the model's server on this computer? (n: it already runs somewhere)", true)?;
    let (mut command, mut host) = (None, None);
    if here {
        println!("\nThe command that starts the server, as you would type it in a terminal. For example:\n  \
                  llama-server -m ~/models/my-model.gguf --alias my-model --port 9982 --jinja");
        command = Some(ask_command("Command", &path)?);
    } else {
        host = Some(ask("Address of that computer", Some("127.0.0.1"), |host| {
            let bad = host.is_empty() || host.contains(['/', ':', ' ']);
            if bad { Err("Only the address, such as 192.168.0.50, without http:// or a port.".into()) } else { Ok(host.to_string()) }
        })?);
    }
    let text = command.as_deref().unwrap_or("");
    let engine = engine_of(text);
    println!("\nThe name for !model. Use the model ID that the server reports in /v1/models.");
    let name = ask_name("Name", flag(text, &["--alias", "--served-model-name"]).as_deref(), &config.names())?;
    // A model elsewhere may use the same number as onipa.
    let mut taken = if host.as_deref().is_none_or(|h| h == "127.0.0.1" || h == "localhost") { vec![config.port] } else { vec![] };
    let port = ask_port("Port the server listens on", port_in(text), &taken)?;
    let ready = ask_ready(if engine == Some(Engine::Splash) { "/ready" } else { "/health" })?;
    let text_only = !confirm("Can the model see images?", flag(text, &["--mmproj"]).is_some())?;
    taken.push(port);

    let mut helpers: Vec<Entry> = Vec::new();
    while here && confirm(&format!("Does it need {} program running first?", if helpers.is_empty() { "another" } else { "one more" }), false)? {
        let command = ask_command("  Command of that program", &path)?;
        let names: Vec<&str> = helpers.iter().map(|h| h.name.as_str()).collect();
        let name = ask_name("  Name for its log", Some("engine").filter(|n| !names.contains(n)), &names)?;
        let port = ask_port("  Port it listens on", port_in(&command), &taken)?;
        let ready = ask_ready("/health")?;
        taken.push(port);
        helpers.push(Entry { name, port, ready, command: Some(command), host: None, engine: None, text_only: false, helpers: vec![] });
    }
    Ok(Entry { name, port, ready, command, host, engine, text_only, helpers })
}

// ---- writing -------------------------------------------------------------

/// Text as a YAML value, in quotes only if it would be read as something else without them.
fn scalar(text: &str) -> String {
    match serde_norway::from_str::<serde_norway::Value>(text) {
        Ok(serde_norway::Value::String(read)) if read == text => text.into(),
        _ => serde_json::Value::from(text).to_string(),
    }
}

/// Break a long command before its flags. YAML joins the lines with single spaces again.
fn wrapped(command: &str) -> Vec<String> {
    let mut lines = vec![String::new()];
    let mut rest = command;
    while !rest.is_empty() {
        let next = rest.match_indices(" -").map(|(at, _)| at).find(|at| *at > 0 && !rest[..*at].ends_with(' '));
        let (part, after) = next.map_or((rest, ""), |at| (&rest[..at], &rest[at + 1..]));
        let line = lines.last_mut().expect("never empty");
        if line.is_empty() {
            line.push_str(part);
        } else if line.len() + part.len() < 95 {
            *line += &format!(" {part}");
        } else {
            lines.push(part.into());
        }
        rest = after;
    }
    lines
}

impl Entry {
    /// The lines of this entry in a YAML list.
    fn lines(&self) -> Vec<String> {
        let mut lines = vec![format!("- name: {}", scalar(&self.name))];
        lines.extend(self.host.as_ref().map(|h| format!("  host: {}", scalar(h))));
        lines.push(format!("  port: {}", self.port));
        if self.ready != "/health" {
            lines.push(format!("  ready: {}", scalar(&self.ready)));
        }
        match self.engine {
            Some(Engine::Splash) => lines.push("  engine: splash".into()),
            Some(Engine::Llama) => lines.push("  engine: llama.cpp".into()),
            None => {}
        }
        if self.text_only {
            lines.push("  text_only: true".into());
        }
        if let Some(command) = &self.command {
            lines.push("  command: >-".into());
            lines.extend(wrapped(command).iter().map(|l| format!("    {l}")));
        }
        if !self.helpers.is_empty() {
            lines.push("  helpers:".into());
            lines.extend(self.helpers.iter().flat_map(Entry::lines).map(|l| format!("    {l}")));
        }
        lines
    }

    fn is(&self, model: &Model) -> bool {
        let helpers = self.helpers.iter().map(|h| (h.name.as_str(), h.command.as_deref(), h.port, h.ready.as_str()));
        model.name == self.name && model.command == self.command && model.port == self.port && model.ready == self.ready
            && model.host == self.host.as_deref().unwrap_or("127.0.0.1") && model.engine == self.engine
            && model.text_only == self.text_only
            && helpers.eq(model.helpers.iter().map(|h| (h.name.as_str(), Some(h.command.as_str()), h.port, h.ready.as_str())))
    }
}

/// Add the entry at the end of `models:` and leave all other text as it is.
fn insert(text: &str, entry: &Entry) -> Option<String> {
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let key = lines.iter().position(|l| l.starts_with("models:"));
    let (at, indent) = if let Some(key) = key {
        let value = lines[key]["models:".len()..].split('#').next().unwrap_or("").trim().to_string();
        if ["[]", "null", "~"].contains(&value.as_str()) {
            lines[key] = "models:".into();
        }
        let is_next_key = |l: &String| !l.is_empty() && !l.starts_with([' ', '\t', '#', '-']);
        let mut end = lines[key + 1..].iter().position(is_next_key).map_or(lines.len(), |i| key + 1 + i);
        // Comments and empty lines directly above the next key belong to that key.
        while end > key + 1 && (lines[end - 1].trim().is_empty() || lines[end - 1].starts_with('#')) {
            end -= 1;
        }
        let first = lines[key + 1..end].iter().find(|l| l.trim_start().starts_with("- "));
        (end, first.map_or(2, |l| l.len() - l.trim_start().len()))
    } else {
        lines.push("models:".into());
        (lines.len(), 2)
    };
    let mut new: Vec<String> = entry.lines().iter().map(|l| format!("{}{l}", " ".repeat(indent))).collect();
    if !lines[at - 1].starts_with("models:") {
        new.insert(0, String::new());
    }
    if lines.get(at).is_some_and(|l| !l.trim().is_empty()) {
        new.push(String::new());
    }
    lines.splice(at..at, new);
    let result = lines.join("\n") + "\n";

    // Only use it if it reads back as the old models plus exactly this one.
    let (before, after) = (Config::parse(text).ok()?, Config::parse(&result).ok()?);
    let (added, kept) = after.models.split_last()?;
    let unchanged = kept.iter().map(|m| format!("{m:?}")).eq(before.models.iter().map(|m| format!("{m:?}")));
    (unchanged && entry.is(added)).then_some(result)
}

/// Replace the file in one step, so that a crash cannot leave half of it.
fn save(path: &Path, text: &str) -> std::io::Result<()> {
    let path = path.canonicalize()?; // the file may be a link into a dotfiles folder
    let temporary = path.with_extension("yml.tmp");
    fs::copy(&path, &temporary)?; // keeps the permissions
    fs::write(&temporary, text)?;
    fs::rename(&temporary, &path)
}

pub fn run() -> Result<(), String> {
    install::create_config()?;
    let entry = ask_model(&Config::load()?)?;
    let shown = entry.lines().iter().map(|l| format!("  {l}\n")).collect::<String>();
    println!("\nThis will be added:\n\n{shown}");
    if !confirm("Add it?", true)? {
        return Err(CANCELLED.into());
    }
    let path = paths::config();
    let problem = |e: std::io::Error| format!("{}: {e}", path.display());
    let text = fs::read_to_string(&path).map_err(problem)?;
    let Some(changed) = insert(&text, &entry) else {
        return Err(format!("{} has an unusual layout, so nothing was changed. Add the lines above under models: with onipa --config.", path.display()));
    };
    save(&path, &changed).map_err(problem)?;
    let start = if service::is_running() { "" } else { "Start onipa with onipa --start. " };
    println!("\nAdded {}. {start}Then send this as a chat message to load it: !model {}", entry.name, entry.name);
    println!("For other settings, such as environment variables, use onipa --config.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(command: &str) -> Entry {
        let engine = Entry { name: "engine".into(), port: 7001, ready: "/v1/models".into(), command: Some("sd --x 'a: b'".into()),
                             host: None, engine: None, text_only: false, helpers: vec![] };
        Entry { name: "123".into(), port: 7000, ready: "/ready".into(), command: Some(command.into()), host: None,
                engine: engine_of(command), text_only: true, helpers: vec![engine] }
    }

    #[test]
    fn entries_are_added_to_any_layout() {
        let long = format!("/opt/llama-server -m '~/my  models/a #1.gguf' --x \"y: z\"  -c 5 --chat-template {{%x%}} {}", "--flag value ".repeat(20).trim());
        for (text, next) in [
            (config::TEMPLATE, "\n\n# Coding agents"),
            ("port: 1", ""), ("models: []  # none\nport: 1\n", "\n\nport: 1"), ("models:\n# about agents\nagents: {}\n", "\n\n# about agents"),
            ("models:\n- name: a\n  port: 5\n\nport: 1\n", "\n\nport: 1"), ("models:\n    - name: a\n      port: 5\n", ""),
        ] {
            let result = insert(text, &entry(&long)).expect(text);
            assert!(result.contains(&format!("'a: b'{next}")), "{result}");
            let kept: Vec<&str> = text.lines().filter(|l| !l.starts_with("models:")).collect();
            assert!(kept.iter().all(|l| result.contains(l)), "{result}");
        }
        assert!(insert("models: [{name: a, port: 5}]\n", &entry("x")).is_none());
    }

    #[test]
    fn defaults_come_from_the_command() {
        let command = "env A=1 /opt/bin/llama-server --alias=my-model --port 9982";
        assert_eq!((port_in(command), flag(command, &["--alias"]).as_deref()), (Some(9982), Some("my-model")));
        assert_eq!(engine_of(command), Some(Engine::Llama));
        assert!(check_command(command).is_ok());
        for bad in ["A=1 llama-server", "a | b", "a && b", "a 'b", ""] {
            assert!(check_command(bad).is_err(), "{bad}");
        }
    }
}
