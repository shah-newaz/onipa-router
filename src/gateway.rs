//! The HTTP server: checks the key, answers !commands and passes on everything else.

use crate::agents::{Agents, LOCAL, Reply};
use crate::backends::{Backends, Running, lock};
use crate::client::{self, fetch_json};
use crate::config::{Config, Model};
use crate::replies::{self, Kind, StreamReply};
use crate::{access, adapt, errorlog, tunnel};
use bytes::Bytes;
use futures_util::stream;
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming, SizeHint};
use hyper::header::{HeaderMap, HeaderName, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use regex::Regex;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_util::sync::WaitForCancellationFutureOwned;

type BoxError = Box<dyn std::error::Error + Send + Sync>;
type Body = UnsyncBoxBody<Bytes, BoxError>;
/// Pieces of a reply; None means: nothing yet, still working.
type Pieces = mpsc::Receiver<Option<String>>;

const HOP_BY_HOP: [&str; 9] = ["connection", "keep-alive", "proxy-authenticate", "proxy-authorization",
    "proxy-connection", "te", "trailer", "transfer-encoding", "upgrade"];
const NOT_FORWARDED: [&str; 5] = ["content-length", "expect", "host", "authorization", "x-api-key"];
const KEEPALIVE: Duration = Duration::from_secs(10);
const MAX_ERROR_BYTES: usize = 100_000;
const MAX_REMEMBERED: usize = 1000;

static PLAIN_PATH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A/[A-Za-z0-9_./:-]{0,80}\z").expect("valid pattern"));
static FILE_LINK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A(?:/v1)?/(?:images|files|videos|audio|media|outputs|artifacts)/[A-Za-z0-9_.-]+\z")
        .expect("valid pattern")
});

fn is_file_link(path: &str) -> bool {
    FILE_LINK.is_match(path) && !path.contains("..")
}

fn is_downloadable_file_response(headers: &HeaderMap) -> bool {
    let disposition = header(headers, "content-disposition");
    if disposition.to_ascii_lowercase().contains("attachment") {
        return true;
    }
    let content_type = header(headers, "content-type")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    content_type.starts_with("image/")
        || content_type.starts_with("video/")
        || content_type.starts_with("audio/")
        || matches!(
            content_type.as_str(),
            "application/octet-stream"
                | "application/pdf"
                | "application/zip"
                | "application/gzip"
                | "application/x-tar"
                | "application/x-7z-compressed"
                | "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
                | "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
                | "application/vnd.openxmlformats-officedocument.presentationml.presentation"
        )
}

struct Gateway {
    backends: Arc<Backends>,
    agents: Arc<Agents>,
    previous: Mutex<PreviousIds>,
    expired_images: Arc<Mutex<HashSet<String>>>,
}

/// Previous turn of the chat, for each !command reply a client may continue from.
#[derive(Default)]
struct PreviousIds {
    known: HashMap<String, Option<String>>,
    order: VecDeque<String>,
}

/// What logs may say about a request: nothing the user wrote.
#[derive(Clone)]
struct Call {
    client: String,
    method: &'static str,
    /// Without the query, and only if it is a plain API path.
    path: String,
    kind: Option<Kind>,
}

impl Call {
    fn log(&self, status: StatusCode) {
        println!("[HTTP] {} {} {} {}", self.client, self.method, self.path, status.as_u16());
    }

    fn log_error(&self, status: StatusCode, message: Option<String>, model: Option<&str>) {
        errorlog::write("request_failed", &[
            ("status", status.as_u16().into()), ("method", self.method.into()), ("path", self.path.as_str().into()),
            ("model", model.into()), ("message", message.into()),
        ]);
    }

    fn json(&self, status: StatusCode, data: &Value) -> Response<Body> {
        self.log(status);
        let mut response = Response::new(whole(data.to_string()));
        *response.status_mut() = status;
        response.headers_mut().insert("content-type", HeaderValue::from_static("application/json"));
        response.headers_mut().insert("access-control-allow-origin", HeaderValue::from_static("*"));
        response
    }

    fn fail(&self, status: u16, message: &str, error_type: &str) -> Response<Body> {
        let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        if status.as_u16() != 499 { // stopped on request
            self.log_error(status, Some(message.into()), None);
        }
        self.json(status, &replies::error_body(self.kind, message, error_type))
    }
}

fn whole(body: impl Into<Bytes>) -> Body {
    Full::new(body.into()).map_err(|never| match never {}).boxed_unsync()
}

fn method_name(method: &Method) -> &'static str {
    ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"].into_iter().find(|m| *m == method.as_str()).unwrap_or("(other)")
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or("")
}

impl Gateway {
    fn has_key(&self, headers: &HeaderMap) -> bool {
        if !self.backends.config().require_api_key {
            return true;
        }
        let bearer = header(headers, "authorization").split_once(' ')
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer")).map_or("", |(_, token)| token.trim());
        access::matches(if bearer.is_empty() { header(headers, "x-api-key").trim() } else { bearer })
    }

    async fn handle(self: Arc<Self>, request: Request<Incoming>, client: String) -> Response<Body> {
        let path = request.uri().path().trim_end_matches('/').to_string();
        let call = Call {
            client,
            method: method_name(request.method()),
            path: if PLAIN_PATH.is_match(request.uri().path()) { request.uri().path().into() } else { "(other)".into() },
            kind: replies::api_kind(&path),
        };
        if request.method() == Method::OPTIONS {
            return preflight(&call, request.headers());
        }
        let forwarded_ip = {
            let h = request.headers();
            let cf = header(h, "cf-connecting-ip");
            let real = header(h, "x-real-ip");
            let xff = header(h, "x-forwarded-for");
            if !cf.is_empty() {
                Some(cf)
            } else if !real.is_empty() {
                Some(real)
            } else if !xff.is_empty() {
                Some(xff)
            } else {
                None
            }
        };
        if let Err(msg) = tunnel::request_allowed(forwarded_ip, &call.client) {
            discard(request.into_body()).await;
            return call.fail(403, &msg, "permission_error");
        }
        let reading = matches!(*request.method(), Method::GET | Method::HEAD);
        let has_key = self.has_key(request.headers());
        // A generated file link has its own secret ID, and chat apps open it without the key.
        if !has_key && path != "/health" && !(reading && is_file_link(&path)) {
            discard(request.into_body()).await;
            return call.fail(401, "Missing or wrong API key. Run onipa --key on the computer that runs onipa, and \
                                   enter it as the API key of this app.", "authentication_error");
        }
        let (parts, body) = request.into_parts();
        let Ok(body) = body.collect().await else {
            return call.fail(400, "Bad request: the body could not be read.", "invalid_request_error");
        };
        let body = body.to_bytes();
        let name = self.backends.config().name.clone();

        if reading {
            if path != "/health"
                && path != "/performance"
                && path != "/v1/models"
                && lock(&self.expired_images).contains(&path)
            {
                return call.fail(410, "This file link has expired after being downloaded.", "gone");
            }
            if path == "/health" {
                let mut status = json!({"status": "ok", "gateway": name});
                if has_key {
                    status["provider"] = self.agents.active().into();
                    status["model"] = self.backends.current().await.map(|m| m.name).into();
                    status["switching_to"] = self.backends.switching().into();
                }
                return call.json(StatusCode::OK, &status);
            }
            if path == "/performance" {
                let local_model = self.backends.current().await.map(|m| m.name);
                return call.json(StatusCode::OK, &self.agents.performance_json(local_model.as_deref()));
            }
            if path == "/v1/models" {
                let entry = self.model_entry(&name).await;
                return call.json(StatusCode::OK, &json!({
                    "object": "list", "data": [entry], "has_more": false, "first_id": name, "last_id": name}));
            }
            if path.strip_prefix("/v1/models/") == Some(&name) {
                return call.json(StatusCode::OK, &self.model_entry(&name).await);
            }
        }

        let multipart = header(&parts.headers, "content-type").contains("multipart");
        let payload = (parts.method == Method::POST && !multipart)
            .then(|| serde_json::from_slice::<Value>(&body).ok()).flatten().filter(Value::is_object);
        if let (Some(kind), Some(payload)) = (call.kind, &payload)
            && let Some((command, argument)) = replies::find_command(kind, payload) {
                return self.run_command(&call, kind, payload, command, argument).await;
            }
        if self.agents.active() != LOCAL {
            return self.send_prompt(&call, payload, &path).await;
        }
        let (mut body, mut payload) = (body, payload);
        if let Some(payload) = &mut payload {
            if self.clean(payload) {
                body = payload.to_string().into();
            }
            let empty = |key: &str| payload[key].as_array().is_some_and(Vec::is_empty);
            if path.ends_with("count_tokens") && (empty("messages") || empty("input")) {
                return call.json(StatusCode::OK, &json!({"input_tokens": 0})); // nothing but a !command
            }
        }
        self.forward(call, parts, body, payload).await
    }

    /// Remove what is between the user and onipa from a request.
    fn clean(&self, payload: &mut Value) -> bool {
        let mut changed = adapt::strip_commands(payload);
        let real = payload["previous_response_id"].as_str().and_then(|id| lock(&self.previous).known.get(id).cloned());
        if let (Some(real), Some(fields)) = (real, payload.as_object_mut()) {
            match real {
                Some(id) => drop(fields.insert("previous_response_id".into(), id.into())),
                None => drop(fields.shift_remove("previous_response_id")),
            }
            changed = true;
        }
        changed
    }

    /// Describe onipa with the running model's details, such as context size.
    async fn model_entry(&self, name: &str) -> Value {
        let mut entry = json!({"created": 0});
        if self.agents.active() == LOCAL
            && let Some(model) = self.backends.current().await {
                let listing = fetch_json(&model.host, model.port, "/v1/models", "GET", 3).await.unwrap_or_default();
                if let (Some(served), Some(entry)) = (listing["data"][0].as_object(), entry.as_object_mut()) {
                    entry.extend(served.clone());
                }
            }
        for (key, value) in [("id", name), ("object", "model"), ("type", "model"), ("display_name", name), ("owned_by", "local")] {
            entry[key] = value.into();
        }
        entry
    }

    // ---- commands --------------------------------------------------------

    async fn run_command(self: &Arc<Self>, call: &Call, kind: Kind, payload: &Value, command: String, argument: Option<String>) -> Response<Body> {
        if kind == Kind::Images {
            return call.fail(400, "Send !commands as a chat message, not an image prompt.", "invalid_request_error");
        }
        // Names from onipa's own lists only: folders and titles stay out of the log.
        let config = self.backends.config();
        let known = argument.as_deref().filter(|a| config.model(a).is_some() || *a == LOCAL || self.agents.knows(a));
        println!("{}", format!("[COMMAND] !{command} {}", known.unwrap_or("")).trim_end());
        let gateway = self.clone();
        let agents = self.agents.clone();
        let local_model = self.backends.current().await.map(|m| m.name);
        let input_text = format!("!{command} {}", argument.as_deref().unwrap_or("")).trim().to_string();
        let work = async move { gateway.execute(&command, argument.as_deref()).await };
        self.send_reply(call, kind, payload, produce(work, agents, input_text, local_model)).await
    }

    async fn execute(&self, command: &str, argument: Option<&str>) -> Reply {
        let (backends, agents) = (&self.backends, &self.agents);
        let on_agent = agents.active() != LOCAL;
        Reply::Text(match command {
            "commands" => replies::command_list(on_agent),
            "system-status" => {
                let mut sections = vec![backends.full_status().await];
                let config = backends.config();
                let provider = agents.active();
                let model = backends.active_model_name().await;
                sections.push(crate::service::status_summary(&config, &provider, &model));
                sections.join("\n\n")
            }
            "performance" => {
                let local_model = backends.current().await.map(|m| m.name);
                let stats = agents.performance_json(local_model.as_deref());
                crate::service::format_performance(&stats)
            }
            "tunnel" => match argument {
                Some(name) => match tunnel::start_named(name) {
                    Ok(state) => format!("Tunnel activated ({name}): {}", state.url),
                    Err(e) => format!("Could not activate tunnel '{name}': {e}"),
                },
                None => {
                    let saved = tunnel::list_profiles();
                    if saved.is_empty() {
                        "No saved tunnel configs. Create one with `onipa --dangerously-expose-tunnel --save`.".into()
                    } else {
                        let names: Vec<&str> = saved.iter().map(|p| p.name.as_str()).collect();
                        format!("Saved tunnels: {}. Send `!tunnel <name>` to activate one.", names.join(", "))
                    }
                }
            },
            _ if on_agent || command == "provider" => {
                return agents.run(command, argument).await.unwrap_or_else(Reply::Text);
            }
            _ if replies::only_for_agents(command) => {
                let names: Vec<String> = agents.names().iter().map(|n| format!("`!provider {n}`")).collect();
                format!("!{command} does not work with the local provider. Switch with {}.", names.join(" or "))
            }
            "stop-tunnel" => match tunnel::stop() {
                Ok(true) => "Tunnel stopped and deactivated.".into(),
                Ok(false) => "No active tunnel to stop.".into(),
                Err(e) => format!("Could not stop tunnel: {e}"),
            },
            "models" => backends.list_models(argument).await,
            "stop" => backends.stop_task().await,
            "shutdown" => backends.shutdown().await,
            "status" => backends.full_status().await,
            _ => match argument {
                Some(name) => backends.switch(name).await,
                None => backends.model_status().await,
            },
        })
    }

    /// Hand the newest message to the bound agent session and stream its work.
    async fn send_prompt(self: &Arc<Self>, call: &Call, payload: Option<Value>, path: &str) -> Response<Body> {
        let name = self.agents.active();
        if path.ends_with("count_tokens") {
            return call.json(StatusCode::OK, &json!({"input_tokens": 0}));
        }
        let (Some(payload), Some(kind)) = (payload, call.kind.filter(|k| *k != Kind::Images)) else {
            return call.fail(400, &format!("The active provider is {name}, which only takes chat messages. \
                                            Send !provider local for local models."), "invalid_request_error");
        };
        let (text, images) = match replies::newest_prompt(kind, &payload) {
            Ok(prompt) => prompt,
            Err(problem) => return call.fail(400, &problem, "invalid_request_error"),
        };
        if text.is_empty() && images.is_empty() {
            return call.fail(400, &format!("There is no new user message for {name}."), "invalid_request_error");
        }
        let agents = self.agents.clone();
        let input_text = text.clone();
        let work = async move { agents.prompt(&text, &images).await.unwrap_or_else(Reply::Text) };
        self.send_reply(call, kind, &payload, produce(work, self.agents.clone(), input_text, None)).await
    }

    /// Send text pieces in the caller's format.
    async fn send_reply(&self, call: &Call, kind: Kind, payload: &Value, mut pieces: Pieces) -> Response<Body> {
        let name = payload["model"].as_str().map_or_else(|| self.backends.config().name.clone(), str::to_string);
        if payload["stream"] != true {
            let mut text = String::new();
            while let Some(piece) = pieces.recv().await {
                text += piece.as_deref().unwrap_or("");
            }
            let reply = replies::full_reply(kind, &name, text.trim());
            self.remember(reply["id"].as_str().unwrap_or(""), payload);
            return call.json(StatusCode::OK, &reply);
        }
        call.log(StatusCode::OK);
        let mut reply = StreamReply::new(kind, &name, payload["stream_options"]["include_usage"] == true);
        self.remember(&reply.id(), payload);
        let first = reply.start();
        let rest = stream::unfold(Some((pieces, reply)), |state| async {
            let (mut pieces, mut reply) = state?;
            Some(match pieces.recv().await {
                Some(Some(text)) => (reply.add(&text), Some((pieces, reply))),
                Some(None) => (": keepalive\n\n".into(), Some((pieces, reply))),
                None => (reply.finish(), None),
            })
        });
        let all = futures_util::StreamExt::chain(stream::iter((!first.is_empty()).then_some(first)), rest);
        let frames = futures_util::StreamExt::map(all, |text| Ok::<_, BoxError>(Frame::data(Bytes::from(text))));
        let mut response = Response::new(StreamBody::new(frames).boxed_unsync());
        for (key, value) in [("content-type", "text/event-stream"), ("cache-control", "no-cache"), ("access-control-allow-origin", "*")] {
            response.headers_mut().insert(key, HeaderValue::from_static(value));
        }
        response
    }

    /// Let a client that continues from a !command reply continue the real chat.
    fn remember(&self, reply_id: &str, payload: &Value) {
        let mut ids = lock(&self.previous);
        let previous = payload["previous_response_id"].as_str().map(str::to_string);
        let real = previous.and_then(|id| ids.known.get(&id).cloned().unwrap_or(Some(id)));
        ids.known.insert(reply_id.into(), real);
        ids.order.push_back(reply_id.into());
        if ids.order.len() > MAX_REMEMBERED
            && let Some(oldest) = ids.order.pop_front() {
                ids.known.remove(&oldest);
            }
    }

    // ---- forwarding ------------------------------------------------------

    async fn forward(&self, call: Call, parts: hyper::http::request::Parts, mut body: Bytes, mut payload: Option<Value>) -> Response<Body> {
        let backends = &self.backends;
        if let Some(name) = backends.switching() {
            return call.fail(503, &format!("Switching to {name}. Try again shortly."), "overloaded_error");
        }
        let Some(model) = backends.current().await else {
            let names = backends.config().names().join(", ");
            return call.fail(503, &format!("No model is running. Send !model <name> to start one: {names}"), "overloaded_error");
        };
        if let Some(payload) = &mut payload {
            // Clients say "onipa"; the server only knows its own name.
            let renamed = payload.get("model").is_some_and(|m| !m.is_null() && *m != model.name.as_str());
            if renamed {
                payload["model"] = model.name.as_str().into();
            }
            if adapt::for_model(payload, &model, call.kind) || renamed {
                body = payload.to_string().into();
            }
        }
        let normalized_path = call.path.trim_end_matches('/').to_string();
        let is_file_get = parts.method == Method::GET && is_file_link(&normalized_path);
        let input_tokens = payload
            .as_ref()
            .map(|p| crate::agents::estimate_tokens(&p.to_string()))
            .unwrap_or(0);
        let started = Instant::now();
        let running = backends.track(&call.path);
        let abort = running.abort.clone();
        let sent = tokio::select! {
            sent = send(&parts, body, &model) => sent,
            // 499 because API clients automatically retry 409 and 5xx.
            () = abort.cancelled() => return call.fail(499, "The task was stopped.", "request_cancelled"),
        };
        let (response, connection) = match sent {
            Ok(sent) => sent,
            Err(problem) => return call.fail(502, &format!("{} {problem}", model.name), "api_error"),
        };
        let (mut head, body) = response.into_parts();
        for name in HOP_BY_HOP {
            head.headers.remove(name);
        }
        call.log(head.status);
        let expire_image_path = (parts.method == Method::GET
            && (is_file_get || is_downloadable_file_response(&head.headers)))
            .then_some(normalized_path);
        let mut response = Response::new(Relay {
            body,
            abort: Box::pin(abort.cancelled_owned()),
            status: head.status,
            error: Vec::new(),
            payload,
            call,
            model: model.name,
            agents: self.agents.clone(),
            expired_images: self.expired_images.clone(),
            expire_image_path,
            started,
            input_tokens,
            output_bytes: 0,
            finished: false,
            _running: running,
            _connection: connection,
        }.boxed_unsync());
        *response.status_mut() = head.status;
        *response.headers_mut() = head.headers;
        response
    }
}

async fn send(parts: &hyper::http::request::Parts, body: Bytes, model: &Model) -> Result<(Response<Incoming>, client::Connection), String> {
    let (mut sender, connection) = client::connect(&model.host, model.port).await.map_err(|e| format!("is not reachable: {e}"))?;
    let path = parts.uri.path_and_query().map_or("/", |p| p.as_str());
    let mut request = Request::builder().method(&parts.method).uri(path).body(Full::new(body)).map_err(|e| format!("failed: {e}"))?;
    // Servers such as Splash refuse a Host that is not the address they were reached at.
    // "keep_host" is for servers that build links from it.
    let own = HeaderValue::from_str(&format!("{}:{}", model.host, model.port)).map_err(|e| format!("failed: {e}"))?;
    let host = parts.headers.get("host").filter(|_| model.keep_host).cloned().unwrap_or(own);
    request.headers_mut().insert("host", host);
    for (name, value) in &parts.headers {
        if !HOP_BY_HOP.contains(&name.as_str()) && !NOT_FORWARDED.contains(&name.as_str()) {
            request.headers_mut().append(HeaderName::clone(name), value.clone());
        }
    }
    let response = sender.send_request(request).await.map_err(|e| format!("failed: {e}"))?;
    Ok((response, connection))
}

/// Passes on the bytes of a reply as they arrive. Dropping it, also when the client hangs up,
/// closes the connection to the model, so that it stops generating.
struct Relay {
    body: Incoming,
    abort: Pin<Box<WaitForCancellationFutureOwned>>,
    status: StatusCode,
    error: Vec<u8>,
    payload: Option<Value>,
    call: Call,
    model: String,
    agents: Arc<Agents>,
    expired_images: Arc<Mutex<HashSet<String>>>,
    expire_image_path: Option<String>,
    started: Instant,
    input_tokens: u64,
    output_bytes: u64,
    finished: bool,
    _running: Running,
    _connection: client::Connection,
}

impl hyper::body::Body for Relay {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        // An error makes a cut-off reply look cut off, not complete.
        if self.abort.as_mut().poll(context).is_ready() {
            return Poll::Ready(Some(Err("the task was stopped".into())));
        }
        let frame = std::task::ready!(Pin::new(&mut self.body).poll_frame(context));
        match &frame {
            Some(Ok(frame)) => {
                if let Some(data) = frame.data_ref() {
                    self.output_bytes = self.output_bytes.saturating_add(data.len() as u64);
                    if self.status.as_u16() >= 400 && self.error.len() < MAX_ERROR_BYTES {
                        self.error.extend_from_slice(data);
                    }
                }
                if self.body.is_end_stream() {
                    self.finished = true;
                    if self.status.is_success() && let Some(path) = self.expire_image_path.take() {
                        lock(&self.expired_images).insert(path);
                    }
                }
            }
            Some(Err(_)) => errorlog::write("reply_cut_off", &[
                ("path", self.call.path.as_str().into()), ("model", self.model.as_str().into()),
            ]),
            None => {
                self.finished = true;
                if self.status.is_success() && let Some(path) = self.expire_image_path.take() {
                    lock(&self.expired_images).insert(path);
                }
            }
        }
        Poll::Ready(frame.map(|f| f.map_err(Into::into)))
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        if (self.finished || self.output_bytes > 0) && self.status.is_success() && let Some(path) = self.expire_image_path.take() {
            lock(&self.expired_images).insert(path);
        }
        if self.status.is_success() && (self.input_tokens > 0 || self.output_bytes > 0) && self.call.kind.is_some() {
            let output_tokens = if self.output_bytes == 0 { 0 } else { (self.output_bytes + 3) / 4 };
            self.agents.record_metrics(self.input_tokens, output_tokens, self.started.elapsed().as_secs_f64(), true);
        }
        if self.status.as_u16() >= 400 {
            // Without a parsed request there is nothing to check the message against.
            let message = errorlog::server_message(&self.error).zip(self.payload.as_ref());
            self.call.log_error(self.status, message.map(|(m, payload)| errorlog::scrub(&m, payload)), Some(&self.model));
        }
    }
}

/// Runs the work in its own task, so that a client that times out cannot interrupt it.
fn produce(
    work: impl Future<Output = Reply> + Send + 'static,
    agents: Arc<Agents>,
    input_text: String,
    model_override: Option<String>,
) -> Pieces {
    let (sender, pieces) = mpsc::channel(16);
    let started = Instant::now();
    let input_tokens = crate::agents::estimate_tokens(&input_text);
    let mut work = tokio::spawn(work);
    tokio::spawn(async move {
        let reply = loop {
            tokio::select! {
                reply = &mut work => break reply,
                () = tokio::time::sleep(KEEPALIVE) => if sender.send(None).await.is_err() { return },
            }
        };
        let output_chars = match reply.unwrap_or_else(|_| Reply::Text("Onipa hit an internal error, see errors.log.".into())) {
            Reply::Text(text) => {
                let chars = text.chars().count() as u64;
                let _ = sender.send(Some(text)).await;
                chars
            }
            Reply::Follow(follow) => {
                let (tap_tx, mut tap_rx) = mpsc::channel::<Option<String>>(16);
                let forward_tx = sender.clone();
                let forwarder = tokio::spawn(async move {
                    let mut chars = 0u64;
                    while let Some(item) = tap_rx.recv().await {
                        if let Some(ref s) = item {
                            chars = chars.saturating_add(s.chars().count() as u64);
                        }
                        if forward_tx.send(item).await.is_err() {
                            break;
                        }
                    }
                    chars
                });
                follow.stream(&tap_tx, KEEPALIVE).await;
                drop(tap_tx);
                forwarder.await.unwrap_or(0)
            }
        };
        let duration_secs = started.elapsed().as_secs_f64();
        let output_tokens = if output_chars == 0 { 0 } else { (output_chars + 3) / 4 };
        agents.record_metrics(input_tokens, output_tokens, duration_secs, true);
        let footer = agents.footer_with_metrics(
            model_override.as_deref(),
            input_tokens,
            output_tokens,
            duration_secs,
            true,
        );
        if !footer.is_empty() {
            let _ = sender.send(Some(footer)).await;
        }
    });
    pieces
}

fn preflight(call: &Call, headers: &HeaderMap) -> Response<Body> {
    call.log(StatusCode::NO_CONTENT);
    let wanted = headers.get("access-control-request-headers").cloned();
    let mut response = Response::new(whole(""));
    *response.status_mut() = StatusCode::NO_CONTENT;
    let answer = response.headers_mut();
    answer.insert("access-control-allow-origin", HeaderValue::from_static("*"));
    answer.insert("access-control-allow-methods", HeaderValue::from_static("GET, POST, PUT, PATCH, DELETE, OPTIONS"));
    answer.insert("access-control-allow-headers", wanted.unwrap_or(HeaderValue::from_static("*")));
    response
}

/// Read and forget a refused upload, within limits: a client that is still sending misses the reply.
async fn discard(mut body: Incoming) {
    let read = async {
        let mut size = 0;
        while let Some(Ok(frame)) = body.frame().await {
            size += frame.data_ref().map_or(0, Bytes::len);
            if size > 20_000_000 {
                break;
            }
        }
    };
    let _ = tokio::time::timeout(Duration::from_secs(5), read).await;
}

pub async fn serve(config: Config) -> Result<(), String> {
    // A panic message can quote a request, so only its place is logged.
    std::panic::set_hook(Box::new(|panic| {
        let place = panic.location().map(|l| format!("{}:{}", l.file(), l.line()));
        errorlog::write("gateway_error", &[("at", place.into())]);
        println!("[ERROR] internal error, see errors.log");
    }));
    access::api_key().map_err(|e| format!("The API key cannot be read: {e}"))?;
    let address = (config.host.clone(), config.port);
    let listener = tokio::net::TcpListener::bind(&address).await
        .map_err(|e| format!("Cannot open {}:{}: {e}", address.0, address.1))?;
    let agents = Arc::new(Agents::new(&config));
    let gateway = Arc::new(Gateway {
        backends: Arc::new(Backends::new(config)),
        agents,
        previous: Mutex::default(),
        expired_images: Arc::new(Mutex::default()),
    });
    let config = gateway.backends.config();
    println!("{} gateway: http://{}:{}/v1", config.name, config.host, config.port);
    println!("Models:  {}", config.names().join(", "));
    println!("Running: {}", gateway.backends.detect().await.map_or("none".into(), |m| m.name));
    println!("Provider: {}", gateway.agents.active());
    tunnel::spawn_watchdog();

    #[cfg(unix)]
    let (mut terminate, mut interrupt) = {
        use tokio::signal::unix::{SignalKind, signal};
        (signal(SignalKind::terminate()).map_err(|e| e.to_string())?, signal(SignalKind::interrupt()).map_err(|e| e.to_string())?)
    };
    loop {
        #[cfg(unix)]
        let (stream, client) = tokio::select! {
            _ = terminate.recv() => break,
            _ = interrupt.recv() => break,
            accepted = listener.accept() => match accepted {
                Ok(accepted) => accepted,
                Err(_) => { // such as too many open files
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
        };
        #[cfg(windows)]
        let (stream, client) = tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            accepted = listener.accept() => match accepted {
                Ok(accepted) => accepted,
                Err(_) => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
        };
        let _ = stream.set_nodelay(true);
        let gateway = gateway.clone();
        tokio::spawn(async move {
            let service = hyper::service::service_fn(move |request| {
                let answer = gateway.clone().handle(request, client.ip().to_string());
                async move { Ok::<_, Infallible>(answer.await) }
            });
            let _ = hyper::server::conn::http1::Builder::new().timer(TokioTimer::new())
                .serve_connection(TokioIo::new(stream), service).await;
        });
    }
    drop(listener);
    gateway.agents.close().await;
    if gateway.backends.owns_model() { // leave servers that were started by hand alone
        println!("Stopping the model this gateway started...");
        gateway.backends.shutdown().await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{is_downloadable_file_response, is_file_link};
    use hyper::header::{HeaderMap, HeaderValue};

    #[test]
    fn file_link_matches_valid_paths_and_rejects_traversal() {
        assert!(is_file_link("/images/abcdefghijklmnopqrstuvwxyz123456"));
        assert!(is_file_link("/images/qwen_out_01.png"));
        assert!(is_file_link("/v1/images/generated-123.webp"));
        assert!(is_file_link("/files/report.pdf"));
        assert!(is_file_link("/v1/videos/clip.mp4"));
        assert!(is_file_link("/audio/voice.wav"));
        assert!(is_file_link("/outputs/archive.zip"));
        assert!(!is_file_link("/images/../config.yml"));
        assert!(!is_file_link("/files/sub/file.pdf"));
        assert!(!is_file_link("/health"));
        assert!(!is_file_link("/v1/models"));
    }

    #[test]
    fn downloadable_file_response_detects_media_and_attachments() {
        let mut headers = HeaderMap::new();
        headers.insert("content-type", HeaderValue::from_static("video/mp4"));
        assert!(is_downloadable_file_response(&headers));

        headers.insert("content-type", HeaderValue::from_static("text/plain"));
        assert!(!is_downloadable_file_response(&headers));

        headers.insert("content-disposition", HeaderValue::from_static("attachment; filename=\"notes.txt\""));
        assert!(is_downloadable_file_response(&headers));
    }
}
