//! Prepares requests for the running model: removes onipa's own messages, and what the server
//! would refuse although the API allows it. Every function tells whether it changed something,
//! so that an unchanged request is forwarded byte for byte.

use crate::config::{Engine, Model};
use crate::replies::{Kind, is_image, parse_command};
use serde_json::{Value, json};

const CLIENT_TOOLS: [&str; 3] = ["function", "custom", "tool_search"];
const CLIENT_CALLS: [&str; 3] = ["function_call", "custom_tool_call", "tool_search_call"];

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

/// Remove !commands, and onipa's replies to them, from the chat history.
pub fn strip_commands(payload: &mut Value) -> bool {
    let is_command = |text: Option<&Value>| text.and_then(Value::as_str).is_some_and(|t| parse_command(t).is_some());
    let mut changed = false;
    for key in ["messages", "input"] {
        let Some(turns) = payload.get_mut(key).and_then(Value::as_array_mut) else { continue };
        let mut after_command = false;
        turns.retain_mut(|turn| {
            let answers_command = std::mem::take(&mut after_command);
            match text(turn, "role") {
                "assistant" if answers_command => {
                    changed = true;
                    return false;
                }
                "user" => {}
                _ => return true,
            }
            if is_command(turn.get("content")) {
                (changed, after_command) = (true, true);
                return false;
            }
            if let Some(blocks) = turn.get_mut("content").and_then(Value::as_array_mut) {
                let before = blocks.len();
                blocks.retain(|block| !is_command(block.get("text"))); // keeps context an agent added
                if blocks.len() != before {
                    (changed, after_command) = (true, true);
                    return !blocks.is_empty();
                }
            }
            true
        });
    }
    changed
}

/// A text-only server refuses the whole chat over one earlier picture. Replace those; a picture
/// in the newest message still gets the server's own error.
fn hide_old_images(payload: &mut Value) -> bool {
    let mut changed = false;
    for (key, text_type) in [("messages", "text"), ("input", "input_text")] {
        let Some(turns) = payload.get_mut(key).and_then(Value::as_array_mut) else { continue };
        let newest = turns.iter().rposition(|t| text(t, "role") == "user").unwrap_or(turns.len());
        for turn in &mut turns[..newest] {
            for field in ["content", "output"] {
                for part in turn.get_mut(field).and_then(Value::as_array_mut).into_iter().flatten() {
                    if is_image(part) {
                        *part = json!({"type": text_type, "text": "[image]"});
                        changed = true;
                    }
                }
            }
        }
    }
    changed
}

fn llama_can_read(item: &Value) -> bool {
    match text(item, "type") {
        "reasoning" => item["summary"].is_array() && item["content"][0]["text"].is_string(),
        "message" | "function_call" | "function_call_output" => true,
        _ => item.get("role").is_some(),
    }
}

/// llama.cpp answers "Cannot determine type of 'item'" for assistant messages without a "type",
/// and for items other models leave in a chat.
fn responses_for_llama(payload: &mut Value) -> bool {
    let Some(items) = payload.get_mut("input").and_then(Value::as_array_mut) else { return false };
    let before = items.len();
    items.retain(llama_can_read);
    let mut changed = items.len() != before;
    for item in items.iter_mut().filter_map(Value::as_object_mut) {
        if item.contains_key("role") && !item.contains_key("type") {
            item.insert("type".into(), "message".into());
            changed = true;
        }
    }
    changed
}

/// Splash refuses results of tools that OpenAI hosts, such as generated images, and offers of
/// those tools.
fn responses_for_splash(payload: &mut Value) -> bool {
    let mut changed = false;
    if let Some(items) = payload.get_mut("input").and_then(Value::as_array_mut) {
        let before = items.len();
        items.retain(|item| !text(item, "type").ends_with("_call") || CLIENT_CALLS.contains(&text(item, "type")));
        changed = items.len() != before;
    }
    let Some(tools) = payload.get_mut("tools").and_then(Value::as_array_mut) else { return changed };
    let before = tools.len();
    tools.retain(|tool| !tool.is_object() || text(tool, "type") == "namespace" || CLIENT_TOOLS.contains(&text(tool, "type")));
    changed |= tools.len() != before;
    let nothing_left = tools.is_empty();
    let hosted = payload.get("tool_choice").is_some_and(|c| c.is_object() && !CLIENT_TOOLS.contains(&text(c, "type")));
    if nothing_left || hosted {
        changed |= payload.as_object_mut().and_then(|p| p.shift_remove("tool_choice")).is_some();
    }
    changed
}

/// Apply the fixes that the model's settings ask for.
pub fn for_model(payload: &mut Value, model: &Model, kind: Option<Kind>) -> bool {
    let mut changed = model.text_only && hide_old_images(payload);
    if kind == Some(Kind::Responses) {
        changed |= match model.engine {
            Some(Engine::Llama) => responses_for_llama(payload),
            Some(Engine::Splash) => responses_for_splash(payload),
            None => false,
        };
    }
    changed
}
