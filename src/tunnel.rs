//! Optional public exposure using free DNS/tunnel services inspired by hemo's no-domain guides.

use crate::config::{self, Config};
use crate::{paths, process};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::net::{Ipv4Addr, UdpSocket};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

const WAIT_SECONDS: u64 = 30;
const PUBLIC_IP_SERVICES: [&str; 3] = [
    "https://api.ipify.org",
    "https://ifconfig.me/ip",
    "https://ipv4.icanhazip.com",
];

static CLOUDFLARE_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"https://[a-z0-9-]+\.trycloudflare\.com").expect("valid pattern")
});
static LHR_HOST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[a-z0-9-]+(?:\.app)?\.lhr\.life").expect("valid pattern")
});
static PINGGY_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"https://[a-z0-9-]+\.[a-z0-9.-]*pinggy(?:-free)?\.(?:link|io)").expect("valid pattern")
});

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider {
    LocalhostRun,
    Pinggy,
    Cloudflare,
    Sslip,
}

impl Provider {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "localhost.run" | "localhostrun" | "lhr" | "lhr.life" => Ok(Self::LocalhostRun),
            "pinggy" | "pinggy.io" | "a.pinggy.io" => Ok(Self::Pinggy),
            "cloudflare" | "trycloudflare" | "cloudflared" => Ok(Self::Cloudflare),
            "sslip" | "sslip.io" => Ok(Self::Sslip),
            other => Err(format!(
                "Unknown tunnel provider {other:?}. Choose one of: localhost.run (default), pinggy.io, cloudflare, sslip.io"
            )),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::LocalhostRun => "localhost.run",
            Self::Pinggy => "pinggy.io",
            Self::Cloudflare => "cloudflare",
            Self::Sslip => "sslip.io",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct State {
    pub provider: String,
    pub url: String,
    pub base_url: String,
    #[serde(default)]
    pub pid: Option<i32>,
    #[serde(default)]
    pub scheme: String,
    #[serde(default)]
    pub note: Option<String>,
    pub started_at: String,
}

fn state_file() -> PathBuf {
    paths::state().join("tunnel.json")
}

fn log_file() -> PathBuf {
    paths::logs().join("tunnel.log")
}

fn caddyfile_path() -> PathBuf {
    paths::state().join("Caddyfile.tunnel")
}

fn own_address(config: &Config) -> &str {
    if config.host == "0.0.0.0" { "127.0.0.1" } else { &config.host }
}

fn search_path(config: &Config) -> String {
    config.search_path()
}

fn save_state(state: &State) -> Result<(), String> {
    fs::create_dir_all(paths::state()).map_err(|e| format!("{}: {e}", paths::state().display()))?;
    let text = serde_json::to_string_pretty(state).map_err(|e| e.to_string())?;
    fs::write(state_file(), text).map_err(|e| format!("{}: {e}", state_file().display()))
}

fn load_state() -> Option<State> {
    let text = fs::read_to_string(state_file()).ok()?;
    serde_json::from_str(&text).ok()
}

fn remove_state() {
    let _ = fs::remove_file(state_file());
    let _ = fs::remove_file(caddyfile_path());
}

fn process_alive(pid: i32) -> bool {
    process::group_alive(pid) || process::signal_process(pid, 0)
}

/// Returns the active tunnel state if one is running. Cleans up stale state files.
pub fn active() -> Option<State> {
    let state = load_state()?;
    if let Some(pid) = state.pid
        && !process_alive(pid)
    {
        remove_state();
        return None;
    }
    Some(state)
}

/// Stop any active tunnel process and clear its state file.
pub fn stop() -> Result<bool, String> {
    let Some(state) = load_state() else {
        remove_state();
        return Ok(false);
    };
    if let Some(pid) = state.pid
        && process_alive(pid)
    {
        stop_pid(pid);
    }
    remove_state();
    Ok(true)
}

fn stop_pid(pid: i32) {
    for (signal, seconds) in [(libc::SIGTERM, 5), (libc::SIGKILL, 2)] {
        if !process::signal_group(pid, signal) {
            process::signal_process(pid, signal);
        }
        let deadline = Instant::now() + Duration::from_secs(seconds);
        while Instant::now() < deadline {
            if !process_alive(pid) {
                return;
            }
            std::thread::sleep(Duration::from_millis(150));
        }
    }
}

fn dns_label(name: &str) -> String {
    let cleaned: String = name
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    if trimmed.is_empty() { "onipa".into() } else { trimmed.to_string() }
}

fn sslip_host(name: &str, ip: Ipv4Addr) -> String {
    format!("{}.{}.sslip.io", dns_label(name), ip.to_string().replace('.', "-"))
}

fn local_ipv4() -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:9").ok()?;
    match socket.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(ip) => Some(ip),
        std::net::IpAddr::V6(_) => None,
    }
}

fn public_ipv4(path: &str) -> Option<Ipv4Addr> {
    let curl = config::find_program("curl", path)?;
    for url in PUBLIC_IP_SERVICES {
        let output = Command::new(&curl)
            .args(["-fsSL", "--max-time", "5", "-4", url])
            .output()
            .ok()?;
        if output.status.success()
            && let Ok(ip) = String::from_utf8_lossy(&output.stdout).trim().parse::<Ipv4Addr>()
        {
            return Some(ip);
        }
    }
    None
}

fn open_log() -> Result<(File, u64), String> {
    fs::create_dir_all(paths::logs()).map_err(|e| format!("{}: {e}", paths::logs().display()))?;
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_file())
        .map_err(|e| format!("{}: {e}", log_file().display()))?;
    let offset = file.metadata().map_or(0, |m| m.len());
    Ok((file, offset))
}

fn read_log_since(offset: u64) -> String {
    let Ok(mut file) = File::open(log_file()) else {
        return String::new();
    };
    let mut text = String::new();
    let _ = file.seek(SeekFrom::Start(offset)).and_then(|_| file.read_to_string(&mut text));
    text
}

fn last_lines(text: &str, count: usize) -> String {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(count)..].join("\n")
}

fn now_stamp() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

fn extract_cloudflare_url(log: &str) -> Option<String> {
    CLOUDFLARE_URL.find(log).map(|m| m.as_str().to_string())
}

fn extract_lhr_url(log: &str) -> Option<String> {
    LHR_HOST.find_iter(log).last().map(|m| format!("https://{}", m.as_str()))
}

fn extract_pinggy_url(log: &str) -> Option<String> {
    PINGGY_URL.find_iter(log).last().map(|m| m.as_str().to_string())
}

fn start_sslip(config: &Config) -> Result<State, String> {
    let path = search_path(config);
    let (ip, is_public) = match public_ipv4(&path) {
        Some(ip) => (ip, true),
        None => {
            let local = local_ipv4().ok_or("Could not determine a public or local IPv4 address for sslip.io.")?;
            (local, false)
        }
    };
    let host = sslip_host(&config.name, ip);
    let target = format!("{}:{}", own_address(config), config.port);

    // Prefer HTTPS via Caddy if installed (same technique as hemo's sslip.io guide).
    if let Some(caddy) = config::find_program("caddy", &path) {
        let caddyfile = caddyfile_path();
        fs::create_dir_all(paths::state()).map_err(|e| format!("{}: {e}", paths::state().display()))?;
        let contents = format!("{host} {{\n    reverse_proxy {target}\n}}\n");
        fs::write(&caddyfile, contents).map_err(|e| format!("{}: {e}", caddyfile.display()))?;

        let (log, offset) = open_log()?;
        let log_err = log.try_clone().map_err(|e| e.to_string())?;
        let mut command = Command::new(caddy);
        command
            .args(["run", "--config"])
            .arg(&caddyfile)
            .stdin(Stdio::null())
            .stdout(log)
            .stderr(log_err);
        if let Ok(mut child) = process::own_group(&mut command).spawn() {
            let pid = child.id() as i32;
            std::thread::sleep(Duration::from_millis(1200));
            if child.try_wait().ok().flatten().is_none() {
                let base_url = format!("https://{host}");
                let note = if is_public {
                    "Requires ports 80 and 443 open/forwarded for automatic HTTPS certificates. \
                     Shared sslip.io domains can hit certificate authority rate limits."
                } else {
                    "Public IP lookup failed; using local IPv4 address."
                };
                return Ok(State {
                    provider: Provider::Sslip.name().into(),
                    url: format!("{base_url}/v1"),
                    base_url,
                    pid: Some(pid),
                    scheme: "https".into(),
                    note: Some(note.into()),
                    started_at: now_stamp(),
                });
            }
            let detail = last_lines(&read_log_since(offset), 3);
            eprintln!("Caddy could not start HTTPS proxy for sslip.io; falling back to HTTP.\n{detail}");
        }
        let _ = fs::remove_file(caddyfile);
    }

    let base_url = format!("http://{host}:{}", config.port);
    let mut notes = Vec::new();
    if is_public {
        notes.push(format!(
            "HTTP only (install caddy for automatic HTTPS). Forward TCP port {} to reach this machine from outside your network.",
            config.port
        ));
    } else {
        notes.push("Public IP lookup failed; using local IPv4 address (reachable on your local network only).".into());
    }
    if config.host == "127.0.0.1" {
        notes.push("Warning: gateway host is 127.0.0.1, so external clients cannot connect directly without a reverse proxy.".into());
    }
    Ok(State {
        provider: Provider::Sslip.name().into(),
        url: format!("{base_url}/v1"),
        base_url,
        pid: None,
        scheme: "http".into(),
        note: Some(notes.join(" ")),
        started_at: now_stamp(),
    })
}

fn start_cloudflare(config: &Config) -> Result<State, String> {
    let path = search_path(config);
    let cloudflared = config::find_program("cloudflared", &path).ok_or(
        "cloudflared was not found. Install it (e.g. `brew install cloudflared` or from \
         https://developers.cloudflare.com/cloudflare-one/networks/connectors/cloudflare-tunnel/downloads/) \
         and try again.",
    )?;
    let (log, offset) = open_log()?;
    let log_err = log.try_clone().map_err(|e| e.to_string())?;
    let target = format!("http://{}:{}", own_address(config), config.port);
    let mut command = Command::new(cloudflared);
    command
        .args(["tunnel", "--url", &target, "--no-autoupdate"])
        .stdin(Stdio::null())
        .stdout(log)
        .stderr(log_err);
    let mut child = process::own_group(&mut command)
        .spawn()
        .map_err(|e| format!("cloudflared did not start: {e}"))?;
    let pid = child.id() as i32;

    let deadline = Instant::now() + Duration::from_secs(WAIT_SECONDS);
    while Instant::now() < deadline {
        let output = read_log_since(offset);
        if let Some(base_url) = extract_cloudflare_url(&output) {
            return Ok(State {
                provider: Provider::Cloudflare.name().into(),
                url: format!("{base_url}/v1"),
                base_url,
                pid: Some(pid),
                scheme: "https".into(),
                note: Some("Quick tunnel URL changes each time you restart it.".into()),
                started_at: now_stamp(),
            });
        }
        if child.try_wait().ok().flatten().is_some() {
            let detail = last_lines(&output, 8);
            return Err(format!("cloudflared stopped before giving a URL:\n{detail}"));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    stop_pid(pid);
    let detail = last_lines(&read_log_since(offset), 8);
    Err(format!("cloudflared did not give a URL within {WAIT_SECONDS} seconds:\n{detail}"))
}

fn start_localhost_run(config: &Config) -> Result<State, String> {
    let path = search_path(config);
    let ssh = config::find_program("ssh", &path).ok_or("ssh was not found. It is required for localhost.run tunnels.")?;
    let (log, offset) = open_log()?;
    let log_err = log.try_clone().map_err(|e| e.to_string())?;
    let forward = format!("80:{}:{}", own_address(config), config.port);
    let mut command = Command::new(ssh);
    command
        .args([
            "-T",
            "-o",
            "StrictHostKeyChecking=accept-new",
            "-o",
            "ServerAliveInterval=30",
            "-o",
            "ExitOnForwardFailure=yes",
            "-R",
            &forward,
            "nokey@localhost.run",
        ])
        .stdin(Stdio::null())
        .stdout(log)
        .stderr(log_err);
    let mut child = process::own_group(&mut command)
        .spawn()
        .map_err(|e| format!("ssh did not start: {e}"))?;
    let pid = child.id() as i32;

    let deadline = Instant::now() + Duration::from_secs(WAIT_SECONDS);
    while Instant::now() < deadline {
        let output = read_log_since(offset);
        if let Some(base_url) = extract_lhr_url(&output) {
            return Ok(State {
                provider: Provider::LocalhostRun.name().into(),
                url: format!("{base_url}/v1"),
                base_url,
                pid: Some(pid),
                scheme: "https".into(),
                note: Some("Free tier is slower and the URL can change from time to time.".into()),
                started_at: now_stamp(),
            });
        }
        if child.try_wait().ok().flatten().is_some() {
            let detail = last_lines(&output, 8);
            return Err(format!("localhost.run stopped before giving a URL:\n{detail}"));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    stop_pid(pid);
    let detail = last_lines(&read_log_since(offset), 8);
    Err(format!("localhost.run did not give a URL within {WAIT_SECONDS} seconds:\n{detail}"))
}

fn start_pinggy(config: &Config) -> Result<State, String> {
    let path = search_path(config);
    let ssh = config::find_program("ssh", &path).ok_or("ssh was not found. It is required for pinggy.io tunnels.")?;
    let (log, offset) = open_log()?;
    let log_err = log.try_clone().map_err(|e| e.to_string())?;
    let forward = format!("0:{}:{}", own_address(config), config.port);
    let mut command = Command::new(ssh);
    command
        .args([
            "-T",
            "-p",
            "443",
            "-o",
            "StrictHostKeyChecking=accept-new",
            "-o",
            "ServerAliveInterval=30",
            "-o",
            "ExitOnForwardFailure=yes",
            "-R",
            &forward,
            "a.pinggy.io",
        ])
        .stdin(Stdio::null())
        .stdout(log)
        .stderr(log_err);
    let mut child = process::own_group(&mut command)
        .spawn()
        .map_err(|e| format!("ssh did not start: {e}"))?;
    let pid = child.id() as i32;

    let deadline = Instant::now() + Duration::from_secs(WAIT_SECONDS);
    while Instant::now() < deadline {
        let output = read_log_since(offset);
        if let Some(base_url) = extract_pinggy_url(&output) {
            return Ok(State {
                provider: Provider::Pinggy.name().into(),
                url: format!("{base_url}/v1"),
                base_url,
                pid: Some(pid),
                scheme: "https".into(),
                note: Some("Free tier URLs are temporary and change when restarted.".into()),
                started_at: now_stamp(),
            });
        }
        if child.try_wait().ok().flatten().is_some() {
            let detail = last_lines(&output, 8);
            return Err(format!("pinggy.io stopped before giving a URL:\n{detail}"));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    stop_pid(pid);
    let detail = last_lines(&read_log_since(offset), 8);
    Err(format!("pinggy.io did not give a URL within {WAIT_SECONDS} seconds:\n{detail}"))
}

/// Start (or replace) the tunnel using the given provider, save state, and print status + warnings.
pub fn start(provider: Provider) -> Result<State, String> {
    let config = Config::load()?;
    let _ = stop();
    let state = match provider {
        Provider::LocalhostRun => start_localhost_run(&config)?,
        Provider::Pinggy => start_pinggy(&config)?,
        Provider::Cloudflare => start_cloudflare(&config)?,
        Provider::Sslip => start_sslip(&config)?,
    };
    save_state(&state)?;
    print_activated(&config, &state);
    Ok(state)
}

pub fn print_status_lines(state: &State) {
    println!("Tunnel: active ({})", state.provider);
    println!("  URL:    {}", state.url);
    if let Some(note) = &state.note {
        println!("  Note:   {note}");
    }
}

fn print_activated(config: &Config, state: &State) {
    println!();
    print_status_lines(state);
    println!("WARNING: your gateway is exposed through {}. Anyone with the URL can reach it.", state.provider);
    if config.require_api_key {
        println!("Keep your API key secret; onipa --key shows it.");
    } else {
        println!("DANGER: require_api_key is false. Anyone who reaches this URL can use your models and agents.");
    }
    if state.scheme == "http" {
        println!("WARNING: this tunnel uses plain HTTP and is not encrypted.");
    }
    println!("Tunnel log: {}", log_file().display());
    println!("Run `onipa --stop-tunnel` (or `onipa --stop`) to close it.");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_providers() {
        assert_eq!(Provider::parse("localhost.run").unwrap(), Provider::LocalhostRun);
        assert_eq!(Provider::parse("lhr").unwrap(), Provider::LocalhostRun);
        assert_eq!(Provider::parse("pinggy").unwrap(), Provider::Pinggy);
        assert_eq!(Provider::parse("pinggy.io").unwrap(), Provider::Pinggy);
        assert_eq!(Provider::parse("cloudflare").unwrap(), Provider::Cloudflare);
        assert_eq!(Provider::parse("trycloudflare").unwrap(), Provider::Cloudflare);
        assert_eq!(Provider::parse("sslip").unwrap(), Provider::Sslip);
        assert_eq!(Provider::parse("sslip.io").unwrap(), Provider::Sslip);
        assert!(Provider::parse("unknown").is_err());
    }

    #[test]
    fn formats_sslip_host() {
        let ip = Ipv4Addr::new(203, 0, 113, 5);
        assert_eq!(sslip_host("onipa", ip), "onipa.203-0-113-5.sslip.io");
        assert_eq!(sslip_host("My Gateway!", ip), "my-gateway.203-0-113-5.sslip.io");
    }

    #[test]
    fn extracts_provider_urls() {
        let cf = "2026-12-31 INF +---+\n| https://bright-river-1234.trycloudflare.com |\n";
        assert_eq!(
            extract_cloudflare_url(cf).as_deref(),
            Some("https://bright-river-1234.trycloudflare.com")
        );
        let lhr = "tunneled with tls termination, https://abc123.app.lhr.life\n";
        assert_eq!(extract_lhr_url(lhr).as_deref(), Some("https://abc123.app.lhr.life"));
        let pinggy = "http://rnwos-1-2-3-4.a.free.pinggy.link\nhttps://rnwos-1-2-3-4.a.free.pinggy.link\n";
        assert_eq!(extract_pinggy_url(pinggy).as_deref(), Some("https://rnwos-1-2-3-4.a.free.pinggy.link"));
    }
}
