//! Onipa: one address for your local models and coding agents. See README.md.

mod access;
mod add_model;
mod adapt;
mod agents;
mod backends;
mod client;
mod config;
mod errorlog;
mod gateway;
mod install;
mod metrics;
mod paths;
mod process;
mod replies;
mod service;

use std::process::ExitCode;

const HELP: &str = "\
onipa: one address for your local models and coding agents

  onipa --start              start in the background; it restarts itself after a crash
  onipa --stop               stop it, and the model and agents it started
  onipa --restart            stop and start
  onipa --status             show whether it runs, its addresses and the active model
  onipa --foreground         show its live output; Ctrl+C returns it to the background

  onipa --add-local-model    add a model by answering a few questions
  onipa --config             open the config file: models, ports, agents
  onipa --commands           show the !commands that apps can send
  onipa --key                show the API key that apps need
  onipa --key --set \"...\"    use your own key

  onipa --install            install this program to /usr/local/bin
  onipa --install --user     install it to ~/.local/bin, without a password
  onipa --install-service    start it whenever you log in
  onipa --uninstall-service  no longer do that
  onipa --uninstall          remove the program and the service, keep your settings

  onipa --version            show the version
";

fn show_commands() {
    println!("Send one of these as a chat message to the model \"onipa\". It must be the whole message.\n");
    for (title, place) in [("Always:", replies::Place::Everywhere), ("With an agent (after !provider hermes, claude or agy):", replies::Place::Agents)] {
        println!("{title}");
        for (usage, action, _) in replies::COMMANDS.iter().filter(|(_, _, p)| *p == place) {
            println!("  {usage:<28} {action}");
        }
        println!();
    }
}

fn key(arguments: &[&str]) -> Result<(), String> {
    match arguments {
        [] => println!("{}", access::api_key().map_err(|e| e.to_string())?),
        ["set", key] => {
            access::set_api_key(key).map_err(|e| e.to_string())?;
            println!("The key is changed and works right away. Enter it in your apps; the old one stopped working.");
            if key.len() < 16 {
                println!("Warning: this key is short. Anyone on your network who guesses it can run commands on this \
                          computer through the agents. 16 or more characters are safer.");
            }
        }
        _ => return Err("Usage: onipa --key                    show the key\n       \
                         onipa --key --set \"some-key\"   use your own key".into()),
    }
    Ok(())
}

fn in_runtime(work: impl Future<Output = Result<(), String>>) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().map_err(|e| e.to_string())?;
    let result = runtime.block_on(work);
    runtime.shutdown_background();
    result
}

fn run(arguments: &[String]) -> Result<(), String> {
    // "onipa start" works like "onipa --start". The value of --set stays as it is.
    let mut words: Vec<&str> = arguments.iter().map(String::as_str).collect();
    for word in words.iter_mut().take(2) {
        *word = word.strip_prefix("--").unwrap_or(word);
    }
    let command = words.first().copied().unwrap_or("help");
    if !["serve", "supervise"].contains(&command) {
        // SAFETY: lets "onipa --commands | head" end quietly.
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    }
    match (command, &words[words.len().min(1)..]) {
        ("help" | "-h", _) => print!("{HELP}"),
        ("version" | "-V", []) => println!("onipa {}", env!("CARGO_PKG_VERSION")),
        ("commands", []) => show_commands(),
        ("key", rest) => return key(rest),
        ("add-local-model", []) => return add_model::run(),
        ("config", []) => return install::edit_config(),
        ("install", []) => return install::install(false),
        ("install", ["user"]) => return install::install(true),
        ("uninstall", []) => return install::uninstall(),
        ("status", []) => return service::status(),
        ("stop", []) => return service::stop(),
        ("start" | "restart" | "foreground" | "install-service", []) => {
            install::create_config()?;
            return match command {
                "start" => service::start(),
                "foreground" => service::foreground(),
                "install-service" => service::install_service(),
                _ => config::Config::load().map(drop).and_then(|()| service::stop()).and_then(|()| service::start()),
            };
        }
        ("uninstall-service", []) => return service::uninstall_service(),
        ("supervise", []) => return in_runtime(service::supervise()),
        ("serve", []) => {
            service::keep_lock_private();
            std::fs::create_dir_all(paths::logs()).map_err(|e| e.to_string())?;
            return in_runtime(gateway::serve(config::Config::load()?));
        }
        _ => return Err(format!("Unknown: onipa {}\n\n{HELP}", arguments.join(" "))),
    }
    Ok(())
}

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    match run(&arguments) {
        Ok(()) => ExitCode::SUCCESS,
        Err(problem) => {
            eprintln!("{problem}");
            ExitCode::FAILURE
        }
    }
}
