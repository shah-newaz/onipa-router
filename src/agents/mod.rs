//! Runs the !commands of the agents and remembers the active one.

mod agy;
mod base;
mod claude;
mod hermes;

use crate::backends::lock;
use crate::config::Config;
use crate::replies::Image;
use crate::{errorlog, paths};
use base::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

pub const LOCAL: &str = "local";
const CONFIRM: Duration = Duration::from_secs(300);

/// What a command or prompt answers.
pub enum Reply {
    Text(String),
    Follow(Follow),
}

/// Streams a turn.
pub struct Follow {
    turn: Arc<Turn>,
    position: usize,
}

impl Follow {
    pub async fn stream(mut self, sender: &mpsc::Sender<Option<String>>, keepalive: Duration) {
        let mut empty = true;
        loop {
            let (piece, last) = match self.turn.next(&mut self.position, keepalive).await {
                Step::Text(text) => (Some(text), false),
                Step::Nothing => (None, false),
                Step::Question(text) => (Some(text), true),
                Step::Finished if empty => (Some("(The agent finished without a reply.)".into()), true),
                Step::Finished => return,
            };
            empty = empty && piece.is_none();
            if sender.send(piece).await.is_err() || last {
                return;
            }
        }
    }
}

/// Kept across restarts. Never prompts or titles.
#[derive(Default, Deserialize, Serialize)]
struct State {
    provider: String,
    #[serde(default)]
    bound: BTreeMap<String, Bound>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Bound {
    id: String,
    folder: String,
    #[serde(default)]
    flags: Vec<String>,
}

enum Action {
    TakeOver(Item, Vec<String>),
    Shutdown(Vec<Item>),
}

/// What the next command may refer to.
#[derive(Default)]
struct Memory {
    pending: Option<(Action, Instant)>,
    /// What !sessions showed last, for "!bind 2".
    listed: Vec<Item>,
}

pub struct Agents {
    providers: Vec<(&'static str, Box<dyn Provider>)>,
    state: Mutex<State>,
    open: Mutex<HashMap<(String, String), Arc<dyn Session>>>,
    /// Commands run one after the other.
    memory: tokio::sync::Mutex<Memory>,
}

fn short_id(id: &str) -> String {
    id.strip_prefix("local-").unwrap_or(id).chars().take(8).collect()
}

fn quoted(title: Option<&str>) -> String {
    format!("“{}”", shorten(title.unwrap_or("Untitled"), 70))
}

fn home(folder: Option<&str>) -> String {
    folder.map_or("unknown folder".into(), paths::short)
}

fn status(core: &Core) -> &'static str {
    match core.running_turn() {
        None => "idle",
        Some(turn) if turn.question().is_some() => "waiting for you",
        Some(_) => "busy",
    }
}

/// Flags for opening the session again: a restart must not repeat "--continue <id>".
fn kept_flags(flags: &[String]) -> Vec<String> {
    let split = split_flags(flags);
    split.others.into_iter().chain(split.yolo.then(|| "--yolo".to_string())).collect()
}

fn progress(core: &Core) -> String {
    let context = || core.details(|d| d.context.clone()).map(|c| format!("\n\nLast message: {c}")).unwrap_or_default();
    let Some(turn) = core.last_turn() else { return format!("No task has run since onipa joined.{}", context()) };
    let mut lines = Vec::new();
    if let Some(ended) = turn.ended() {
        lines.push(format!("Finished {}.", ago(now() - ended)));
    } else {
        let seconds = (now() - turn.started) as u64;
        lines.push(if seconds < 60 { format!("Working for {seconds} s.") } else {
            format!("Working for {} min {} s.", seconds / 60, seconds % 60)
        });
        lines.extend(turn.activity().map(|a| format!("Latest step: {a}")));
    }
    let text = turn.text();
    if !text.is_empty() {
        let extra = text.chars().count().saturating_sub(1500);
        let tail: String = text.chars().skip(extra).collect();
        lines.push(format!("Latest output:\n\n{}{tail}", if extra > 0 { "…" } else { "" }));
    }
    lines.extend(turn.question().map(|(_, text)| text.trim().to_string()));
    lines.join("\n\n")
}

impl Agents {
    pub fn new(config: &Config) -> Self {
        let mut providers: Vec<(&'static str, Box<dyn Provider>)> = Vec::new();
        for (name, settings) in &config.agents {
            match name.as_str() {
                "hermes" => providers.push(("hermes", Box::new(hermes::Hermes::new(settings, config)))),
                "claude" => providers.push(("claude", Box::new(claude::Claude::new(settings, config)))),
                "agy" => providers.push(("agy", Box::new(agy::Antigravity::new(settings, config)))),
                _ => {}
            }
        }
        let saved = std::fs::read_to_string(paths::state().join("provider.json")).ok();
        let mut state: State = saved.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        if !providers.iter().any(|(name, _)| *name == state.provider) {
            state.provider = LOCAL.into();
        }
        Self { providers, state: Mutex::new(state), open: Mutex::default(), memory: Default::default() }
    }

    // ---- state -----------------------------------------------------------

    pub fn names(&self) -> Vec<&'static str> {
        self.providers.iter().map(|(name, _)| *name).collect()
    }

    pub fn knows(&self, name: &str) -> bool {
        self.names().contains(&name)
    }

    pub fn active(&self) -> String {
        lock(&self.state).provider.clone()
    }

    fn provider(&self) -> Result<&dyn Provider> {
        let active = self.active();
        let found = self.providers.iter().find(|(name, _)| *name == active);
        found.map(|(_, provider)| provider.as_ref()).ok_or_else(|| "No agent is active.".into())
    }

    fn change_state(&self, change: impl FnOnce(&mut State)) -> Result<()> {
        let mut state = lock(&self.state);
        change(&mut state);
        let (path, temporary) = (paths::state().join("provider.json"), paths::state().join("provider.tmp"));
        let text = serde_json::to_string_pretty(&*state).map_err(|e| e.to_string())?;
        std::fs::write(&temporary, text).and_then(|()| std::fs::rename(&temporary, &path))
            .map_err(|e| format!("Onipa could not save its state: {e}"))
    }

    fn saved(&self) -> Option<Bound> {
        let state = lock(&self.state);
        state.bound.get(&state.provider).cloned()
    }

    fn opened(&self, id: &str) -> Option<Arc<dyn Session>> {
        lock(&self.open).get(&(self.active(), id.to_string())).filter(|s| s.core().alive()).cloned()
    }

    /// The bound session, if it is running.
    fn current(&self) -> Option<Arc<dyn Session>> {
        self.opened(&self.saved()?.id)
    }

    /// The bound session; opened again if onipa or the agent restarted.
    async fn bound(&self) -> Result<Option<Arc<dyn Session>>> {
        let Some(saved) = self.saved() else { return Ok(None) };
        if let Some(session) = self.opened(&saved.id) {
            return Ok(Some(session));
        }
        let provider = self.provider()?;
        if provider.sessions().await?.iter().any(|s| s.id == saved.id && s.open_elsewhere) {
            return Err("This session is now open in another program. Send !detach, then !bind to take it over again.".into());
        }
        let known = Item { id: saved.id, folder: Some(saved.folder), ..Item::default() };
        let session = provider.resume(&known, &saved.flags).await?;
        self.attach(session.clone(), &saved.flags)?;
        Ok(Some(session))
    }

    fn attach(&self, session: Arc<dyn Session>, flags: &[String]) -> Result<()> {
        let (active, core) = (self.active(), session.core());
        let bound = Bound { id: core.id.clone(), folder: core.folder.clone(), flags: kept_flags(flags) };
        lock(&self.open).insert((active.clone(), core.id.clone()), session.clone());
        self.change_state(|s| drop(s.bound.insert(active, bound)))
    }

    pub fn footer(&self) -> String {
        let active = self.active();
        let mut text = format!("\n\n---\nProvider: {active}");
        if let Some(saved) = self.saved() {
            let session = lock(&self.open).get(&(active, saved.id.clone())).cloned();
            let name = session.and_then(|s| s.core().title()).unwrap_or_else(|| short_id(&saved.id));
            text += &format!(" · session: {} · folder: {}", shorten(&name, 50), home(Some(&saved.folder)));
        } else if active != LOCAL {
            text += " · no session";
        }
        text
    }

    // ---- prompts ---------------------------------------------------------

    pub async fn prompt(&self, text: &str, images: &[Image]) -> Result<Reply> {
        let _guard = self.memory.lock().await;
        let Some(session) = self.bound().await? else {
            return Err(format!("No session is bound. Send `!start <folder>` for a new one, or `!sessions` and \
                                `!bind <number>` to join one.{}", self.footer()));
        };
        if let Some(turn) = session.core().running_turn() {
            match turn.question() {
                Some((QuestionKind::Approval, question)) => return Err(question.trim().into()),
                Some(_) => return Ok(answer(turn, Some(text.into()))),
                None => {}
            }
        }
        let (turn, position) = prompt(session.as_ref(), text, images).await?;
        Ok(Reply::Follow(Follow { turn, position }))
    }

    // ---- commands --------------------------------------------------------

    /// Run a command of an agent, or !provider.
    pub async fn run(&self, command: &str, argument: Option<&str>) -> Result<Reply> {
        let mut memory = self.memory.lock().await;
        let memory = &mut *memory;
        let text = match command {
            "provider" => self.switch_provider(memory, argument),
            "sessions" => self.list_sessions(memory).await,
            "bind" => self.bind(memory, argument.unwrap_or("")).await,
            "start" => self.start(memory, argument.unwrap_or("")).await,
            "detach" => self.detach(),
            "stop" => self.stop().await,
            "status" => Ok(self.status()),
            "model" => self.model(argument).await,
            "models" => self.models(argument).await,
            "usage" => self.usage().await,
            "approve" => return self.approve(),
            "deny" => return self.reply_to_question(None),
            "confirm" => self.confirm(memory).await,
            "shutdown" => self.shutdown(memory).await,
            _ => Err(format!("!{command} does not work here.")),
        };
        text.map(Reply::Text)
    }

    fn switch_provider(&self, memory: &mut Memory, name: Option<&str>) -> Result<String> {
        let Some(name) = name else {
            let active = self.active();
            let lines: Vec<String> = [LOCAL].into_iter().chain(self.names())
                .map(|p| format!("- `{p}`{}", if p == active { " (active)" } else { "" })).collect();
            return Ok(format!("Providers:\n{}", lines.join("\n")));
        };
        let name = match name.to_lowercase().as_str() {
            "claude-code" => "claude".into(),
            "antigravity" => "agy".into(),
            other => other.to_string(),
        };
        if name != LOCAL && !self.knows(&name) {
            let known = [LOCAL].into_iter().chain(self.names()).collect::<Vec<_>>().join(", ");
            return Err(format!("Unknown provider `{}`. Available: {known}", shorten(&name, 30)));
        }
        *memory = Memory::default();
        self.change_state(|s| s.provider = name.clone())?;
        Ok(if name == LOCAL {
            "Provider switched to local. Messages go to the local model again.".into()
        } else if self.saved().is_some() {
            format!("Provider switched to {name}. Messages go to its bound session.")
        } else {
            format!("Provider switched to {name}. Send `!start <folder>` or `!sessions`.")
        })
    }

    /// The provider's sessions, with what onipa knows about its own; running ones first.
    async fn sessions(&self) -> Result<Vec<Item>> {
        let mut found = self.provider()?.sessions().await?;
        let active = self.active();
        let mine: Vec<Arc<dyn Session>> = {
            let mut open = lock(&self.open);
            open.retain(|_, session| session.core().alive());
            open.iter().filter(|((provider, _), _)| *provider == active).map(|(_, s)| s.clone()).collect()
        };
        for session in mine {
            let core = session.core();
            let at = found.iter().position(|s| s.id == core.id).unwrap_or_else(|| {
                found.push(Item { id: core.id.clone(), ..Item::default() });
                found.len() - 1
            });
            let item = &mut found[at];
            item.folder = Some(core.folder.clone());
            item.title = core.title().or(item.title.take());
            item.status = status(core).into();
            (item.open_elsewhere, item.mine, item.updated) = (false, true, now());
        }
        found.sort_by(|a, b| a.is_saved().cmp(&b.is_saved()).then(b.updated.total_cmp(&a.updated)));
        Ok(found)
    }

    async fn list_sessions(&self, memory: &mut Memory) -> Result<String> {
        let (saved, active): (Vec<Item>, Vec<Item>) = self.sessions().await?.into_iter().partition(Item::is_saved);
        let count = active.len();
        memory.listed = active.into_iter().chain(saved.into_iter().take(8)).collect();
        if memory.listed.is_empty() {
            return Ok(format!("{} has no sessions yet. Send `!start <folder>`.", self.provider()?.label()));
        }
        let section = |title: &str, from: usize, to: usize| {
            let lines: String = (from..to).map(|i| format!("\n{}. {}", i + 1, self.line(&memory.listed[i]))).collect();
            format!("{title}:{}", if lines.is_empty() { " none".into() } else { lines })
        };
        Ok(format!("{}\n\n{}\n\nJoin one with `!bind <number>`.",
                   section("Active sessions", 0, count), section("Recent, not running", count, memory.listed.len())))
    }

    fn line(&self, item: &Item) -> String {
        let mut details = vec![if item.is_saved() { ago(now() - item.updated) } else { item.status.clone() }];
        if self.saved().is_some_and(|s| s.id == item.id) {
            details.push("bound".into());
        }
        if item.open_elsewhere {
            details.push("open in another program".into());
        }
        let title = shorten(item.title.as_deref().unwrap_or("Untitled"), 70);
        format!("**{title}** · {} · {} · `{}`", home(item.folder.as_deref()), details.join(", "), short_id(&item.id))
    }

    async fn find(&self, memory: &mut Memory, wanted: &str) -> Result<Item> {
        if wanted.len() <= 3 && wanted.bytes().all(|b| b.is_ascii_digit()) {
            if memory.listed.is_empty() {
                self.list_sessions(memory).await?;
            }
            let number: usize = wanted.parse().unwrap_or(0);
            let chosen = number.checked_sub(1).and_then(|i| memory.listed.get(i)).cloned()
                .ok_or("There is no session with that number. Send !sessions.")?;
            let latest = self.sessions().await?.into_iter().find(|s| s.id == chosen.id);
            return Ok(latest.unwrap_or(chosen));
        }
        let found = self.sessions().await?;
        let lower = wanted.to_lowercase();
        let by_id = |s: &Item| wanted.len() >= 4 && s.id.strip_prefix("local-").unwrap_or(&s.id).starts_with(wanted);
        let by_title = |s: &Item| s.title.as_deref().unwrap_or("").to_lowercase().contains(&lower);
        let tests: [&dyn Fn(&Item) -> bool; 3] = [&|s| s.id == wanted, &by_id, &by_title];
        for test in tests {
            let matches: Vec<&Item> = found.iter().filter(|s| test(s)).collect();
            match matches[..] {
                [] => {}
                [only] => return Ok(only.clone()),
                _ => return Err("Several sessions match. Send !sessions and use the number.".into()),
            }
        }
        Err("No session matches that. Send !sessions to see them.".into())
    }

    fn must_be_free(&self, action: &str) -> Result<()> {
        match self.saved() {
            Some(_) => Err(format!("A session is already bound. Send !detach first to {action}.")),
            None => Ok(()),
        }
    }

    async fn bind(&self, memory: &mut Memory, argument: &str) -> Result<String> {
        self.must_be_free("bind another session")?;
        let mut words = split_words(argument)?;
        let flags = words.split_off(words.iter().position(|w| w.starts_with('-')).unwrap_or(words.len()));
        if !words.is_empty() {
            let item = self.find(memory, &words.join(" ")).await?;
            return self.join(memory, item, &flags).await;
        }
        let mut running: Vec<Item> = self.sessions().await?.into_iter().filter(|s| !s.is_saved()).collect();
        if running.len() == 1 {
            return self.join(memory, running.remove(0), &flags).await;
        }
        let problem = if running.is_empty() { "No session is running." } else { "Several sessions are running." };
        Ok(format!("{problem} Choose one:\n\n{}", self.list_sessions(memory).await?))
    }

    async fn join(&self, memory: &mut Memory, item: Item, flags: &[String]) -> Result<String> {
        if item.open_elsewhere {
            let doing = item.last.as_ref().map(|l| format!("\n\nLast message: {l}")).unwrap_or_default();
            let busy = if item.status == "busy" { " It is working right now, and that task would be cut off." } else { "" };
            let text = format!("{} is open in another program ({}).{busy} Taking over closes it there and continues the \
                                same conversation here.{doing}", quoted(item.title.as_deref()), home(item.folder.as_deref()));
            return Ok(ask_confirm(memory, &text, Action::TakeOver(item, flags.to_vec())));
        }
        if !item.folder.as_ref().is_some_and(|f| std::path::Path::new(f).is_dir()) {
            return Err("The folder of that session no longer exists.".into());
        }
        let session = match self.opened(&item.id) {
            Some(_) if !flags.is_empty() => return Err("Flags cannot be changed while the session is running.".into()),
            Some(session) => session,
            None => self.provider()?.resume(&item, flags).await?,
        };
        self.attach(session.clone(), flags)?;
        let core = session.core();
        let text = format!("Bound to {}.", quoted(core.title().as_deref()));
        if core.running_turn().is_some() {
            return Ok(format!("{text}\n\n{}", progress(core)));
        }
        let context = core.details(|d| d.context.clone());
        Ok(text + &context.map(|c| format!("\n\nLast message: {c}")).unwrap_or_default())
    }

    async fn start(&self, memory: &mut Memory, argument: &str) -> Result<String> {
        self.must_be_free("start a new one")?;
        let mut words = split_words(argument)?;
        if words.first().is_none_or(|w| w.starts_with('-')) {
            return Err("Which folder? For example: `!start ~/apps/myapp`".into());
        }
        let mut flags = words.split_off(1);
        let folder = real_folder(&words[0]);
        if !folder.is_dir() {
            return Err(format!("The folder {} does not exist.", shorten(&words[0], 100)));
        }
        let folder = folder.to_string_lossy().into_owned();
        let split = split_flags(&flags);
        let mut intro = "Session started.";
        if split.resume {
            let item = match &split.session {
                Some(id) => Some(self.find(memory, id).await?),
                None => self.provider()?.latest(&folder).await?,
            };
            if let Some(mut item) = item {
                if self.opened(&item.id).is_some() {
                    item.open_elsewhere = false;
                    flags.clear();
                }
                return self.join(memory, item, &flags).await;
            }
            intro = "There was no earlier session in that folder, so a new one was started.";
        }
        let session = self.provider()?.start(&folder, &flags).await?;
        self.attach(session, &flags)?;
        Ok(format!("{intro} Your next messages go to it."))
    }

    fn detach(&self) -> Result<String> {
        if self.saved().is_none() {
            return Err("No session is bound.".into());
        }
        let active = self.active();
        self.change_state(|s| drop(s.bound.remove(&active)))?;
        Ok("Detached. The session keeps running; `!sessions` shows it.".into())
    }

    async fn stop(&self) -> Result<String> {
        let session = self.current();
        let Some((session, turn)) = session.and_then(|s| s.core().running_turn().map(|t| (s, t))) else {
            return Ok("No task is running.".into());
        };
        session.interrupt().await?;
        Ok(if turn.wait_end(Duration::from_secs(15)).await {
            "The task was stopped. The session is still open."
        } else {
            "The agent was asked to stop but is still finishing."
        }.into())
    }

    fn status(&self) -> String {
        if self.saved().is_none() {
            return "No session is bound.".into();
        }
        let Some(session) = self.current() else {
            return "The bound session is not running. Your next message opens it again.".into();
        };
        let core = session.core();
        format!("Session: {}\nModel: {}\n\n{}", status(core), core.model().unwrap_or("default".into()), progress(core))
    }

    async fn model(&self, name: Option<&str>) -> Result<String> {
        let session = if name.is_some() { self.bound().await? } else { self.current() };
        let session = session.ok_or("Start or bind a session first. `!start <folder> --model <name>` also works.")?;
        let core = session.core();
        let Some(name) = name else {
            return Ok(format!("Active model: {}\nStatus: {}", core.model().unwrap_or("default".into()), status(core)));
        };
        session.set_model(name).await?;
        Ok(format!("Model switched to {}.", core.model().unwrap_or_else(|| name.into())))
    }

    async fn models(&self, wanted: Option<&str>) -> Result<String> {
        let session = self.current();
        let mut listed = session.as_ref().map(|s| s.core().details(|d| d.models.clone())).unwrap_or_default();
        if listed.is_empty() {
            listed = self.provider()?.models().await?;
        }
        let (total, wanted) = (listed.len(), wanted.unwrap_or("").to_lowercase());
        let current = session.and_then(|s| s.core().model());
        let lines: Vec<String> = listed.iter().filter(|(n, d)| format!("{n} {d}").to_lowercase().contains(&wanted)).map(|(n, d)| {
            let active = if current.as_ref() == Some(n) { " (active)" } else { "" };
            format!("- `{n}` {d}").trim_end().to_string() + active
        }).collect();
        if lines.is_empty() {
            return Ok(format!("None of the {total} models match that."));
        }
        Ok(format!("{} of {total} models:\n{}", lines.len(), lines.join("\n")))
    }

    async fn usage(&self) -> Result<String> {
        if let Some(session) = self.current()
            && let Some(text) = session.usage().await? {
                return Ok(text);
            }
        self.provider()?.usage().await
    }

    fn reply_to_question(&self, value: Option<String>) -> Result<Reply> {
        let turn = self.current().and_then(|s| s.core().running_turn()).filter(|t| t.question().is_some());
        Ok(answer(turn.ok_or("The agent is not waiting for anything.")?, value))
    }

    fn approve(&self) -> Result<Reply> {
        let question = self.current().and_then(|s| s.core().running_turn()?.question());
        match question {
            Some((QuestionKind::Words, text)) => Err(text.trim().into()),
            _ => self.reply_to_question(Some(String::new())),
        }
    }

    async fn confirm(&self, memory: &mut Memory) -> Result<String> {
        match memory.pending.take().filter(|(_, deadline)| Instant::now() < *deadline) {
            None => Err("There is nothing to confirm.".into()),
            Some((Action::Shutdown(others), _)) => self.stop_all(&others).await,
            Some((Action::TakeOver(mut item, flags), _)) => {
                self.must_be_free("bind another session")?;
                self.provider()?.take_over(&item).await?;
                item.open_elsewhere = false;
                self.join(memory, item, &flags).await
            }
        }
    }

    async fn shutdown(&self, memory: &mut Memory) -> Result<String> {
        let others: Vec<Item> = self.sessions().await?.into_iter().filter(|s| !s.is_saved() && !s.mine).collect();
        if others.is_empty() {
            return self.stop_all(&others).await;
        }
        let lines: String = others.iter().map(|s| format!("\n- {}", self.line(s))).collect();
        Ok(ask_confirm(memory, &format!("This also closes sessions that onipa did not start:{lines}"), Action::Shutdown(others)))
    }

    async fn stop_all(&self, others: &[Item]) -> Result<String> {
        let active = self.active();
        let mine: Vec<Arc<dyn Session>> =
            lock(&self.open).extract_if(|(provider, _), _| *provider == active).map(|(_, session)| session).collect();
        for session in mine {
            if session.core().running_turn().is_some() {
                let _ = session.interrupt().await;
            }
            session.close().await;
        }
        let provider = self.provider()?;
        provider.shutdown(others).await?;
        self.change_state(|s| drop(s.bound.remove(&active)))?;
        Ok(format!("All {} sessions are stopped. Their conversations are saved.", provider.label()))
    }

    /// Onipa is stopping: end the agents it runs. Their conversations stay saved.
    pub async fn close(&self) {
        let sessions: Vec<Arc<dyn Session>> = lock(&self.open).drain().map(|(_, session)| session).collect();
        let closing = futures_util::future::join_all(sessions.iter().map(|s| s.close()));
        if tokio::time::timeout(Duration::from_secs(20), closing).await.is_err() {
            errorlog::write("agent_close_failed", &[]);
        }
        for (_, provider) in &self.providers {
            provider.close().await;
        }
    }
}

fn answer(turn: Arc<Turn>, value: Option<String>) -> Reply {
    let position = turn.position();
    turn.answer(value);
    Reply::Follow(Follow { turn, position })
}

fn ask_confirm(memory: &mut Memory, text: &str, action: Action) -> String {
    memory.pending = Some((action, Instant::now() + CONFIRM));
    format!("{text}\n\nSend `!confirm` to continue.")
}
