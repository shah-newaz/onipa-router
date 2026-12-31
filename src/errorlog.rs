//! Error log that never contains prompts.
//!
//! Request bodies are never written. Servers can quote a request inside their error message,
//! so every word that also occurs in the request is masked, except plain API vocabulary.

use crate::paths;
use regex::{Captures, Regex, RegexBuilder};
use serde_json::Value;
use std::fs;
use std::io::Write;
use std::sync::{LazyLock, Mutex};

const MASK: &str = "[hidden]";
const MAX_BYTES: u64 = 1_000_000;
/// Field values that are API vocabulary, not something the user wrote.
const SAFE_KEYS: [&str; 5] = ["type", "role", "model", "object", "status"];
const VOCABULARY: &str = " a an and any are argument array as assistant at bad be body boolean call cannot chat code \
completion content context could determine empty error exceed exceeded exceeds expected failed \
field file for format found from function got has id image in input integer internal invalid is \
item items json key length limit list max maximum message messages missing model must name no \
not null number object of on one only or output parameter parse prompt property reasoning \
request required requires response role schema server size stream string support supported \
system template text the this to token tokens tool tools too type unexpected unknown \
unsupported url user valid value was with ";

static WORDS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\w&&[^_]]+").expect("valid pattern"));
static LOCK: Mutex<()> = Mutex::new(());

fn strings<'a>(value: &'a Value, key: &str, found: &mut Vec<&'a str>) {
    match value {
        Value::Object(map) => map.iter().for_each(|(name, item)| strings(item, name, found)),
        Value::Array(items) => items.iter().for_each(|item| strings(item, key, found)),
        Value::String(text) if !SAFE_KEYS.contains(&key) && !text.starts_with("data:") => found.push(text),
        _ => {}
    }
}

fn single_spaced(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Mask every word of the message that the request also contains, and prompts quoted whole.
pub fn scrub(message: &str, payload: &Value) -> String {
    let mut message: String = single_spaced(message).chars().take(500).collect();
    let mut found = Vec::new();
    strings(payload, "", &mut found);
    let content: Vec<String> = found.into_iter().map(single_spaced).filter(|t| !t.is_empty()).collect();
    for text in &content {
        if text.len() <= 2000 && message.to_lowercase().contains(&text.to_lowercase())
            && let Ok(quoted) = RegexBuilder::new(&regex::escape(text)).case_insensitive(true).build() {
                message = quoted.replace_all(&message, MASK).into_owned();
            }
    }
    let haystack = content.join("\n").to_lowercase();
    let masked: Vec<String> = message
        .split(MASK)
        .map(|part| {
            WORDS.replace_all(part, |word: &Captures| {
                let lower = word[0].to_lowercase();
                let known = VOCABULARY.contains(&format!(" {lower} "));
                if known || !haystack.contains(&lower) { word[0].to_string() } else { MASK.to_string() }
            })
            .into_owned()
        })
        .collect();
    let repeated = Regex::new(r"\[hidden\](?:\W+\[hidden\])+").expect("valid pattern");
    repeated.replace_all(&masked.join(MASK), MASK).into_owned()
}

/// The message inside an API error reply, if it is in a known shape.
pub fn server_message(body: &[u8]) -> Option<String> {
    let reply: Value = serde_json::from_slice(body).ok()?;
    let error = reply.get("error").unwrap_or(&reply);
    error.as_str().or_else(|| error.get("message")?.as_str()).map(str::to_string)
}

/// Add a line. Values must not come from a request unless they went through `scrub`.
pub fn write(event: &str, details: &[(&str, Value)]) {
    let fields: Vec<String> =
        details.iter().filter(|(_, v)| !v.is_null()).map(|(name, value)| format!("{name}={value}")).collect();
    let time = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
    let _guard = LOCK.lock();
    let path = paths::logs().join("errors.log");
    if path.metadata().is_ok_and(|m| m.len() > MAX_BYTES) {
        for number in (1..3).rev() {
            let _ = fs::rename(path.with_extension(format!("log.{number}")), path.with_extension(format!("log.{}", number + 1)));
        }
        let _ = fs::rename(&path, path.with_extension("log.1"));
    }
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{time} {event} {}", fields.join(" "));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn prompts_are_masked() {
        let payload = json!({"model": "m", "messages": [{"role": "user", "content": "Zebra crossing at NOON_time"}]});
        assert_eq!(scrub("template failed at: zebra crossing at noon_time (code 77)", &payload),
                   "template failed at: [hidden] (code 77)");
        assert_eq!(scrub("invalid zebra, crossing token 5", &payload), "invalid [hidden] token 5");
        assert_eq!(scrub("unknown role user", &payload), "unknown role user");
    }
}
