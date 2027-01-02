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
use serde_json::{Value, json};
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
    /// The home chosen with --home, if it is not the one from config.yml.
    #[serde(default)]
    home: Option<String>,
    /// The last selected model, persisted across restarts.
    #[serde(default)]
    model: Option<String>,
    /// By slot.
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

impl State {
    /// Every home of an agent has its own sessions.
    fn slot(&self) -> String {
        self.home.as_ref().map_or(self.provider.clone(), |home| format!("{} --home {home}", self.provider))
    }
}

#[derive(Clone, Default)]
pub struct PerformanceStats {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub elapsed_secs: f64,
    pub requests: u64,
    pub estimated: bool,
}

impl PerformanceStats {
    pub fn record(&mut self, input_tokens: u64, output_tokens: u64, duration_secs: f64, estimated: bool) {
        self.input_tokens = self.input_tokens.saturating_add(input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(output_tokens);
        self.elapsed_secs += duration_secs.max(0.0);
        self.requests = self.requests.saturating_add(1);
        if estimated {
            self.estimated = true;
        }
    }

    pub fn tokens_per_second(&self) -> f64 {
        if self.elapsed_secs > 0.001 && self.output_tokens > 0 {
            self.output_tokens as f64 / self.elapsed_secs
        } else {
            0.0
        }
    }
}

pub fn estimate_tokens(text: &str) -> u64 {
    let chars = text.chars().count() as u64;
    if chars == 0 { 0 } else { (chars + 3) / 4 }
}

pub struct Agents {
    config: Config,
    /// By slot, made when first used.
    providers: Mutex<HashMap<String, Arc<dyn Provider>>>,
    state: Mutex<State>,
    open: Mutex<HashMap<(String, String), Arc<dyn Session>>>,
    /// Commands run one after the other.
    memory: tokio::sync::Mutex<Memory>,
    stats: Mutex<PerformanceStats>,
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
        let saved = std::fs::read_to_string(paths::state().join("provider.json")).ok();
        let mut state: State = saved.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        if !config.agents.contains_key(&state.provider) {
            (state.provider, state.home) = (LOCAL.into(), None);
        }
        Self {
            config: config.clone(),
            providers: Mutex::default(),
            state: Mutex::new(state),
            open: Mutex::default(),
            memory: Default::default(),
            stats: Mutex::default(),
        }
    }

    // ---- state -----------------------------------------------------------

    pub fn names(&self) -> Vec<&str> {
        self.config.agents.keys().map(String::as_str).collect()
    }

    pub fn knows(&self, name: &str) -> bool {
        self.names().contains(&name)
    }

    pub fn active(&self) -> String {
        lock(&self.state).provider.clone()
    }

    fn slot(&self) -> String {
        lock(&self.state).slot()
    }

    /// The active provider, with the chosen home if there is one: "claude (~/.claude-work)".
    fn active_name(&self) -> String {
        let state = lock(&self.state);
        state.home.as_ref().map_or(state.provider.clone(), |folder| format!("{} ({})", state.provider, home(Some(folder))))
    }

    fn provider(&self) -> Result<Arc<dyn Provider>> {
        let (name, home) = {
            let state = lock(&self.state);
            (state.provider.clone(), state.home.clone())
        };
        self.provider_at(&name, home)
    }

    fn provider_at(&self, name: &str, home: Option<String>) -> Result<Arc<dyn Provider>> {
        let mut settings = self.config.agents.get(name).ok_or("No agent is active.")?.clone();
        let slot = State { provider: name.into(), home: home.clone(), ..State::default() }.slot();
        settings.home = home.or(settings.home);
        Ok(lock(&self.providers).entry(slot).or_insert_with(|| match name {
            "hermes" => Arc::new(hermes::Hermes::new(&settings, &self.config)),
            "claude" => Arc::new(claude::Claude::new(&settings, &self.config)),
            _ => Arc::new(agy::Antigravity::new(&settings, &self.config)),
        }).clone())
    }

    /// Check what the user gave for --home. None: it is the usual home of that agent.
    fn chosen_home(&self, name: &str, folder: &str) -> Result<Option<String>> {
        let path = home_folder(folder);
        if !path.is_absolute() {
            return Err("Write the whole path of the home, starting with `~/` or `/`.".into());
        }
        if !path.is_dir() {
            return Err(format!("The home {} does not exist. For a new one, create that folder first.", shorten(folder, 100)));
        }
        let usual = self.provider_at(name, None)?.home() == path;
        Ok((!usual).then(|| path.to_string_lossy().into_owned()))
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
        state.bound.get(&state.slot()).cloned()
    }

    fn opened(&self, id: &str) -> Option<Arc<dyn Session>> {
        lock(&self.open).get(&(self.slot(), id.to_string())).filter(|s| s.core().alive()).cloned()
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
        let (slot, core) = (self.slot(), session.core());
        let bound = Bound { id: core.id.clone(), folder: core.folder.clone(), flags: kept_flags(flags) };
        lock(&self.open).insert((slot.clone(), core.id.clone()), session.clone());
        self.change_state(|s| drop(s.bound.insert(slot, bound)))
    }

    pub fn current_model(&self) -> Option<String> {
        if let Some(saved) = self.saved()
            && let Some(session) = lock(&self.open).get(&(self.slot(), saved.id)).cloned()
            && let Some(model) = session.core().model()
        {
            return Some(model);
        }
        lock(&self.state).model.clone()
    }

    pub fn record_metrics(&self, input_tokens: u64, output_tokens: u64, duration_secs: f64, estimated: bool) {
        lock(&self.stats).record(input_tokens, output_tokens, duration_secs, estimated);
    }

    pub fn performance_json(&self, local_model: Option<&str>) -> Value {
        let stats = lock(&self.stats).clone();
        let active = self.active();
        let (session_name, dir) = match self.saved() {
            Some(saved) => {
                let open = lock(&self.open).get(&(self.slot(), saved.id.clone())).cloned();
                let name = open.and_then(|s| s.core().title()).unwrap_or_else(|| short_id(&saved.id));
                (shorten(&name, 50), home(Some(&saved.folder)))
            }
            None => (if active == LOCAL { "local".into() } else { "none".into() }, "-".into()),
        };
        let model = if active == LOCAL {
            local_model.unwrap_or("none").to_string()
        } else {
            self.current_model().unwrap_or_else(|| "default".into())
        };
        json!({
            "provider": self.active_name(),
            "session": session_name,
            "dir": dir,
            "model": model,
            "input_tokens": stats.input_tokens,
            "output_tokens": stats.output_tokens,
            "total_tokens": stats.input_tokens.saturating_add(stats.output_tokens),
            "elapsed_secs": stats.elapsed_secs,
            "tokens_per_second": stats.tokens_per_second(),
            "requests": stats.requests,
            "estimated": stats.estimated,
        })
    }

    pub fn footer(&self) -> String {
        self.footer_with_metrics(None, 0, 0, 0.0, true)
    }

    pub fn footer_with_metrics(
        &self,
        model_override: Option<&str>,
        input_tokens: u64,
        output_tokens: u64,
        duration_secs: f64,
        estimated: bool,
    ) -> String {
        let active = self.active();
        let mut parts = vec![format!("Provider: {}", self.active_name())];
        if let Some(saved) = self.saved() {
            let session = lock(&self.open).get(&(self.slot(), saved.id.clone())).cloned();
            let name = session.and_then(|s| s.core().title()).unwrap_or_else(|| short_id(&saved.id));
            parts.push(format!("session: {}", shorten(&name, 50)));
            parts.push(format!("dir: {}", home(Some(&saved.folder))));
        } else if active != LOCAL {
            parts.push("no session".into());
        }
        let model = model_override
            .map(str::to_string)
            .or_else(|| self.current_model())
            .unwrap_or_else(|| "default".into());
        parts.push(format!("model: {model}"));
        let total = input_tokens.saturating_add(output_tokens);
        if total > 0 {
            let prefix = if estimated { "~" } else { "" };
            parts.push(format!("tokens: {prefix}{total} ({input_tokens} in / {output_tokens} out)"));
        } else {
            parts.push("tokens: 0".into());
        }
        if duration_secs > 0.0 {
            parts.push(format!("time: {duration_secs:.2}s"));
        }
        format!("\n\n---\n{}", parts.join(" · "))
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

    fn switch_provider(&self, memory: &mut Memory, argument: Option<&str>) -> Result<String> {
        let mut words = split_words(argument.unwrap_or(""))?;
        let folder = take_home(&mut words)?;
        let Some(name) = words.first() else {
            let (active, shown) = (self.active(), self.active_name());
            let lines: Vec<String> = [LOCAL].into_iter().chain(self.names())
                .map(|p| if p == active { format!("- `{p}`{} (active)", &shown[p.len()..]) } else { format!("- `{p}`") }).collect();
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
        let chosen = match folder {
            Some(_) if name == LOCAL => return Err("`--home` is only for agents.".into()),
            Some(folder) => self.chosen_home(&name, &folder)?,
            None => None,
        };
        *memory = Memory::default();
        self.change_state(|s| (s.provider, s.home) = (name.clone(), chosen))?;
        let shown = self.active_name();
        Ok(if name == LOCAL {
            "Provider switched to local. Messages go to the local model again.".into()
        } else if self.saved().is_some() {
            format!("Provider switched to {shown}. Messages go to its bound session.")
        } else {
            format!("Provider switched to {shown}. Send `!start <folder>` or `!sessions`.")
        })
    }

    /// The provider's sessions, with what onipa knows about its own; running ones first.
    async fn sessions(&self) -> Result<Vec<Item>> {
        let mut found = self.provider()?.sessions().await?;
        let active = self.slot();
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
        let mut words = split_words(argument)?;
        let Some(folder) = take_home(&mut words)? else { return self.start_here(memory, words).await };
        let chosen = self.chosen_home(&self.active(), &folder)?;
        let before = lock(&self.state).home.clone();
        if chosen != before {
            *memory = Memory::default();
            self.change_state(|s| s.home = chosen)?;
        }
        let started = self.start_here(memory, words).await;
        if started.is_err() {
            self.change_state(|s| s.home = before)?;
        }
        started
    }

    async fn start_here(&self, memory: &mut Memory, mut words: Vec<String>) -> Result<String> {
        self.must_be_free("start a new one")?;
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
        self.change_state(|s| drop(s.bound.remove(&s.slot())))?;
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
        let actual = core.model().unwrap_or_else(|| name.into());
        let _ = self.change_state(|s| s.model = Some(actual.clone()));
        Ok(format!("Model switched to {actual}."))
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
        let active = self.slot();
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
        let providers: Vec<Arc<dyn Provider>> = lock(&self.providers).drain().map(|(_, provider)| provider).collect();
        futures_util::future::join_all(providers.iter().map(|p| p.close())).await;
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
