//! Where onipa keeps its files. `ONIPA_HOME` puts everything in one folder instead.

use std::path::PathBuf;

pub fn home() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map_or_else(|| PathBuf::from(if cfg!(windows) { "C:\\" } else { "/" }), PathBuf::from)
}

pub fn custom_home() -> Option<PathBuf> {
    std::env::var_os("ONIPA_HOME").filter(|v| !v.is_empty()).map(PathBuf::from)
}

fn folder(variable: &str, default: &str) -> PathBuf {
    if let Some(custom) = custom_home() {
        return custom;
    }
    #[cfg(windows)]
    {
        let _ = (variable, default);
        let base = std::env::var_os("LOCALAPPDATA")
            .or_else(|| std::env::var_os("APPDATA"))
            .map(PathBuf::from);
        return base.unwrap_or_else(home).join("Onipa");
    }
    #[cfg(not(windows))]
    {
        let base = std::env::var_os(variable).map(PathBuf::from).filter(|p| p.is_absolute());
        base.unwrap_or_else(|| home().join(default)).join("onipa")
    }
}

pub fn config_folder() -> PathBuf {
    folder("XDG_CONFIG_HOME", ".config")
}

pub fn config() -> PathBuf {
    config_folder().join("config.yml")
}

pub fn api_key() -> PathBuf {
    config_folder().join("api_key")
}

pub fn state() -> PathBuf {
    folder("XDG_STATE_HOME", ".local/state")
}

pub fn logs() -> PathBuf {
    state().join("logs")
}

/// Show a path with `~` for the home folder.
pub fn short(path: &str) -> String {
    let home = home().to_string_lossy().into_owned();
    match path.strip_prefix(&home) {
        Some(rest) if home.len() > 1 && (rest.is_empty() || rest.starts_with('/')) => format!("~{rest}"),
        _ => path.to_string(),
    }
}
