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
mod tunnel;

use std::process::ExitCode;

const HELP: &str = "\
onipa: one address for your local models and coding agents

  onipa --start [--port <n>] start in the background (default port 9901; saves custom port)
  onipa --stop               stop it, and the model, agents and tunnel it started
  onipa --restart            stop and start
  onipa --status             show whether it runs, its addresses, tunnel and active model
  onipa --performance        show current session token input/output and tok/s
  onipa --provider [name]    show or set and persist the active provider
  onipa --model [name]       show or set and persist the active model
  onipa --provider <p> --model <m>
                             activate and persist both provider and model
  onipa --foreground         show its live output; Ctrl+C returns it to the background

  onipa --dangerously-expose-tunnel
                             expose the gateway through a tunnel (default: saved default or localhost.run)
  onipa --dangerously-expose-tunnel --tunnel-provider <name>
                             provider: localhost.run, pinggy.io, cloudflare, sslip.io, or custom
  onipa --dangerously-expose-tunnel --custom [--config <path>]
                             configure a custom SSH tunnel interactively or from a YAML/JSON file
  onipa --dangerously-expose-tunnel --custom-managed
                             configure a managed relay tunnel (e.g. rathole, frp, chisel) without SSH
  onipa --dangerously-expose-tunnel --save [--set-default]
                             save the tunnel config (and optionally set it as default)
  onipa --dangerously-expose-tunnel --list
                             list all saved tunnel configs
  onipa --dangerously-expose-tunnel --tunnel <name> [--set-default]
                             start a previously saved tunnel config
  onipa --stop-tunnel        close an active tunnel

  onipa --add-local-model    add a model by answering a few questions
  onipa --config             open the config file: models, ports, agents
  onipa --commands           show the !commands that apps can send
  onipa --key                show the API key that apps need
  onipa --key --set \"...\"    use your own key

  onipa --install            install this program to /usr/local/bin
  onipa --install --user     install it to ~/.local/bin, without a password
  onipa --update             replace the installed onipa with this downloaded binary
  onipa --update --user      update the copy in ~/.local/bin, without a password
  onipa --install-service    start it whenever you log in
  onipa --uninstall-service  no longer do that
  onipa --uninstall          remove the program and the service, keep your settings

  onipa --credits            show author credits, license terms and disclaimer
  onipa --version            show the version
";

const CREDITS: &str = "\
Built with love by A B M Shahnewaz Rifat.

Copyright (c) 2027 A B M Shahnewaz Rifat. All rights reserved.

License: Onipa Router Source-Available License (Verbatim Redistribution Only)
You may freely use and share unmodified copies of this software with this notice
and attribution intact. Modification, redistribution of modified copies, and
rebranding are not permitted without prior written permission. See LICENSE.

Disclaimer:
THE SOFTWARE IS PROVIDED \"AS IS\", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE, TITLE, AND NON-INFRINGEMENT. IN NO EVENT
SHALL THE AUTHOR OR COPYRIGHT HOLDER BE LIABLE FOR ANY CLAIM, DAMAGES, OR
OTHER LIABILITY ARISING FROM, OUT OF, OR IN CONNECTION WITH THE SOFTWARE OR
THE USE OR OTHER DEALINGS IN THE SOFTWARE.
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

fn parse_port_value(raw: &str) -> Result<u16, String> {
    let port: u16 = raw
        .trim()
        .parse()
        .map_err(|_| format!("Invalid port {raw:?}. Enter a number between 1 and 65535."))?;
    if port == 0 {
        return Err("Port must be between 1 and 65535.".into());
    }
    Ok(port)
}

fn parse_start_port(rest: &[&str]) -> Result<Option<u16>, String> {
    match rest {
        [] => Ok(None),
        ["--port", raw] | ["port", raw] => parse_port_value(raw).map(Some),
        [flag] if flag.starts_with("--port=") => {
            parse_port_value(flag.trim_start_matches("--port=")).map(Some)
        }
        [flag] if flag.starts_with("port=") => {
            parse_port_value(flag.trim_start_matches("port=")).map(Some)
        }
        [raw] if raw.chars().all(|c| c.is_ascii_digit()) => parse_port_value(raw).map(Some),
        _ => Err(format!("Unknown arguments: {}", rest.join(" "))),
    }
}

struct ParsedTunnelFlags {
    expose: bool,
    list: bool,
    options: tunnel::StartOptions,
    rest: Vec<String>,
}

fn parse_tunnel_flags(arguments: &[String]) -> Result<ParsedTunnelFlags, String> {
    let mut expose = false;
    let mut list = false;
    let mut options = tunnel::StartOptions::default();
    let has_expose = arguments
        .iter()
        .any(|a| a.strip_prefix("--").unwrap_or(a) == "dangerously-expose-tunnel");
    let mut rest = Vec::with_capacity(arguments.len());
    let mut index = 0;
    while index < arguments.len() {
        let arg = arguments[index].as_str();
        let stripped = arg.strip_prefix("--").unwrap_or(arg);
        match stripped {
            "dangerously-expose-tunnel" => {
                expose = true;
                index += 1;
            }
            "custom" if has_expose => {
                options.custom = true;
                options.provider = Some(tunnel::Provider::Custom);
                index += 1;
            }
            "custom-managed" if has_expose => {
                options.custom_managed = true;
                options.provider = Some(tunnel::Provider::Custom);
                index += 1;
            }
            "save" if has_expose => {
                options.save = true;
                index += 1;
            }
            "list" if has_expose => {
                list = true;
                index += 1;
            }
            "set-default" if has_expose => {
                options.set_default = true;
                index += 1;
            }
            "tunnel-provider" => {
                let value = arguments.get(index + 1).ok_or(
                    "Missing value for --tunnel-provider. Choose one of: localhost.run, pinggy.io, cloudflare, sslip.io, custom",
                )?;
                options.provider = Some(tunnel::Provider::parse(value)?);
                index += 2;
            }
            "tunnel" if has_expose => {
                let value = arguments.get(index + 1).ok_or("Missing tunnel name for --tunnel <name>.")?;
                options.saved_name = Some(value.clone());
                index += 2;
            }
            "config" if has_expose => {
                let value = arguments.get(index + 1).ok_or("Missing file path for --config <path>.")?;
                options.config_path = Some(value.clone());
                index += 2;
            }
            _ => {
                if let Some(value) = stripped.strip_prefix("tunnel-provider=") {
                    options.provider = Some(tunnel::Provider::parse(value)?);
                    index += 1;
                } else if has_expose && let Some(value) = stripped.strip_prefix("tunnel=") {
                    options.saved_name = Some(value.to_string());
                    index += 1;
                } else if has_expose && let Some(value) = stripped.strip_prefix("config=") {
                    options.config_path = Some(value.to_string());
                    index += 1;
                } else {
                    rest.push(arguments[index].clone());
                    index += 1;
                }
            }
        }
    }
    Ok(ParsedTunnelFlags { expose, list, options, rest })
}

fn parse_provider_model_flags(arguments: &[String]) -> Option<Result<(Option<String>, Option<String>, bool, bool), String>> {
    let mut has_provider = false;
    let mut has_model = false;
    let mut provider: Option<String> = None;
    let mut model: Option<String> = None;
    let mut i = 0;
    while i < arguments.len() {
        let arg = arguments[i].as_str();
        let stripped = arg.strip_prefix("--").unwrap_or(arg);
        if stripped == "provider" {
            has_provider = true;
            if let Some(next) = arguments.get(i + 1)
                && !next.starts_with("--")
            {
                provider = Some(next.clone());
                i += 2;
            } else {
                i += 1;
            }
        } else if let Some(val) = stripped.strip_prefix("provider=") {
            has_provider = true;
            if val.trim().is_empty() {
                return Some(Err("Missing value for --provider.".into()));
            }
            provider = Some(val.trim().to_string());
            i += 1;
        } else if stripped == "model" {
            has_model = true;
            if let Some(next) = arguments.get(i + 1)
                && !next.starts_with("--")
            {
                model = Some(next.clone());
                i += 2;
            } else {
                i += 1;
            }
        } else if let Some(val) = stripped.strip_prefix("model=") {
            has_model = true;
            if val.trim().is_empty() {
                return Some(Err("Missing value for --model.".into()));
            }
            model = Some(val.trim().to_string());
            i += 1;
        } else {
            return None;
        }
    }
    if !has_provider && !has_model {
        return None;
    }
    let show_provider = has_provider && provider.is_none();
    let show_model = has_model && model.is_none();
    Some(Ok((provider, model, show_provider, show_model)))
}

fn run(arguments: &[String]) -> Result<(), String> {
    if let Some(parsed) = parse_provider_model_flags(arguments) {
        let (provider, model, show_provider, show_model) = parsed?;
        return service::select_provider_and_model(
            provider.as_deref(),
            model.as_deref(),
            show_provider,
            show_model,
        );
    }
    let parsed = parse_tunnel_flags(arguments)?;
    let (expose_tunnel, list_tunnels, tunnel_opts, remaining) =
        (parsed.expose, parsed.list, parsed.options, parsed.rest);
    // "onipa start" works like "onipa --start". The value of --set stays as it is.
    let mut words: Vec<&str> = remaining.iter().map(String::as_str).collect();
    for word in words.iter_mut().take(2) {
        *word = word.strip_prefix("--").unwrap_or(word);
    }
    let command = if words.is_empty() && expose_tunnel {
        "expose-tunnel"
    } else {
        words.first().copied().unwrap_or("help")
    };
    #[cfg(unix)]
    if !["serve", "supervise"].contains(&command) {
        // SAFETY: lets "onipa --commands | head" end quietly.
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    }
    if tunnel_opts.provider.is_some() && !expose_tunnel {
        return Err("--tunnel-provider requires --dangerously-expose-tunnel.".into());
    }
    if list_tunnels {
        tunnel::print_list();
        return Ok(());
    }
    match (command, &words[words.len().min(1)..]) {
        ("expose-tunnel", []) => {
            install::create_config()?;
            if !service::is_running() {
                service::start()?;
            }
            tunnel::start_with_options(&tunnel_opts).map(drop)?;
        }
        ("stop-tunnel", []) => {
            if tunnel::stop()? {
                println!("Tunnel stopped.");
            } else {
                println!("No tunnel is active.");
            }
        }
        ("help" | "-h", _) => {
            print!("{HELP}");
            println!("\n{}", tunnel::CUSTOM_CONFIG_HELP);
        }
        ("credits", []) => print!("{CREDITS}"),
        ("version" | "-V", []) => println!("onipa {}", env!("CARGO_PKG_VERSION")),
        ("commands", []) => show_commands(),
        ("key", rest) => return key(rest),
        ("add-local-model", []) => return add_model::run(),
        ("config", []) => return install::edit_config(),
        ("install", []) => return install::install(false),
        ("install", ["user"]) => return install::install(true),
        ("update", []) => return install::update(false),
        ("update", ["user"]) => return install::update(true),
        ("uninstall", []) => return install::uninstall(),
        ("status", []) => return service::status(),
        ("performance", []) => return service::performance(),
        ("stop", []) => return service::stop(),
        ("start" | "restart" | "foreground" | "install-service", rest) => {
            let custom_port = if rest.is_empty() {
                None
            } else if matches!(command, "start" | "restart" | "foreground") {
                parse_start_port(rest)?
            } else {
                return Err(format!("Unknown: onipa {}\n\n{HELP}", arguments.join(" ")));
            };
            install::create_config()?;
            if let Some(port) = custom_port {
                config::set_port(port)?;
                println!("Saved port {port} to {}", paths::config().display());
            }
            match command {
                "start" => {
                    service::start()?;
                    if expose_tunnel {
                        tunnel::start_with_options(&tunnel_opts).map(drop)?;
                    }
                }
                "foreground" => {
                    if expose_tunnel {
                        if !service::is_running() {
                            service::start()?;
                        }
                        tunnel::start_with_options(&tunnel_opts).map(drop)?;
                    }
                    service::foreground()?;
                }
                "install-service" => {
                    service::install_service()?;
                    if expose_tunnel {
                        tunnel::start_with_options(&tunnel_opts).map(drop)?;
                    }
                }
                _ => {
                    config::Config::load().map(drop).and_then(|()| service::stop()).and_then(|()| service::start())?;
                    if expose_tunnel {
                        tunnel::start_with_options(&tunnel_opts).map(drop)?;
                    }
                }
            }
            return Ok(());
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
