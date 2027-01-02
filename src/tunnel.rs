//! Optional public exposure using free DNS/tunnel services or user-configured custom tunnels.

use crate::config::{self, Config};
use crate::{paths, process};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

const WAIT_SECONDS: u64 = 30;
const PUBLIC_IP_SERVICES: [&str; 3] = [
    "https://api.ipify.org",
    "https://ifconfig.me/ip",
    "https://ipv4.icanhazip.com",
];

pub const CUSTOM_CONFIG_HELP: &str = "\
Custom tunnel config format (YAML or JSON):

  name: my-tunnel               # optional; defaults to filename or prompt
  provider: custom              # custom | localhost.run | pinggy.io | cloudflare | sslip.io
  allowed_ips:                  # required; IPs, wildcards (192.168.0.%), or 0.0.0.0 (world)
    - \"192.168.0.%\"
  permanent_endpoint: https://onipa-tunnel-1.intelle-hub.com  # optional
  # For SSH reverse tunnel (provider: custom):
  host: 172.236.153.161
  user: root                    # default: root
  ssh_port: 22                  # default: 22
  remote_port: 9901
  remote_bind: 127.0.0.1        # default: 127.0.0.1
  identity_file: ~/.ssh/id_ed25519  # optional
  # Or a custom command instead of SSH (optional):
  # command: \"ssh -N -R 9901:127.0.0.1:{local_port} root@example.com\"
";

static CLOUDFLARE_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"https://[a-z0-9-]+\.trycloudflare\.com").expect("valid pattern")
});
static LHR_HOST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[a-z0-9-]+(?:\.app)?\.lhr\.life").expect("valid pattern")
});
static PINGGY_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"https://[a-z0-9-]+\.[a-z0-9.-]*pinggy(?:-free)?\.(?:link|io)").expect("valid pattern")
});
static GENERIC_HTTPS_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"https://[a-zA-Z0-9.-]+\.[a-zA-Z]{2,}(?::\d+)?").expect("valid pattern")
});

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    #[serde(alias = "localhost.run", alias = "lhr", alias = "lhr.life")]
    LocalhostRun,
    #[serde(alias = "pinggy.io", alias = "a.pinggy.io")]
    Pinggy,
    #[serde(alias = "trycloudflare", alias = "cloudflared")]
    Cloudflare,
    #[serde(alias = "sslip.io")]
    Sslip,
    Custom,
}

impl Provider {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "localhost.run" | "localhostrun" | "lhr" | "lhr.life" => Ok(Self::LocalhostRun),
            "pinggy" | "pinggy.io" | "a.pinggy.io" => Ok(Self::Pinggy),
            "cloudflare" | "trycloudflare" | "cloudflared" => Ok(Self::Cloudflare),
            "sslip" | "sslip.io" => Ok(Self::Sslip),
            "custom" => Ok(Self::Custom),
            other => Err(format!(
                "Unknown tunnel provider {other:?}. Choose one of: localhost.run (default), pinggy.io, cloudflare, sslip.io, custom"
            )),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::LocalhostRun => "localhost.run",
            Self::Pinggy => "pinggy.io",
            Self::Cloudflare => "cloudflare",
            Self::Sslip => "sslip.io",
            Self::Custom => "custom",
        }
    }
}

/// A saved, named tunnel profile stored in `~/.config/onipa/tunnels/<name>.yml`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SavedConfig {
    pub name: String,
    pub provider: String,
    #[serde(default)]
    pub allowed_ips: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permanent_endpoint: Option<String>,
    // Custom SSH reverse tunnel options
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_bind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_file: Option<String>,
    // Optional raw command override for custom tunnels
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct StartOptions {
    pub provider: Option<Provider>,
    pub custom: bool,
    pub custom_managed: bool,
    pub config_path: Option<String>,
    pub saved_name: Option<String>,
    pub save: bool,
    pub set_default: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct State {
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    pub url: String,
    pub base_url: String,
    #[serde(default)]
    pub allowed_ips: Vec<String>,
    #[serde(default)]
    pub pid: Option<i32>,
    #[serde(default)]
    pub scheme: String,
    #[serde(default)]
    pub note: Option<String>,
    pub started_at: String,
}

pub fn tunnels_dir() -> PathBuf {
    paths::config_folder().join("tunnels")
}

fn default_file() -> PathBuf {
    tunnels_dir().join("default")
}

fn profile_file(name: &str) -> PathBuf {
    tunnels_dir().join(format!("{name}.yml"))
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

fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/") {
        paths::home().join(rest)
    } else if raw == "~" {
        paths::home()
    } else {
        PathBuf::from(raw)
    }
}

fn valid_profile_name(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("Tunnel name cannot be empty.".into());
    }
    if !trimmed.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err("Tunnel name may only contain letters, digits, '-' and '_'.".into());
    }
    Ok(trimmed.to_string())
}

// ---- IP allowlist validation & matching ----------------------------------

/// Validates a single IPv4 pattern: exact IP (`192.168.0.6`), `0.0.0.0` (world),
/// or wildcard octets (`192.168.%.%`, `192.168.0.%`).
pub fn validate_ip_pattern(raw: &str) -> Result<String, String> {
    let pattern = raw.trim();
    if pattern.is_empty() {
        return Err("IP pattern cannot be empty.".into());
    }
    let parts: Vec<&str> = pattern.split('.').collect();
    if parts.len() != 4 {
        return Err(format!(
            "Invalid IP pattern {pattern:?}. Use IPv4 like 192.168.0.6, wildcards like 192.168.0.%, or 0.0.0.0 for the world."
        ));
    }
    for part in &parts {
        if *part == "%" {
            continue;
        }
        if part.is_empty() || !part.chars().all(|c| c.is_ascii_digit()) {
            return Err(format!("Invalid octet {part:?} in IP pattern {pattern:?}."));
        }
        let n: u16 = part.parse().map_err(|_| format!("Invalid octet {part:?} in IP pattern {pattern:?}."))?;
        if n > 255 {
            return Err(format!("Octet {n} out of range (0-255) in IP pattern {pattern:?}."));
        }
    }
    Ok(pattern.to_string())
}

/// Parse a comma-separated list of IP patterns. Must contain at least one valid entry.
pub fn parse_allowed_ips(raw: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for part in raw.split(',') {
        let trimmed = part.trim();
        if !trimmed.is_empty() {
            out.push(validate_ip_pattern(trimmed)?);
        }
    }
    if out.is_empty() {
        return Err("You must provide at least one allowed IP (or 0.0.0.0 to allow everyone).".into());
    }
    Ok(out)
}

/// Check if an incoming client IP matches any pattern in `allowed_ips`.
/// Empty `allowed_ips` or containing `"0.0.0.0"` allows all clients.
pub fn ip_allowed(allowed_ips: &[String], client_ip: &str) -> bool {
    if allowed_ips.is_empty() {
        return true;
    }
    let cleaned = client_ip.trim();
    let ip: Option<Ipv4Addr> = cleaned.parse::<IpAddr>().ok().and_then(|addr| match addr {
        IpAddr::V4(v4) => Some(v4),
        IpAddr::V6(v6) => v6.to_ipv4_mapped(),
    });
    for pattern in allowed_ips {
        if pattern == "0.0.0.0" {
            return true;
        }
        if let Some(v4) = ip {
            let octets = v4.octets();
            let parts: Vec<&str> = pattern.split('.').collect();
            if parts.len() == 4
                && parts
                    .iter()
                    .zip(octets.iter())
                    .all(|(p, o)| *p == "%" || p.parse::<u8>().ok() == Some(*o))
            {
                return true;
            }
        }
    }
    false
}

/// Used by `gateway.rs` on each HTTP request to enforce the active tunnel's IP allowlist.
/// Requests without forwarded headers from loopback are direct local calls and always allowed.
pub fn request_allowed(forwarded_ip: Option<&str>, peer_ip: &str) -> Result<(), String> {
    let Some(state) = active() else {
        return Ok(());
    };
    if state.allowed_ips.is_empty() || state.allowed_ips.iter().any(|p| p == "0.0.0.0") {
        return Ok(());
    }
    let effective = match forwarded_ip.map(str::trim).filter(|s| !s.is_empty()) {
        Some(fwd) => fwd.split(',').next().map(str::trim).unwrap_or(peer_ip),
        None => {
            if matches!(peer_ip, "127.0.0.1" | "::1" | "::ffff:127.0.0.1") {
                return Ok(());
            }
            peer_ip
        }
    };
    if ip_allowed(&state.allowed_ips, effective) {
        Ok(())
    } else {
        Err(format!("Access denied for IP {effective} by tunnel allowlist."))
    }
}

// ---- Saved tunnel configs ------------------------------------------------

pub fn save_profile(profile: &SavedConfig) -> Result<PathBuf, String> {
    let name = valid_profile_name(&profile.name)?;
    fs::create_dir_all(tunnels_dir()).map_err(|e| format!("{}: {e}", tunnels_dir().display()))?;
    let path = profile_file(&name);
    let mut normalized = profile.clone();
    normalized.name = name;
    let text = serde_norway::to_string(&normalized).map_err(|e| e.to_string())?;
    fs::write(&path, text).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(path)
}

pub fn load_profile(name: &str) -> Result<SavedConfig, String> {
    let name = valid_profile_name(name)?;
    let path = profile_file(&name);
    let text = fs::read_to_string(&path)
        .map_err(|_| format!("No saved tunnel named {name:?}. Run `onipa --dangerously-expose-tunnel --list` to see saved tunnels."))?;
    let mut profile: SavedConfig = serde_norway::from_str(&text)
        .map_err(|e| format!("Could not parse {}: {e}", path.display()))?;
    if profile.name.trim().is_empty() {
        profile.name = name;
    }
    Ok(profile)
}

pub fn set_default_profile(name: &str) -> Result<(), String> {
    let name = valid_profile_name(name)?;
    if !profile_file(&name).exists() {
        return Err(format!("Cannot set default: saved tunnel {name:?} does not exist."));
    }
    fs::create_dir_all(tunnels_dir()).map_err(|e| format!("{}: {e}", tunnels_dir().display()))?;
    fs::write(default_file(), format!("{name}\n")).map_err(|e| format!("{}: {e}", default_file().display()))
}

pub fn default_profile_name() -> Option<String> {
    let text = fs::read_to_string(default_file()).ok()?;
    let name = text.trim();
    (!name.is_empty()).then(|| name.to_string())
}

pub fn list_profiles() -> Vec<SavedConfig> {
    let Ok(entries) = fs::read_dir(tunnels_dir()) else {
        return Vec::new();
    };
    let mut items = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("yml")
            && let Ok(text) = fs::read_to_string(&path)
            && let Ok(profile) = serde_norway::from_str::<SavedConfig>(&text)
        {
            items.push(profile);
        }
    }
    items.sort_by(|a, b| a.name.cmp(&b.name));
    items
}

pub fn print_list() {
    let profiles = list_profiles();
    let default = default_profile_name();
    if profiles.is_empty() {
        println!("No saved tunnel configs yet.");
        println!("Create one with: onipa --dangerously-expose-tunnel --save");
        println!("Or custom:       onipa --dangerously-expose-tunnel --custom --save");
        return;
    }
    println!("Saved tunnel configs ({}):", tunnels_dir().display());
    for p in profiles {
        let mark = if default.as_deref() == Some(p.name.as_str()) { " [default]" } else { "" };
        let endpoint = p.permanent_endpoint.as_deref().unwrap_or("(dynamic URL)");
        let ips = if p.allowed_ips.is_empty() { "(not set)".to_string() } else { p.allowed_ips.join(", ") };
        println!("  - {}{mark}: provider={}, endpoint={}, allowed_ips=[{}]", p.name, p.provider, endpoint, ips);
    }
}

fn load_external_config(raw_path: &str) -> Result<SavedConfig, String> {
    let path = expand_tilde(raw_path);
    let text = fs::read_to_string(&path)
        .map_err(|e| format!("Could not read tunnel config {}: {e}", path.display()))?;
    let mut parsed: SavedConfig = if path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("json")) {
        serde_json::from_str(&text).map_err(|e| format!("Invalid JSON in {}: {e}", path.display()))?
    } else {
        serde_norway::from_str(&text)
            .or_else(|_| serde_json::from_str(&text))
            .map_err(|e| format!("Invalid YAML/JSON in {}: {e}", path.display()))?
    };
    if parsed.provider.trim().is_empty() {
        parsed.provider = "custom".into();
    }
    let _ = Provider::parse(&parsed.provider)?;
    if !parsed.allowed_ips.is_empty() {
        parsed.allowed_ips = parsed
            .allowed_ips
            .iter()
            .map(|p| validate_ip_pattern(p))
            .collect::<Result<Vec<_>, _>>()?;
    }
    if parsed.name.trim().is_empty() {
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("custom-tunnel");
        parsed.name = stem.to_string();
    }
    Ok(parsed)
}

// ---- Interactive prompts -------------------------------------------------

fn prompt(label: &str) -> Result<String, String> {
    print!("{label}");
    io::stdout().flush().map_err(|e| e.to_string())?;
    let mut line = String::new();
    io::stdin().read_line(&mut line).map_err(|e| e.to_string())?;
    Ok(line.trim().to_string())
}

fn prompt_with_default(label: &str, default: &str) -> Result<String, String> {
    let answer = prompt(&format!("{label} [{default}]: "))?;
    Ok(if answer.is_empty() { default.to_string() } else { answer })
}

fn prompt_allowed_ips() -> Result<Vec<String>, String> {
    println!();
    println!("Allowed client IPs for this tunnel:");
    println!("  - Single or comma-separated IPv4:  192.168.0.6, 192.168.0.4");
    println!("  - Wildcards with %:                192.168.0.%  or  192.168.%.%");
    println!("  - World (DANGER, anyone can reach): 0.0.0.0");
    loop {
        let raw = prompt("Allowed IP(s): ")?;
        match parse_allowed_ips(&raw) {
            Ok(ips) => {
                if ips.iter().any(|ip| ip == "0.0.0.0") {
                    println!("Note: 0.0.0.0 opens this tunnel to the entire internet. Keep your API key strong!");
                }
                return Ok(ips);
            }
            Err(e) => eprintln!("  {e}"),
        }
    }
}

fn prompt_permanent_endpoint() -> Result<Option<String>, String> {
    let raw = prompt("Permanent endpoint URL (leave blank if you do not have a permanent DNS): ")?;
    if raw.is_empty() {
        return Ok(None);
    }
    let normalized = if raw.starts_with("http://") || raw.starts_with("https://") {
        raw
    } else {
        format!("https://{raw}")
    };
    Ok(Some(normalized.trim_end_matches('/').to_string()))
}

fn prompt_custom_fields(existing: Option<&SavedConfig>) -> Result<SavedConfig, String> {
    let default_name = existing.map(|p| p.name.as_str()).unwrap_or("custom-tunnel");
    let name = valid_profile_name(&prompt_with_default("Custom tunnel name", default_name)?)?;
    let host = prompt_with_default("SSH host / server", existing.and_then(|p| p.host.as_deref()).unwrap_or(""))?;
    if host.is_empty() {
        return Err("Custom tunnel SSH host cannot be empty.".into());
    }
    let user = prompt_with_default("SSH user", existing.and_then(|p| p.user.as_deref()).unwrap_or("root"))?;
    let ssh_port: u16 = prompt_with_default(
        "SSH port",
        &existing.and_then(|p| p.ssh_port).unwrap_or(22).to_string(),
    )?
    .parse()
    .map_err(|_| "SSH port must be a number (1-65535).")?;
    let remote_port: u16 = prompt_with_default(
        "Remote tunnel port on server (e.g. 9901)",
        &existing.and_then(|p| p.remote_port).unwrap_or(9901).to_string(),
    )?
    .parse()
    .map_err(|_| "Remote port must be a number (1-65535).")?;
    let remote_bind = prompt_with_default(
        "Remote bind address",
        existing.and_then(|p| p.remote_bind.as_deref()).unwrap_or("127.0.0.1"),
    )?;
    let identity_raw = prompt(&format!(
        "SSH identity key path (optional, blank for default){}: ",
        existing
            .and_then(|p| p.identity_file.as_deref())
            .map(|s| format!(" [{s}]"))
            .unwrap_or_default()
    ))?;
    let identity_file = if identity_raw.is_empty() {
        existing.and_then(|p| p.identity_file.clone())
    } else {
        Some(identity_raw)
    };
    let permanent_endpoint = match existing.and_then(|p| p.permanent_endpoint.clone()) {
        Some(ep) => {
            let ans = prompt_with_default("Permanent endpoint URL", &ep)?;
            (!ans.is_empty()).then(|| ans.trim_end_matches('/').to_string())
        }
        None => prompt_permanent_endpoint()?,
    };
    let allowed_ips = if let Some(ips) = existing.map(|p| &p.allowed_ips).filter(|l| !l.is_empty()) {
        ips.clone()
    } else {
        prompt_allowed_ips()?
    };
    Ok(SavedConfig {
        name,
        provider: Provider::Custom.name().into(),
        allowed_ips,
        permanent_endpoint,
        host: Some(host),
        user: Some(user),
        ssh_port: Some(ssh_port),
        remote_port: Some(remote_port),
        remote_bind: Some(remote_bind),
        identity_file,
        command: existing.and_then(|p| p.command.clone()),
    })
}

// ---- State & process helpers ---------------------------------------------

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
    for (signal, seconds) in [(process::SIGTERM, 5), (process::SIGKILL, 2)] {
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
        IpAddr::V4(ip) => Some(ip),
        IpAddr::V6(_) => None,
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

fn endpoint_host(endpoint: &str) -> &str {
    endpoint
        .strip_prefix("https://")
        .or_else(|| endpoint.strip_prefix("http://"))
        .unwrap_or(endpoint)
        .split('/')
        .next()
        .unwrap_or(endpoint)
}

// ---- Provider launchers --------------------------------------------------

fn start_sslip(config: &Config, profile: &SavedConfig) -> Result<State, String> {
    let path = search_path(config);
    let (ip, is_public) = match public_ipv4(&path) {
        Some(ip) => (ip, true),
        None => {
            let local = local_ipv4().ok_or("Could not determine a public or local IPv4 address for sslip.io.")?;
            (local, false)
        }
    };
    let host = profile
        .permanent_endpoint
        .as_deref()
        .map(endpoint_host)
        .map(str::to_string)
        .unwrap_or_else(|| sslip_host(&config.name, ip));
    let target = format!("{}:{}", own_address(config), config.port);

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
                    "Requires ports 80 and 443 open/forwarded for automatic HTTPS certificates."
                } else {
                    "Public IP lookup failed; using local IPv4 address."
                };
                return Ok(State {
                    provider: Provider::Sslip.name().into(),
                    profile: Some(profile.name.clone()).filter(|n| !n.is_empty()),
                    url: format!("{base_url}/v1"),
                    base_url,
                    allowed_ips: profile.allowed_ips.clone(),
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
    Ok(State {
        provider: Provider::Sslip.name().into(),
        profile: Some(profile.name.clone()).filter(|n| !n.is_empty()),
        url: format!("{base_url}/v1"),
        base_url,
        allowed_ips: profile.allowed_ips.clone(),
        pid: None,
        scheme: "http".into(),
        note: Some(notes.join(" ")),
        started_at: now_stamp(),
    })
}

fn start_cloudflare(config: &Config, profile: &SavedConfig) -> Result<State, String> {
    let path = search_path(config);
    let cloudflared = config::find_program("cloudflared", &path).ok_or(
        "cloudflared was not found. Install it and try again.",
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
                profile: Some(profile.name.clone()).filter(|n| !n.is_empty()),
                url: format!("{base_url}/v1"),
                base_url,
                allowed_ips: profile.allowed_ips.clone(),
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

fn start_localhost_run(config: &Config, profile: &SavedConfig) -> Result<State, String> {
    let path = search_path(config);
    let ssh = config::find_program("ssh", &path).ok_or("ssh was not found. It is required for localhost.run tunnels.")?;
    let (log, offset) = open_log()?;
    let log_err = log.try_clone().map_err(|e| e.to_string())?;
    let forward = match profile.permanent_endpoint.as_deref() {
        Some(ep) => format!("{}:80:{}:{}", endpoint_host(ep), own_address(config), config.port),
        None => format!("80:{}:{}", own_address(config), config.port),
    };
    let mut command = Command::new(ssh);
    command
        .args([
            "-T",
            "-o",
            "StrictHostKeyChecking=accept-new",
            "-o",
            "ServerAliveInterval=15",
            "-o",
            "ServerAliveCountMax=3",
            "-o",
            "TCPKeepAlive=yes",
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
        if let Some(ep) = profile.permanent_endpoint.as_deref()
            && output.to_ascii_lowercase().contains("tunneled")
        {
            let base_url = ep.trim_end_matches('/').to_string();
            return Ok(State {
                provider: Provider::LocalhostRun.name().into(),
                profile: Some(profile.name.clone()).filter(|n| !n.is_empty()),
                url: format!("{base_url}/v1"),
                base_url,
                allowed_ips: profile.allowed_ips.clone(),
                pid: Some(pid),
                scheme: "https".into(),
                note: Some("Permanent domain requested via localhost.run.".into()),
                started_at: now_stamp(),
            });
        }
        if let Some(base_url) = extract_lhr_url(&output) {
            return Ok(State {
                provider: Provider::LocalhostRun.name().into(),
                profile: Some(profile.name.clone()).filter(|n| !n.is_empty()),
                url: format!("{base_url}/v1"),
                base_url,
                allowed_ips: profile.allowed_ips.clone(),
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

fn start_pinggy(config: &Config, profile: &SavedConfig) -> Result<State, String> {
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
            "ServerAliveInterval=15",
            "-o",
            "ServerAliveCountMax=3",
            "-o",
            "TCPKeepAlive=yes",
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
            let final_base = profile.permanent_endpoint.clone().unwrap_or(base_url);
            return Ok(State {
                provider: Provider::Pinggy.name().into(),
                profile: Some(profile.name.clone()).filter(|n| !n.is_empty()),
                url: format!("{final_base}/v1"),
                base_url: final_base,
                allowed_ips: profile.allowed_ips.clone(),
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

fn start_custom(config: &Config, profile: &SavedConfig) -> Result<State, String> {
    let path = search_path(config);
    let (log, offset) = open_log()?;
    let log_err = log.try_clone().map_err(|e| e.to_string())?;
    let local_host = own_address(config);
    let local_port = config.port;

    let command = if let Some(raw_cmd) = profile.command.as_deref().filter(|s| !s.trim().is_empty()) {
        let mut expanded = raw_cmd
            .replace("{local_host}", local_host)
            .replace("{local_port}", &local_port.to_string());
        if let Some(ep) = profile.permanent_endpoint.as_deref() {
            expanded = expanded.replace("{endpoint}", ep);
        }
        if let Some(host) = profile.host.as_deref() {
            expanded = expanded.replace("{server}", host);
        }
        if let Some(rport) = profile.remote_port {
            expanded = expanded.replace("{remote_port}", &rport.to_string());
        }
        expanded
    } else {
        String::new()
    };
    let mut command = if !command.is_empty() {
        let parts = shell_words::split(&command).map_err(|e| format!("Invalid custom command: {e}"))?;
        let Some((program, args)) = parts.split_first() else {
            return Err("Custom tunnel command is empty.".into());
        };
        let resolved = config::find_program(program, &path).unwrap_or_else(|| Path::new(program).to_path_buf());
        let mut cmd = Command::new(resolved);
        cmd.args(args);
        cmd
    } else {
        let ssh = config::find_program("ssh", &path).ok_or("ssh was not found. It is required for custom SSH tunnels.")?;
        let host = profile.host.as_deref().filter(|s| !s.is_empty()).ok_or("Custom tunnel config is missing `host`.")?;
        let user = profile.user.as_deref().unwrap_or("root");
        let ssh_port = profile.ssh_port.unwrap_or(22);
        let remote_port = profile.remote_port.ok_or("Custom tunnel config is missing `remote_port`.")?;
        let remote_bind = profile.remote_bind.as_deref().unwrap_or("127.0.0.1");
        let forward = format!("{remote_bind}:{remote_port}:{local_host}:{local_port}");
        let mut cmd = Command::new(ssh);
        cmd.args([
            "-N",
            "-T",
            "-p",
            &ssh_port.to_string(),
            "-o",
            "StrictHostKeyChecking=accept-new",
            "-o",
            "ServerAliveInterval=15",
            "-o",
            "ServerAliveCountMax=3",
            "-o",
            "TCPKeepAlive=yes",
            "-o",
            "ExitOnForwardFailure=yes",
            "-R",
            &forward,
        ]);
        if let Some(id_file) = profile.identity_file.as_deref().filter(|s| !s.trim().is_empty()) {
            cmd.arg("-i").arg(expand_tilde(id_file));
        }
        cmd.arg(format!("{user}@{host}"));
        cmd
    };

    command.stdin(Stdio::null()).stdout(log).stderr(log_err);
    let mut child = process::own_group(&mut command)
        .spawn()
        .map_err(|e| format!("Custom tunnel failed to start: {e}"))?;
    let pid = child.id() as i32;

    std::thread::sleep(Duration::from_millis(1800));
    if child.try_wait().ok().flatten().is_some() {
        let detail = last_lines(&read_log_since(offset), 10);
        return Err(format!("Custom tunnel exited immediately:\n{detail}"));
    }

    let base_url = if let Some(ep) = profile.permanent_endpoint.as_deref().filter(|s| !s.is_empty()) {
        ep.trim_end_matches('/').to_string()
    } else if let Some(found) = GENERIC_HTTPS_URL.find(&read_log_since(offset)) {
        found.as_str().to_string()
    } else if let (Some(host), Some(rport)) = (profile.host.as_deref(), profile.remote_port) {
        format!("http://{host}:{rport}")
    } else {
        "http://127.0.0.1".into()
    };
    let scheme = if base_url.starts_with("https://") { "https" } else { "http" };
    Ok(State {
        provider: Provider::Custom.name().into(),
        profile: Some(profile.name.clone()).filter(|n| !n.is_empty()),
        url: format!("{base_url}/v1"),
        base_url,
        allowed_ips: profile.allowed_ips.clone(),
        pid: Some(pid),
        scheme: scheme.into(),
        note: Some(format!("Custom tunnel profile '{}'.", profile.name)),
        started_at: now_stamp(),
    })
}

fn prompt_custom_managed_fields() -> Result<SavedConfig, String> {
    let name = valid_profile_name(&prompt_with_default("Managed tunnel name", "managed-tunnel")?)?;
    let endpoint = prompt_permanent_endpoint()?;
    let command = prompt("Relay command (e.g. rathole -c ~/.config/rathole.toml or chisel client {server} R:{remote_port}:{local_host}:{local_port}): ")?;
    if command.trim().is_empty() {
        return Err("Managed tunnel command cannot be empty.".into());
    }
    let server = prompt("Relay server address (optional, used for {server}): ")?;
    let server = (!server.is_empty()).then_some(server);
    let remote_port_raw = prompt("Remote port (optional, used for {remote_port}): ")?;
    let remote_port = if remote_port_raw.is_empty() {
        None
    } else {
        Some(remote_port_raw.parse::<u16>().map_err(|_| "Remote port must be a number (1-65535).")?)
    };
    let allowed_ips = prompt_allowed_ips()?;
    Ok(SavedConfig {
        name,
        provider: Provider::Custom.name().into(),
        allowed_ips,
        permanent_endpoint: endpoint,
        host: server,
        user: None,
        ssh_port: None,
        remote_port,
        remote_bind: None,
        identity_file: None,
        command: Some(command),
    })
}

/// Check if the currently recorded tunnel dropped unexpectedly and restart its saved profile.
/// Returns `None` when no tunnel is recorded, it is still alive, or it has no saved profile.
pub fn ensure_alive() -> Option<Result<State, String>> {
    let state = load_state()?;
    let pid = state.pid?;
    if process_alive(pid) {
        return None;
    }
    let profile = state.profile?;
    append_log(&format!("[{}] tunnel '{profile}' (pid {pid}) exited unexpectedly; reconnecting...", now_stamp()));
    Some(start_named(&profile))
}

/// Spawns a background watchdog that keeps an active saved tunnel alive across idle drops or
/// network blips. Stops automatically if the tunnel is explicitly deactivated (`!stop-tunnel` or
/// `onipa --stop-tunnel`), which removes `tunnel.json`.
pub fn spawn_watchdog() {
    tokio::spawn(async {
        const BASE_SECS: u64 = 10;
        const MAX_BACKOFF_SECS: u64 = 60;
        let mut backoff = BASE_SECS;
        loop {
            tokio::time::sleep(Duration::from_secs(backoff)).await;
            let outcome = tokio::task::spawn_blocking(ensure_alive).await.ok().flatten();
            match outcome {
                Some(Ok(state)) => {
                    backoff = BASE_SECS;
                    println!("[TUNNEL] reconnected {} -> {}", state.profile.as_deref().unwrap_or(&state.provider), state.url);
                }
                Some(Err(err)) => {
                    append_log(&format!("[{}] tunnel reconnect failed: {err}", now_stamp()));
                    println!("[TUNNEL] reconnect failed: {err}");
                    backoff = (backoff * 2).min(MAX_BACKOFF_SECS);
                }
                None => {
                    backoff = BASE_SECS;
                }
            }
        }
    });
}

fn append_log(message: &str) {
    if let Ok((mut file, _)) = open_log() {
        let _ = writeln!(file, "{message}");
    }
}

/// Start a saved tunnel profile by name (used by `!tunnel <name>` and `--tunnel <name>`).
pub fn start_named(name: &str) -> Result<State, String> {
    let profile = load_profile(name)?;
    activate_profile(&profile)
}

/// Build/load the effective profile from CLI options, optionally save / set default, and start it.
pub fn start_with_options(opts: &StartOptions) -> Result<State, String> {
    let mut profile = if let Some(cfg_path) = opts.config_path.as_deref() {
        let mut p = load_external_config(cfg_path)?;
        if p.allowed_ips.is_empty() {
            p.allowed_ips = prompt_allowed_ips()?;
        }
        if opts.save || opts.set_default || p.provider == "custom" {
            let saved_name = prompt_with_default("Save tunnel profile as", &p.name)?;
            p.name = valid_profile_name(&saved_name)?;
            save_profile(&p)?;
        }
        p
    } else if let Some(saved_name) = opts.saved_name.as_deref() {
        load_profile(saved_name)?
    } else if opts.custom_managed {
        let p = prompt_custom_managed_fields()?;
        save_profile(&p)?;
        p
    } else if opts.custom || opts.provider == Some(Provider::Custom) {
        let p = prompt_custom_fields(None)?;
        save_profile(&p)?;
        p
    } else if opts.provider.is_none()
        && !opts.save
        && let Some(default_name) = default_profile_name()
    {
        load_profile(&default_name)?
    } else {
        let provider = opts.provider.unwrap_or(Provider::LocalhostRun);
        let allowed_ips = prompt_allowed_ips()?;
        let permanent_endpoint = prompt_permanent_endpoint()?;
        let name = if opts.save || opts.set_default {
            valid_profile_name(&prompt_with_default("Save tunnel profile as", provider.name())?)?
        } else {
            String::new()
        };
        let p = SavedConfig {
            name,
            provider: provider.name().into(),
            allowed_ips,
            permanent_endpoint,
            host: None,
            user: None,
            ssh_port: None,
            remote_port: None,
            remote_bind: None,
            identity_file: None,
            command: None,
        };
        if opts.save || opts.set_default {
            save_profile(&p)?;
        }
        p
    };

    if opts.save && !profile.name.is_empty() && !profile_file(&profile.name).exists() {
        profile.name = valid_profile_name(&prompt_with_default("Save tunnel profile as", &profile.name)?)?;
        save_profile(&profile)?;
    }
    if opts.set_default {
        if profile.name.is_empty() {
            profile.name = valid_profile_name(&prompt("Name for default tunnel profile: ")?)?;
            save_profile(&profile)?;
        }
        set_default_profile(&profile.name)?;
        println!("Set default tunnel to '{}'.", profile.name);
    }

    activate_profile(&profile)
}

fn activate_profile(profile: &SavedConfig) -> Result<State, String> {
    let config = Config::load()?;
    let provider = Provider::parse(&profile.provider)?;
    let _ = stop();
    let state = match provider {
        Provider::LocalhostRun => start_localhost_run(&config, profile)?,
        Provider::Pinggy => start_pinggy(&config, profile)?,
        Provider::Cloudflare => start_cloudflare(&config, profile)?,
        Provider::Sslip => start_sslip(&config, profile)?,
        Provider::Custom => start_custom(&config, profile)?,
    };
    save_state(&state)?;
    print_activated(&config, &state);
    Ok(state)
}

pub fn status_lines(state: &State) -> Vec<String> {
    let label = match state.profile.as_deref() {
        Some(name) => format!("{} ({name})", state.provider),
        None => state.provider.clone(),
    };
    let mut lines = vec![
        format!("Tunnel: active ({label})"),
        format!("  URL:         {}", state.url),
    ];
    if !state.allowed_ips.is_empty() {
        lines.push(format!("  Allowed IPs: {}", state.allowed_ips.join(", ")));
    }
    if let Some(note) = &state.note {
        lines.push(format!("  Note:        {note}"));
    }
    lines
}

pub fn print_status_lines(state: &State) {
    for line in status_lines(state) {
        println!("{line}");
    }
}

fn print_activated(config: &Config, state: &State) {
    println!();
    print_status_lines(state);
    if state.allowed_ips.iter().any(|ip| ip == "0.0.0.0") || state.allowed_ips.is_empty() {
        println!("WARNING: your gateway is exposed through {}. Anyone with the URL can reach it.", state.provider);
    } else {
        println!("Tunnel IP allowlist active: {}.", state.allowed_ips.join(", "));
    }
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
        assert_eq!(Provider::parse("pinggy.io").unwrap(), Provider::Pinggy);
        assert_eq!(Provider::parse("cloudflare").unwrap(), Provider::Cloudflare);
        assert_eq!(Provider::parse("sslip.io").unwrap(), Provider::Sslip);
        assert_eq!(Provider::parse("custom").unwrap(), Provider::Custom);
        assert!(Provider::parse("unknown").is_err());
    }

    #[test]
    fn validates_and_matches_ip_patterns() {
        let parsed = parse_allowed_ips("192.168.0.6, 192.168.1.%").unwrap();
        assert_eq!(parsed, vec!["192.168.0.6", "192.168.1.%"]);
        assert!(ip_allowed(&parsed, "192.168.0.6"));
        assert!(ip_allowed(&parsed, "192.168.1.42"));
        assert!(!ip_allowed(&parsed, "192.168.0.7"));
        assert!(!ip_allowed(&parsed, "10.0.0.1"));

        let wild = parse_allowed_ips("192.168.%.%").unwrap();
        assert!(ip_allowed(&wild, "192.168.55.99"));
        assert!(!ip_allowed(&wild, "10.0.0.1"));

        let world = parse_allowed_ips("0.0.0.0").unwrap();
        assert!(ip_allowed(&world, "8.8.8.8"));

        assert!(parse_allowed_ips("").is_err());
        assert!(parse_allowed_ips("999.0.0.1").is_err());
        assert!(parse_allowed_ips("not-an-ip").is_err());
    }

    #[test]
    fn formats_sslip_host() {
        let ip = Ipv4Addr::new(203, 0, 113, 5);
        assert_eq!(sslip_host("onipa", ip), "onipa.203-0-113-5.sslip.io");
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
