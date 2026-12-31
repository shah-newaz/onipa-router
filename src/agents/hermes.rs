//! Hermes: every session lives in Hermes's own local gateway, reached over a WebSocket.

use super::base::*;
use crate::backends::lock;
use crate::config::{Agent, Config};
use crate::replies::Image;
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};
use tokio_util::sync::CancellationToken;

const FLAGS: [(&str, &str); 4] = [("-m", "model"), ("--model", "model"), ("--provider", "provider"), ("--reasoning", "reasoning")];
const RECENT: usize = 12;
const LOST: &str = "The connection to Hermes was lost.";

fn string(value: &Value) -> Option<String> {
    value.as_str().filter(|t| !t.is_empty()).map(str::to_string)
}

fn text_of(value: &Value) -> &str {
    value.as_str().unwrap_or("")
}

#[derive(Default)]
struct Progress {
    generation: Value,
    subscription: Value,
    stopping: bool,
    /// Text of the current reply already arrived piece by piece.
    streamed: bool,
}

struct HermesSession {
    core: Core,
    hermes: Arc<Shared>,
    progress: Mutex<Progress>,
    myself: Weak<Self>,
}

impl HermesSession {
    fn new(hermes: Arc<Shared>, snapshot: &Value, folder: &str, title: Option<String>) -> Arc<Self> {
        let details = Details { title, model: string(&snapshot["info"]["model"]), ..Details::default() };
        let progress = Progress {
            generation: snapshot["execution_generation"].clone(),
            subscription: snapshot["subscription_id"].clone(),
            ..Progress::default()
        };
        Arc::new_cyclic(|myself| Self {
            core: Core::new(text_of(&snapshot["session_id"]), folder, details), hermes, progress: Mutex::new(progress),
            myself: myself.clone(),
        })
    }

    /// Show a turn that was already running when onipa joined.
    fn restore(&self, snapshot: &Value) {
        let inflight = &snapshot["inflight"];
        if snapshot["running"] == true || inflight["streaming"] == true {
            let turn = Turn::new(string(&inflight["user"]));
            turn.add(text_of(&inflight["assistant"]));
            self.core.details(|d| d.turn = Some(turn));
        }
        for item in snapshot["prompts"].as_array().into_iter().flatten() {
            let payload = if item["payload"].is_object() { &item["payload"] } else { item };
            let kind = text_of(&payload["kind"]);
            if ["approval", "clarify"].contains(&kind) && payload["prompt_id"].is_string() {
                self.question(kind, payload);
            }
        }
    }

    fn event(&self, kind: &str, params: &Value) {
        let payload = &params["payload"];
        if !params["execution_generation"].is_null() {
            lock(&self.progress).generation = params["execution_generation"].clone();
        }
        match kind {
            "message.start" => drop(self.core.active_turn()),
            "message.delta" => {
                self.core.active_turn().add(text_of(&payload["text"]));
                lock(&self.progress).streamed = true;
            }
            "tool.start" => {
                self.core.active_turn().use_tool(payload["name"].as_str().unwrap_or("tool"), text_of(&payload["context"]));
            }
            "session.info" => self.core.details(|d| {
                d.model = string(&payload["model"]).or(d.model.take());
                d.title = string(&payload["title"]).or(d.title.take());
            }),
            "approval.request" => self.question("approval", payload),
            "clarify.request" => self.question("clarify", payload),
            "approval.settled" | "clarify.settled" => {
                if let Some(turn) = self.core.last_turn() {
                    turn.withdraw(text_of(&payload["prompt_id"]));
                }
            }
            "message.complete" => {
                let Some(turn) = self.core.running_turn() else { return };
                let (stopping, streamed) = {
                    let mut progress = lock(&self.progress);
                    (std::mem::take(&mut progress.stopping), std::mem::take(&mut progress.streamed))
                };
                if !streamed {
                    turn.add(text_of(&payload["text"]));
                }
                let outcome = text_of(&payload["outcome"]);
                turn.finish(if stopping {
                    Some("Stopped.".into())
                } else if !["completed", ""].contains(&outcome) {
                    let reason = payload["error"].as_str().unwrap_or(outcome);
                    Some(format!("Hermes ended the task: {}", shorten(reason, 500)))
                } else {
                    None
                });
            }
            "error" => {
                if let Some(turn) = self.core.running_turn() {
                    turn.finish(Some(format!("Hermes reported a problem: {}", shorten(text_of(&payload["message"]), 500))));
                }
            }
            _ => {}
        }
    }

    /// A permission or question from Hermes; it gives up after its own time limit.
    fn question(&self, kind: &str, payload: &Value) {
        let Some(session) = self.myself.upgrade() else { return };
        let key = text_of(&payload["prompt_id"]).to_string();
        let generation = match &payload["execution_generation"] {
            Value::Null => lock(&self.progress).generation.clone(),
            generation => generation.clone(),
        };
        let limit = payload["timeout_s"].as_f64().filter(|s| *s > 0.0)
            .map(|s| format!("\n\nHermes waits {} seconds for this.", s as u64)).unwrap_or_default();
        let approval = kind == "approval";
        let choices: Vec<String> = payload["choices"].as_array().into_iter().flatten().map(|c| text_of(c).into()).collect();
        let text = if approval {
            let reason = string(&payload["description"]).map(|d| format!("\n\nReason: {}", shorten(&d, 300))).unwrap_or_default();
            format!("allow this command?\n\n```\n{}\n```{reason}{limit}", beginning(text_of(&payload["command"])))
        } else {
            format!("{}{}{limit}", text_of(&payload["question"]), numbered(&choices))
        };
        let turn = self.core.active_turn();
        let answer = turn.ask(&key, if approval { QuestionKind::Approval } else { QuestionKind::Words }, text);
        tokio::spawn(async move {
            let Ok(value) = answer.await else { return };
            let (method, field, value) = if approval {
                ("approval.respond", "choice", if value.is_some() { "once" } else { "deny" }.to_string())
            } else {
                ("clarify.respond", "answer", pick(value.unwrap_or_default(), &choices))
            };
            let mut params = json!({"session_id": session.core.id, "execution_generation": generation, "prompt_id": key});
            params[field] = value.into();
            if let Err(problem) = session.hermes.call(method, params, 60).await {
                turn.add(&format!("\n\n{problem}\n\n"));
            }
        });
    }

    async fn slash(&self, command: &str) -> Result<String> {
        let answer = self.hermes.call("slash.exec", json!({"session_id": self.core.id, "command": command}), 60).await?;
        Ok(text_of(&answer["output"]).into())
    }
}

#[async_trait]
impl Session for HermesSession {
    fn core(&self) -> &Core {
        &self.core
    }

    // During a turn Hermes steers, redirects or queues it, as its own settings say.
    async fn send(&self, text: &str, images: &[Image]) -> Result<()> {
        if !images.is_empty() {
            return Err("Images cannot be sent to Hermes through onipa yet.".into());
        }
        let submission = uuid::Uuid::new_v4().simple().to_string();
        let params = json!({"session_id": self.core.id, "submission_id": submission, "text": text});
        self.hermes.call("prompt.submit", params, 60).await.map(drop)
    }

    async fn interrupt(&self) -> Result<()> {
        let generation = {
            let mut progress = lock(&self.progress);
            progress.stopping = true;
            progress.generation.clone()
        };
        let params = json!({"session_id": self.core.id, "execution_generation": generation});
        self.hermes.call("session.interrupt", params, 60).await.map(drop)
    }

    async fn set_model(&self, name: &str) -> Result<()> {
        let info = self.hermes.call("session.resume", json!({"session_id": self.core.id, "omit_messages": true}), 60).await?;
        if !info["subscription_id"].is_null() {
            lock(&self.progress).subscription = info["subscription_id"].clone();
        }
        let payload = self.hermes.find_model(name).await?;
        self.hermes.call("session.mutate", json!({
            "session_id": self.core.id, "request_id": uuid::Uuid::new_v4().simple().to_string(), "operation": "model",
            "expected_revision": info["revision"], "expected_generation": info["execution_generation"], "payload": payload,
        }), 60).await?;
        self.core.details(|d| d.model = string(&payload["model"]));
        Ok(())
    }

    async fn usage(&self) -> Result<Option<String>> {
        self.slash("/usage").await.map(Some)
    }

    async fn close(&self) {
        self.core.details(|d| d.ended = true);
        lock(&self.hermes.opened).remove(&self.core.id);
        if let Some(link) = self.hermes.link().await {
            let subscription = lock(&self.progress).subscription.clone();
            let _ = link.call("session.detach", json!({"session_id": self.core.id, "subscription_id": subscription}), 10).await;
        }
    }
}

/// The connection to the Hermes gateway.
struct Link {
    outgoing: mpsc::UnboundedSender<Message>,
    calls: Calls,
    closed: CancellationToken,
}

impl Link {
    async fn open(hermes: &Arc<Shared>, details: &Value) -> Result<Arc<Self>> {
        let problem = |e: &dyn std::fmt::Display| format!("Cannot connect to Hermes: {e}");
        let mut request = text_of(&details["url"]).into_client_request().map_err(|e| problem(&e))?;
        let protocols: Vec<&str> = details["protocols"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        if !protocols.is_empty() {
            let value = protocols.join(", ").parse().map_err(|_| problem(&"unexpected protocol names"))?;
            request.headers_mut().insert("Sec-WebSocket-Protocol", value);
        }
        let connecting = tokio_tungstenite::connect_async(request);
        let (socket, _) = tokio::time::timeout(Duration::from_secs(20), connecting).await
            .map_err(|_| problem(&"it did not answer"))?.map_err(|e| problem(&e))?;
        let (mut sink, mut messages) = socket.split();
        let (outgoing, mut queue) = mpsc::unbounded_channel();
        let link = Arc::new(Self { outgoing, calls: Calls::default(), closed: CancellationToken::new() });
        let closed = link.closed.clone();
        tokio::spawn(async move {
            loop {
                let message = tokio::select! {
                    message = queue.recv() => message,
                    () = closed.cancelled() => None,
                };
                let Some(message) = message else { break };
                if sink.send(message).await.is_err() {
                    break;
                }
            }
            closed.cancel();
            let _ = sink.close().await;
        });
        let (reader, hermes) = (link.clone(), hermes.clone());
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    message = messages.next() => match message {
                        Some(Ok(Message::Text(text))) => reader.handle(&hermes, &text),
                        Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                        Some(Ok(_)) => {}
                    },
                    () = reader.closed.cancelled() => break,
                }
            }
            reader.closed.cancel();
            reader.calls.close();
            let opened: Vec<_> = lock(&hermes.opened).drain().map(|(_, session)| session).collect();
            for session in opened {
                session.core.end(LOST);
            }
        });
        link.call("client.capabilities", json!({"server_requests": true}), 60).await?;
        Ok(link)
    }

    fn handle(&self, hermes: &Shared, text: &str) {
        let Ok(message) = serde_json::from_str::<Value>(text) else { return };
        let Some(method) = message["method"].as_str() else {
            return self.calls.settle(message["id"].as_u64(), message);
        };
        let params = &message["params"];
        if method == "event" {
            let session = lock(&hermes.opened).get(text_of(&params["session_id"])).cloned();
            if let Some(session) = session {
                session.event(text_of(&params["type"]), params);
            }
        } else if !message["id"].is_null() { // requests meant for a screen, such as passwords
            let _ = self.write(json!({"id": message["id"], "error": {"code": -32601, "message": "not supported"}}));
        }
    }

    fn write(&self, mut message: Value) -> Result<()> {
        message["jsonrpc"] = "2.0".into();
        let sent = !self.closed.is_cancelled() && self.outgoing.send(Message::text(message.to_string())).is_ok();
        if sent { Ok(()) } else { Err(format!("{LOST} Send !bind to join again.")) }
    }

    async fn call(&self, method: &str, params: Value, seconds: u64) -> Result<Value> {
        let write = |key| self.write(json!({"id": key, "method": method, "params": params}));
        match self.calls.call(write, seconds).await? {
            Ok(answer) if answer.get("error").is_some() => {
                Err(format!("Hermes refused: {}", shorten(text_of(&answer["error"]["message"]), 300)))
            }
            Ok(answer) => Ok(answer["result"].clone()),
            Err(NoAnswer::Late) => Err("Hermes did not answer in time.".into()),
            Err(NoAnswer::Closed) => Err(LOST.into()),
        }
    }
}

struct Shared {
    launcher: Launcher,
    link: tokio::sync::Mutex<Option<Arc<Link>>>,
    opened: Mutex<HashMap<String, Arc<HermesSession>>>,
    started_gateway: AtomicBool,
}

impl Shared {
    async fn attach(&self, flags: &[&str]) -> Result<(bool, Value)> {
        let arguments: Vec<&str> = ["gateway", "attach", "--json"].iter().chain(flags).copied().collect();
        // In a new home Hermes installs its own dependencies first.
        let seconds = if self.launcher.has_default_home() { 90 } else { 600 };
        let (worked, output, error) = self.launcher.run(&arguments, seconds).await?;
        let details = output.find('{').and_then(|at| serde_json::from_str(&output[at..]).ok());
        let reason = if error.is_empty() { output } else { error };
        details.map(|d| (worked, d)).ok_or_else(|| format!("Hermes did not start: {}", shorten(&reason, 300)))
    }

    /// The open connection, if there is one.
    async fn link(&self) -> Option<Arc<Link>> {
        self.link.lock().await.clone().filter(|l| !l.closed.is_cancelled())
    }

    async fn connect(self: &Arc<Self>) -> Result<Arc<Link>> {
        let mut link = self.link.lock().await;
        if let Some(link) = link.as_ref().filter(|l| !l.closed.is_cancelled()) {
            return Ok(link.clone());
        }
        let (mut worked, mut details) = self.attach(&[]).await?;
        if !worked {
            (worked, details) = self.attach(&["--start"]).await?;
            self.started_gateway.store(worked, Ordering::Relaxed);
        }
        if !worked {
            let reason = string(&details["detail"]).or(string(&details["state"])).unwrap_or_default();
            return Err(format!("Hermes did not start: {}", shorten(&reason, 100)));
        }
        Ok(link.insert(Link::open(self, &details).await?).clone())
    }

    async fn call(self: &Arc<Self>, method: &str, params: Value, seconds: u64) -> Result<Value> {
        self.connect().await?.call(method, params, seconds).await
    }

    /// Every model as (service, name of the service, model), the current service first.
    async fn offers(self: &Arc<Self>) -> Result<Vec<(Value, String)>> {
        let answer = self.call("model.options", json!({}), 60).await?;
        let mut services = answer["providers"].as_array().cloned().unwrap_or_default();
        services.sort_by_key(|s| s["is_current"] != true);
        Ok(services.into_iter().flat_map(|mut service| {
            let models = service["models"].take();
            let names: Vec<String> = models.as_array().into_iter().flatten().filter_map(string).collect();
            names.into_iter().map(move |name| (service.clone(), name))
        }).collect())
    }

    /// Hermes offers the same model from several services; `service:model` picks one.
    async fn find_model(self: &Arc<Self>, name: &str) -> Result<Value> {
        let offers = self.offers().await?;
        let found = offers.iter().find(|(service, model)| {
            name == model || name.strip_prefix(text_of(&service["slug"])).and_then(|r| r.strip_prefix(':')) == Some(model)
        });
        found.map(|(service, model)| json!({"model": model, "provider": service["slug"]}))
            .ok_or_else(|| format!("Hermes has no model called `{}`. Try `!models -s <text>`.", shorten(name, 60)))
    }

    async fn open(self: &Arc<Self>, id: &str, folder: &str, title: Option<String>, flags: &[String], resumed: bool) -> Result<Arc<HermesSession>> {
        let flags = split_flags(flags);
        let values = take_values(&flags.others, &FLAGS)?;
        let snapshot = self.call("session.resume", json!({"session_id": id, "omit_messages": true}), 120).await?;
        let session = HermesSession::new(self.clone(), &snapshot, folder, title);
        lock(&self.opened).insert(session.core.id.clone(), session.clone());
        session.restore(&snapshot);
        if flags.yolo && session.slash("/yolo").await?.contains("OFF") {
            session.slash("/yolo").await?; // it is a switch, and it was on already
        }
        if let Some(model) = values.get("model").filter(|_| resumed) {
            session.set_model(model).await?;
        }
        Ok(session)
    }

    async fn stop_gateway(&self) {
        if let Some(link) = self.link.lock().await.take() {
            link.closed.cancel();
        }
        let _ = self.launcher.run(&["gateway", "stop"], 60).await;
        self.started_gateway.store(false, Ordering::Relaxed);
    }
}

pub struct Hermes(Arc<Shared>);

impl Hermes {
    pub fn new(settings: &Agent, config: &Config) -> Self {
        let launcher = Launcher::new("Hermes", "hermes", "~/.hermes", HomeSetting::Variable("HERMES_HOME"), settings, config);
        Self(Arc::new(Shared { launcher, link: Default::default(), opened: Mutex::default(), started_gateway: false.into() }))
    }

    async fn listed(&self, params: Value) -> Result<Vec<Value>> {
        let answer = self.0.call("session.list", params, 60).await?;
        Ok(answer["sessions"].as_array().cloned().unwrap_or_default())
    }

    async fn list(&self, limit: usize) -> Result<Vec<Item>> {
        let live = self.listed(json!({"picker": true})).await?;
        let saved = self.listed(json!({"picker": true, "scope": "stored", "limit": limit})).await?;
        let mut found: Vec<Item> = Vec::new();
        for (item, is_live) in live.iter().map(|i| (i, true)).chain(saved.iter().map(|i| (i, false))) {
            let Some(id) = string(&item["id"]).filter(|id| found.iter().all(|f| f.id != *id)) else { continue };
            let status = if item["running"] == true { "busy" } else if is_live { "open" } else { "saved" };
            found.push(Item {
                id,
                title: string(&item["title"]),
                folder: string(&item["cwd"]),
                last: string(&item["last_reply"]).or(string(&item["preview"])).map(|l| shorten(&l, 300)),
                status: status.into(),
                updated: item["last_active_at"].as_f64().unwrap_or(0.0),
                ..Item::default()
            });
        }
        Ok(found)
    }
}

#[async_trait]
impl Provider for Hermes {
    fn label(&self) -> &'static str {
        self.0.launcher.label
    }

    fn home(&self) -> &Path {
        &self.0.launcher.home
    }

    async fn sessions(&self) -> Result<Vec<Item>> {
        self.list(RECENT).await
    }

    async fn latest(&self, folder: &str) -> Result<Option<Item>> {
        let folder = real_folder(folder);
        let here = self.list(200).await?.into_iter().filter(|s| s.folder.as_deref().is_some_and(|f| real_folder(f) == folder));
        Ok(here.max_by(|a, b| a.updated.total_cmp(&b.updated)))
    }

    async fn start(&self, folder: &str, flags: &[String]) -> Result<Arc<dyn Session>> {
        let values = take_values(&split_flags(flags).others, &FLAGS)?;
        let mut params = json!({"request_id": uuid::Uuid::new_v4().simple().to_string(), "source": "tui", "cwd": folder});
        if let Some(model) = values.get("model") {
            let name = values.get("provider").map_or_else(|| model.clone(), |service| format!("{service}:{model}"));
            let found = self.0.find_model(&name).await?;
            (params["model"], params["provider"]) = (found["model"].clone(), found["provider"].clone());
        }
        if let Some(reasoning) = values.get("reasoning") {
            params["reasoning_effort"] = reasoning.as_str().into();
        }
        let created = self.0.call("session.create", params, 120).await?;
        Ok(self.0.open(text_of(&created["session_id"]), folder, None, flags, false).await?)
    }

    async fn resume(&self, item: &Item, flags: &[String]) -> Result<Arc<dyn Session>> {
        let session = self.0.open(&item.id, item.folder.as_deref().unwrap_or("/"), item.title.clone(), flags, true).await?;
        session.core.details(|d| d.context = item.last.clone());
        Ok(session)
    }

    async fn models(&self) -> Result<Vec<(String, String)>> {
        Ok(self.0.offers().await?.into_iter().map(|(service, model)| {
            let name = if service["is_current"] == true { model } else { format!("{}:{model}", text_of(&service["slug"])) };
            (name, text_of(&service["name"]).into())
        }).collect())
    }

    async fn usage(&self) -> Result<String> {
        let (_, output, error) = self.0.launcher.run(&["usage"], 60).await?;
        Ok(format!("{}\n\nStart or bind a session for its own /usage details.", if output.is_empty() { error } else { output }))
    }

    async fn shutdown(&self, others: &[Item]) -> Result<()> {
        for item in others.iter().filter(|i| i.status == "busy") {
            let snapshot = self.0.call("session.resume", json!({"session_id": item.id, "omit_messages": true}), 60).await;
            if let Ok(snapshot) = snapshot {
                let params = json!({"session_id": item.id, "execution_generation": snapshot["execution_generation"]});
                let _ = self.0.call("session.interrupt", params, 60).await;
            }
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        self.0.stop_gateway().await;
        Ok(())
    }

    /// Stop the Hermes gateway if onipa started it and nobody is using it.
    async fn close(&self) {
        if !self.0.started_gateway.load(Ordering::Relaxed) {
            return;
        }
        let Some(link) = self.0.link().await else { return };
        let Ok(live) = link.call("session.list", json!({"picker": true}), 10).await else { return };
        if !live["sessions"].as_array().into_iter().flatten().any(|s| s["running"] == true) {
            self.0.stop_gateway().await;
        }
    }
}
