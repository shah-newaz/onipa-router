//! Runs the gateway in the background and restarts it whenever it dies.

use crate::config::Config;
use crate::{access, paths, process, tunnel};
use serde_json::Value;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{TcpStream, UdpSocket};
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const MAX_LOG_BYTES: u64 = 5_000_000;
const LOCK_VARIABLE: &str = "ONIPA_LOCK";

fn log_file() -> PathBuf {
    paths::logs().join("gateway.log")
}

fn pid_file() -> PathBuf {
    paths::state().join("service.pid")
}

fn program() -> Result<PathBuf, String> {
    std::env::current_exe().map_err(|e| format!("onipa cannot find itself: {e}"))
}

// ---- lock ----------------------------------------------------------------

/// Held by the supervisor and the gateway, so it is free only when both are gone.
fn try_lock() -> Result<Option<File>, String> {
    let path = paths::state().join("service.lock");
    fs::create_dir_all(paths::logs()).map_err(|e| format!("{}: {e}", paths::logs().display()))?;
    let file = OpenOptions::new().create(true).append(true).open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(e)) => Err(format!("{}: {e}", path.display())),
    }
}

pub fn is_running() -> bool {
    matches!(try_lock(), Ok(None))
}

/// The gateway keeps the lock it inherited, but the models and agents it starts must not get it.
pub fn keep_lock_private() {
    #[cfg(unix)]
    if let Some(number) = std::env::var(LOCK_VARIABLE).ok().and_then(|v| v.parse::<i32>().ok()) {
        // SAFETY: only changes a flag of a file this process inherited.
        unsafe { libc::fcntl(number, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
}

// ---- supervisor ----------------------------------------------------------

fn note(text: &str) {
    println!("[SERVICE] {} {text}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"));
}

/// Keep the gateway running until this process is asked to stop.
pub async fn supervise() -> Result<(), String> {
    // Another one may still be stopping when the system starts this one.
    let deadline = Instant::now() + Duration::from_secs(40);
    let lock = loop {
        match try_lock()? {
            Some(lock) => break lock,
            None if Instant::now() > deadline => return Ok(()),
            None => tokio::time::sleep(Duration::from_millis(500)).await,
        }
    };
    let log = OpenOptions::new().create(true).append(true).open(log_file()).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    let (mut terminate, mut interrupt, _hangup, descriptor) = {
        use tokio::signal::unix::{SignalKind, signal};
        // SAFETY: replaces the standard outputs with an open file.
        unsafe {
            libc::dup2(log.as_raw_fd(), 1);
            libc::dup2(log.as_raw_fd(), 2);
        }
        (
            signal(SignalKind::terminate()).map_err(|e| e.to_string())?,
            signal(SignalKind::interrupt()).map_err(|e| e.to_string())?,
            signal(SignalKind::hangup()).map_err(|e| e.to_string())?,
            lock.as_raw_fd(),
        )
    };
    let mut delay = 1;
    loop {
        let started = Instant::now();
        let mut command = Command::new(program()?);
        command.arg("serve").stdin(Stdio::null());
        #[cfg(unix)]
        {
            command.env(LOCK_VARIABLE, descriptor.to_string());
            // SAFETY: fcntl may be called between fork and exec.
            unsafe {
                command.pre_exec(move || {
                    libc::fcntl(descriptor, libc::F_SETFD, 0);
                    Ok(())
                });
            }
        }
        #[cfg(windows)]
        {
            let stdout_log = log.try_clone().map_err(|e| e.to_string())?;
            let stderr_log = log.try_clone().map_err(|e| e.to_string())?;
            command.stdout(stdout_log).stderr(stderr_log);
            let _ = &lock;
            let _ = LOCK_VARIABLE;
        }
        let mut child = tokio::process::Command::from(command).spawn().map_err(|e| format!("The gateway did not start: {e}"))?;
        let pid = child.id().unwrap_or(0) as i32;
        fs::write(pid_file(), format!("{} {pid}", std::process::id())).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        let code = loop {
            tokio::select! {
                code = child.wait() => break Some(code),
                _ = terminate.recv() => break None,
                _ = interrupt.recv() => break None,
                () = tokio::time::sleep(Duration::from_secs(60)) => {
                    if log.metadata().is_ok_and(|m| m.len() > MAX_LOG_BYTES) {
                        let _ = log.set_len(0);
                    }
                }
            }
        };
        #[cfg(windows)]
        let code = loop {
            tokio::select! {
                code = child.wait() => break Some(code),
                _ = tokio::signal::ctrl_c() => break None,
                () = tokio::time::sleep(Duration::from_secs(60)) => {
                    if log.metadata().is_ok_and(|m| m.len() > MAX_LOG_BYTES) {
                        let _ = log.set_len(0);
                    }
                }
            }
        };
        let Some(code) = code else {
            process::signal_process(pid, process::SIGTERM);
            let _ = child.wait().await;
            break;
        };
        delay = if started.elapsed() > Duration::from_secs(60) { 1 } else { (delay * 2).min(30) };
        let reason = code.map_or_else(|e| e.to_string(), |c| c.to_string());
        note(&format!("the gateway stopped unexpectedly ({reason}), restarting in {delay} s"));
        #[cfg(unix)]
        tokio::select! {
            () = tokio::time::sleep(Duration::from_secs(delay)) => {}
            _ = terminate.recv() => break,
            _ = interrupt.recv() => break,
        }
        #[cfg(windows)]
        tokio::select! {
            () = tokio::time::sleep(Duration::from_secs(delay)) => {}
            _ = tokio::signal::ctrl_c() => break,
        }
    }
    let _ = fs::remove_file(pid_file());
    note("stopped");
    Ok(())
}

// ---- terminal commands ---------------------------------------------------

/// An address this computer can use to reach the gateway.
fn own_address(config: &Config) -> &str {
    if config.host == "0.0.0.0" { "127.0.0.1" } else { &config.host }
}

/// The addresses to enter in apps. Finding the network address sends nothing.
fn addresses(config: &Config) -> String {
    let here = format!("http://{}:{}/v1", own_address(config), config.port);
    let socket = UdpSocket::bind("0.0.0.0:0").and_then(|s| s.connect("192.0.2.1:9").and_then(|()| s.local_addr()));
    match socket {
        Ok(address) if config.host == "0.0.0.0" => {
            format!("  On this computer:  {here}\n  From your network: http://{}:{}/v1", address.ip(), config.port)
        }
        _ => format!("  Address: {here}"),
    }
}

/// What the gateway says about itself, if it answers.
fn query_json(config: &Config, path: &str) -> Option<Value> {
    let mut stream = TcpStream::connect((own_address(config), config.port)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let key = access::api_key().unwrap_or_default();
    write!(stream, "GET {path} HTTP/1.0\r\nHost: onipa\r\nx-api-key: {key}\r\n\r\n").ok()?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer).ok()?;
    serde_json::from_str(answer.split_once("\r\n\r\n")?.1).ok()
}

fn health(config: &Config) -> Option<Value> {
    let status = query_json(config, "/health")?;
    status.get("gateway").is_some().then_some(status)
}

pub fn format_performance(stats: &Value) -> String {
    let provider = stats["provider"].as_str().unwrap_or("unknown");
    let session = stats["session"].as_str().unwrap_or("none");
    let dir = stats["dir"].as_str().unwrap_or("-");
    let model = stats["model"].as_str().unwrap_or("default");
    let input_tokens = stats["input_tokens"].as_u64().unwrap_or(0);
    let output_tokens = stats["output_tokens"].as_u64().unwrap_or(0);
    let total_tokens = stats["total_tokens"].as_u64().unwrap_or(input_tokens + output_tokens);
    let elapsed_secs = stats["elapsed_secs"].as_f64().unwrap_or(0.0);
    let tps = stats["tokens_per_second"].as_f64().unwrap_or(0.0);
    let requests = stats["requests"].as_u64().unwrap_or(0);
    let prefix = if stats["estimated"].as_bool().unwrap_or(true) && total_tokens > 0 { "~" } else { "" };
    format!(
        "Session performance\n  Provider:       {provider}\n  Session:        {session}\n  Dir:            {dir}\n  Model:          {model}\n  Requests:       {requests}\n  Input tokens:   {prefix}{input_tokens}\n  Output tokens:  {prefix}{output_tokens}\n  Total tokens:   {prefix}{total_tokens}\n  Response time:  {elapsed_secs:.2} s\n  Throughput:     {tps:.1} tok/s"
    )
}

pub fn performance() -> Result<(), String> {
    let config = Config::load()?;
    let stats = query_json(&config, "/performance")
        .ok_or_else(|| "onipa is not running or could not report performance. Start it with: onipa --start".to_string())?;
    if let Some(msg) = stats["error"]["message"].as_str() {
        return Err(msg.to_string());
    }
    println!("{}", format_performance(&stats));
    Ok(())
}

fn post_command(config: &Config, command: &str) -> Option<String> {
    let mut stream = TcpStream::connect((own_address(config), config.port)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(30))).ok()?;
    let key = access::api_key().unwrap_or_default();
    let payload = serde_json::json!({
        "model": config.name,
        "stream": false,
        "messages": [{"role": "user", "content": command}]
    })
    .to_string();
    write!(
        stream,
        "POST /v1/chat/completions HTTP/1.0\r\nHost: onipa\r\nContent-Type: application/json\r\nContent-Length: {}\r\nx-api-key: {key}\r\n\r\n{payload}",
        payload.len()
    )
    .ok()?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer).ok()?;
    let body: Value = serde_json::from_str(answer.split_once("\r\n\r\n")?.1).ok()?;
    body["choices"][0]["message"]["content"]
        .as_str()
        .map(str::to_string)
        .or_else(|| body["error"]["message"].as_str().map(str::to_string))
}

fn load_provider_state() -> Value {
    let path = paths::state().join("provider.json");
    fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| serde_json::json!({"provider": "local"}))
}

fn save_provider_state(state: &Value) -> Result<(), String> {
    fs::create_dir_all(paths::state()).map_err(|e| format!("{}: {e}", paths::state().display()))?;
    let path = paths::state().join("provider.json");
    let tmp = paths::state().join("provider.tmp");
    let text = serde_json::to_string_pretty(state).map_err(|e| e.to_string())?;
    fs::write(&tmp, text)
        .and_then(|()| fs::rename(&tmp, &path))
        .map_err(|e| format!("Could not save {}: {e}", path.display()))
}

fn normalize_provider_name(name: &str) -> String {
    match name.trim().to_lowercase().as_str() {
        "claude-code" => "claude".into(),
        "antigravity" => "agy".into(),
        other => other.to_string(),
    }
}

pub fn select_provider_and_model(
    provider: Option<&str>,
    model: Option<&str>,
    show_provider: bool,
    show_model: bool,
) -> Result<(), String> {
    let config = Config::load()?;
    let running = health(&config).is_some();

    if let Some(raw_provider) = provider {
        let name = normalize_provider_name(raw_provider);
        if name != "local" && !config.agents.contains_key(&name) {
            let mut known = vec!["local"];
            known.extend(config.agents.keys().map(String::as_str));
            return Err(format!("Unknown provider `{raw_provider}`. Available: {}", known.join(", ")));
        }
        if running {
            if let Some(reply) = post_command(&config, &format!("!provider {name}")) {
                println!("{}", reply.split("\n\n---\n").next().unwrap_or(&reply));
            }
        }
        let mut state = load_provider_state();
        state["provider"] = name.clone().into();
        if model.is_none() {
            // Leave existing model cleared only when switching provider alone via CLI
            if let Some(obj) = state.as_object_mut() {
                obj.remove("model");
            }
        }
        save_provider_state(&state)?;
        if !running {
            println!("Saved provider: {name} (takes effect on next onipa --start).");
        }
    } else if show_provider {
        if running && let Some(reply) = post_command(&config, "!provider") {
            println!("{}", reply.split("\n\n---\n").next().unwrap_or(&reply));
        } else {
            let state = load_provider_state();
            let active = state["provider"].as_str().unwrap_or("local");
            let mut known = vec!["local"];
            known.extend(config.agents.keys().map(String::as_str));
            println!("Providers:");
            for p in known {
                let mark = if p == active { " (active)" } else { "" };
                println!("- `{p}`{mark}");
            }
        }
    }

    if let Some(model_name) = model {
        let trimmed = model_name.trim();
        if trimmed.is_empty() {
            return Err("Model name cannot be empty.".into());
        }
        let mut state = load_provider_state();
        state["model"] = trimmed.into();
        save_provider_state(&state)?;
        if running {
            if let Some(reply) = post_command(&config, &format!("!model {trimmed}")) {
                println!("{}", reply.split("\n\n---\n").next().unwrap_or(&reply));
            }
        } else {
            println!("Saved model: {trimmed} (takes effect on next onipa --start).");
        }
    } else if show_model {
        if running && let Some(reply) = post_command(&config, "!model") {
            println!("{}", reply.split("\n\n---\n").next().unwrap_or(&reply));
        } else {
            let state = load_provider_state();
            let active = state["model"].as_str().unwrap_or("default");
            println!("Saved model: {active}");
            if !config.models.is_empty() {
                println!("Local models: {}", config.names().join(", "));
            }
        }
    }

    Ok(())
}

pub fn start() -> Result<(), String> {
    let config = Config::load()?;
    if is_running() {
        println!("{} is already running.\n{}", config.name, addresses(&config));
        return Ok(());
    }
    if health(&config).is_some() {
        return Err(format!("Port {} is already used by a gateway that was started another way. Stop it first.", config.port));
    }
    fs::create_dir_all(paths::logs()).map_err(|e| format!("{}: {e}", paths::logs().display()))?;
    let offset = log_file().metadata().map_or(0, |m| m.len());
    if manager::is_installed() {
        manager::start()?;
    } else {
        let mut command = Command::new(program()?);
        command.arg("supervise").current_dir("/").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        process::own_group(&mut command).spawn().map_err(|e| format!("onipa cannot be started: {e}"))?;
    }
    for _ in 0..75 {
        std::thread::sleep(Duration::from_millis(200));
        if health(&config).is_some() {
            println!("{} is running in the background.\n{}", config.name, addresses(&config));
            if config.require_api_key {
                println!("Apps need the API key; onipa --key shows it.");
            }
            println!("onipa --foreground shows its output, onipa --stop stops it.");
            return Ok(());
        }
    }
    let mut text = String::new();
    if let Ok(mut log) = File::open(log_file()) {
        let _ = log.seek(SeekFrom::Start(offset)).and_then(|_| log.read_to_string(&mut text));
    }
    let lines: Vec<&str> = text.lines().collect();
    let _ = end();
    Err(format!("{} did not start:\n{}", config.name, lines[lines.len().saturating_sub(8)..].join("\n")))
}

pub fn stop() -> Result<(), String> {
    let stopped_tunnel = tunnel::stop()?;
    if !is_running() {
        if stopped_tunnel {
            println!("Tunnel stopped. onipa is not running.");
        } else {
            println!("onipa is not running.");
        }
        return Ok(());
    }
    println!("Stopping onipa, and the model, agents and tunnel it started...");
    end()?;
    println!("onipa is stopped.");
    if manager::is_installed() {
        println!("It starts again when you log in. onipa --uninstall-service turns that off.");
    }
    Ok(())
}

/// Stop the supervisor and the gateway, and wait until both are gone.
fn end() -> Result<(), String> {
    #[cfg(all(unix, not(target_os = "macos")))]
    if manager::is_installed() {
        let _ = manager::stop();
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if !is_running() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    let text = fs::read_to_string(pid_file()).unwrap_or_default();
    let is_ours = |pid: &i32| {
        let command = process::describe(*pid, "command");
        command.ends_with(" supervise") || command.ends_with(" serve")
    };
    let pids: Vec<i32> = text.split_whitespace().filter_map(|p| p.parse().ok()).filter(is_ours).collect();
    for (signal, seconds) in [(process::SIGTERM, 60), (process::SIGKILL, 5)] {
        // The supervisor is first and stops the gateway itself.
        let targets = if signal == process::SIGTERM { &pids[..pids.len().min(1)] } else { &pids[..] };
        for pid in targets {
            process::signal_process(*pid, signal);
        }
        let deadline = Instant::now() + Duration::from_secs(seconds);
        while Instant::now() < deadline {
            if !is_running() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    Err("onipa could not be stopped.".into())
}

pub fn foreground() -> Result<(), String> {
    if !is_running() {
        start()?;
    }
    println!("Showing live output. Ctrl+C returns it to the background.\n");
    #[cfg(unix)]
    {
        let mut command = Command::new("tail");
        command.args(["-n", "30", "-F"]).arg(log_file());
        // SAFETY: signal may be called between fork and exec. Ctrl+C ends only `tail`.
        unsafe {
            libc::signal(libc::SIGINT, libc::SIG_IGN);
            command.pre_exec(|| {
                libc::signal(libc::SIGINT, libc::SIG_DFL);
                Ok(())
            });
        }
        command.status().map_err(|e| format!("The output cannot be shown: {e}"))?;
    }
    #[cfg(windows)]
    {
        let _ = Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                &format!("Get-Content -Path '{}' -Tail 30 -Wait", log_file().display()),
            ])
            .status();
    }
    println!("\nStill running in the background. onipa --stop stops it.");
    Ok(())
}

pub fn status_lines(config: &Config, state_label: &str, details: Option<(&str, &str)>) -> Vec<String> {
    let mut lines = vec![format!("{}: {state_label}", config.name)];
    if let Some((provider, model)) = details {
        lines.push(addresses(config));
        lines.push(format!("  Provider: {provider}"));
        lines.push(format!("  Model:    {model}"));
    }
    if let Some(tunnel) = tunnel::active() {
        lines.extend(tunnel::status_lines(&tunnel));
    }
    lines.push(format!(
        "Starts when you log in: {}",
        if manager::is_installed() { "yes" } else { "no (onipa --install-service)" }
    ));
    lines.push(format!(
        "Models: {}",
        if config.models.is_empty() {
            "none yet, add one with onipa --add-local-model".into()
        } else {
            config.names().join(", ")
        }
    ));
    lines.push(format!("Config: {}\nLogs:   {}", paths::config().display(), paths::logs().display()));
    lines
}

pub fn status_summary(config: &Config, provider: &str, model: &str) -> String {
    status_lines(config, "running", Some((provider, model))).join("\n")
}

pub fn status() -> Result<(), String> {
    let config = Config::load()?;
    let running = health(&config);
    let state_label = if running.is_some() { "running" } else if is_running() { "starting" } else { "stopped" };
    let details = running.as_ref().map(|status| {
        let provider = status["provider"].as_str().unwrap_or("unknown");
        let model = status["switching_to"].as_str().or(status["model"].as_str()).unwrap_or("none");
        (provider, model)
    });
    for line in status_lines(&config, state_label, details) {
        println!("{line}");
    }
    Ok(())
}

pub fn install_service() -> Result<(), String> {
    Config::load()?;
    let was_running = is_running();
    manager::install(&program()?)?;
    println!("onipa now starts when you log in, and again if it crashes.");
    if was_running { Ok(()) } else { start() }
}

pub fn uninstall_service() -> Result<(), String> {
    if !manager::is_installed() {
        println!("onipa is not installed as a service.");
        return Ok(());
    }
    let was_running = is_running();
    if was_running {
        stop()?;
    }
    manager::uninstall()?;
    println!("onipa no longer starts when you log in.{}", if was_running { " Start it with onipa --start." } else { "" });
    Ok(())
}

pub fn is_service_installed() -> bool {
    manager::is_installed()
}

/// launchd or systemd, whichever this system has.
mod manager {
    use super::*;

    fn run(program: &str, arguments: &[&str]) -> Result<(), String> {
        let output = Command::new(program).args(arguments).output().map_err(|e| format!("{program}: {e}"))?;
        if output.status.success() {
            return Ok(());
        }
        Err(format!("{program} {} failed: {}", arguments[0], String::from_utf8_lossy(&output.stderr).trim()))
    }

    /// A copy with its own ONIPA_HOME gets its own service.
    fn name() -> String {
        let suffix: String = paths::custom_home().map(|home| {
            home.to_string_lossy().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
        }).unwrap_or_default();
        format!("onipa{suffix}")
    }

    pub fn is_installed() -> bool {
        file().exists()
    }

    fn write(text: String) -> Result<(), String> {
        let file = file();
        let problem = |e: std::io::Error| format!("{}: {e}", file.display());
        fs::create_dir_all(file.parent().unwrap_or(&file)).map_err(problem)?;
        fs::write(&file, text).map_err(problem)
    }

    #[cfg(target_os = "macos")]
    fn file() -> PathBuf {
        paths::home().join("Library/LaunchAgents").join(format!("{}.plist", name()))
    }

    #[cfg(target_os = "macos")]
    fn domain() -> String {
        // SAFETY: plain system call.
        format!("gui/{}", unsafe { libc::getuid() })
    }

    #[cfg(target_os = "macos")]
    pub fn install(program: &std::path::Path) -> Result<(), String> {
        let escape = |text: &str| text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
        let variables = paths::custom_home().map(|home| format!(
            "  <key>EnvironmentVariables</key>\n  <dict><key>ONIPA_HOME</key><string>{}</string></dict>\n",
            escape(&home.to_string_lossy()))).unwrap_or_default();
        write(format!(r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{}</string>
  <key>ProgramArguments</key><array><string>{}</string><string>supervise</string></array>
{variables}  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
  <key>ExitTimeOut</key><integer>60</integer>
  <key>ProcessType</key><string>Interactive</string>
</dict>
</plist>
"#, name(), escape(&program.to_string_lossy())))?;
        let _ = run("launchctl", &["bootout", &format!("{}/{}", domain(), name())]);
        run("launchctl", &["bootstrap", &domain(), &file().to_string_lossy()])
    }

    #[cfg(target_os = "macos")]
    pub fn start() -> Result<(), String> {
        let service = format!("{}/{}", domain(), name());
        run("launchctl", &["kickstart", &service])
            .or_else(|_| run("launchctl", &["bootstrap", &domain(), &file().to_string_lossy()]))
    }

    #[cfg(target_os = "macos")]
    pub fn uninstall() -> Result<(), String> {
        let _ = run("launchctl", &["bootout", &format!("{}/{}", domain(), name())]);
        fs::remove_file(file()).map_err(|e| format!("{}: {e}", file().display()))
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    fn file() -> PathBuf {
        let base = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).filter(|p| p.is_absolute());
        base.unwrap_or_else(|| paths::home().join(".config")).join("systemd/user").join(format!("{}.service", name()))
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    pub fn install(program: &std::path::Path) -> Result<(), String> {
        let quote = |text: &str| format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%"));
        let variable = paths::custom_home()
            .map(|home| format!("Environment={}\n", quote(&format!("ONIPA_HOME={}", home.display())))).unwrap_or_default();
        write(format!("[Unit]\nDescription=Onipa, one address for local models and coding agents\n\n\
                       [Service]\nExecStart={} supervise\n{variable}Restart=always\nRestartSec=5\n\
                       KillMode=mixed\nTimeoutStopSec=60\n\n[Install]\nWantedBy=default.target\n",
                      quote(&program.to_string_lossy())))?;
        run("systemctl", &["--user", "daemon-reload"])?;
        run("systemctl", &["--user", "enable", &format!("{}.service", name())])?;
        if run("loginctl", &["enable-linger"]).is_err() {
            println!("To start it at boot, before you log in, run: sudo loginctl enable-linger $USER");
        }
        Ok(())
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    pub fn start() -> Result<(), String> {
        run("systemctl", &["--user", "start", &format!("{}.service", name())])
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    pub fn stop() -> Result<(), String> {
        run("systemctl", &["--user", "stop", &format!("{}.service", name())])
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    pub fn uninstall() -> Result<(), String> {
        let _ = run("systemctl", &["--user", "disable", &format!("{}.service", name())]);
        fs::remove_file(file()).map_err(|e| format!("{}: {e}", file().display()))?;
        run("systemctl", &["--user", "daemon-reload"])
    }

    #[cfg(windows)]
    fn file() -> PathBuf {
        let appdata = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(paths::home);
        appdata
            .join("Microsoft/Windows/Start Menu/Programs/Startup")
            .join(format!("{}.cmd", name()))
    }

    #[cfg(windows)]
    pub fn install(program: &std::path::Path) -> Result<(), String> {
        let env_line = paths::custom_home()
            .map(|h| format!("set \"ONIPA_HOME={}\"\r\n", h.display()))
            .unwrap_or_default();
        write(format!(
            "@echo off\r\n{env_line}start \"\" /B \"{}\" supervise\r\n",
            program.display()
        ))
    }

    #[cfg(windows)]
    pub fn start() -> Result<(), String> {
        let mut command = Command::new(program()?);
        command.arg("supervise").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        process::own_group(&mut command).spawn().map_err(|e| format!("onipa cannot be started: {e}"))?;
        Ok(())
    }

    #[cfg(windows)]
    pub fn uninstall() -> Result<(), String> {
        fs::remove_file(file()).map_err(|e| format!("{}: {e}", file().display()))
    }
}
