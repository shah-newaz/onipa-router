//! Copies the program to where the shell finds it, and creates the first config file.

use crate::{config, paths, service};
use std::fs;
use std::io::IsTerminal;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(unix)]
const SYSTEM: &str = "/usr/local/bin";
#[cfg(windows)]
const BIN_NAME: &str = "onipa.exe";
#[cfg(unix)]
const BIN_NAME: &str = "onipa";

fn user_folder() -> PathBuf {
    #[cfg(windows)]
    {
        return paths::config_folder().join("bin");
    }
    #[cfg(unix)]
    {
        paths::home().join(".local/bin")
    }
}

/// Write next to the target and rename: replacing a running program in place would break it.
fn copy(source: &Path, folder: &Path) -> std::io::Result<()> {
    fs::create_dir_all(folder)?;
    let temporary = folder.join(".onipa.new");
    let written = fs::read(source)
        .and_then(|program| fs::write(&temporary, program))
        .and_then(|()| {
            #[cfg(unix)]
            fs::set_permissions(&temporary, fs::Permissions::from_mode(0o755))?;
            Ok(())
        })
        .and_then(|()| fs::rename(&temporary, folder.join(BIN_NAME)));
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

#[cfg(unix)]
fn copy_as_root(source: &Path) -> bool {
    println!("{SYSTEM} belongs to the system, so sudo asks for your password. For an installation without it, \
              press Ctrl+C and run: onipa --install --user");
    let script = r#"mkdir -p "$2" && cat "$1" > "$2/.onipa.new" && chmod 755 "$2/.onipa.new" && mv -f "$2/.onipa.new" "$2/onipa""#;
    Command::new("sudo").args(["sh", "-c", script, "onipa"]).arg(source).arg(SYSTEM).status().is_ok_and(|s| s.success())
}

#[cfg(windows)]
fn copy_as_root(_source: &Path) -> bool {
    false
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
    #[cfg(windows)]
    let folder = {
        let _ = only_user;
        let f = user_folder();
        copy(&source, &f).map_err(|e| format!("{}: {e}", f.display()))?;
        f
    };
    #[cfg(unix)]
    let folder = {
        let system = Path::new(SYSTEM);
        let mut f = system.to_path_buf();
        if only_user || copy(&source, system).is_err() && !(std::io::stdin().is_terminal() && copy_as_root(&source)) {
            f = user_folder();
            copy(&source, &f).map_err(|e| format!("{}: {e}", f.display()))?;
        }
        let other = if f == system { user_folder() } else { system.to_path_buf() }.join(BIN_NAME);
        if other.exists() {
            println!("There is another copy at {}. Remove it, or your shell may run that one.", other.display());
        }
        f
    };
    println!("Installed {}", folder.join(BIN_NAME).display());
    if !is_on_path(&folder) {
        println!("{}", path_help(&folder));
    }
    if std::env::var_os("SUDO_USER").is_none() { // under sudo it would belong to root
        create_config()?;
    }
    println!("Next:\n  onipa --add-local-model  add a model by answering a few questions\n  \
              onipa --config           change the settings\n  onipa --start            start it\n  \
              onipa --install-service  start it whenever you log in\n  onipa --key              show the API key for your apps");
    Ok(())
}

fn read_version(program: &Path) -> Option<String> {
    let output = Command::new(program).arg("--version").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!text.is_empty()).then_some(text)
}

fn update_target_folder(only_user: bool) -> Option<PathBuf> {
    if only_user {
        let user = user_folder();
        return user.join(BIN_NAME).exists().then_some(user);
    }
    #[cfg(unix)]
    {
        let system = PathBuf::from(SYSTEM);
        if system.join(BIN_NAME).exists() {
            return Some(system);
        }
    }
    let user = user_folder();
    user.join(BIN_NAME).exists().then_some(user)
}

pub fn update(only_user: bool) -> Result<(), String> {
    let source = std::env::current_exe()
        .and_then(|p| p.canonicalize())
        .map_err(|e| format!("onipa cannot find itself: {e}"))?;
    let Some(folder) = update_target_folder(only_user) else {
        println!("onipa is not installed yet; installing it now.");
        return install(only_user);
    };
    let target = folder.join(BIN_NAME);
    if target.canonicalize().ok().as_ref() == Some(&source) {
        return Err(format!(
            "You ran the already-installed copy ({}). Download the new release binary and run: ./onipa --update",
            target.display()
        ));
    }

    let previous_version = read_version(&target);
    let new_version = format!("onipa {}", env!("CARGO_PKG_VERSION"));
    let inside_onipa = std::env::var_os("ONIPA_LOCK").is_some_and(|v| !v.is_empty());
    let was_running = service::is_running();
    if was_running && !inside_onipa {
        println!("Stopping the running onipa service before updating...");
        service::stop()?;
    }

    #[cfg(unix)]
    let updated = copy(&source, &folder).or_else(|e| {
        if folder == Path::new(SYSTEM) && std::io::stdin().is_terminal() && copy_as_root(&source) {
            Ok(())
        } else if folder == Path::new(SYSTEM) {
            Err(format!("Could not update {}: {e}. Re-run with sudo (e.g. sudo {} --update).", target.display(), source.display()))
        } else {
            Err(format!("{}: {e}", target.display()))
        }
    });
    #[cfg(windows)]
    let updated = copy(&source, &folder).map_err(|e| format!("{}: {e}", target.display()));

    if let Err(err) = updated {
        if was_running && !inside_onipa {
            let _ = Command::new(&target).arg("--start").status();
        }
        return Err(err);
    }

    #[cfg(unix)]
    {
        let other = if folder == Path::new(SYSTEM) { user_folder() } else { PathBuf::from(SYSTEM) }.join(BIN_NAME);
        if other.exists() {
            println!("There is another copy at {}. Remove it, or your shell may run that one.", other.display());
        }
    }

    match previous_version {
        Some(old) => println!("Updated {} ({old} -> {new_version})", target.display()),
        None => println!("Updated {} to {new_version}", target.display()),
    }

    if !is_on_path(&folder) {
        println!("{}", path_help(&folder));
    }

    if was_running && inside_onipa {
        println!("Running inside an onipa-managed session; left the active service running. Run `onipa --restart` from an external terminal to load the new binary.");
    } else if was_running {
        println!("Restarting the onipa service...");
        let status = Command::new(&target)
            .arg("--start")
            .status()
            .map_err(|e| format!("Updated, but could not restart {}: {e}", target.display()))?;
        if !status.success() {
            return Err("Updated, but failed to restart onipa. Run: onipa --start".into());
        }
    }

    Ok(())
}

pub fn uninstall() -> Result<(), String> {
    if service::is_service_installed() {
        service::uninstall_service()?;
    } else if service::is_running() {
        service::stop()?;
    }
    #[cfg(unix)]
    let candidates = vec![PathBuf::from(SYSTEM), user_folder()];
    #[cfg(windows)]
    let candidates = vec![user_folder()];
    let installed: Vec<PathBuf> = candidates.iter().map(|f| f.join(BIN_NAME)).filter(|p| p.exists()).collect();
    if installed.is_empty() {
        println!("onipa is not installed.");
    }
    for program in installed {
        #[cfg(unix)]
        let removed = fs::remove_file(&program).is_ok() || Command::new("sudo").args(["rm", "-f"]).arg(&program).status().is_ok_and(|s| s.success());
        #[cfg(windows)]
        let removed = fs::remove_file(&program).is_ok();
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
    #[cfg(unix)]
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
