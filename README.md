<p align="center">
  <img src="assets/logo.png" alt="Onipa logo" width="240">
</p>

<h1 align="center">Onipa</h1>

<p align="center">
  <b>One address for all your local models and coding agents.</b><br>
  Switch models, start agents and check your machine from any chat app, by sending a message.
</p>

<table align="center">
  <tr>
    <td align="center" width="420">
      <h3>📱 Looking for an Android client to chat with your local LLMs?</h3>
      <p>Try <a href="https://github.com/shah-newaz/onipa-android"><b>Onipa Android</b></a>, the companion app.<br>
      Point it at your Onipa address and send <code>!commands</code> from your phone.</p>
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

Onipa puts one address in front of all of it. Your apps are set up once, with the model name `onipa`. Everything else
happens in the chat:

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

For macOS and Linux, on ARM or Intel/AMD. Onipa does not include models or model servers; it starts the ones you have.

**1. Download** the program from the [latest release](https://github.com/shah-newaz/onipa-router/releases/latest):

| System | Archive |
|---|---|
| Mac with Apple silicon | `onipa-macos-arm64.tar.gz` |
| Mac with Intel | `onipa-macos-x86_64.tar.gz` |
| Linux, Intel/AMD | `onipa-linux-x86_64.tar.gz` |
| Linux, ARM | `onipa-linux-arm64.tar.gz` |

```sh
curl -fL https://github.com/shah-newaz/onipa-router/releases/latest/download/onipa-macos-arm64.tar.gz | tar xz
```

**2. Install** it:

```sh
./onipa --install            # to /usr/local/bin, asks for your password
./onipa --install --user     # or to ~/.local/bin, without a password
```

It tells you what to do if that folder is not on your `PATH`.

**3. Set up and start:**

```sh
onipa --add-local-model      # add a model by answering a few questions
onipa --start                # start it and show its addresses
onipa --key                  # the API key for your apps
onipa --install-service      # optional: start it whenever you log in
```

**4. Connect your apps.** Use the address from `onipa --start` (such as `http://<your computer>:9901/v1`), the API key,
and the model `onipa`. Then send `!commands`.

<details>
<summary>Build it from source instead</summary>

You need a current [Rust](https://rustup.rs) (1.89 or newer).

```sh
git clone https://github.com/shah-newaz/onipa-router
cd onipa-router
cargo build --release
./target/release/onipa --install
```
</details>

<details>
<summary>macOS says the program cannot be opened</summary>

The program is not signed by Apple, so a copy downloaded with a browser is blocked. Allow it with
`xattr -d com.apple.quarantine onipa`. Downloading with `curl` avoids this.
</details>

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

> [!IMPORTANT]
> **The models in a new config file are placeholders.** They are real setups for Splash, llama.cpp and
> stable-diffusion.cpp that show what is possible, but the model files they name are not on your computer, so
> `!model` cannot start them. Replace them with your own or delete them.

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

A command must be the whole message.

| Command | Effect |
|---|---|
| `!commands` | List the commands |
| `!models`, `!models -s <text>` | List or search the models |
| `!model`, `!model <name>` | Show the active model, or switch |
| `!status` | Running tasks, CPU, GPU, memory and temperatures |
| `!stop` | Stop the running task, keep the model or session |
| `!shutdown` | Stop the model servers, or all sessions of the active agent |
| `!provider`, `!provider <name>` | Show or switch between `local`, `hermes`, `claude` and `agy` |
| `!provider <name> --home <folder>` | Switch to an agent with [another home](#another-home) |

With an agent active:

| Command | Effect |
|---|---|
| `!start <folder> [flags]` | Start a session; `-c` continues the latest one in that folder |
| `!sessions`, `!bind <number>` | List sessions and join one, also one that is open in a terminal |
| `!approve`, `!deny` | Answer when the agent asks for permission |
| `!detach` | Leave the session; it keeps running |
| `!usage` | Show usage and limits |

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
| `onipa --start`, `--stop`, `--restart` | Run it in the background |
| `onipa --status` | Show whether it runs, its addresses, the active tunnel and model, and mistakes in the config |
| `onipa --foreground` | Show live output; Ctrl+C returns it to the background |
| `onipa --dangerously-expose-tunnel` | Expose the gateway with a free tunnel service (default: `localhost.run`) |
| `onipa --tunnel-provider <name>` | Choose `localhost.run`, `pinggy.io`, `cloudflare`, or `sslip.io` when exposing a tunnel |
| `onipa --stop-tunnel` | Close an active tunnel while leaving Onipa running |
| `onipa --add-local-model` | Add a model by answering a few questions |
| `onipa --config` | Open the config file |
| `onipa --commands` | List the chat commands |
| `onipa --key`, `--key --set "..."` | Show the API key, or use your own |
| `onipa --install-service`, `--uninstall-service` | Start it at login, or stop doing that (launchd or systemd) |
| `onipa --uninstall` | Remove the program and the service, keep your settings |

They also work without the dashes, such as `onipa start`.

## Expose a tunnel (optional)

Off by default. When you want to reach Onipa from outside your network without buying a domain, pass
`--dangerously-expose-tunnel` when starting Onipa or while it is already running:

```sh
onipa --dangerously-expose-tunnel                                   # default: localhost.run
onipa --start --dangerously-expose-tunnel                           # start Onipa and expose it
onipa --dangerously-expose-tunnel --tunnel-provider pinggy.io       # SSH tunnel via pinggy.io
onipa --dangerously-expose-tunnel --tunnel-provider cloudflare      # Cloudflare quick tunnel
onipa --dangerously-expose-tunnel --tunnel-provider sslip.io        # wildcard DNS (public IP / VPS)
```

This follows the no-domain approaches documented by [hemo](https://hemo.kartik-labhshetwar.workers.dev/docs/no-domain)
([source](https://github.com/KartikLabhshetwar/hemo)):

| Provider | How it works | Notes |
|---|---|---|
| `localhost.run` (default) | Runs `ssh -R 80:127.0.0.1:<port> nokey@localhost.run` | HTTPS `lhr.life` URL using `ssh` (same technique as hemo's `share.sh`). Works behind NAT with no extra install. Free tier is slower and the URL can change. |
| `pinggy.io` | Runs `ssh -p 443 -R0:127.0.0.1:<port> a.pinggy.io` | HTTPS `pinggy.link` URL over SSH port 443. Works behind NAT with no extra install. Free tier URLs are temporary. |
| `cloudflare` | Runs `cloudflared tunnel --url http://127.0.0.1:<port>` | HTTPS `trycloudflare.com` URL; requires `cloudflared` installed. URL changes on restart. |
| `sslip.io` | Maps `<name>.<ip-with-dashes>.sslip.io` to your IP | Wildcard DNS only (needs a public IP or forwarded ports, not a NAT relay). Uses `caddy` for automatic HTTPS if installed (ports 80 and 443); otherwise falls back to HTTP on your gateway port. |

- On activation and whenever you run `onipa --status`, Onipa prints the active tunnel status, provider and URL.
- `onipa --stop-tunnel` closes only the tunnel. `onipa --stop` stops both Onipa and any active tunnel.
- Tunnel output is written to `logs/tunnel.log` inside Onipa's state folder.

> [!WARNING]
> **Anyone with the tunnel URL can reach your gateway.** Keep `require_api_key: true` and keep your API key secret
> (`onipa --key`). Without Caddy, `sslip.io` uses plain HTTP and is not encrypted. Traffic through `localhost.run`,
> `pinggy.io`, or `cloudflare` passes through those third-party providers.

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
