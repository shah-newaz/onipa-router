//! Finds !commands in API requests and answers them in the caller's API format.

use regex::Regex;
use serde_json::{Value, json};
use std::sync::LazyLock;
use uuid::Uuid;

/// Where a command works.
#[derive(Clone, Copy, PartialEq)]
pub enum Place {
    Everywhere,
    Agents,
}
use Place::{Agents, Everywhere};

pub const COMMANDS: [(&str, &str, Place); 24] = [
    ("!commands", "Show this list", Everywhere),
    ("!tunnel <name>", "Activate a saved tunnel config", Everywhere),
    ("!stop-tunnel", "Stop/deactivate the active tunnel", Everywhere),
    ("!provider", "Show the providers and which one is active", Everywhere),
    ("!provider <name>", "Switch to local, hermes, claude or agy", Everywhere),
    ("!provider <name> --home <folder>", "The same, with another home of that agent, such as ~/.claude-work", Everywhere),
    ("!models", "List the available models", Everywhere),
    ("!models -s <text>", "List only models with <text> in the name", Everywhere),
    ("!model", "Show the active model and its status", Everywhere),
    ("!model <name>", "Switch to another model", Everywhere),
    ("!status", "Show what is running: the task, and for local also CPU, GPU, memory and temperatures", Everywhere),
    ("!system-status", "Show local system metrics (CPU, GPU, memory, temperatures) plus service and tunnel details", Everywhere),
    ("!performance", "Show current session token input/output and tok/s", Everywhere),
    ("!stop", "Stop the running task and keep the model or session", Everywhere),
    ("!start <folder> [flags]", "Start a session in a folder. The agent's own flags work, such as --yolo, \
      --dangerously-skip-permissions, --model, or -c to continue the latest one. --home <folder> uses another home of the agent", Agents),
    ("!sessions", "List active and recent sessions", Agents),
    ("!bind", "Join the running session", Agents),
    ("!bind <number, id or title>", "Join that session", Agents),
    ("!detach", "Leave the session; it keeps running", Agents),
    ("!approve", "Allow what the agent asks for", Agents),
    ("!deny", "Refuse it", Agents),
    ("!confirm", "Go ahead with what onipa asked you to confirm", Agents),
    ("!usage", "Show the agent's usage and limits", Agents),
    ("!shutdown", "Stop all inference servers, or all sessions of the active agent", Everywhere),
];

static COMMAND: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\A!(commands|providers?|models?|system-status|performance|status|stop-tunnel|stop|start|sessions|bind|detach|approve|deny|confirm|usage|shutdown|tunnel)(?:[ \t]+(\S.*))?\z")
        .expect("valid pattern")
});
static SEARCH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A(?:-s|--search|[—–]s)\s+(.+)\z").expect("valid pattern"));

static HOME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A\S+[ \t]+(?:--|[—–])home(?:[ \t=].*)?\z").expect("valid pattern"));

pub fn command_list(for_agent: bool) -> String {
    let lines = COMMANDS.iter().filter(|(_, _, place)| for_agent || *place == Everywhere);
    let lines: Vec<String> = lines.map(|(usage, action, _)| format!("- `{usage}`: {action}")).collect();
    format!("Available commands:\n{}", lines.join("\n"))
}

pub fn only_for_agents(command: &str) -> bool {
    let first = |usage: &str| usage[1..].split(' ').next() == Some(command);
    COMMANDS.iter().any(|(u, _, _)| first(u)) && COMMANDS.iter().filter(|(u, _, _)| first(u)).all(|(_, _, p)| *p == Agents)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Chat,
    Responses,
    Messages,
    Completions,
    Images,
}

pub fn api_kind(path: &str) -> Option<Kind> {
    [
        ("/chat/completions", Kind::Chat),
        ("/responses", Kind::Responses),
        ("/messages", Kind::Messages),
        ("/completions", Kind::Completions),
        ("/images/generations", Kind::Images),
        ("/images/edits", Kind::Images),
    ]
    .into_iter()
    .find(|(suffix, _)| path.ends_with(suffix))
    .map(|(_, kind)| kind)
}

pub type Command = (String, Option<String>);

/// Anything after a command that it does not take makes it a normal message.
pub fn parse_command(text: &str) -> Option<Command> {
    let found = COMMAND.captures(text.trim())?;
    let mut name = found[1].to_lowercase();
    if name == "providers" {
        name = "provider".into();
    }
    let Some(argument) = found.get(2).map(|m| m.as_str().trim()) else { return Some((name, None)) };
    let argument = match name.as_str() {
        "provider" | "model" | "tunnel" if !argument.contains(char::is_whitespace) => argument,
        "provider" if HOME.is_match(argument) => argument,
        "models" => SEARCH.captures(argument)?.get(1)?.as_str(),
        "start" | "bind" => argument,
        _ => return None,
    };
    Some((name, Some(argument.trim().to_string())))
}

/// Text blocks of a message. Agents often add their own blocks beside the user's.
fn texts(content: Option<&Value>) -> Vec<&str> {
    match content {
        Some(Value::String(text)) => vec![text],
        Some(Value::Array(blocks)) => blocks.iter().filter_map(|b| b.get("text")?.as_str()).collect(),
        _ => vec![],
    }
}

enum Newest<'a> {
    Text(&'a str),
    Content(Option<&'a Value>),
}

/// The newest message, if the user wrote it.
fn newest(kind: Kind, body: &Value) -> Option<Newest<'_>> {
    match body.get(if kind == Kind::Responses { "input" } else { "messages" })? {
        Value::String(text) => Some(Newest::Text(text)),
        Value::Array(turns) => {
            let role = |turn: &Value| turn.get("role").and_then(Value::as_str).unwrap_or("").to_string();
            let last = turns.iter().rev().find(|t| t.is_object() && !["system", "developer"].contains(&role(t).as_str()))?;
            (role(last) == "user").then(|| Newest::Content(last.get("content")))
        }
        _ => None,
    }
}

/// The command, if the newest user message is one.
pub fn find_command(kind: Kind, body: &Value) -> Option<Command> {
    let found = if matches!(kind, Kind::Completions | Kind::Images) {
        texts(body.get("prompt"))
    } else {
        match newest(kind, body)? {
            Newest::Text(text) => vec![text],
            Newest::Content(content) => texts(content),
        }
    };
    found.into_iter().rev().find_map(parse_command)
}

#[derive(Clone)]
pub struct Image {
    pub media_type: String,
    pub data: String,
}

/// The user's newest message, for an agent.
pub fn newest_prompt(kind: Kind, body: &Value) -> Result<(String, Vec<Image>), String> {
    if kind == Kind::Completions {
        return Ok((texts(body.get("prompt")).join("\n\n"), vec![]));
    }
    let content = match newest(kind, body) {
        None => return Ok((String::new(), vec![])),
        Some(Newest::Text(text)) => return Ok((text.to_string(), vec![])),
        Some(Newest::Content(content)) => content,
    };
    let mut images = Vec::new();
    for block in content.and_then(Value::as_array).into_iter().flatten().filter(|b| is_image(b)) {
        let field = |name: &str| block["source"][name].as_str().unwrap_or("").to_string();
        if field("type") == "base64" {
            images.push(Image { media_type: field("media_type"), data: field("data") });
            continue;
        }
        let url = block["image_url"].as_str().or(block["image_url"]["url"].as_str()).unwrap_or("");
        let (media_type, data) = url.strip_prefix("data:").and_then(|rest| rest.split_once(";base64,"))
            .ok_or("Attach the image itself; links to images are not supported.")?;
        images.push(Image { media_type: media_type.into(), data: data.into() });
    }
    Ok((texts(content).join("\n\n"), images))
}

pub fn is_image(part: &Value) -> bool {
    matches!(part.get("type").and_then(Value::as_str), Some("image_url" | "input_image" | "image"))
}

pub fn error_body(kind: Option<Kind>, message: &str, error_type: &str) -> Value {
    if kind == Some(Kind::Messages) {
        return json!({"type": "error", "error": {"type": error_type, "message": message}});
    }
    json!({"error": {"message": message, "type": error_type, "param": null, "code": error_type}})
}

fn id(prefix: &str) -> String {
    format!("{prefix}{}", Uuid::new_v4().simple())
}

pub fn full_reply(kind: Kind, model: &str, text: &str) -> Value {
    let created = chrono::Utc::now().timestamp();
    let usage = json!({"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0});
    match kind {
        Kind::Responses => json!({
            "id": id("resp_"), "object": "response", "created_at": created, "status": "completed",
            "error": null, "incomplete_details": null, "instructions": null, "metadata": {}, "model": model,
            "output": [{"id": id("msg_"), "type": "message", "status": "completed", "role": "assistant",
                        "content": [{"type": "output_text", "text": text, "annotations": []}]}],
            "parallel_tool_calls": true, "temperature": null, "tool_choice": "auto", "tools": [], "top_p": null,
            "usage": {"input_tokens": 0, "input_tokens_details": {"cached_tokens": 0}, "output_tokens": 0,
                      "output_tokens_details": {"reasoning_tokens": 0}, "total_tokens": 0}}),
        Kind::Messages => json!({
            "id": id("msg_"), "type": "message", "role": "assistant", "model": model,
            "content": [{"type": "text", "text": text}], "stop_reason": "end_turn", "stop_sequence": null,
            "usage": {"input_tokens": 0, "output_tokens": 0}}),
        Kind::Completions => json!({
            "id": id("cmpl-"), "object": "text_completion", "created": created, "model": model,
            "choices": [{"index": 0, "text": text, "logprobs": null, "finish_reason": "stop"}], "usage": usage}),
        Kind::Chat | Kind::Images => json!({
            "id": id("chatcmpl-"), "object": "chat.completion", "created": created, "model": model,
            "choices": [{"index": 0, "message": {"role": "assistant", "content": text}, "logprobs": null,
                         "finish_reason": "stop"}], "usage": usage}),
    }
}

/// A copy of `base` with some fields replaced or added.
fn with(base: &Value, changes: Value) -> Value {
    let mut result = base.clone();
    if let (Some(target), Value::Object(changes)) = (result.as_object_mut(), changes) {
        target.extend(changes);
    }
    result
}

/// A reply as server-sent events, written piece by piece.
pub struct StreamReply {
    kind: Kind,
    include_usage: bool,
    reply: Value,
    text: String,
    sequence: u64,
}

impl StreamReply {
    pub fn new(kind: Kind, model: &str, include_usage: bool) -> Self {
        Self { kind, include_usage, reply: full_reply(kind, model, ""), text: String::new(), sequence: 0 }
    }

    pub fn id(&self) -> String {
        self.reply["id"].as_str().unwrap_or_default().to_string()
    }

    fn events(&mut self, events: Vec<Value>) -> String {
        let mut out = String::new();
        for mut event in events {
            if self.kind == Kind::Responses {
                event["sequence_number"] = self.sequence.into();
                self.sequence += 1;
            }
            out += &format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap_or_default());
        }
        out
    }

    fn chunk(&self, choice: Value, finish: Option<&str>) -> String {
        let choice = with(&with(&json!({"index": 0, "logprobs": null}), choice), json!({"finish_reason": finish}));
        let mut reply = with(&self.reply, json!({"choices": [choice]}));
        if let Some(fields) = reply.as_object_mut() {
            fields.shift_remove("usage");
        }
        if self.kind == Kind::Chat {
            reply["object"] = "chat.completion.chunk".into();
        }
        format!("data: {reply}\n\n")
    }

    fn part(&self, event: &str, more: Value) -> Value {
        let place = json!({"type": event, "item_id": self.reply["output"][0]["id"], "output_index": 0, "content_index": 0});
        with(&place, more)
    }

    pub fn start(&mut self) -> String {
        match self.kind {
            Kind::Messages => self.events(vec![
                json!({"type": "message_start", "message": with(&self.reply, json!({"content": [], "stop_reason": null}))}),
                json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
            ]),
            Kind::Responses => {
                let item = self.reply["output"][0].clone();
                let pending = with(&self.reply, json!({"status": "in_progress", "output": [], "usage": null}));
                self.events(vec![
                    json!({"type": "response.created", "response": pending}),
                    json!({"type": "response.in_progress", "response": pending}),
                    json!({"type": "response.output_item.added", "output_index": 0,
                           "item": with(&item, json!({"status": "in_progress", "content": []}))}),
                    self.part("response.content_part.added", json!({"part": item["content"][0]})),
                ])
            }
            Kind::Chat => self.chunk(json!({"delta": {"role": "assistant", "content": ""}}), None),
            _ => String::new(),
        }
    }

    pub fn add(&mut self, text: &str) -> String {
        self.text += text;
        match self.kind {
            Kind::Messages => self.events(vec![
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
            ]),
            Kind::Responses => {
                let event = self.part("response.output_text.delta", json!({"delta": text, "logprobs": []}));
                self.events(vec![event])
            }
            Kind::Chat => self.chunk(json!({"delta": {"content": text}}), None),
            _ => self.chunk(json!({"text": text}), None),
        }
    }

    pub fn finish(&mut self) -> String {
        match self.kind {
            Kind::Messages => self.events(vec![
                json!({"type": "content_block_stop", "index": 0}),
                json!({"type": "message_delta", "delta": {"stop_reason": "end_turn", "stop_sequence": null},
                       "usage": {"output_tokens": 0}}),
                json!({"type": "message_stop"}),
            ]),
            Kind::Responses => {
                self.reply["output"][0]["content"][0]["text"] = self.text.clone().into();
                let item = self.reply["output"][0].clone();
                self.events(vec![
                    self.part("response.output_text.done", json!({"text": self.text, "logprobs": []})),
                    self.part("response.content_part.done", json!({"part": item["content"][0]})),
                    json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
                    json!({"type": "response.completed", "response": self.reply}),
                ])
            }
            _ => {
                let end = if self.kind == Kind::Chat { json!({"delta": {}}) } else { json!({"text": ""}) };
                let mut out = self.chunk(end, Some("stop"));
                if self.include_usage {
                    let mut last = with(&self.reply, json!({"choices": []}));
                    if self.kind == Kind::Chat {
                        last["object"] = "chat.completion.chunk".into();
                    }
                    out += &format!("data: {last}\n\n");
                }
                out + "data: [DONE]\n\n"
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_are_recognised() {
        let parse = |t: &str| parse_command(t).map(|(n, a)| format!("{n}|{}", a.unwrap_or_default()));
        for (text, expected) in [
            (" !Stop \n", "stop|"), ("!providers", "provider|"), ("!model  a-b", "model|a-b"),
            ("!system-status", "system-status|"),
            ("!performance", "performance|"),
            ("!models —s Gem ma", "models|Gem ma"), ("!start ~/a b --yolo", "start|~/a b --yolo"), ("!bind 2", "bind|2"),
            ("!provider claude —home ~/a b", "provider|claude —home ~/a b"),
        ] {
            assert_eq!(parse(text).as_deref(), Some(expected), "{text}");
        }
        for text in ["!stop now", "please !stop", "!models x", "!model a b", "!provider a b", "!provider a --homes b", "!nope", "!stop\nx", "!"] {
            assert_eq!(parse(text), None, "{text}");
        }
        assert!(only_for_agents("bind") && only_for_agents("usage"));
        assert!(!only_for_agents("shutdown") && !only_for_agents("model") && !only_for_agents("system-status"));
    }

    #[test]
    fn images_need_data() {
        let body = |url: &str| json!({"messages": [{"role": "user", "content": [
            {"type": "text", "text": "hi"}, {"type": "image_url", "image_url": {"url": url}}]}]});
        let (text, images) = newest_prompt(Kind::Chat, &body("data:image/png;base64,QUJD")).unwrap();
        assert_eq!((text.as_str(), images[0].media_type.as_str(), images[0].data.as_str()), ("hi", "image/png", "QUJD"));
        assert!(newest_prompt(Kind::Chat, &body("https://example.com/a.png")).is_err());
    }
}
