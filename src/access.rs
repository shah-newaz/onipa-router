//! The API key every client needs.

use crate::paths;
use std::fs;
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

/// Read the key, or make one the first time.
pub fn api_key() -> io::Result<String> {
    match fs::read_to_string(paths::api_key()) {
        Ok(text) if !text.trim().is_empty() => return Ok(text.trim().to_string()),
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let key = format!("onipa-{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
    set_api_key(&key)?;
    Ok(key)
}

/// Save a key. A running gateway uses it from the next request on.
pub fn set_api_key(key: &str) -> io::Result<()> {
    if key.is_empty() || !key.bytes().all(|b| (b'!'..=b'~').contains(&b)) {
        return Err(io::Error::other(
            "The key must not be empty, and may only have English letters, digits and symbols, without spaces.",
        ));
    }
    fs::create_dir_all(paths::config_folder())?;
    let temporary = paths::config_folder().join(format!("api_key.{}.tmp", std::process::id()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(&temporary)?;
    writeln!(file, "{key}")?;
    fs::rename(temporary, paths::api_key())
}

/// Compare without revealing through timing how much of the key was right.
pub fn matches(given: &str) -> bool {
    let Ok(key) = api_key() else { return false };
    let (a, b) = (given.as_bytes(), key.as_bytes());
    a.len() == b.len() && a.iter().zip(b).fold(0, |diff, (x, y)| diff | (x ^ y)) == 0
}
