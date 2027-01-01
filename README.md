<p align="center">
  <img src="assets/logo.png" alt="Onipa logo" width="240">
</p>

<h1 align="center">Onipa</h1>

<p align="center">
  <b>One address for your local LLMs and coding agent CLIs.</b><br>
  Chat with and control your local models, Claude Code (<code>claude</code>), Hermes (<code>hermes</code>) and Antigravity (<code>agy</code>) clients across your devices — by sending a message from any chat app.
</p>

<table align="center">
  <tr>
    <td align="center" width="420">
      <h3>📱 Control your models, CLIs and devices from your phone</h3>
      <p>Try <a href="https://github.com/shah-newaz/onipa-android"><b>Onipa Android</b></a>, the companion app.<br>
      Point it at your Onipa address to chat with local LLMs or your <code>claude</code>, <code>hermes</code> and <code>agy</code> CLIs, and send <code>!commands</code> from anywhere.</p>
      <p><a href="https://github.com/shah-newaz/onipa-android"><b>Get Onipa Android →</b></a></p>
    </td>
    <td>
      <a href="https://github.com/shah-newaz/onipa-android"><img src="assets/android-light.png" alt="Onipa Android: a chat with a code block, light theme" width="190"></a>
    </td>
    <td>
      <a href="https://github.com/shah-newaz/onipa-android"><img src="assets/android-dark.png" alt="Onipa Android: the same chat, dark theme" width="190"></a>
    </td>
  </tr>
</table>

## The problem

Running models at home gets messy quickly:

- **Every model is its own server**, with its own command, port and name. Changing models means changing every app.
- **Most computers fit one large model at a time.** To switch, you go back to that computer, stop one server and
  start another.
- **Away from the keyboard you are stuck.** Your phone can chat with a model, but it cannot load a different one, stop
  a runaway task or tell you why nothing answers.
- **Coding agents live in a terminal.** You cannot easily follow or continue that work from the sofa.

Onipa is not only for talking to local LLMs — if you just want to control and chat with your `claude`, `hermes` or `agy` CLI clients from your phone, another laptop, or even another computer's agent (even with no local models configured), Onipa puts one standard API address in front of all of them. For example, Hermes running on one machine can connect to Onipa as a custom model and orchestrate the CLIs on another Onipa-enabled machine. Your apps are set up once, with the model name `onipa`. Everything else happens in the chat:

```text
You    !models
Onipa  Available models:
       - gemma (running)
       - qwen-image

You    !model qwen-image
Onipa  Model switched to qwen-image!

You    a lighthouse at dusk
Onipa  (the picture)

You    !provider claude
You    !start ~/apps/website
Onipa  Session started. Your next messages go to it.

You    Fix the failing test
Onipa  > Bash: npm test
       The agent needs you: allow Bash? Send !approve or !deny.
```

## How it works

```mermaid
flowchart LR
    A[Chat apps, IDEs and scripts<br>on your laptop or phone] -->|one address,<br>one API key| O((Onipa))
    O -->|"!provider local"| M[The running model server<br>llama-server, sd-server, Splash, ...]
    O -->|"!provider hermes, claude, agy"| G[Coding agents<br>Hermes, Claude Code, Antigravity]
    C[config.yml] -.-> O
```

1. Onipa runs in the background and listens on port 9901. It speaks the OpenAI API (chat completions, responses,
   completions, images) and the Anthropic messages API.
2. A message that is a `!command` is answered by Onipa itself. The command and its reply are later removed from the
   chat history, so no model ever sees them.
3. Everything else goes to the running model, and the answer is streamed back as it arrives. Tools, effort levels and
   images pass through. Only the model name is changed to the one that server knows, plus a few fixes for chat items
   that some servers refuse.
4. `!model <name>` stops the running server, starts the next one and answers when it is ready.
5. With an agent active, messages go to a session of that agent in a folder of your choice, and you see its work live.

If Onipa crashes, it restarts itself and takes over the model that is still running.

## Install

Onipa does not include models or model servers; it starts the ones you have.

### macOS

> **Best for:** Apple silicon or Intel Macs running local inference (`llama-server`, Splash, `sd-server`, etc.).

**1. Download** from the [latest release](https://github.com/shah-newaz/onipa-router/releases/latest):

| System | Archive |
|---|---|
| Mac with Apple silicon | `onipa-macos-arm64.tar.gz` |
| Mac with Intel | `onipa-macos-x86_64.tar.gz` |

```sh
curl -fL https://github.com/shah-newaz/onipa-router/releases/latest/download/onipa-macos-arm64.tar.gz | tar xz
```

**2. Install** it:

```sh
./onipa --install            # to /usr/local/bin, asks for your password
./onipa --install --user     # or to ~/.local/bin, without a password
```

> **Gatekeeper note:** If macOS blocks a browser-downloaded copy, allow it with `xattr -d com.apple.quarantine onipa`. Downloading with `curl` avoids this.

### Linux

> **Best for:** Linux desktops, GPU servers, or headless hosts (Intel/AMD and ARM64).

**1. Download** from the [latest release](https://github.com/shah-newaz/onipa-router/releases/latest):

| System | Archive |
|---|---|
| Linux, Intel/AMD | `onipa-linux-x86_64.tar.gz` |
| Linux, ARM64 | `onipa-linux-arm64.tar.gz` |

```sh
curl -fL https://github.com/shah-newaz/onipa-router/releases/latest/download/onipa-linux-x86_64.tar.gz | tar xz
```

**2. Install** it:

```sh
./onipa --install            # to /usr/local/bin, asks for your password
./onipa --install --user     # or to ~/.local/bin, without a password
```

### Windows

> **Best for:** Windows 10/11 (x86_64). Each GitHub release includes both a native **NSIS installer** (`onipa-setup-<version>.exe`) and a portable zip (`onipa-windows-x86_64.zip`).

**Option 1 — NSIS installer (recommended):**
Download `onipa-setup-<version>.exe` from the [latest release](https://github.com/shah-newaz/onipa-router/releases/latest) and run it. It installs `onipa.exe` into `%LOCALAPPDATA%\Onipa\bin` and adds it to your user `PATH`.

**Option 2 — Portable zip + PowerShell script:**

```powershell
# Extract onipa-windows-x86_64.zip, then run:
powershell -ExecutionPolicy Bypass -File scripts\install.ps1 -ExePath path\to\onipa.exe
```

**Option 3 — Build the NSIS installer locally** (with `makensis` installed):

```sh
makensis /DEXE_PATH=..\target\release\onipa.exe /DVERSION=1.0.0 scripts/onipa.nsi
```

### Build from source

You need a current [Rust](https://rustup.rs) (1.89 or newer).

```sh
git clone https://github.com/shah-newaz/onipa-router
cd onipa-router
cargo build --release
./target/release/onipa --install
```

### First-time setup (all OSes)

```sh
onipa --add-local-model      # add a model by answering a few questions
onipa --start                # start it and show its addresses
onipa --key                  # show the API key for your apps
onipa --install-service      # optional: start it whenever you log in (macOS launchd / Linux systemd)
```

Then connect your apps using the address from `onipa --start` (such as `http://<your computer>:9901/v1`), the API
key, and the model name `onipa`. Send `!commands` to verify.

## Add a model

```sh
onipa --add-local-model
```

It asks for the command that starts the model's server, and suggests the name, port and other settings from it. It shows
the result before it saves, and leaves the rest of your config file as it is:

```text
Should onipa start the model's server on this computer? (n: it already runs somewhere) [Y/n]:
Command: llama-server -m ~/models/gemma.gguf --alias gemma --port 9982 --jinja
Name [gemma]:
Port the server listens on [9982]:
Path that answers 200 once it is ready [/health]:
Can the model see images? [y/N]:
Does it need another program running first? [y/N]:
```

> [!NOTE]
> **New installs start with an empty config** (`models: []`, `agents: {}`). Use `onipa --add-local-model` or edit
> `~/.config/onipa/config.yml` to add your models and agents.

You can also edit the file yourself. `onipa --config` opens `~/.config/onipa/config.yml`
([the default file](src/template.yml)). Each model needs a name, a port and the command that starts it:

```yaml
models:
  - name: gemma
    port: 9982
    engine: llama.cpp
    command: llama-server -m ~/models/gemma.gguf --alias gemma --port 9982 --jinja

  - name: on-another-computer   # no command: Onipa only forwards to it
    host: 192.168.0.50
    port: 8080
```

- The name must be the model ID that the server reports in `/v1/models`.
- New models work with the next `!command`. Other changes need `onipa --restart`.
- Commands run without a shell: `~` and `$NAME` work, aliases and shell functions do not.
- Whatever listens on the port of a model that has a `command` is treated as that server. A switch or `!shutdown` stops
  it, also if you started it by hand.
- The comments in the file explain the other settings, such as environment variables and helper programs.

## Chat commands

Because Onipa speaks the standard OpenAI and Anthropic APIs, `!command` messages work from **any** client connected to Onipa as a custom model — not just the Android app. That includes desktop chat apps, IDEs, scripts, and **other agents acting as orchestrators** (for example, Hermes on one computer sending `!provider`, `!start`, and follow-up prompts to drive `claude`, `hermes`, or `agy` CLIs on another Onipa-enabled machine).

Send any `!command` as the whole message to check on or control that machine, the router itself, its local models, and its `claude`, `hermes` or `agy` CLI agents.

### Router, devices and local models (available everywhere)

| Command | Effect |
|---|---|
| `!commands` | Show the list of available commands for the active provider |
| `!status` | Show what is running: the active task, and for `local` also CPU, GPU, memory and temperatures |
| `!stop` | Stop the running task and keep the model or agent session alive |
| `!shutdown` | Stop all inference servers, or all sessions of the active agent |
| `!tunnel <name>` | Activate a saved tunnel config by name (`!tunnel` lists saved configs) |
| `!stop-tunnel` | Stop/deactivate the active tunnel (and stop auto-reconnect) |
| `!provider` (`!providers`) | Show the providers and which one is active |
| `!provider <name>` | Switch between `local`, `hermes`, `claude` and `agy` |
| `!provider <name> --home <folder>` | Switch to an agent with [another home](#another-home), such as `~/.claude-work` |
| `!models` | List the available local models |
| `!models -s <text>` | List only models with `<text>` in the name |
| `!model` | Show the active model and its status |
| `!model <name>` | Switch to another local model |

### CLI agents and sessions (`!provider hermes`, `claude` or `agy`)

| Command | Effect |
|---|---|
| `!start <folder> [flags]` | Start a session in a folder. The agent's own flags work (e.g. `--yolo`, `--dangerously-skip-permissions`, `--model`, or `-c` to continue the latest one). Add `--home <folder>` to use another home of that agent |
| `!sessions` | List active and recent sessions |
| `!bind` | Join the running session |
| `!bind <number, id or title>` | Join a specific session, including one open in a terminal |
| `!detach` | Leave the session; it keeps running |
| `!approve` | Allow what the agent is asking permission to do |
| `!deny` | Refuse the agent's permission request |
| `!confirm` | Go ahead with what Onipa asked you to confirm (such as taking over a terminal session) |
| `!usage` | Show the agent's usage and limits |

## Agents

`!provider hermes`, `!provider claude` or `!provider agy` (Antigravity) sends all further messages, from every device,
to that agent. `!provider local` goes back to the local models. Onipa uses the agents you already have installed and
signed in to.

| | Hermes | Claude Code | Antigravity |
|---|---|---|---|
| How it runs | Hermes's own local gateway | One `claude` process per session | One `agy acp` process per session |
| Session open in a terminal | Joined live; both show it | Taken over after `!confirm` | Taken over after `!confirm` |
| Message while it works | Yes | Yes | No, wait or `!stop` |
| Images | No | Yes | Yes |
| Flags for `!start` | `--yolo --model --provider --reasoning -c` | Claude's own flags | `--dangerously-skip-permissions --model --mode --effort --agent --add-dir -c` |

### Another home

Each agent keeps its settings, sign-in and conversations in its own folder: `~/.hermes`, `~/.claude` or `~/.gemini`. If
yours is somewhere else, for example for a second account, add `--home`:

```text
!provider claude --home ~/.claude-work
!start ~/apps/website --home ~/.claude-work
```

- The home stays active, also after a restart, until the next `!provider`. Without `--home` that goes back to the usual
  one.
- Every home has its own sessions. Switching leaves them running, and switching back returns to the bound one.
- The folder must exist. An empty one is a new home, where the agent may need you to sign in on the computer first.
- To make it the usual home, set it in `onipa --config`, then run `onipa --restart`:

```yaml
agents:
  claude:
    home: ~/.claude-work
```

### Good to know

- `!detach` leaves a session running. `onipa --stop` ends the Claude and Antigravity sessions that onipa runs, and any
  task in progress; the conversations stay saved and can be resumed anywhere.
- Hermes keeps running on its own after onipa stops if a task is still in progress.

## Terminal commands

| Command | Effect |
|---|---|
| `onipa --start`, `--stop`, `--restart` | Run it in the background (default port: **`9901`**) |
| `onipa --start --port <port>` (or `onipa --start <port>`) | Start on a custom port and **save it** in `config.yml` for future runs/restarts |
| `onipa --status` | Show whether it runs, its addresses, the active tunnel and model, and mistakes in the config |
| `onipa --foreground` | Show live output; Ctrl+C returns it to the background |
| `onipa --dangerously-expose-tunnel` | Expose the gateway (uses saved default if set, otherwise `localhost.run`) |
| `onipa --dangerously-expose-tunnel --tunnel-provider <name>` | Choose `localhost.run`, `pinggy.io`, `cloudflare`, `sslip.io`, or `custom` |
| `onipa --dangerously-expose-tunnel --custom [--config <path>]` | Configure a custom SSH tunnel interactively or from a YAML/JSON file |
| `onipa --dangerously-expose-tunnel --custom-managed` | Configure a managed relay tunnel (e.g. `rathole`, `frp`, `chisel`) without SSH |
| `onipa --dangerously-expose-tunnel --save [--set-default]` | Save the tunnel config as a named profile (optionally set as default) |
| `onipa --dangerously-expose-tunnel --list` | List all saved tunnel configs |
| `onipa --dangerously-expose-tunnel --tunnel <name> [--set-default]` | Reuse a previously saved tunnel config |
| `onipa --stop-tunnel` | Close an active tunnel while leaving Onipa running |
| `onipa --add-local-model` | Add a model by answering a few questions |
| `onipa --config` | Open the config file |
| `onipa --commands` | List the chat commands |
| `onipa --key`, `--key --set "..."` | Show the API key, or use your own |
| `onipa --install-service`, `--uninstall-service` | Start it at login, or stop doing that (launchd or systemd) |
| `onipa --uninstall` | Remove the program and the service, keep your settings |

They also work without the dashes, such as `onipa start`.

## Expose a tunnel (optional)

Off by default. When you want to reach Onipa from outside your network, pass `--dangerously-expose-tunnel` when
starting Onipa or while it is already running:

```sh
onipa --dangerously-expose-tunnel                                   # saved default, or localhost.run
onipa --start --dangerously-expose-tunnel                           # start Onipa and expose it
onipa --dangerously-expose-tunnel --tunnel-provider pinggy.io       # SSH tunnel via pinggy.io
onipa --dangerously-expose-tunnel --tunnel-provider cloudflare      # Cloudflare quick tunnel
onipa --dangerously-expose-tunnel --tunnel-provider sslip.io        # wildcard DNS (public IP / VPS)
onipa --dangerously-expose-tunnel --custom                          # interactive custom tunnel setup
onipa --dangerously-expose-tunnel --custom --config ~/my-tunnel.yml # load custom tunnel from YAML/JSON
```

### Supported providers

| Provider | How it works | Notes |
|---|---|---|
| `localhost.run` (default) | Runs `ssh -R 80:127.0.0.1:<port> nokey@localhost.run` | HTTPS `lhr.life` URL using `ssh`. Works behind NAT with no extra install. Supports optional permanent domain if you enter one. |
| `pinggy.io` | Runs `ssh -p 443 -R0:127.0.0.1:<port> a.pinggy.io` | HTTPS `pinggy.link` URL over SSH port 443. Works behind NAT with no extra install. Free tier URLs are temporary. |
| `cloudflare` | Runs `cloudflared tunnel --url http://127.0.0.1:<port>` | HTTPS `trycloudflare.com` URL; requires `cloudflared` installed. URL changes on restart. |
| `sslip.io` | Maps `<name>.<ip-with-dashes>.sslip.io` to your IP | Wildcard DNS (needs a public IP or forwarded ports). Uses `caddy` for automatic HTTPS if installed; otherwise HTTP. |
| `custom` | SSH reverse tunnel to your own server, or any custom `command:` | Ideal for permanent self-hosted endpoints (e.g. Nginx + Let's Encrypt on your own VPS). |

### IP allowlist (required on every new tunnel)

When configuring a new tunnel, Onipa prompts for the client IP(s) allowed to reach your gateway through the tunnel:

- **Single or comma-separated IPv4:** `192.168.0.6, 192.168.0.4`
- **Wildcards with `%`:** `192.168.0.%` or `192.168.%.%`
- **World (DANGER):** `0.0.0.0` (allows everyone; keep your API key strong!)

Requests are checked against `CF-Connecting-IP`, `X-Real-IP`, `X-Forwarded-For`, or the peer IP. Non-matching IPs get
`403 Forbidden`. Local loopback requests without forwarded headers are always allowed.

### Permanent endpoint

Every new tunnel setup asks for an optional permanent endpoint URL (leave blank if you do not have a permanent DNS):
- Leaving it blank preserves dynamic URLs for providers like `localhost.run` and `pinggy.io`.
- Providing a domain (e.g. `https://onipa-tunnel-1.intelle-hub.com`) saves it in the profile and requests it on start.

### Saved tunnel profiles (`--save`, `--list`, `--tunnel`, `--set-default`)

Saved profiles live in `~/.config/onipa/tunnels/<name>.yml`. Flags combine intuitively:

```sh
onipa --dangerously-expose-tunnel --custom --save --set-default
onipa --dangerously-expose-tunnel --save
onipa --dangerously-expose-tunnel --list
onipa --dangerously-expose-tunnel --tunnel my-saved-tunnel
onipa --dangerously-expose-tunnel --tunnel my-saved-tunnel --set-default
```

From a chat app on your local network, activate any **saved** profile with:

```text
!tunnel my-saved-tunnel
```

(`!tunnel` only works with saved configs and cannot execute arbitrary commands or external files.)

### Custom tunnel config format (YAML or JSON)

```yaml
name: my-tunnel
provider: custom
allowed_ips:
  - "192.168.0.%"
permanent_endpoint: https://onipa-tunnel-1.intelle-hub.com
host: 172.236.153.161
user: root
ssh_port: 22
remote_port: 9901
remote_bind: 127.0.0.1
identity_file: ~/.ssh/id_ed25519
# Optional custom command override instead of SSH:
# command: "ssh -N -R 9901:127.0.0.1:{local_port} root@example.com"
```

Run `onipa --help` to print this schema in the terminal.

<details>
<summary>Example self-hosted Nginx reverse proxy for a custom SSH tunnel</summary>

```nginx
server {
    listen 80;
    server_name onipa-tunnel-1.example.com;

    client_max_body_size 100M;

    location / {
        proxy_pass http://127.0.0.1:9901;
        proxy_http_version 1.1;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection "upgrade";
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_buffering off;
        proxy_request_buffering off;
        proxy_read_timeout 3600s;
        proxy_send_timeout 3600s;
    }
}
```
Then run `certbot --nginx -d onipa-tunnel-1.example.com` for HTTPS.
</details>

- On activation and whenever you run `onipa --status`, Onipa prints the active tunnel status, provider, profile, URL, and allowed IPs.
- `onipa --stop-tunnel` closes only the tunnel. `onipa --stop` stops both Onipa and any active tunnel.
- Tunnel output is written to `logs/tunnel.log` inside Onipa's state folder.

> [!WARNING]
> **Keep `require_api_key: true` and restrict `allowed_ips` whenever possible.** If you use `0.0.0.0`, anyone with the
> tunnel URL can reach your gateway. Without Caddy, `sslip.io` uses plain HTTP and is not encrypted. Traffic through
> `localhost.run`, `pinggy.io`, or `cloudflare` passes through those third-party providers.

## Security and privacy

- **Keep the API key secret.** Through the agents, anyone who has it can run commands on your computer. Every request
  needs it, except `/health` and links to generated images. With `require_api_key: false` nobody needs it.
- **The connection is not encrypted.** Use Onipa in a network you trust or through a VPN. Do not open its port to the
  internet.
- **Model servers have their own ports,** which this key does not protect. Let them listen on `127.0.0.1`.
- **Onipa does not log prompts.** Its logs hold the address, path and status of requests. If a server quotes your
  message in an error, those words are masked. The model servers' own output is saved too, and what they print is up to
  them.

Settings and the key are in `~/.config/onipa`, logs and state in `~/.local/state/onipa`. `XDG_CONFIG_HOME` and
`XDG_STATE_HOME` are respected, and `ONIPA_HOME=<folder>` keeps everything in one folder.

## Development

```sh
cargo build --release                       # target/release/onipa
cargo test
python3 tests/regression.py <onipa>         # routing, commands, streaming, switching, with fake models
python3 tests/passthrough.py <onipa>        # effort, tool and thinking fields arrive unchanged
python3 tests/homes.py <onipa>              # --home, with fake agents
python3 tests/add_model.py <onipa>          # the questions of --add-local-model, and loading the result
tests/service.sh <onipa> [login]            # crash recovery; "login" tests launchd or systemd
```

A static Linux program can also be built on a Mac: `cargo build --release --target x86_64-unknown-linux-musl`.

To release, publish a GitHub release with a tag such as `v1.0.0`. The
[workflow](.github/workflows/release.yml) then builds all four programs and attaches them.

| Source | |
|---|---|
| `main.rs`, `install.rs`, `service.rs`, `tunnel.rs`, `add_model.rs` | Terminal commands, installation, background service, optional tunnels, `--add-local-model` |
| `gateway.rs`, `replies.rs`, `adapt.rs` | HTTP and forwarding, `!commands`, request fixes |
| `backends.rs`, `process.rs`, `client.rs` | Model servers |
| `agents/` | Agents. To add one, implement `Provider` and list it in `agents/mod.rs` and `config.rs` |
| `config.rs`, `template.yml`, `paths.rs`, `access.rs` | Settings and the key |
| `metrics.rs`, `errorlog.rs` | Hardware readings, error log |

## License & Credits

Built with love by **A B M Shahnewaz Rifat**.

Copyright (c) 2027 A B M Shahnewaz Rifat. All rights reserved.

This project is distributed under the **Onipa Router Source-Available License** ([LICENSE](LICENSE)):
- You may freely use and redistribute **unmodified, verbatim copies** with attribution and license notices intact.
- You may **not** modify, redistribute modified versions, rebrand, or remove author credits without prior written permission.
- The software is provided **"AS IS"**, without warranty of any kind.

Run `onipa --credits` to view credits, license terms, and the full disclaimer in the terminal.
