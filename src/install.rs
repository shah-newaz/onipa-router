//! Copies the program to where the shell finds it, and creates the first config file.

use crate::{config, paths, service};
use std::fs;
use std::io::IsTerminal;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const SYSTEM: &str = "/usr/local/bin";

fn user_folder() -> PathBuf {
    paths::home().join(".local/bin")
}

/// Write next to the target and rename: replacing a running program in place would break it.
fn copy(source: &Path, folder: &Path) -> std::io::Result<()> {
    fs::create_dir_all(folder)?;
    let temporary = folder.join(".onipa.new");
    let written = fs::read(source).and_then(|program| fs::write(&temporary, program))
        .and_then(|()| fs::set_permissions(&temporary, fs::Permissions::from_mode(0o755)))
        .and_then(|()| fs::rename(&temporary, folder.join("onipa")));
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

fn copy_as_root(source: &Path) -> bool {
    println!("{SYSTEM} belongs to the system, so sudo asks for your password. For an installation without it, \
              press Ctrl+C and run: onipa --install --user");
    let script = r#"mkdir -p "$2" && cat "$1" > "$2/.onipa.new" && chmod 755 "$2/.onipa.new" && mv -f "$2/.onipa.new" "$2/onipa""#;
    Command::new("sudo").args(["sh", "-c", script, "onipa"]).arg(source).arg(SYSTEM).status().is_ok_and(|s| s.success())
}

fn is_on_path(folder: &Path) -> bool {
    std::env::var_os("PATH").is_some_and(|path| std::env::split_paths(&path).any(|p| p == folder))
}

fn path_help(folder: &Path) -> String {
    let folder = folder.to_string_lossy();
    let shell = std::env::var("SHELL").unwrap_or_default();
    let command = match shell.rsplit('/').next() {
        Some("fish") => format!("fish_add_path {folder}"),
        Some("zsh") => format!("echo 'export PATH=\"{folder}:$PATH\"' >> ~/.zshrc && source ~/.zshrc"),
        Some("bash") => format!("echo 'export PATH=\"{folder}:$PATH\"' >> ~/.bashrc && source ~/.bashrc"),
        _ => format!("export PATH=\"{folder}:$PATH\"   (add this line to your shell's startup file)"),
    };
    format!("\n{folder} is not on your PATH yet. Run this once:\n  {command}\n")
}

pub fn install(only_user: bool) -> Result<(), String> {
    let source = std::env::current_exe().and_then(|p| p.canonicalize()).map_err(|e| format!("onipa cannot find itself: {e}"))?;
    let system = Path::new(SYSTEM);
    let mut folder = system.to_path_buf();
    if only_user || copy(&source, system).is_err() && !(std::io::stdin().is_terminal() && copy_as_root(&source)) {
        folder = user_folder();
        copy(&source, &folder).map_err(|e| format!("{}: {e}", folder.display()))?;
    }
    println!("Installed {}", folder.join("onipa").display());
    let other = if folder == system { user_folder() } else { system.to_path_buf() }.join("onipa");
    if other.exists() {
        println!("There is another copy at {}. Remove it, or your shell may run that one.", other.display());
    }
    if !is_on_path(&folder) {
        println!("{}", path_help(&folder));
    }
    if std::env::var_os("SUDO_USER").is_none() { // under sudo it would belong to root
        create_config()?;
    }
    println!("Next:\n  onipa --add-local-model  add a model by answering a few questions\n  \
              onipa --config           change the settings; the models in a new file are placeholders\n  onipa --start            start it\n  \
              onipa --install-service  start it whenever you log in\n  onipa --key              show the API key for your apps");
    Ok(())
}

pub fn uninstall() -> Result<(), String> {
    if service::is_service_installed() {
        service::uninstall_service()?;
    } else if service::is_running() {
        service::stop()?;
    }
    let installed: Vec<PathBuf> = [PathBuf::from(SYSTEM), user_folder()].iter().map(|f| f.join("onipa")).filter(|p| p.exists()).collect();
    if installed.is_empty() {
        println!("onipa is not installed.");
    }
    for program in installed {
        let removed = fs::remove_file(&program).is_ok() || Command::new("sudo").args(["rm", "-f"]).arg(&program).status().is_ok_and(|s| s.success());
        println!("{} {}", if removed { "Removed" } else { "Could not remove" }, program.display());
    }
    println!("Kept your settings in {} and the logs in {}.", paths::config_folder().display(), paths::state().display());
    Ok(())
}

pub fn create_config() -> Result<(), String> {
    let path = paths::config();
    if path.exists() {
        return Ok(());
    }
    let problem = |e: std::io::Error| format!("{}: {e}", path.display());
    fs::create_dir_all(paths::config_folder()).map_err(problem)?;
    fs::write(&path, config::TEMPLATE).map_err(problem)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).map_err(problem)?;
    println!("Created {}", path.display());
    Ok(())
}

/// Open the config file in the user's editor and check it afterwards.
pub fn edit_config() -> Result<(), String> {
    create_config()?;
    let path = paths::config();
    println!("{}", path.display());
    let set = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
    let found = |name: &str| config::find_program(name, &std::env::var("PATH").unwrap_or_default()).is_some();
    if !std::io::stdin().is_terminal() {
        return config::Config::load().map(drop);
    }
    let editor = match set("VISUAL").or_else(|| set("EDITOR")) {
        Some(editor) => editor,
        None if cfg!(target_os = "macos") && set("SSH_CONNECTION").is_none() => "open -t".into(),
        None => ["nano", "vim", "vi"].into_iter().find(|e| found(e)).ok_or("No editor was found. Set $EDITOR.")?.into(),
    };
    let words = shell_words::split(&editor).map_err(|_| "The quotes in $EDITOR do not match.")?;
    let status = Command::new(&words[0]).args(&words[1..]).arg(&path).status().map_err(|e| format!("{editor}: {e}"))?;
    if !status.success() {
        return Err(format!("{editor} did not work. Set $EDITOR to another editor."));
    }
    if editor == "open -t" {
        println!("Opened in your text editor. After saving, onipa --status shows mistakes.");
        return Ok(());
    }
    config::Config::load()?;
    println!("The config is valid. New models work right away; other changes after onipa --restart.");
    Ok(())
}
