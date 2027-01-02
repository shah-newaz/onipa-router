//! Starts, stops and identifies the inference servers in config.yml.

use crate::client::{fetch, fetch_json, is_listening};
use crate::config::{Config, Model, prepare};
use crate::{errorlog, metrics, paths, process};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

/// A program onipa started, in its own process group.
#[derive(Clone)]
struct Program {
    group: i32,
    /// When it started, so that a reused process number is not mistaken for it.
    since: String,
}

#[derive(Default)]
struct State {
    active: Option<String>,
    switching: Option<(String, Instant)>,
    programs: Vec<Program>,
    /// The model we started and expect to be up.
    started: Option<String>,
    /// A model without a command that was chosen with !model.
    external: Option<String>,
    /// Name and reason when the last start failed.
    failure: Option<(String, String)>,
    cancel_start: CancellationToken,
}

struct Request {
    path: String,
    since: Instant,
    abort: CancellationToken,
}

pub struct Backends {
    config: Mutex<Arc<Config>>,
    config_is_broken: AtomicBool,
    state: Mutex<State>,
    switch: tokio::sync::Mutex<()>,
    requests: Mutex<BTreeMap<u64, Request>>,
}

/// A forwarded request; it counts as running until this is dropped.
pub struct Running {
    backends: Arc<Backends>,
    key: u64,
    pub abort: CancellationToken,
}

impl Drop for Running {
    fn drop(&mut self) {
        lock(&self.backends.requests).remove(&self.key);
    }
}

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn state_file() -> PathBuf {
    paths::state().join("running.json")
}

fn is_external(model: &Model) -> bool {
    model.command.is_none()
}

impl Backends {
    pub fn new(config: Config) -> Self {
        let backends = Self {
            config: Mutex::new(Arc::new(config)),
            config_is_broken: AtomicBool::new(false),
            state: Mutex::default(),
            switch: tokio::sync::Mutex::default(),
            requests: Mutex::default(),
        };
        backends.adopt();
        backends
    }

    /// Take over the model that a crashed gateway left running.
    fn adopt(&self) {
        let saved = fs::read_to_string(state_file()).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok());
        let Some(saved) = saved else { return };
        let config = self.config();
        let Some(model) = saved["name"].as_str().and_then(|name| config.model(name)) else { return };
        let mut state = lock(&self.state);
        if is_external(model) {
            state.external = Some(model.name.clone());
            return;
        }
        for program in saved["programs"].as_array().into_iter().flatten() {
            let group = program["group"].as_i64().unwrap_or(0) as i32;
            let since = program["since"].as_str().unwrap_or("").to_string();
            if !since.is_empty() && process::describe(group, "lstart") == since {
                state.programs.push(Program { group, since });
            }
        }
        if !state.programs.is_empty() {
            state.started = Some(model.name.clone());
        }
    }

    fn save(&self, name: &str) {
        let programs: Vec<Value> =
            lock(&self.state).programs.iter().map(|p| json!({"group": p.group, "since": p.since})).collect();
        if let Err(error) = fs::write(state_file(), json!({"name": name, "programs": programs}).to_string()) {
            errorlog::write("state_not_saved", &[("error", error.kind().to_string().into())]);
        }
    }

    // ---- state -----------------------------------------------------------

    pub fn config(&self) -> Arc<Config> {
        lock(&self.config).clone()
    }

    /// Pick up changes of config.yml without a restart.
    fn reload(&self) -> Arc<Config> {
        match Config::load() {
            Ok(config) => {
                self.config_is_broken.store(false, Ordering::Relaxed);
                *lock(&self.config) = Arc::new(config);
            }
            // The reason can quote the file, which may hold passwords, so it is not logged.
            Err(_) => {
                if !self.config_is_broken.swap(true, Ordering::Relaxed) {
                    println!("[CONFIG] config.yml has a mistake, keeping the previous one");
                    errorlog::write("config_error", &[]);
                }
            }
        }
        self.config()
    }

    pub fn switching(&self) -> Option<String> {
        lock(&self.state).switching.as_ref().map(|(name, _)| name.clone())
    }

    /// Whether this gateway started the running model. Others are left alone when it stops.
    pub fn owns_model(&self) -> bool {
        !lock(&self.state).programs.is_empty()
    }

    /// Work out what is running, including servers started by hand.
    pub async fn detect(&self) -> Option<Model> {
        let config = self.config();
        let external = lock(&self.state).external.clone();
        let mut found = external.and_then(|name| config.model(&name)).cloned();
        let mut checked = HashSet::new();
        for model in config.models.iter().filter(|m| !is_external(m)) {
            if found.is_some() {
                break;
            }
            if !checked.insert(model.port) || !is_listening(&model.host, model.port).await {
                continue;
            }
            let owners: Vec<&Model> = config.models.iter().filter(|m| !is_external(m) && m.port == model.port).collect();
            if owners.len() == 1 {
                found = Some(model.clone());
                continue;
            }
            let listing = fetch_json(&model.host, model.port, "/v1/models", "GET", 3).await.unwrap_or_default();
            let served: Vec<&str> = listing["data"].as_array().into_iter().flatten().filter_map(|i| i["id"].as_str()).collect();
            found = owners.into_iter().find(|m| served.contains(&m.name.as_str())).cloned();
        }
        lock(&self.state).active = found.as_ref().map(|m| m.name.clone());
        found
    }

    pub async fn current(&self) -> Option<Model> {
        let name = lock(&self.state).active.clone();
        if let Some(model) = name.and_then(|name| self.config().model(&name).cloned())
            && is_listening(&model.host, model.port).await {
                return Some(model);
            }
        self.detect().await
    }

    // ---- processes -------------------------------------------------------

    fn living_groups(&self) -> Vec<i32> {
        lock(&self.state).programs.iter().map(|p| p.group).filter(|g| process::group_alive(*g)).collect()
    }

    /// Ctrl+C for everything on our ports, escalating only if it will not exit.
    async fn stop_servers(&self) -> Result<bool, String> {
        let config = self.config();
        let local = config.models.iter().filter(|m| !is_external(m));
        let ports: HashSet<u16> = local.flat_map(|m| m.helpers.iter().map(|h| h.port).chain([m.port])).collect();
        let mut stopped = lock(&self.state).external.take().is_some();
        let running = async || {
            let ports = ports.clone();
            let listeners = tokio::task::spawn_blocking(move || process::listeners(&ports)).await.unwrap_or_default();
            (self.living_groups(), listeners)
        };
        for (signal, name, wait) in [
            (process::SIGINT, "SIGINT", config.stop_grace_seconds),
            (process::SIGTERM, "SIGTERM", 5),
            (process::SIGKILL, "SIGKILL", 5),
        ] {
            let (groups, pids) = running().await;
            if groups.is_empty() && pids.is_empty() {
                break;
            }
            stopped = true;
            println!("[STOP] {name} groups={groups:?} pids={pids:?}");
            for group in &groups {
                process::signal_group(*group, signal);
            }
            for pid in pids {
                if process::group_of(pid).is_some_and(|group| !groups.contains(&group)) {
                    process::signal_process(pid, signal);
                }
            }
            let deadline = Instant::now() + Duration::from_secs(wait);
            while Instant::now() < deadline {
                let (groups, pids) = running().await;
                if groups.is_empty() && pids.is_empty() {
                    break;
                }
                sleep(Duration::from_millis(300)).await;
            }
        }
        let (groups, pids) = running().await;
        if !groups.is_empty() || !pids.is_empty() {
            return Err("a running server could not be stopped".into());
        }
        let mut state = lock(&self.state);
        state.programs.clear();
        (state.active, state.started, state.failure) = (None, None, None);
        let _ = fs::remove_file(state_file());
        Ok(stopped)
    }

    /// Start the model's helpers and then the model. The error says what went wrong.
    async fn start(&self, config: &Config, model: &Model, commands: Vec<Launch>, cancel: &CancellationToken) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(config.start_timeout_seconds);
        let mut running: Vec<(PathBuf, watch::Receiver<bool>)> = Vec::new();
        for mut launch in commands {
            let log_path = paths::logs().join(format!("{}.log", launch.log));
            println!("[START] {} (log: {})", launch.log, log_path.display());
            let log = fs::File::create(&log_path).map_err(|e| format!("{}: {e}", log_path.display()))?;
            let errors = log.try_clone().map_err(|e| e.to_string())?;
            process::own_group(&mut launch.command).stdin(std::process::Stdio::null()).stdout(log).stderr(errors);
            let mut child = tokio::process::Command::from(launch.command).spawn().map_err(|e| format!("{}: {e}", launch.log))?;
            let group = child.id().unwrap_or(0) as i32;
            let (exited, watcher) = watch::channel(false);
            tokio::spawn(async move {
                let _ = child.wait().await;
                exited.send_replace(true);
            });
            running.push((log_path, watcher));
            lock(&self.state).programs.push(Program { group, since: process::describe(group, "lstart") });
            self.save(&model.name);
            loop {
                let failed = running.iter().find(|(_, exited)| *exited.borrow());
                let (log, reason) = match failed {
                    Some((log, _)) => (log, "it exited"),
                    None if Instant::now() > deadline => (&running[running.len() - 1].0, "it was not ready in time"),
                    None => {
                        if fetch(&launch.host, launch.port, &launch.ready, "GET", 3).await.is_some_and(|r| r.0 == 200) {
                            break;
                        }
                        tokio::select! {
                            () = cancel.cancelled() => return Err("cancelled".into()),
                            () = sleep(Duration::from_secs(1)) => continue,
                        }
                    }
                };
                let text = String::from_utf8_lossy(&fs::read(log).unwrap_or_default()).into_owned();
                let lines: Vec<&str> = text.trim().lines().collect();
                let tail = lines[lines.len().saturating_sub(5)..].join("\n");
                return Err(format!("{reason}.\n{tail}\nFull log: {}", log.display()));
            }
        }
        Ok(())
    }

    // ---- commands --------------------------------------------------------

    pub async fn list_models(&self, wanted: Option<&str>) -> String {
        let config = self.reload();
        let active = if self.switching().is_some() { None } else { self.detect().await.map(|m| m.name) };
        let wanted = wanted.unwrap_or("").to_lowercase();
        let lines: Vec<String> = config.names().iter().filter(|n| n.to_lowercase().contains(&wanted))
            .map(|n| format!("- {n}{}", if active.as_deref() == Some(n) { " (running)" } else { "" })).collect();
        let mut text = match (lines.is_empty(), config.models.is_empty()) {
            (_, true) => "No models are set up yet. Add one with onipa --add-local-model.".to_string(),
            (true, _) => "No model matches that.".to_string(),
            _ => format!("Available models:\n{}", lines.join("\n")),
        };
        if self.config_is_broken.load(Ordering::Relaxed) {
            text += "\n\nconfig.yml has a mistake, so its previous version is still used. onipa --status shows the mistake.";
        }
        text
    }

    pub async fn model_status(&self) -> String {
        let (name, state) = self.state().await;
        format!("Active model: {name}\nStatus: {state}")
    }

    pub async fn active_model_name(&self) -> String {
        self.state().await.0
    }

    pub async fn full_status(&self) -> String {
        let (name, state) = self.state().await;
        let mut lines = vec![format!("Status: {state}")];
        lines.extend(lock(&self.requests).values().map(|r| format!("- {}, {} s", r.path, r.since.elapsed().as_secs())));
        lines.push(format!("Active model: {name}"));
        lines.push(tokio::task::spawn_blocking(metrics::report).await.unwrap_or_default());
        lines.join("\n")
    }

    /// Active model and whether it is listening, working, loading, in error or stopped.
    async fn state(&self) -> (String, String) {
        if let Some((name, since)) = lock(&self.state).switching.clone() {
            return (name, format!("loading ({} s so far)", since.elapsed().as_secs()));
        }
        if let Some(model) = self.detect().await {
            let state = match fetch(&model.host, model.port, &model.ready, "GET", 3).await.map(|r| r.0) {
                None => "error (the server is not responding)".into(),
                Some(503) => "loading".into(),
                Some(200) => match lock(&self.requests).len() {
                    0 => "listening".into(),
                    busy => format!("working ({busy} running)"),
                },
                Some(status) => format!("error (health check returned {status})"),
            };
            return (model.name, state);
        }
        let alive = !self.living_groups().is_empty();
        let state = lock(&self.state);
        if let Some((name, reason)) = &state.failure {
            return (name.clone(), format!("error (could not start: {reason})"));
        }
        match &state.started {
            Some(name) if alive => (name.clone(), "loading".into()),
            Some(name) => {
                let log = paths::logs().join(format!("{name}.log"));
                (name.clone(), format!("error (stopped unexpectedly, see {})", log.display()))
            }
            None => ("none".into(), "stopped".into()),
        }
    }

    pub async fn switch(&self, name: &str) -> String {
        let config = self.reload();
        let Some(model) = config.model(name) else {
            return format!("Unknown model {name}. Available models: {}", config.names().join(", "));
        };
        let name = &model.name;
        // A client that timed out may retry the same switch: wait for that one.
        let _guard = match self.switch.try_lock() {
            Ok(guard) => guard,
            Err(_) => match self.switching() {
                Some(other) if other != *name => return format!("Busy switching to {other}. Try again shortly."),
                _ => self.switch.lock().await,
            },
        };
        if self.detect().await.is_some_and(|m| m.name == *name) {
            return format!("You are already using {name}");
        }
        // Find mistakes before stopping what works.
        let commands = match launches(&config, model) {
            Ok(commands) => commands,
            Err(problem) => return format!("Could not start {name}: {problem}"),
        };
        let cancel = CancellationToken::new();
        {
            let mut state = lock(&self.state);
            state.switching = Some((name.clone(), Instant::now()));
            state.cancel_start = cancel.clone();
        }
        let result = self.replace_model(&config, model, commands, &cancel).await;
        lock(&self.state).switching = None;
        result
    }

    async fn replace_model(&self, config: &Config, model: &Model, commands: Vec<Launch>, cancel: &CancellationToken) -> String {
        let name = &model.name;
        let cancelled = format!("Switch to {name} was cancelled.");
        self.abort_requests();
        match self.stop_servers().await {
            Err(problem) => return format!("Could not start {name}: {problem}"),
            Ok(true) if !is_external(model) => tokio::select! {
                () = cancel.cancelled() => return cancelled,
                () = sleep(Duration::from_secs(config.cooldown_seconds)) => {}
            },
            Ok(_) => {}
        }
        if is_external(model) {
            if !is_listening(&model.host, model.port).await {
                return format!("Could not reach {name} at {}:{}. Onipa does not start this one.", model.host, model.port);
            }
            lock(&self.state).external = Some(name.clone());
            self.save(name);
        } else if let Err(problem) = self.start(config, model, commands, cancel).await {
            let _ = self.stop_servers().await;
            if problem == "cancelled" {
                return cancelled;
            }
            let reason = problem.lines().next().unwrap_or("").to_string();
            errorlog::write("start_failed", &[
                ("model", name.as_str().into()), ("reason", reason.into()), ("log", format!("logs/{name}.log").into()),
            ]);
            lock(&self.state).failure = Some((name.clone(), problem.clone()));
            return format!("Could not start {name}: {problem}");
        } else {
            lock(&self.state).started = Some(name.clone());
        }
        lock(&self.state).active = Some(name.clone());
        format!("Model switched to {name}!")
    }

    pub async fn stop_task(&self) -> String {
        if let Some(name) = self.switching() {
            return format!("Busy switching to {name}. Send !shutdown to cancel it.");
        }
        let Some(model) = self.current().await else { return "No model is running.".into() };
        let mut count = self.abort_requests() as u64;
        if let Some(path) = &model.cancel {
            let reply = fetch_json(&model.host, model.port, path, "POST", 10).await.unwrap_or_default();
            count = count.max(reply["cancelled"].as_u64().unwrap_or(0));
        }
        if count == 0 {
            return format!("No task is running on {}.", model.name);
        }
        format!("Stopped the running task on {}.", model.name)
    }

    pub async fn shutdown(&self) -> String {
        lock(&self.state).cancel_start.cancel();
        let _guard = self.switch.lock().await;
        self.reload();
        self.abort_requests();
        match self.stop_servers().await {
            Ok(true) => "All inference servers are shut down.".into(),
            Ok(false) => "No inference server is running.".into(),
            Err(problem) => format!("!shutdown failed: {problem}"),
        }
    }

    // ---- requests --------------------------------------------------------

    pub fn track(self: &Arc<Self>, path: &str) -> Running {
        let abort = CancellationToken::new();
        let mut requests = lock(&self.requests);
        let key = requests.last_key_value().map_or(0, |(key, _)| key + 1);
        requests.insert(key, Request { path: path.into(), since: Instant::now(), abort: abort.clone() });
        Running { backends: self.clone(), key, abort }
    }

    fn abort_requests(&self) -> usize {
        let requests = lock(&self.requests);
        requests.values().for_each(|request| request.abort.cancel());
        requests.len()
    }
}

/// A program to start, and how to see that it is ready.
struct Launch {
    command: std::process::Command,
    log: String,
    host: String,
    port: u16,
    ready: String,
}

fn launches(config: &Config, model: &Model) -> Result<Vec<Launch>, String> {
    let path = config.search_path();
    let mut found = Vec::new();
    for helper in &model.helpers {
        found.push(Launch {
            command: prepare(&helper.command, helper.folder.as_deref(), &helper.env, &path)?,
            log: format!("{}-{}", model.name, helper.name),
            host: "127.0.0.1".into(),
            port: helper.port,
            ready: helper.ready.clone(),
        });
    }
    if let Some(command) = &model.command {
        found.push(Launch {
            command: prepare(command, model.folder.as_deref(), &model.env, &path)?,
            log: model.name.clone(),
            host: model.host.clone(),
            port: model.port,
            ready: model.ready.clone(),
        });
    }
    Ok(found)
}
