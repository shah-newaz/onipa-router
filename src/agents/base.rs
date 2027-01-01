//! What every agent shares: turns, sessions and starting programs.

use crate::backends::lock;
use crate::config::{self, Agent, Config};
use crate::process;
use crate::replies::Image;
use async_trait::async_trait;
use serde_json::Value;
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::timeout;

/// Errors are texts for the user.
pub type Result<T> = std::result::Result<T, String>;

const RESUME_FLAGS: [&str; 5] = ["-c", "--c", "--continue", "-r", "--resume"];
const YOLO_FLAGS: [&str; 2] = ["--yolo", "--dangerously-skip-permissions"];
/// Set by an agent for its own children; a new agent must not think it is one of them.
const INHERITED: [&str; 6] = ["CLAUDECODE", "CLAUDE_CODE", "CLAUDE_AGENT", "CLAUDE_EFFORT", "CLAUDE_PID", "AI_AGENT"];

pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64()
}

pub fn shorten(text: &str, limit: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= limit { text } else { text.chars().take(limit - 1).chain(['…']).collect() }
}

/// The beginning of a text, with its line breaks.
pub fn beginning(text: &str) -> String {
    text.chars().take(1500).collect()
}

pub fn ago(seconds: f64) -> String {
    for (size, unit) in [(86400.0, "d"), (3600.0, "h"), (60.0, "min")] {
        if seconds >= size {
            return format!("{} {unit} ago", (seconds / size) as u64);
        }
    }
    "just now".into()
}

// ---- turns ---------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
pub enum QuestionKind {
    /// Answered with !approve (some text) or !deny (none).
    Approval,
    /// Answered in words.
    Words,
}

/// Something the agent waits for.
struct Question {
    key: String,
    kind: QuestionKind,
    text: String,
    answer: oneshot::Sender<Option<String>>,
}

impl Question {
    fn show(&self) -> String {
        let hint = match self.kind {
            QuestionKind::Approval => "Send `!approve` or `!deny`.",
            QuestionKind::Words => "Send your answer as a normal message.",
        };
        format!("\n\n**The agent needs you:** {}\n\n{hint}", self.text)
    }
}

#[derive(Default)]
struct Progress {
    text: String,
    questions: VecDeque<Question>,
    activity: Option<String>,
    ended: Option<f64>,
}

/// One task of an agent, from the prompt to its last word.
pub struct Turn {
    pub prompt: Option<String>,
    pub started: f64,
    progress: Mutex<Progress>,
    changed: watch::Sender<()>,
}

pub enum Step {
    Text(String),
    /// The agent waits for the user; what to show.
    Question(String),
    Nothing,
    Finished,
}

impl Turn {
    pub fn new(prompt: Option<String>) -> Arc<Self> {
        Arc::new(Self { prompt, started: now(), progress: Mutex::default(), changed: watch::Sender::new(()) })
    }

    fn change<T>(&self, change: impl FnOnce(&mut Progress) -> T) -> T {
        let result = change(&mut lock(&self.progress));
        self.changed.send_replace(());
        result
    }

    pub fn running(&self) -> bool {
        self.ended().is_none()
    }

    pub fn ended(&self) -> Option<f64> {
        lock(&self.progress).ended
    }

    pub fn activity(&self) -> Option<String> {
        lock(&self.progress).activity.clone()
    }

    pub fn text(&self) -> String {
        lock(&self.progress).text.trim().to_string()
    }

    /// Where the text ends now, for `next`.
    pub fn position(&self) -> usize {
        lock(&self.progress).text.len()
    }

    /// The kind and text of the first open question.
    pub fn question(&self) -> Option<(QuestionKind, String)> {
        lock(&self.progress).questions.front().map(|q| (q.kind, q.show()))
    }

    pub fn add(&self, text: &str) {
        if !text.is_empty() {
            self.change(|p| p.text += text);
        }
    }

    pub fn use_tool(&self, name: &str, detail: &str) {
        let activity = if detail.is_empty() { name.to_string() } else { format!("{name}: {}", shorten(detail, 100)) };
        self.change(|p| {
            let gap = if p.text.is_empty() || p.text.ends_with('\n') { "" } else { "\n\n" };
            p.text += &format!("{gap}> {activity}\n\n");
            p.activity = Some(activity);
        });
    }

    /// Ask the user. The receiver fails if the question is withdrawn or the turn ends.
    pub fn ask(&self, key: &str, kind: QuestionKind, text: String) -> oneshot::Receiver<Option<String>> {
        let (answer, receiver) = oneshot::channel();
        self.change(|p| p.questions.push_back(Question { key: key.into(), kind, text, answer }));
        receiver
    }

    pub fn withdraw(&self, key: &str) {
        self.change(|p| p.questions.retain(|q| q.key != key));
    }

    /// Answer the first open question.
    pub fn answer(&self, value: Option<String>) -> bool {
        let question = self.change(|p| p.questions.pop_front());
        question.is_some_and(|q| q.answer.send(value).is_ok())
    }

    pub fn finish(&self, note: Option<String>) {
        self.change(|p| {
            if p.ended.is_some() {
                return;
            }
            if let Some(note) = note {
                let gap = if p.text.is_empty() { "" } else { "\n\n" };
                p.text += &format!("{gap}{note}");
            }
            p.ended = Some(now());
            p.questions.clear();
        });
    }

    /// Wait for more text after `position`, or for the agent to finish or ask something.
    pub async fn next(&self, position: &mut usize, wait: Duration) -> Step {
        let deadline = Instant::now() + wait;
        let mut changed = self.changed.subscribe();
        loop {
            {
                let progress = lock(&self.progress);
                if progress.text.len() > *position {
                    let new = progress.text[*position..].to_string();
                    *position = progress.text.len();
                    return Step::Text(new);
                }
                if let Some(question) = progress.questions.front() {
                    return Step::Question(question.show());
                }
                if progress.ended.is_some() {
                    return Step::Finished;
                }
            }
            if timeout(deadline.saturating_duration_since(Instant::now()), changed.changed()).await.is_err() {
                return Step::Nothing;
            }
        }
    }

    /// Wait until the turn ends; false if it still runs after that time.
    pub async fn wait_end(&self, wait: Duration) -> bool {
        let mut changed = self.changed.subscribe();
        let _ = timeout(wait, async { while self.running() && changed.changed().await.is_ok() {} }).await;
        !self.running()
    }
}

// ---- sessions ------------------------------------------------------------

/// A session as listed by an agent.
#[derive(Clone, Default)]
pub struct Item {
    pub id: String,
    pub title: Option<String>,
    pub folder: Option<String>,
    /// The last message, shortened.
    pub last: Option<String>,
    /// "saved" if nothing runs it.
    pub status: String,
    pub updated: f64,
    pub open_elsewhere: bool,
    pub mine: bool,
    pub pid: Option<i32>,
    pub interactive: bool,
}

impl Item {
    pub fn is_saved(&self) -> bool {
        self.status == "saved"
    }
}

#[derive(Default)]
pub struct Details {
    pub title: Option<String>,
    pub model: Option<String>,
    /// What it was doing before onipa joined.
    pub context: Option<String>,
    /// Name and description of the models this session can use, if it knows them.
    pub models: Vec<(String, String)>,
    pub turn: Option<Arc<Turn>>,
    pub ended: bool,
}

/// What onipa knows about any session it can send prompts to.
pub struct Core {
    pub id: String,
    pub folder: String,
    details: Mutex<Details>,
}

impl Core {
    pub fn new(id: &str, folder: &str, details: Details) -> Self {
        Self { id: id.into(), folder: folder.into(), details: Mutex::new(details) }
    }

    /// Read or change the details. Must not be called again inside `action`.
    pub fn details<T>(&self, action: impl FnOnce(&mut Details) -> T) -> T {
        action(&mut lock(&self.details))
    }

    pub fn alive(&self) -> bool {
        !self.details(|d| d.ended)
    }

    pub fn title(&self) -> Option<String> {
        self.details(|d| d.title.clone())
    }

    pub fn model(&self) -> Option<String> {
        self.details(|d| d.model.clone())
    }

    pub fn last_turn(&self) -> Option<Arc<Turn>> {
        self.details(|d| d.turn.clone())
    }

    pub fn running_turn(&self) -> Option<Arc<Turn>> {
        self.last_turn().filter(|t| t.running())
    }

    /// The running turn; one that another program started also counts.
    pub fn active_turn(&self) -> Arc<Turn> {
        self.details(|d| match &d.turn {
            Some(turn) if turn.running() => turn.clone(),
            _ => d.turn.insert(Turn::new(None)).clone(),
        })
    }

    /// The program ended or the connection is gone.
    pub fn end(&self, note: &str) {
        self.details(|d| d.ended = true);
        if let Some(turn) = self.running_turn() {
            turn.finish(Some(note.into()));
        }
    }
}

#[async_trait]
pub trait Session: Send + Sync {
    fn core(&self) -> &Core;

    /// Whether the agent takes a message in the middle of its work.
    fn can_steer(&self) -> bool {
        true
    }

    async fn send(&self, text: &str, images: &[Image]) -> Result<()>;
    async fn interrupt(&self) -> Result<()>;
    async fn set_model(&self, name: &str) -> Result<()>;

    /// Usage of this session, if the agent shows it per session.
    async fn usage(&self) -> Result<Option<String>> {
        Ok(None)
    }

    /// Stop the session; the conversation stays saved.
    async fn close(&self);
}

/// Send a prompt. Returns the turn, and how much of it the user already saw.
pub async fn prompt(session: &dyn Session, text: &str, images: &[Image]) -> Result<(Arc<Turn>, usize)> {
    let core = session.core();
    if let Some(turn) = core.running_turn() {
        if turn.prompt.as_deref() == Some(text) {
            return Ok((turn, 0)); // a client that timed out and sent it again
        }
        if !session.can_steer() {
            return Err("The agent is still working and cannot take another message now. \
                        Use !status to follow it or !stop to stop it.".into());
        }
        let position = turn.position();
        session.send(text, images).await?;
        return Ok((turn, position));
    }
    let turn = Turn::new(Some(text.into()));
    core.details(|d| {
        d.title.get_or_insert_with(|| shorten(text, 60));
        d.turn = Some(turn.clone());
    });
    if let Err(problem) = session.send(text, images).await {
        turn.finish(None);
        return Err(problem);
    }
    Ok((turn, 0))
}

#[async_trait]
pub trait Provider: Send + Sync {
    fn label(&self) -> &'static str;
    fn home(&self) -> &Path;
    async fn sessions(&self) -> Result<Vec<Item>>;

    /// The most recent session of a folder.
    async fn latest(&self, folder: &str) -> Result<Option<Item>> {
        let here = self.sessions().await?.into_iter().filter(|s| s.folder.as_deref().is_some_and(|f| same_folder(f, folder)));
        Ok(here.max_by(|a, b| a.updated.total_cmp(&b.updated)))
    }

    async fn start(&self, folder: &str, flags: &[String]) -> Result<Arc<dyn Session>>;
    async fn resume(&self, item: &Item, flags: &[String]) -> Result<Arc<dyn Session>>;

    /// Close the program that has a session open, so that onipa can continue it.
    async fn take_over(&self, _item: &Item) -> Result<()> {
        Err("This session cannot be taken over.".into())
    }

    /// Name and description of every model.
    async fn models(&self) -> Result<Vec<(String, String)>>;
    async fn usage(&self) -> Result<String>;

    /// Stop what is left after onipa closed its own sessions.
    async fn shutdown(&self, others: &[Item]) -> Result<()> {
        for item in others {
            self.take_over(item).await?;
        }
        Ok(())
    }

    /// Onipa itself is stopping.
    async fn close(&self) {}
}

// ---- flags ---------------------------------------------------------------

/// The flags onipa handles itself, and the others.
#[derive(Debug, Default, PartialEq)]
pub struct Flags {
    pub resume: bool,
    pub session: Option<String>,
    pub yolo: bool,
    pub others: Vec<String>,
}

pub fn split_flags(flags: &[String]) -> Flags {
    let mut found = Flags::default();
    let mut flags = flags.iter().peekable();
    while let Some(flag) = flags.next() {
        let (name, value) = flag.split_once('=').map_or((flag.as_str(), None), |(n, v)| (n, Some(v)));
        if RESUME_FLAGS.contains(&name) {
            found.resume = true;
            if let Some(id) = value.or_else(|| flags.next_if(|f| !f.starts_with('-')).map(String::as_str)) {
                found.session = Some(id.into());
            }
        } else if YOLO_FLAGS.contains(&flag.as_str()) {
            found.yolo = true;
        } else {
            found.others.push(flag.clone());
        }
    }
    found
}

/// Read `--name value` pairs. `allowed` maps every accepted flag to its key.
pub fn take_values(flags: &[String], allowed: &[(&str, &'static str)]) -> Result<HashMap<&'static str, String>> {
    let mut values = HashMap::new();
    let mut flags = flags.iter();
    while let Some(flag) = flags.next() {
        let (name, value) = flag.split_once('=').map_or((flag.as_str(), None), |(n, v)| (n, Some(v)));
        let Some((_, key)) = allowed.iter().find(|(n, _)| *n == name) else {
            let known: BTreeSet<&str> = allowed.iter().map(|(n, _)| *n).chain(["--continue"]).chain(YOLO_FLAGS).collect();
            let known = known.into_iter().collect::<Vec<_>>().join(", ");
            return Err(format!("`{}` is not supported here. Supported: {known}", shorten(name, 40)));
        };
        let value = value.or_else(|| flags.next().map(String::as_str)).ok_or(format!("`{name}` needs a value."))?;
        values.insert(*key, value.to_string());
    }
    Ok(values)
}

/// Split an argument like a shell does. Phones turn "--" into a dash and quotes into curly ones.
pub fn split_words(text: &str) -> Result<Vec<String>> {
    let dash = regex::Regex::new(r"(^|\s)[—–](\w)").expect("valid pattern");
    let text = dash.replace_all(text, "$1--$2").replace(['“', '”'], "\"");
    shell_words::split(&text).map_err(|_| "The quotes in that command do not match.".into())
}

pub fn real_folder(folder: &str) -> PathBuf {
    let path = if folder == "~" || folder.starts_with("~/") { config::expand_path(folder) } else { folder.into() };
    path.canonicalize().unwrap_or(path)
}

fn same_folder(a: &str, b: &str) -> bool {
    real_folder(a) == real_folder(b)
}

// ---- programs ------------------------------------------------------------

/// Starts an agent's program with the settings from config.yml.
#[derive(Clone)]
pub struct Launcher {
    pub label: &'static str,
    command: String,
    settings: Agent,
    path: String,
    home_setting: HomeSetting,
    pub home: PathBuf,
}

/// How an agent is told to use another home than its default one.
#[derive(Clone, Copy)]
pub enum HomeSetting {
    Variable(&'static str),
    Flag(&'static str),
}

/// A home as a clean path. Antigravity's is the folder around `antigravity-cli`.
pub fn home_folder(text: &str) -> PathBuf {
    let path: PathBuf = config::expand_path(text).components().collect();
    if path.ends_with("antigravity-cli") { path.parent().map(Path::to_path_buf).unwrap_or(path) } else { path }
}

/// Remove `--home <folder>` from the words of a command.
pub fn take_home(words: &mut Vec<String>) -> Result<Option<String>> {
    let Some(at) = words.iter().position(|w| w == "--home" || w.starts_with("--home=")) else { return Ok(None) };
    let flag = words.remove(at);
    let folder = match flag.split_once('=') {
        Some((_, folder)) => folder.to_string(),
        None if at < words.len() => words.remove(at),
        None => String::new(),
    };
    if folder.is_empty() || folder.starts_with('-') {
        return Err("`--home` needs a folder, for example `--home ~/.claude-work`.".into());
    }
    Ok(Some(folder))
}

impl Launcher {
    pub fn new(label: &'static str, name: &str, default: &str, home_setting: HomeSetting, settings: &Agent, config: &Config) -> Self {
        let command = settings.command.clone().unwrap_or_else(|| name.into());
        let variable = match home_setting {
            HomeSetting::Variable(name) => settings.env.get(name).and_then(|v| v.as_ref()).map(config::EnvValue::text),
            HomeSetting::Flag(_) => None,
        };
        let home = home_folder(settings.home.as_deref().or(variable.as_deref()).unwrap_or(default));
        let mut settings = settings.clone();
        // The default home is never named: Claude uses another sign-in when it is.
        settings.home = (home != home_folder(default)).then(|| home.to_string_lossy().into_owned());
        Self { label, command, settings, path: config.search_path(), home_setting, home }
    }

    pub fn has_default_home(&self) -> bool {
        self.settings.home.is_none()
    }

    fn command(&self, arguments: &[String], folder: Option<&Path>) -> Result<std::process::Command> {
        let mut command = config::prepare(&self.command, None, &self.settings.env, &self.path)
            .map_err(|e| format!("{} cannot be started: {e}. Check it with onipa --config.", self.label))?;
        for (name, _) in std::env::vars_os() {
            let text = name.to_string_lossy();
            if INHERITED.iter().any(|i| text.starts_with(i)) && !self.settings.env.contains_key(&*text) {
                command.env_remove(&name);
            }
        }
        if let Some(folder) = folder {
            command.current_dir(folder);
        }
        match (self.home_setting, &self.settings.home) {
            (HomeSetting::Variable(name), Some(home)) => drop(command.env(name, home)),
            (HomeSetting::Variable(name), None) => drop(command.env_remove(name)),
            (HomeSetting::Flag(name), Some(home)) => drop(command.arg(format!("{name}={home}"))),
            (HomeSetting::Flag(_), None) => {}
        }
        command.args(arguments);
        Ok(command)
    }

    /// Run to the end. Returns success, output and error output.
    pub async fn run(&self, arguments: &[&str], seconds: u64) -> Result<(bool, String, String)> {
        let arguments: Vec<String> = arguments.iter().map(|a| a.to_string()).collect();
        let mut command = tokio::process::Command::from(self.command(&arguments, None)?);
        let output = command.stdin(Stdio::null()).kill_on_drop(true).output();
        let output = timeout(Duration::from_secs(seconds), output).await
            .map_err(|_| format!("{} did not answer within {seconds} s.", self.label))?
            .map_err(|e| format!("{} cannot be started: {e}", self.label))?;
        let colors = regex::Regex::new(r"\x1b\[[0-9;?]*[A-Za-z]").expect("valid pattern");
        let text = |bytes: &[u8]| colors.replace_all(&String::from_utf8_lossy(bytes), "").trim().to_string();
        Ok((output.status.success(), text(&output.stdout), text(&output.stderr)))
    }
}

/// A running program that exchanges one JSON message per line.
pub struct Program {
    label: &'static str,
    input: Mutex<Option<mpsc::UnboundedSender<String>>>,
    errors: Arc<Mutex<Option<String>>>,
    group: i32,
    exited: watch::Receiver<bool>,
}

impl Program {
    /// `on_message` gets every message in order. `on_end` runs once the program has exited.
    pub fn start(
        launcher: &Launcher, arguments: &[String], folder: &Path,
        on_message: impl Fn(Value) + Send + 'static, on_end: impl FnOnce() + Send + 'static,
    ) -> Result<Self> {
        let mut command = launcher.command(arguments, Some(folder))?;
        process::own_group(&mut command).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let problem = |e: std::io::Error| format!("{} cannot be started: {e}", launcher.label);
        let mut child = tokio::process::Command::from(command).spawn().map_err(problem)?;
        let (Some(mut stdin), Some(stdout), Some(stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take()) else {
            return Err(format!("{} cannot be started.", launcher.label));
        };
        let (input, mut lines) = mpsc::unbounded_channel::<String>();
        tokio::spawn(async move {
            while let Some(line) = lines.recv().await {
                if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
                    break;
                }
            }
        });
        let errors = Arc::new(Mutex::new(None));
        let last_error = errors.clone();
        let reading_errors = tokio::spawn(async move {
            let mut reader = BufReader::new(stderr);
            let mut line = Vec::new();
            while reader.read_until(b'\n', &mut line).await.is_ok_and(|size| size > 0) {
                let text = shorten(&String::from_utf8_lossy(&line), 300);
                if !text.is_empty() {
                    *lock(&last_error) = Some(text);
                }
                line.clear();
            }
        });
        let group = child.id().unwrap_or(0) as i32;
        let (exit, exited) = watch::channel(false);
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut line = Vec::new();
            while reader.read_until(b'\n', &mut line).await.is_ok_and(|size| size > 0) {
                if let Ok(message) = serde_json::from_slice::<Value>(&line)
                    && message.is_object() {
                        on_message(message);
                    }
                line.clear();
            }
            let _ = child.wait().await;
            // Let the last error line arrive; a child of the program may keep the pipe open.
            let _ = timeout(Duration::from_millis(200), reading_errors).await;
            on_end();
            exit.send_replace(true);
        });
        Ok(Self { label: launcher.label, input: Mutex::new(Some(input)), errors, group, exited })
    }

    pub fn write(&self, message: &Value) -> Result<()> {
        let sent = lock(&self.input).as_ref().is_some_and(|input| input.send(format!("{message}\n")).is_ok());
        if sent && !*self.exited.borrow() {
            return Ok(());
        }
        Err(format!("The {} session has ended. Send !start or !bind.", self.label))
    }

    pub fn why_it_stopped(&self) -> String {
        format!("{} stopped: {}", self.label, lock(&self.errors).as_deref().unwrap_or("no reason given"))
    }

    /// End the program with everything it started.
    pub async fn stop(&self) {
        lock(&self.input).take();
        let mut exited = self.exited.clone();
        for (signal, seconds) in [(process::SIGTERM, 8), (process::SIGKILL, 3)] {
            if *exited.borrow() {
                return;
            }
            process::signal_group(self.group, signal);
            if timeout(Duration::from_secs(seconds), exited.wait_for(|e| *e)).await.is_ok() {
                return;
            }
        }
    }
}

/// End someone else's program, but only if it is still the expected one.
pub async fn end_process(pid: i32, expected: &str) -> Result<()> {
    let is_there = || process::describe(pid, "command").contains(expected);
    if !is_there() {
        return Ok(());
    }
    process::signal_process(pid, process::SIGTERM);
    let deadline = Instant::now() + Duration::from_secs(15);
    while is_there() {
        if Instant::now() > deadline {
            return Err("The other program did not close. Close it yourself, then bind again.".into());
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    Ok(())
}

/// Requests that wait for their answer.
#[derive(Default)]
pub struct Calls {
    count: AtomicU64,
    waiting: Mutex<HashMap<u64, oneshot::Sender<Value>>>,
}

pub enum NoAnswer {
    Late,
    Closed,
}

impl Calls {
    pub fn number(&self) -> u64 {
        self.count.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Send a request with `write` and wait for its answer.
    pub async fn call(&self, write: impl FnOnce(u64) -> Result<()>, seconds: u64) -> Result<std::result::Result<Value, NoAnswer>> {
        let key = self.number();
        let (sender, answer) = oneshot::channel();
        lock(&self.waiting).insert(key, sender);
        if let Err(problem) = write(key) {
            lock(&self.waiting).remove(&key);
            return Err(problem);
        }
        let answer = timeout(Duration::from_secs(seconds), answer).await;
        lock(&self.waiting).remove(&key);
        Ok(match answer {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(_)) => Err(NoAnswer::Closed),
            Err(_) => Err(NoAnswer::Late),
        })
    }

    pub fn settle(&self, key: Option<u64>, answer: Value) {
        if let Some(sender) = key.and_then(|key| lock(&self.waiting).remove(&key)) {
            let _ = sender.send(answer);
        }
    }

    /// Nothing will answer any more.
    pub fn close(&self) {
        lock(&self.waiting).clear();
    }
}

/// A list of choices, and the choice that a number stands for.
pub fn numbered(choices: &[String]) -> String {
    choices.iter().enumerate().map(|(i, choice)| format!("\n{}. {choice}", i + 1)).collect()
}

pub fn pick(answer: String, choices: &[String]) -> String {
    let number = answer.trim().parse::<usize>().ok();
    number.and_then(|n| choices.get(n.checked_sub(1)?)).cloned().unwrap_or(answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<String> {
        split_words(text).unwrap()
    }

    #[test]
    fn flags_are_split() {
        let found = split_flags(&words("—yolo -c abc --model x --resume=id2"));
        assert_eq!(found, Flags { resume: true, session: Some("id2".into()), yolo: true, others: words("--model x") });
        assert_eq!(split_flags(&words("-c --model=x")).session, None);
        let allowed = [("-m", "model"), ("--model", "model")];
        assert_eq!(take_values(&words("--model=x"), &allowed).unwrap()["model"], "x");
        assert!(take_values(&words("--model"), &allowed).unwrap_err().contains("needs a value"));
        assert!(take_values(&words("--nope 1"), &allowed).unwrap_err().contains("--yolo"));
        assert_eq!(words("“~/my app” –c"), ["~/my app", "--c"]);
        assert!(split_words("\"x").is_err());
    }

    #[test]
    fn homes_are_read() {
        let mut found = words("claude —home “/a b/c/” -c");
        assert_eq!(take_home(&mut found).unwrap().as_deref(), Some("/a b/c/"));
        assert_eq!(found, ["claude", "-c"]);
        assert_eq!(take_home(&mut words("x --home=/y")).unwrap().as_deref(), Some("/y"));
        assert_eq!(take_home(&mut words("x --yolo")), Ok(None));
        assert!(take_home(&mut words("x --home")).is_err() && take_home(&mut words("x --home --yolo")).is_err());
        assert_eq!(home_folder("/a b/c/"), Path::new("/a b/c"));
        assert_eq!(home_folder("~/.gemini/antigravity-cli"), home_folder("~/.gemini"));
    }

    #[test]
    fn homes_reach_the_program() {
        let config = Config::parse("agents: {claude: {command: /bin/echo, data: ~/.other, env: {CLAUDE_CONFIG_DIR: /old}}}").unwrap();
        let variable = HomeSetting::Variable("CLAUDE_CONFIG_DIR");
        let named = |home: Option<&str>, how| {
            let mut settings = config.agents["claude"].clone();
            settings.home = home.map(Into::into).or(settings.home);
            Launcher::new("Claude Code", "claude", "~/.claude", how, &settings, &config).command(&["x".into()], None).unwrap()
        };
        let value = |command: &std::process::Command| {
            command.get_envs().find(|(k, _)| *k == "CLAUDE_CONFIG_DIR").and_then(|(_, v)| v.map(PathBuf::from))
        };
        assert_eq!(value(&named(None, variable)), Some(home_folder("~/.other")));
        assert_eq!(value(&named(Some("/new"), variable)), Some("/new".into()));
        assert_eq!(value(&named(Some("~/.claude/"), variable)), None);
        let flag = named(Some("/new"), HomeSetting::Flag("--gemini_dir"));
        assert!(flag.get_args().eq(["--gemini_dir=/new", "x"]));
    }

    #[tokio::test]
    async fn turns_stream_questions_and_text() {
        let (turn, mut at, wait) = (Turn::new(None), 0, Duration::from_millis(20));
        assert!(matches!(turn.next(&mut at, wait).await, Step::Nothing));
        turn.add("héllo");
        turn.use_tool("Bash", "ls  -l");
        assert!(matches!(turn.next(&mut at, wait).await, Step::Text(t) if t == "héllo\n\n> Bash: ls -l\n\n"));
        let answer = turn.ask("k", QuestionKind::Words, "which?".into());
        assert!(matches!(turn.next(&mut at, wait).await, Step::Question(t) if t.contains("which?")));
        assert!(turn.answer(Some("2".into())));
        assert_eq!(pick(answer.await.unwrap().unwrap(), &["a".into(), "b".into()]), "b");
        let withdrawn = turn.ask("k", QuestionKind::Approval, "may I?".into());
        turn.finish(Some("Stopped.".into()));
        assert!(withdrawn.await.is_err() && turn.wait_end(wait).await && !turn.answer(None));
        assert!(matches!(turn.next(&mut at, wait).await, Step::Text(t) if t == "\n\nStopped."));
        assert!(matches!(turn.next(&mut at, wait).await, Step::Finished));
    }
}
