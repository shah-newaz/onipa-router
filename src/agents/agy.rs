//! Antigravity CLI: one `agy acp` process per session (Agent Client Protocol).

use super::base::*;
use crate::backends::lock;
use crate::config::{Agent, Config};
use crate::replies::Image;
use crate::{paths, process};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

const FLAGS: [(&str, &str); 5] = [("--model", "model"), ("--mode", "mode"), ("--effort", "effort"), ("--agent", "agent"),
    ("--add-dir", "add-dir")];

fn text_of(value: &Value) -> &str {
    value.as_str().unwrap_or("")
}

/// JSON-RPC over the program's input and output.
struct Connection {
    program: OnceLock<Program>,
    calls: Calls,
    /// The session, once it is known. Its prompt is answered in order with the other messages.
    session: OnceLock<Arc<Shared>>,
}

/// What the reader of messages needs of a session.
struct Shared {
    core: OnceLock<Core>,
    /// The number of the running prompt and its turn.
    prompt: Mutex<Option<(u64, Arc<Turn>)>>,
    /// The saved conversation is replayed first.
    loading: AtomicBool,
    last: Mutex<Option<String>>,
    stopping: AtomicBool,
}

impl Connection {
    async fn open(launcher: &Launcher, folder: &Path, arguments: &[String], session: Option<Arc<Shared>>) -> Result<Arc<Self>> {
        let connection = Arc::new(Self { program: OnceLock::new(), calls: Calls::default(), session: OnceLock::new() });
        if let Some(session) = session {
            let _ = connection.session.set(session);
        }
        let arguments: Vec<String> = std::iter::once("acp".to_string()).chain(arguments.iter().cloned()).collect();
        let (reading, ending) = (connection.clone(), connection.clone());
        let program = Program::start(launcher, &arguments, folder, move |m| reading.handle(m), move || {
            ending.calls.close();
            if let Some(core) = ending.session.get().and_then(|s| s.core.get()) {
                core.end("Antigravity stopped before it finished.");
            }
        })?;
        let _ = connection.program.set(program);
        let hello = json!({"protocolVersion": 1, "clientCapabilities": {}, "clientInfo": {"name": "onipa", "version": "1"}});
        if let Err(problem) = connection.call("initialize", hello, 60).await {
            connection.stop().await;
            return Err(problem);
        }
        Ok(connection)
    }

    fn write(&self, mut message: Value) -> Result<()> {
        message["jsonrpc"] = "2.0".into();
        self.program.get().ok_or("Antigravity is not running.")?.write(&message)
    }

    async fn call(&self, method: &str, params: Value, seconds: u64) -> Result<Value> {
        let write = |key| self.write(json!({"id": key, "method": method, "params": params}));
        match self.calls.call(write, seconds).await? {
            Ok(answer) if answer.get("error").is_some() => {
                Err(format!("Antigravity refused: {}", shorten(text_of(&answer["error"]["message"]), 300)))
            }
            Ok(answer) => Ok(answer["result"].clone()),
            Err(NoAnswer::Late) => Err("Antigravity did not answer in time.".into()),
            Err(NoAnswer::Closed) => Err(self.program.get().map_or_else(String::new, Program::why_it_stopped)),
        }
    }

    async fn stop(&self) {
        if let Some(program) = self.program.get() {
            program.stop().await;
        }
    }

    fn handle(self: &Arc<Self>, message: Value) {
        let session = self.session.get();
        let Some(method) = message["method"].as_str() else {
            let key = message["id"].as_u64();
            let prompt = session.and_then(|s| lock(&s.prompt).take_if(|(number, _)| Some(*number) == key));
            match (session, prompt) {
                (Some(session), Some((_, turn))) => session.finish(&turn, &message),
                _ => self.calls.settle(key, message),
            }
            return;
        };
        match session {
            Some(session) if method == "session/request_permission" => self.question(session, &message),
            _ if message.get("id").is_some() => {
                let refusal = json!({"id": message["id"], "error": {"code": -32601, "message": "not supported"}});
                let _ = self.write(refusal);
            }
            Some(session) => session.update(&message["params"]["update"]),
            None => {}
        }
    }

    fn question(self: &Arc<Self>, session: &Shared, message: &Value) {
        let Some(core) = session.core.get() else { return };
        let call = &message["params"]["toolCall"];
        let name = call["name"].as_str().or(call["kind"].as_str()).unwrap_or("this");
        let text = format!("allow **{name}**?\n\n```\n{}\n```", beginning(text_of(&call["title"])));
        let answer = core.active_turn().ask(&message["id"].to_string(), QuestionKind::Approval, text);
        let (connection, id, options) = (self.clone(), message["id"].clone(), message["params"]["options"].clone());
        tokio::spawn(async move {
            let Ok(value) = answer.await else { return };
            let kinds = if value.is_some() { ["allow_once", "allow_always"] } else { ["reject_once", "reject_always"] };
            let option = kinds.iter().find_map(|k| options.as_array()?.iter().find(|o| o["kind"] == *k));
            let outcome = option.map_or(json!({"outcome": "cancelled"}), |o| json!({"outcome": "selected", "optionId": o["optionId"]}));
            let _ = connection.write(json!({"id": id, "result": {"outcome": outcome}}));
        });
    }
}

impl Shared {
    fn update(&self, update: &Value) {
        let (kind, text) = (text_of(&update["sessionUpdate"]), text_of(&update["content"]["text"]));
        if self.loading.load(Ordering::Relaxed) {
            let who = match kind {
                "user_message_chunk" => "You",
                "agent_message_chunk" => "Antigravity",
                _ => return,
            };
            if !text.is_empty() {
                *lock(&self.last) = Some(format!("{who}: {}", shorten(text, 300)));
            }
            return;
        }
        let Some(core) = self.core.get() else { return };
        match kind {
            "agent_message_chunk" => core.active_turn().add(text),
            "tool_call" => {
                let name = update["name"].as_str().or(update["kind"].as_str()).unwrap_or("tool");
                core.active_turn().use_tool(name, text_of(&update["title"]));
            }
            "session_info_update" => {
                if let Some(title) = update["title"].as_str().filter(|t| !t.is_empty()) {
                    core.details(|d| d.title = Some(title.into()));
                }
            }
            _ => {}
        }
    }

    /// The answer to a prompt ends its turn.
    fn finish(&self, turn: &Turn, message: &Value) {
        let stopping = self.stopping.swap(false, Ordering::Relaxed);
        let reason = text_of(&message["result"]["stopReason"]);
        turn.finish(if let Some(error) = message.get("error") {
            Some(format!("Antigravity reported a problem: {}", shorten(text_of(&error["message"]), 500)))
        } else if stopping {
            Some("Stopped.".into())
        } else if !["end_turn", ""].contains(&reason) {
            Some(format!("Ended early: {reason}"))
        } else {
            None
        });
    }
}

struct AgySession {
    connection: Arc<Connection>,
    shared: Arc<Shared>,
}

impl AgySession {
    async fn open(launcher: &Launcher, folder: &str, flags: &[String], known: Option<&Item>) -> Result<Arc<dyn Session>> {
        let flags = split_flags(flags);
        let values = take_values(&flags.others, &FLAGS)?;
        let mut arguments: Vec<String> =
            ["agent", "add-dir"].iter().filter_map(|k| Some(format!("--{k}={}", values.get(k)?))).collect();
        if flags.yolo {
            arguments.push("--dangerously-skip-permissions".into());
        }
        let shared = Arc::new(Shared {
            core: OnceLock::new(), prompt: Mutex::default(), loading: true.into(), last: Mutex::default(), stopping: false.into(),
        });
        let connection = Connection::open(launcher, Path::new(folder), &arguments, Some(shared.clone())).await?;
        let session = Self { connection, shared };
        match session.prepare(folder, known, &values).await {
            Ok(()) => Ok(Arc::new(session)),
            Err(problem) => {
                session.connection.stop().await;
                Err(problem)
            }
        }
    }

    async fn prepare(&self, folder: &str, known: Option<&Item>, values: &std::collections::HashMap<&str, String>) -> Result<()> {
        let mut params = json!({"cwd": folder, "mcpServers": []});
        let (id, opened) = if let Some(item) = known {
            params["sessionId"] = item.id.as_str().into();
            (item.id.clone(), self.connection.call("session/load", params, 120).await?)
        } else {
            let opened = self.connection.call("session/new", params, 120).await?;
            (opened["sessionId"].as_str().ok_or("Antigravity did not open a session.")?.to_string(), opened)
        };
        let models = &opened["models"];
        let details = Details {
            title: known.and_then(|k| k.title.clone()),
            model: models["currentModelId"].as_str().map(str::to_string),
            context: lock(&self.shared.last).take(),
            models: models["availableModels"].as_array().into_iter().flatten()
                .map(|m| (text_of(&m["modelId"]).into(), text_of(&m["name"]).into())).collect(),
            ..Details::default()
        };
        let _ = self.shared.core.set(Core::new(&id, folder, details));
        self.shared.loading.store(false, Ordering::Relaxed);
        if let Some(model) = values.get("model") {
            self.set_model(model).await?;
        }
        if let Some(mode) = values.get("mode") {
            self.connection.call("session/set_mode", json!({"sessionId": id, "modeId": mode}), 60).await?;
        }
        if let Some(effort) = values.get("effort") {
            let option = json!({"sessionId": id, "configId": "thought_level", "value": effort});
            self.connection.call("session/set_config_option", option, 60).await?;
        }
        Ok(())
    }
}

#[async_trait]
impl Session for AgySession {
    fn core(&self) -> &Core {
        self.shared.core.get().expect("set before the session is handed out")
    }

    fn can_steer(&self) -> bool {
        false // a second prompt ends the first
    }

    async fn send(&self, text: &str, images: &[Image]) -> Result<()> {
        let mut prompt = Vec::new();
        if !text.is_empty() {
            prompt.push(json!({"type": "text", "text": text}));
        }
        prompt.extend(images.iter().map(|i| json!({"type": "image", "mimeType": i.media_type, "data": i.data})));
        let key = self.connection.calls.number();
        *lock(&self.shared.prompt) = Some((key, self.core().active_turn()));
        let params = json!({"sessionId": self.core().id, "prompt": prompt});
        self.connection.write(json!({"id": key, "method": "session/prompt", "params": params}))
    }

    async fn interrupt(&self) -> Result<()> {
        self.shared.stopping.store(true, Ordering::Relaxed);
        if let Some(turn) = self.core().running_turn() {
            while turn.answer(None) {}
        }
        self.connection.write(json!({"method": "session/cancel", "params": {"sessionId": self.core().id}}))
    }

    async fn set_model(&self, name: &str) -> Result<()> {
        self.connection.call("session/set_model", json!({"sessionId": self.core().id, "modelId": name}), 60).await?;
        self.core().details(|d| d.model = Some(name.into()));
        Ok(())
    }

    async fn close(&self) {
        self.core().details(|d| d.ended = true);
        self.connection.stop().await;
    }
}

pub struct Antigravity {
    launcher: Launcher,
    presence: PathBuf,
}

impl Antigravity {
    pub fn new(settings: &Agent, config: &Config) -> Self {
        let launcher = Launcher::new("Antigravity", "agy", "~/.gemini", HomeSetting::Flag("--gemini_dir"), settings, config);
        let presence = launcher.home.join("antigravity-cli/presence");
        Self { launcher, presence }
    }

    /// The process that has a session open in a terminal holds its lock file.
    fn lock_files(&self) -> Vec<PathBuf> {
        let files = std::fs::read_dir(&self.presence).into_iter().flatten().flatten().map(|e| e.path());
        files.filter(|p| p.extension().is_some_and(|e| e == "lock")).filter_map(|p| p.canonicalize().ok()).collect()
    }
}

#[async_trait]
impl Provider for Antigravity {
    fn label(&self) -> &'static str {
        self.launcher.label
    }

    fn home(&self) -> &Path {
        &self.launcher.home
    }

    async fn sessions(&self) -> Result<Vec<Item>> {
        let connection = Connection::open(&self.launcher, &paths::home(), &[], None).await?;
        let listed = connection.call("session/list", json!({}), 60).await;
        connection.stop().await;
        let files = self.lock_files();
        let holders = tokio::task::spawn_blocking(move || process::holders(&files)).await.unwrap_or_default();
        let holder = |id: &str| holders.iter().find(|(file, _)| file.file_stem().is_some_and(|s| s == id)).map(|(_, pid)| *pid);
        Ok(listed?["sessions"].as_array().into_iter().flatten().filter_map(|item| {
            let id = item["sessionId"].as_str()?.to_string();
            let pid = holder(&id);
            let updated = chrono::DateTime::parse_from_rfc3339(text_of(&item["updatedAt"])).ok();
            Some(Item {
                folder: item["cwd"].as_str().map(str::to_string),
                title: item["title"].as_str().map(str::to_string),
                status: if pid.is_some() { "open" } else { "saved" }.into(),
                updated: updated.map_or(0.0, |t| t.timestamp() as f64),
                open_elsewhere: pid.is_some(),
                pid,
                id,
                ..Item::default()
            })
        }).collect())
    }

    async fn start(&self, folder: &str, flags: &[String]) -> Result<Arc<dyn Session>> {
        AgySession::open(&self.launcher, folder, flags, None).await
    }

    async fn resume(&self, item: &Item, flags: &[String]) -> Result<Arc<dyn Session>> {
        AgySession::open(&self.launcher, item.folder.as_deref().unwrap_or("/"), flags, Some(item)).await
    }

    async fn take_over(&self, item: &Item) -> Result<()> {
        match item.pid {
            Some(pid) => end_process(pid, "agy").await,
            None => Ok(()),
        }
    }

    async fn models(&self) -> Result<Vec<(String, String)>> {
        let (_, output, error) = self.launcher.run(&["models"], 60).await?;
        let rows: Vec<_> = output.lines().filter_map(|l| l.split_once('\t')).map(|(n, d)| (n.into(), d.into())).collect();
        if rows.is_empty() {
            return Err(format!("Antigravity returned no models. {}", shorten(&error, 200)));
        }
        Ok(rows)
    }

    async fn usage(&self) -> Result<String> {
        let (_, output, error) = self.launcher.run(&["usage"], 60).await?;
        Ok(format!("```\n{}\n```", if output.is_empty() { error } else { output }))
    }
}
