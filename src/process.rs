//! Starting, finding and stopping programs.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Command;

#[cfg(unix)]
pub const SIGINT: i32 = libc::SIGINT;
#[cfg(unix)]
pub const SIGTERM: i32 = libc::SIGTERM;
#[cfg(unix)]
pub const SIGKILL: i32 = libc::SIGKILL;

#[cfg(windows)]
pub const SIGINT: i32 = 2;
#[cfg(windows)]
pub const SIGTERM: i32 = 15;
#[cfg(windows)]
pub const SIGKILL: i32 = 9;

/// Run the command in its own session (Unix), so that it and its children can be stopped together.
#[cfg(unix)]
pub fn own_group(command: &mut Command) -> &mut Command {
    use std::os::unix::process::CommandExt;
    // SAFETY: only calls functions that are safe between fork and exec.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGPIPE] {
                libc::signal(signal, libc::SIG_DFL);
            }
            Ok(())
        })
    }
}

#[cfg(windows)]
pub fn own_group(command: &mut Command) -> &mut Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    command.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW)
}

#[cfg(unix)]
pub fn signal_group(group: i32, signal: i32) -> bool {
    // SAFETY: plain system call.
    group > 1 && unsafe { libc::killpg(group, signal) == 0 }
}

#[cfg(windows)]
pub fn signal_group(group: i32, signal: i32) -> bool {
    signal_process(group, signal)
}

pub fn group_alive(group: i32) -> bool {
    signal_group(group, 0)
}

#[cfg(unix)]
pub fn signal_process(pid: i32, signal: i32) -> bool {
    // SAFETY: plain system call.
    pid > 1 && unsafe { libc::kill(pid, signal) == 0 }
}

#[cfg(windows)]
pub fn signal_process(pid: i32, signal: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    if signal == 0 {
        let output = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .output();
        return output.is_ok_and(|o| {
            let text = String::from_utf8_lossy(&o.stdout);
            text.contains(&format!("\"{pid}\""))
        });
    }
    let mut args = vec!["/T", "/PID", &pid.to_string()];
    let pid_str = pid.to_string();
    args = if signal == SIGKILL || signal == SIGTERM {
        vec!["/F", "/T", "/PID", &pid_str]
    } else {
        vec!["/T", "/PID", &pid_str]
    };
    Command::new("taskkill").args(args).status().is_ok_and(|s| s.success())
}

#[cfg(unix)]
pub fn group_of(pid: i32) -> Option<i32> {
    // SAFETY: plain system call.
    let group = unsafe { libc::getpgid(pid) };
    (group >= 0).then_some(group)
}

#[cfg(windows)]
pub fn group_of(pid: i32) -> Option<i32> {
    (pid > 0).then_some(pid)
}

/// One field of `ps` (Unix) or process description (Windows); empty if the process is gone.
#[cfg(unix)]
pub fn describe(pid: i32, field: &str) -> String {
    let output = Command::new("ps").args(["-o", &format!("{field}="), "-p", &pid.to_string()]).env("LC_ALL", "C").output();
    output.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default()
}

#[cfg(windows)]
pub fn describe(pid: i32, _field: &str) -> String {
    if signal_process(pid, 0) {
        "onipa".into()
    } else {
        String::new()
    }
}

/// Processes that listen on any of the ports, except this one.
pub fn listeners(ports: &HashSet<u16>) -> HashSet<i32> {
    if ports.is_empty() {
        return HashSet::new();
    }
    let mut found = system::listeners(ports);
    found.remove(&(std::process::id() as i32));
    found
}

/// Which process has each of these files open.
pub fn holders(files: &[PathBuf]) -> HashMap<PathBuf, i32> {
    if files.is_empty() { HashMap::new() } else { system::holders(files) }
}

#[cfg(target_os = "macos")]
mod system {
    use super::*;

    fn lsof(arguments: &[String]) -> String {
        let output = Command::new("/usr/sbin/lsof").args(arguments).output();
        output.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default()
    }

    pub fn listeners(ports: &HashSet<u16>) -> HashSet<i32> {
        let mut arguments: Vec<String> = ["-nP", "-t", "-sTCP:LISTEN"].map(String::from).to_vec();
        arguments.extend(ports.iter().map(|p| format!("-iTCP:{p}")));
        lsof(&arguments).split_whitespace().filter_map(|p| p.parse().ok()).collect()
    }

    pub fn holders(files: &[PathBuf]) -> HashMap<PathBuf, i32> {
        let mut arguments: Vec<String> = ["-F", "pn", "--"].map(String::from).to_vec();
        arguments.extend(files.iter().map(|f| f.to_string_lossy().into_owned()));
        let (mut found, mut pid) = (HashMap::new(), 0);
        for line in lsof(&arguments).lines() {
            if let Some(number) = line.strip_prefix('p') {
                pid = number.parse().unwrap_or(0);
            } else if let Some(name) = line.strip_prefix('n') {
                found.insert(PathBuf::from(name), pid);
            }
        }
        found
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
mod system {
    use super::*;
    use std::fs;

    /// Every open file of every process we may look at, as (pid, link target).
    fn open_files() -> impl Iterator<Item = (i32, PathBuf)> {
        let processes = fs::read_dir("/proc").into_iter().flatten().flatten();
        processes.filter_map(|p| p.file_name().to_str()?.parse::<i32>().ok()).flat_map(|pid| {
            let files = fs::read_dir(format!("/proc/{pid}/fd")).into_iter().flatten().flatten();
            files.filter_map(move |f| Some((pid, fs::read_link(f.path()).ok()?)))
        })
    }

    pub fn listeners(ports: &HashSet<u16>) -> HashSet<i32> {
        let mut sockets = HashSet::new();
        for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
            for line in fs::read_to_string(table).unwrap_or_default().lines().skip(1) {
                let fields: Vec<&str> = line.split_whitespace().collect();
                let port = fields.get(1).and_then(|a| u16::from_str_radix(a.rsplit(':').next()?, 16).ok());
                if fields.get(3) == Some(&"0A") && port.is_some_and(|p| ports.contains(&p)) {
                    if let Some(inode) = fields.get(9) {
                        sockets.insert(PathBuf::from(format!("socket:[{inode}]")));
                    }
                }
            }
        }
        if sockets.is_empty() {
            return HashSet::new();
        }
        open_files().filter(|(_, target)| sockets.contains(target)).map(|(pid, _)| pid).collect()
    }

    pub fn holders(files: &[PathBuf]) -> HashMap<PathBuf, i32> {
        open_files().filter(|(_, target)| files.contains(target)).map(|(pid, target)| (target, pid)).collect()
    }
}

#[cfg(windows)]
mod system {
    use super::*;

    pub fn listeners(ports: &HashSet<u16>) -> HashSet<i32> {
        let output = Command::new("netstat").args(["-ano", "-p", "tcp"]).output();
        let Ok(output) = output else {
            return HashSet::new();
        };
        let mut found = HashSet::new();
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.len() >= 5 && fields[3].eq_ignore_ascii_case("LISTENING") {
                if let Some(port) = fields[1].rsplit(':').next().and_then(|p| p.parse::<u16>().ok()) {
                    if ports.contains(&port) {
                        if let Ok(pid) = fields[4].parse::<i32>() {
                            found.insert(pid);
                        }
                    }
                }
            }
        }
        found
    }

    pub fn holders(_files: &[PathBuf]) -> HashMap<PathBuf, i32> {
        HashMap::new()
    }
}
