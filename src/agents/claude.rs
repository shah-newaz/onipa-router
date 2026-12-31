//! Claude Code: one `claude -p` process per session, driven over its JSON stream.

use super::base::*;
use crate::config::{Agent, Config};
use crate::paths;
use crate::replies::Image;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, UNIX_EPOCH};

const STREAM: [&str; 9] = ["-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose",
    "--include-partial-messages", "--permission-prompt-tool", "stdio"];
const OWNED: [&str; 15] = ["-p", "--print", "--input-format", "--output-format", "--permission-prompt-tool", "--bg",
    "--background", "--session-id", "--tmux", "--desktop", "--cloud", "--teleport", "--permission-prompts",
    "--no-session-persistence", "--fork-session"];
const RECENT: usize = 12;

fn string(value: &Value) -> Option<String> {
    value.as_str().filter(|t| !t.is_empty()).map(str::to_string)
}

fn tool_detail(input: &Value) -> String {
    let keys = ["command", "file_path", "path", "pattern", "url", "query", "description", "prompt"];
    keys.iter().find_map(|key| string(&input[*key])).unwrap_or_default()
}

struct ClaudeSession {
    core: Core,
    program: OnceLock<Program>,
    calls: Calls,
    /// Text of the current message already arrived piece by piece.
    streamed: AtomicBool,
    stopping: AtomicBool,
    myself: Weak<Self>,
}

impl ClaudeSession {
    async fn open(launcher: &Launcher, core: Core, arguments: Vec<String>) -> Result<Arc<Self>> {
        let folder = PathBuf::from(&core.folder);
        let session = Arc::new_cyclic(|myself| Self {
            core, program: OnceLock::new(), calls: Calls::default(), streamed: false.into(), stopping: false.into(),
            myself: myself.clone(),
        });
        let arguments: Vec<String> = STREAM.iter().map(|s| s.to_string()).chain(arguments).collect();
        let (reading, ending) = (session.clone(), session.clone());
        let program = Program::start(launcher, &arguments, &folder, move |m| reading.handle(&m), move || {
            ending.calls.close();
            ending.core.end("Claude stopped before it finished.");
        })?;
        let _ = session.program.set(program);
        match session.control(json!({"subtype": "initialize"}), 60).await {
            Ok(details) => {
                let models = details["models"].as_array().into_iter().flatten().filter_map(|m| {
                    let about = string(&m["description"]).or(string(&m["displayName"])).unwrap_or_default();
                    Some((string(&m["value"])?, about))
                }).collect();
                session.core.details(|d| d.models = models);
                Ok(session)
            }
            Err(problem) => {
                session.close().await;
                Err(problem)
            }
        }
    }

    fn write(&self, message: &Value) -> Result<()> {
        self.program.get().ok_or("Claude is not running.")?.write(message)
    }

    async fn control(&self, request: Value, seconds: u64) -> Result<Value> {
        let write = |key| self.write(&json!({"type": "control_request", "request_id": format!("onipa-{key}"), "request": request}));
        match self.calls.call(write, seconds).await? {
            Ok(answer) if answer["subtype"] == "error" => {
                Err(format!("Claude refused: {}", shorten(answer["error"].as_str().unwrap_or(""), 300)))
            }
            Ok(answer) => Ok(answer["response"].clone()),
            Err(NoAnswer::Late) => Err("Claude did not answer in time.".into()),
            Err(NoAnswer::Closed) => Err(self.program.get().map_or_else(String::new, Program::why_it_stopped)),
        }
    }

    fn handle(&self, data: &Value) {
        match data["type"].as_str().unwrap_or("") {
            "control_response" => {
                let answer = &data["response"];
                let key = answer["request_id"].as_str().and_then(|k| k.strip_prefix("onipa-")?.parse().ok());
                self.calls.settle(key, answer.clone());
            }
            "control_request" => self.question(data["request_id"].as_str().unwrap_or(""), &data["request"]),
            "control_cancel_request" => {
                if let Some(turn) = self.core.last_turn() {
                    turn.withdraw(data["request_id"].as_str().unwrap_or(""));
                }
            }
            "system" if data["subtype"] == "init" => {
                if let Some(model) = string(&data["model"]) {
                    self.core.details(|d| d.model = Some(model));
                }
            }
            _ if data["parent_tool_use_id"].is_string() => {} // a subagent's own words
            "stream_event" => {
                let delta = &data["event"]["delta"];
                if delta["type"] == "text_delta" {
                    self.streamed.store(true, Ordering::Relaxed);
                    self.core.active_turn().add(delta["text"].as_str().unwrap_or(""));
                }
            }
            "assistant" => {
                for block in data["message"]["content"].as_array().into_iter().flatten() {
                    if block["type"] == "text" {
                        let turn = self.core.active_turn();
                        if !self.streamed.swap(false, Ordering::Relaxed) {
                            turn.add(block["text"].as_str().unwrap_or(""));
                        }
                        turn.add("\n\n");
                    } else if block["type"] == "tool_use" {
                        let name = block["name"].as_str().unwrap_or("tool");
                        self.core.active_turn().use_tool(name, &tool_detail(&block["input"]));
                    }
                }
            }
            "result" => {
                let Some(turn) = self.core.running_turn() else { return };
                self.streamed.store(false, Ordering::Relaxed);
                let failed = data["is_error"] == true || data["subtype"] != "success";
                turn.finish(if self.stopping.swap(false, Ordering::Relaxed) {
                    Some("Stopped.".into())
                } else if failed {
                    let reason = string(&data["result"]).or(string(&data["subtype"])).unwrap_or_default();
                    Some(format!("Claude reported a problem: {}", shorten(&reason, 500)))
                } else {
                    None
                });
            }
            _ => {}
        }
    }

    /// Claude asks for a permission, or has questions for the user.
    fn question(&self, key: &str, request: &Value) {
        let Some(session) = self.myself.upgrade() else { return };
        let (key, input) = (key.to_string(), request["input"].clone());
        if request["subtype"] != "can_use_tool" {
            let refusal = json!({"subtype": "error", "request_id": key, "error": "not supported"});
            let _ = self.write(&json!({"type": "control_response", "response": refusal}));
            return;
        }
        let turn = self.core.active_turn();
        let name = request["tool_name"].as_str().unwrap_or("a tool");
        let questions = input["questions"].as_array().filter(|q| name == "AskUserQuestion" && !q.is_empty()).cloned();
        let detail = string(&input["plan"]).unwrap_or_else(|| tool_detail(&input));
        // Asked before the task starts, so that the reply that is being streamed sees it.
        let approval = questions.is_none().then(|| {
            turn.ask(&key, QuestionKind::Approval, format!("allow **{name}**?\n\n```\n{}\n```", beginning(&detail)))
        });
        tokio::spawn(async move {
            let response = if let Some(approval) = approval {
                match approval.await {
                    Err(_) => return,
                    Ok(Some(_)) => json!({"behavior": "allow", "updatedInput": input}),
                    Ok(None) => json!({"behavior": "deny", "message": "The user denied this."}),
                }
            } else {
                let mut answers = json!({});
                for item in questions.into_iter().flatten() {
                    let question = item["question"].as_str().unwrap_or("");
                    let labels: Vec<String> = item["options"].as_array().into_iter().flatten()
                        .map(|o| o["label"].as_str().unwrap_or("").to_string()).collect();
                    match turn.ask(&key, QuestionKind::Words, format!("{question}{}", numbered(&labels))).await {
                        Err(_) => return,
                        Ok(Some(answer)) => answers[question] = pick(answer, &labels).into(),
                        Ok(None) => {
                            answers = Value::Null;
                            break;
                        }
                    }
                }
                if answers.is_null() {
                    json!({"behavior": "deny", "message": "The user did not answer."})
                } else {
                    let mut input = input;
                    input["answers"] = answers;
                    json!({"behavior": "allow", "updatedInput": input})
                }
            };
            let answer = json!({"subtype": "success", "request_id": key, "response": response});
            let _ = session.write(&json!({"type": "control_response", "response": answer}));
        });
    }
}

#[async_trait]
impl Session for ClaudeSession {
    fn core(&self) -> &Core {
        &self.core
    }

    async fn send(&self, text: &str, images: &[Image]) -> Result<()> {
        let mut content = Vec::new();
        if !text.is_empty() {
            content.push(json!({"type": "text", "text": text}));
        }
        content.extend(images.iter().map(|image| json!({"type": "image", "source": {
            "type": "base64", "media_type": image.media_type, "data": image.data}})));
        self.write(&json!({"type": "user", "message": {"role": "user", "content": content}}))
    }

    async fn interrupt(&self) -> Result<()> {
        self.stopping.store(true, Ordering::Relaxed);
        self.control(json!({"subtype": "interrupt"}), 20).await.map(drop)
    }

    async fn set_model(&self, name: &str) -> Result<()> {
        let answer = self.control(json!({"subtype": "set_model", "model": name}), 20).await?;
        let model = string(&answer["model"]).unwrap_or_else(|| name.into());
        self.core.details(|d| d.model = Some(model));
        Ok(())
    }

    async fn close(&self) {
        self.core.details(|d| d.ended = true);
        if let Some(program) = self.program.get() {
            program.stop().await;
        }
    }
}

pub struct Claude {
    launcher: Launcher,
    projects: PathBuf,
}

/// Folder, title and latest activity of a saved conversation.
#[derive(Default)]
struct Saved {
    folder: Option<String>,
    title: Option<String>,
    last: Option<String>,
}

fn describe(path: &Path) -> Saved {
    const PART: u64 = 200_000;
    let mut data = Vec::new();
    let read = || -> std::io::Result<()> {
        let mut file = std::fs::File::open(path)?;
        let size = file.metadata()?.len();
        file.by_ref().take(PART).read_to_end(&mut data)?;
        if size > PART {
            data.push(b'\n');
            file.seek(SeekFrom::Start(PART.max(size.saturating_sub(PART))))?;
            file.read_to_end(&mut data)?;
        }
        Ok(())
    };
    let _ = { let mut read = read; read() };
    let (mut found, mut first) = (Saved::default(), None);
    for line in data.split(|b| *b == b'\n') {
        let Ok(entry) = serde_json::from_slice::<Value>(line) else { continue };
        found.folder = found.folder.or_else(|| string(&entry["cwd"]));
        found.title = string(&entry["customTitle"]).or(string(&entry["aiTitle"])).or(found.title);
        if entry["isSidechain"] == true || entry["isMeta"] == true {
            continue;
        }
        let content = &entry["message"]["content"];
        let blocks = content.as_array().into_iter().flatten().filter(|b| b["type"] == "text").map(|b| &b["text"]);
        for text in std::iter::once(content).chain(blocks).filter_map(string) {
            if entry["type"] == "user" && !text.starts_with(['<', '[']) {
                found.last = Some(format!("You: {}", shorten(&text, 300)));
                first.get_or_insert(text);
            } else if entry["type"] == "assistant" {
                found.last = Some(format!("Claude: {}", shorten(&text, 300)));
            }
        }
    }
    found.title = found.title.or(first.map(|f| shorten(&f, 60)));
    found
}

fn modified(path: &Path) -> f64 {
    let time = path.metadata().and_then(|m| m.modified()).ok();
    time.and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0.0, |d| d.as_secs_f64())
}

/// Saved conversations in a folder: (id, file, last change).
fn conversations(folder: &Path) -> Vec<(String, PathBuf, f64)> {
    let entries = std::fs::read_dir(folder).into_iter().flatten().flatten().map(|e| e.path());
    entries.filter(|p| p.extension().is_some_and(|e| e == "jsonl")).filter_map(|path| {
        let id = path.file_stem()?.to_str()?.to_string();
        let changed = modified(&path);
        uuid::Uuid::parse_str(&id).ok().map(|_| (id, path, changed))
    }).collect()
}

impl Claude {
    pub fn new(settings: &Agent, config: &Config) -> Self {
        let launcher = Launcher::new("Claude Code", "claude", "~/.claude", HomeSetting::Variable("CLAUDE_CONFIG_DIR"), settings, config);
        let projects = launcher.home.join("projects");
        Self { launcher, projects }
    }

    async fn open(&self, id: &str, folder: &str, details: Details, first: [&str; 2], flags: &[String]) -> Result<Arc<dyn Session>> {
        let flags = split_flags(flags);
        if let Some(flag) = flags.others.iter().find(|f| OWNED.contains(&f.split('=').next().unwrap_or(f))) {
            return Err(format!("`{}` cannot be used here: onipa controls it.", shorten(flag, 40)));
        }
        let mut arguments: Vec<String> = first.iter().map(|a| a.to_string()).chain(flags.others).collect();
        if flags.yolo {
            arguments.push("--dangerously-skip-permissions".into());
        }
        Ok(ClaudeSession::open(&self.launcher, Core::new(id, folder, details), arguments).await?)
    }

    /// A short-lived process for questions that need no session.
    async fn helper(&self) -> Result<Arc<ClaudeSession>> {
        let core = Core::new("", &paths::home().to_string_lossy(), Details::default());
        ClaudeSession::open(&self.launcher, core, vec!["--no-session-persistence".into()]).await
    }
}

async fn ask_usage(helper: &ClaudeSession) -> Result<String> {
    let mut text = String::new();
    for _ in 0..3 {
        let (turn, _) = prompt(helper, "/usage", &[]).await?;
        let ended = turn.wait_end(Duration::from_secs(20)).await;
        text = turn.text();
        if !ended || !text.starts_with("Estimated cost") {
            break;
        }
        tokio::time::sleep(Duration::from_secs(2)).await; // the limits were not loaded yet
    }
    Ok(if text.is_empty() { "Claude returned no usage details.".into() } else { text })
}

#[async_trait]
impl Provider for Claude {
    fn label(&self) -> &'static str {
        self.launcher.label
    }

    fn home(&self) -> &Path {
        &self.launcher.home
    }

    async fn sessions(&self) -> Result<Vec<Item>> {
        let (worked, output, _) = self.launcher.run(&["agents", "--json"], 60).await?;
        let listed = output.find('[').filter(|_| worked).and_then(|at| serde_json::from_str::<Value>(&output[at..]).ok());
        let live: Vec<Value> = listed.and_then(|l| l.as_array().cloned()).unwrap_or_default();
        let folders = std::fs::read_dir(&self.projects).into_iter().flatten().flatten();
        let mut files: Vec<_> = folders.flat_map(|f| conversations(&f.path())).collect();
        files.sort_by(|a, b| b.2.total_cmp(&a.2));
        let mut ids: Vec<String> = live.iter().filter_map(|s| string(&s["sessionId"])).collect();
        for (id, _, _) in files.iter().take(RECENT) {
            if !ids.contains(id) {
                ids.push(id.clone());
            }
        }
        let mut files: HashMap<String, (PathBuf, f64)> = files.into_iter().map(|(id, path, time)| (id, (path, time))).collect();
        Ok(ids.into_iter().map(|id| {
            let running = live.iter().find(|s| s["sessionId"] == id.as_str());
            let field = |name: &str| running.and_then(|r| string(&r[name]));
            let file = files.remove(&id);
            let saved = file.as_ref().map(|(path, _)| describe(path)).unwrap_or_default();
            Item {
                folder: field("cwd").or(saved.folder),
                title: field("name").or(saved.title),
                last: saved.last,
                status: if running.is_some() { field("status").unwrap_or("open".into()) } else { "saved".into() },
                updated: file.map_or_else(now, |(_, time)| time),
                open_elsewhere: running.is_some(),
                mine: false,
                pid: running.and_then(|r| r["pid"].as_i64()).map(|p| p as i32),
                interactive: field("kind").as_deref() == Some("interactive"),
                id,
            }
        }).collect())
    }

    async fn latest(&self, folder: &str) -> Result<Option<Item>> {
        // The folder's own list: the general one stops at the newest few sessions.
        let real = real_folder(folder).to_string_lossy().into_owned();
        let name: String = real.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
        let newest = conversations(&self.projects.join(name)).into_iter().max_by(|a, b| a.2.total_cmp(&b.2));
        let Some((id, path, updated)) = newest else { return Ok(None) };
        if let Some(known) = self.sessions().await?.into_iter().find(|s| s.id == id) {
            return Ok(Some(known));
        }
        let saved = describe(&path);
        Ok(Some(Item { id, folder: Some(folder.into()), title: saved.title, last: saved.last, status: "saved".into(), updated, ..Item::default() }))
    }

    async fn start(&self, folder: &str, flags: &[String]) -> Result<Arc<dyn Session>> {
        let id = uuid::Uuid::new_v4().to_string();
        self.open(&id, folder, Details::default(), ["--session-id", &id], flags).await
    }

    async fn resume(&self, item: &Item, flags: &[String]) -> Result<Arc<dyn Session>> {
        let details = Details { title: item.title.clone(), context: item.last.clone(), ..Details::default() };
        self.open(&item.id, item.folder.as_deref().unwrap_or("/"), details, ["--resume", &item.id], flags).await
    }

    async fn take_over(&self, item: &Item) -> Result<()> {
        if item.interactive {
            return match item.pid {
                Some(pid) => end_process(pid, "claude").await,
                None => Ok(()),
            };
        }
        let short: String = item.id.chars().take(8).collect();
        let (worked, _, error) = self.launcher.run(&["stop", &short], 60).await?;
        if worked { Ok(()) } else { Err(format!("Claude could not stop that session: {}", shorten(&error, 200))) }
    }

    async fn models(&self) -> Result<Vec<(String, String)>> {
        let helper = self.helper().await?;
        helper.close().await;
        Ok(helper.core.details(|d| std::mem::take(&mut d.models)))
    }

    async fn usage(&self) -> Result<String> {
        let helper = self.helper().await?;
        let text = ask_usage(&helper).await;
        helper.close().await;
        text
    }
}
