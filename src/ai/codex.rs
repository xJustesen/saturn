//! Codex's side of the assistant: `codex app-server`, JSON-RPC over stdio.

use std::collections::{HashMap, HashSet, VecDeque};

use serde_json::{Map, Value, json};
use tokio::process::Command;
use tokio::sync::mpsc::UnboundedReceiver;

use super::client::{Protocol, Sink, drive, program};
use super::{
    AiCommand, AiConfig, AiEvent, Image, MCP_SERVER, ModelInfo, Permission, PermissionRequest,
    ToolContent, TurnOutcome, Usage,
};

pub(crate) async fn run(config: AiConfig, cmd_rx: UnboundedReceiver<AiCommand>, emit: Sink) {
    let mut cmd = Command::new(program(&config));
    cmd.arg("app-server")
        .current_dir(&config.cwd)
        .kill_on_drop(true);
    if !config.use_api_key {
        cmd.env_remove("OPENAI_API_KEY").env_remove("CODEX_API_KEY");
    }
    drive("codex", cmd, Session::new(config, emit), cmd_rx, None).await;
}

/// A request we sent and codex has yet to answer.
enum Sent {
    Initialize,
    Account,
    RateLimits,
    Models,
    Thread { resume: bool },
    TurnStart,
    Interrupt,
}

/// What a server request still waits for.
enum Open {
    /// A command or patch of codex's own.
    Approval,
    /// One of saturn's tools that must be allowed before it runs.
    Gate {
        name: String,
        arguments: Value,
        call_id: Option<String>,
    },
    /// A `ToolCall` the host has yet to answer.
    Tool,
}

struct Session {
    emit: Sink,
    config: AiConfig,
    /// Saturn's tools that run without asking.
    allowed: HashSet<String>,
    next_id: u64,
    sent: HashMap<u64, Sent>,
    /// Open server requests: host id → (JSON-RPC id, what it waits for).
    open: HashMap<String, (Value, Open)>,

    thread: Option<String>,
    thread_error: Option<String>,
    version: Option<String>,
    account_ok: bool,
    logged_out: bool,

    thread_model: Option<String>,
    default_model: Option<String>,
    /// The last `SetModel`, possibly "default".
    chosen: Option<String>,
    /// The model of the last `Ready`; `None` before the first one.
    announced: Option<Option<String>>,

    queue: VecDeque<Vec<Value>>,
    running: bool,
    turn_id: Option<String>,
    interrupt_wanted: bool,
    /// The last item of the turn was an answer, with no tool since.
    after_message: bool,
    /// Paths of the turn's patches, by item id: approvals do not carry them.
    patches: HashMap<String, String>,
    usage: Usage,
    limits: Map<String, Value>,
}

impl Session {
    fn new(config: AiConfig, emit: Sink) -> Self {
        let prefix = format!("mcp__{MCP_SERVER}__");
        let allowed = config
            .allowed_tools
            .iter()
            .filter_map(|t| t.strip_prefix(&prefix))
            .map(String::from)
            .collect();
        Session {
            emit,
            config,
            allowed,
            next_id: 0,
            sent: HashMap::new(),
            open: HashMap::new(),
            thread: None,
            thread_error: None,
            version: None,
            account_ok: false,
            logged_out: false,
            thread_model: None,
            default_model: None,
            chosen: None,
            announced: None,
            queue: VecDeque::new(),
            running: false,
            turn_id: None,
            interrupt_wanted: false,
            after_message: false,
            patches: HashMap::new(),
            usage: Usage::default(),
            limits: Map::new(),
        }
    }

    fn request(&mut self, kind: Sent, method: &str, params: Value) -> Value {
        self.next_id += 1;
        self.sent.insert(self.next_id, kind);
        json!({"id": self.next_id, "method": method, "params": params})
    }

    fn model(&self) -> Option<String> {
        match self.chosen.as_deref() {
            None => self.thread_model.clone(),
            Some("default") if self.config.model.is_none() => self.thread_model.clone(),
            Some("default") => self.default_model.clone(),
            Some(model) => Some(model.to_string()),
        }
    }

    /// Send `Ready` once the account and the thread are there, and again when
    /// the model moved.
    fn announce(&mut self) {
        let Some(session_id) = self.thread.clone() else {
            return;
        };
        let model = self.model();
        if !self.account_ok || self.announced.as_ref() == Some(&model) {
            return;
        }
        self.announced = Some(model.clone());
        (self.emit)(AiEvent::Ready {
            model,
            session_id,
            version: self.version.clone(),
        });
    }

    fn thread_request(&mut self, resume: bool) -> Value {
        let config = &self.config;
        let mut params = json!({
            "cwd": config.cwd,
            "sandbox": "read-only",
            "approvalPolicy": if config.minimal { "never" } else { "on-request" },
        });
        if let Some(model) = &config.model {
            params["model"] = json!(model);
        }
        if let Some(prompt) = &config.system_prompt {
            let key = if config.minimal {
                "baseInstructions"
            } else {
                "developerInstructions"
            };
            params[key] = json!(prompt);
        }
        if config.minimal {
            params["config"] = json!({"features.shell_tool": false, "web_search": "disabled"});
        }
        if resume {
            params["threadId"] = json!(config.resume);
            params["excludeTurns"] = json!(true);
        } else {
            if !config.tools.is_empty() {
                params["dynamicTools"] = config
                    .tools
                    .iter()
                    .map(|t| {
                        json!({"type": "function", "name": t.name,
                            "description": t.description, "inputSchema": t.input_schema})
                    })
                    .collect();
            }
            if config.minimal {
                params["ephemeral"] = json!(true);
            }
        }
        let method = if resume {
            "thread/resume"
        } else {
            "thread/start"
        };
        self.request(Sent::Thread { resume }, method, params)
    }

    /// Start the next queued turn, if one can start.
    fn pump(&mut self) -> Vec<Value> {
        if let Some(message) = &self.thread_error {
            for _ in self.queue.drain(..) {
                (self.emit)(AiEvent::TurnDone {
                    outcome: TurnOutcome::Error(message.clone()),
                    usage: Usage::default(),
                    cost: 0.0,
                });
            }
        }
        if self.running || self.logged_out {
            return Vec::new();
        }
        let Some(thread) = self.thread.clone() else {
            return Vec::new();
        };
        let Some(input) = self.queue.pop_front() else {
            return Vec::new();
        };
        let mut params = json!({"threadId": thread, "input": input});
        if self.chosen.is_some()
            && let Some(model) = self.model()
        {
            params["model"] = json!(model);
        }
        if let Some(effort) = &self.config.effort {
            params["effort"] = json!(effort);
        }
        self.running = true;
        self.usage = Usage::default();
        vec![self.request(Sent::TurnStart, "turn/start", params)]
    }

    fn interrupt(&mut self) -> Vec<Value> {
        let (Some(thread), Some(turn)) = (self.thread.clone(), self.turn_id.clone()) else {
            self.interrupt_wanted = self.running;
            return Vec::new();
        };
        self.interrupt_wanted = false;
        let params = json!({"threadId": thread, "turnId": turn});
        vec![self.request(Sent::Interrupt, "turn/interrupt", params)]
    }

    fn set_turn_id(&mut self, id: &Value) -> Vec<Value> {
        let Some(id) = id.as_str() else {
            return Vec::new();
        };
        self.turn_id = Some(id.to_string());
        if self.interrupt_wanted {
            return self.interrupt();
        }
        Vec::new()
    }

    /// Forget the running turn and withdraw what it was still asking.
    fn close_turn(&mut self) {
        self.running = false;
        self.turn_id = None;
        self.interrupt_wanted = false;
        self.after_message = false;
        self.patches.clear();
        for (id, _) in self.open.drain() {
            (self.emit)(AiEvent::RequestCancelled { id });
        }
    }

    fn turn_done(&self, outcome: TurnOutcome) {
        (self.emit)(AiEvent::TurnDone {
            outcome,
            usage: self.usage,
            cost: 0.0,
        });
    }

    fn not_logged_in(&mut self) {
        self.logged_out = true;
        (self.emit)(AiEvent::NotLoggedIn);
    }

    fn limit_reached(&self) {
        let resets_at = ["primary", "secondary"]
            .iter()
            .filter_map(|w| self.limits.get(*w))
            .filter(|w| w["usedPercent"].as_f64().is_some_and(|p| p >= 100.0))
            .filter_map(|w| w["resetsAt"].as_u64())
            .max();
        (self.emit)(AiEvent::LimitReached { resets_at });
    }

    /// Updates are sparse: a null does not clear what was seen before.
    fn merge_limits(&mut self, snapshot: &Value) {
        let Some(snapshot) = snapshot.as_object() else {
            return;
        };
        for (key, value) in snapshot.iter().filter(|(_, v)| !v.is_null()) {
            self.limits.insert(key.clone(), value.clone());
        }
    }

    fn on_response(&mut self, msg: &Value) -> Vec<Value> {
        let Some(sent) = msg["id"].as_u64().and_then(|id| self.sent.remove(&id)) else {
            return Vec::new();
        };
        let result = &msg["result"];
        let error = msg.get("error").map(|e| {
            e["message"]
                .as_str()
                .unwrap_or("request failed")
                .to_string()
        });
        if let Some(error) = &error {
            tracing::warn!("ai: codex request failed: {error}");
        }
        match sent {
            Sent::Initialize => {
                // `codex/0.177.4 (…)`
                self.version = result["userAgent"]
                    .as_str()
                    .and_then(|ua| ua.split_once('/')?.1.split_whitespace().next())
                    .map(String::from);
                return vec![
                    json!({"method": "initialized"}),
                    self.request(
                        Sent::Account,
                        "account/read",
                        json!({"refreshToken": false}),
                    ),
                    self.request(Sent::RateLimits, "account/rateLimits/read", Value::Null),
                    self.request(Sent::Models, "model/list", json!({})),
                    self.thread_request(self.config.resume.is_some()),
                ];
            }
            Sent::Account => {
                if error.is_none()
                    && result["account"].is_null()
                    && result["requiresOpenaiAuth"] == true
                {
                    self.not_logged_in();
                } else {
                    self.account_ok = true;
                    self.announce();
                }
            }
            Sent::RateLimits => {
                self.merge_limits(&result["rateLimits"]);
                if result["ordinaryUsageAllowed"] == false
                    || !result["rateLimits"]["rateLimitReachedType"].is_null()
                {
                    self.limit_reached();
                }
            }
            Sent::Models => {
                let Some(data) = result["data"].as_array() else {
                    return Vec::new();
                };
                let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
                self.default_model = data
                    .iter()
                    .find(|m| m["isDefault"] == true)
                    .map(|m| text(&m["id"]));
                (self.emit)(AiEvent::Models(
                    data.iter()
                        .filter(|m| m["hidden"] != true)
                        .map(|m| ModelInfo {
                            id: text(&m["id"]),
                            description: text(&m["description"]),
                        })
                        .collect(),
                ));
                self.announce();
            }
            Sent::Thread { resume } => {
                if let Some(error) = error {
                    if resume {
                        return vec![self.thread_request(false)];
                    }
                    self.thread_error = Some(error);
                } else {
                    self.thread = result["thread"]["id"].as_str().map(String::from);
                    self.thread_model = result["model"].as_str().map(String::from);
                    self.announce();
                }
                return self.pump();
            }
            Sent::TurnStart => {
                if let Some(error) = error {
                    self.close_turn();
                    self.turn_done(TurnOutcome::Error(error));
                    return self.pump();
                }
                if self.running {
                    return self.set_turn_id(&result["turn"]["id"]);
                }
            }
            Sent::Interrupt => {}
        }
        Vec::new()
    }

    fn on_notification(&mut self, method: &str, params: &Value) -> Vec<Value> {
        if let Some(thread) = params["threadId"].as_str()
            && self.thread.as_deref() != Some(thread)
        {
            return Vec::new();
        }
        match method {
            "turn/started" => {
                self.running = true;
                return self.set_turn_id(&params["turn"]["id"]);
            }
            "turn/completed" => return self.on_turn_completed(&params["turn"]),
            "item/agentMessage/delta" => {
                if let Some(delta) = params["delta"].as_str() {
                    (self.emit)(AiEvent::TextDelta(delta.to_string()));
                }
            }
            "item/started" => self.on_item(&params["item"], false),
            "item/completed" => self.on_item(&params["item"], true),
            "thread/tokenUsage/updated" => {
                let last = &params["tokenUsage"]["last"];
                let count = |key: &str| last[key].as_u64().unwrap_or_default();
                self.usage = Usage {
                    input_tokens: count("inputTokens"),
                    output_tokens: count("outputTokens"),
                    cache_read_input_tokens: count("cachedInputTokens"),
                    context_tokens: count("inputTokens"),
                    ..Usage::default()
                };
            }
            "account/rateLimits/updated" => {
                self.merge_limits(&params["rateLimits"]);
                if !params["rateLimits"]["rateLimitReachedType"].is_null() {
                    self.limit_reached();
                }
            }
            "serverRequest/resolved" => {
                let id = host_id(&params["requestId"]);
                if self.open.remove(&id).is_some() {
                    (self.emit)(AiEvent::RequestCancelled { id });
                }
            }
            _ => {}
        }
        Vec::new()
    }

    fn on_turn_completed(&mut self, turn: &Value) -> Vec<Value> {
        if !self.running {
            return Vec::new();
        }
        self.close_turn();
        let error = &turn["error"];
        let message = error["message"]
            .as_str()
            .unwrap_or("turn failed")
            .to_string();
        let outcome = match turn["status"].as_str() {
            Some("completed") => TurnOutcome::Completed,
            Some("interrupted") => TurnOutcome::Interrupted,
            _ => match error["codexErrorInfo"].as_str() {
                Some(
                    "usageLimitExceeded"
                    | "apiKeySpendLimitExceeded"
                    | "projectSpendLimitExceeded"
                    | "organizationSpendLimitExceeded",
                ) => {
                    self.limit_reached();
                    TurnOutcome::Limited(message)
                }
                Some("unauthorized") => {
                    self.not_logged_in();
                    return Vec::new();
                }
                _ => TurnOutcome::Error(message),
            },
        };
        self.turn_done(outcome);
        self.pump()
    }

    fn on_item(&mut self, item: &Value, done: bool) {
        let kind = item["type"].as_str().unwrap_or_default();
        let id = item["id"].as_str().unwrap_or_default().to_string();
        if kind == "agentMessage" {
            if !done {
                if self.after_message {
                    (self.emit)(AiEvent::TextDelta("\n\n".to_string()));
                }
                self.after_message = true;
            }
            return;
        }
        let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
        let failed = item["status"] == "failed";
        let refused = failed || item["status"] == "declined";
        let mut images = 0;
        let (name, input, is_error, output) = match kind {
            "dynamicToolCall" => {
                let mut output = String::new();
                for part in item["contentItems"].as_array().into_iter().flatten() {
                    match part["type"].as_str() {
                        Some("inputText") => output.push_str(&text(&part["text"])),
                        Some("inputImage") => images += 1,
                        _ => {}
                    }
                }
                let is_error = failed || item["success"] == false;
                (
                    text(&item["tool"]),
                    item["arguments"].clone(),
                    is_error,
                    output,
                )
            }
            "commandExecution" => (
                "shell".to_string(),
                json!({"command": item["command"]}),
                refused,
                text(&item["aggregatedOutput"]),
            ),
            "fileChange" => {
                let paths: Vec<&str> = item["changes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|c| c["path"].as_str())
                    .collect();
                let paths = paths.join(", ");
                self.patches.insert(id.clone(), paths.clone());
                (
                    "edit".to_string(),
                    json!({"file_path": paths}),
                    refused,
                    String::new(),
                )
            }
            "mcpToolCall" => {
                let content = item["result"]["content"].as_array();
                let mut output: String = content
                    .into_iter()
                    .flatten()
                    .filter_map(|c| c["text"].as_str())
                    .collect();
                if output.is_empty() {
                    output = text(&item["error"]["message"]);
                }
                (
                    text(&item["tool"]),
                    item["arguments"].clone(),
                    failed,
                    output,
                )
            }
            "webSearch" => (
                "web_search".to_string(),
                json!({"query": item["query"]}),
                false,
                String::new(),
            ),
            _ => return,
        };
        self.after_message = false;
        (self.emit)(if done {
            AiEvent::ToolResult {
                id,
                is_error,
                text: output,
                images,
            }
        } else {
            AiEvent::ToolStart {
                id,
                name,
                input,
                parent: None,
            }
        });
    }

    fn on_request(&mut self, rpc_id: Value, method: &str, params: &Value) -> Vec<Value> {
        let id = host_id(&rpc_id);
        match method {
            "item/commandExecution/requestApproval" => {
                let input = json!({"command": params["command"]});
                self.ask(id.clone(), "shell", input, params, &params["itemId"]);
                self.open.insert(id, (rpc_id, Open::Approval));
            }
            "item/fileChange/requestApproval" => {
                let item = params["itemId"].as_str().unwrap_or_default();
                let input = json!({"file_path": self.patches.get(item)});
                self.ask(id.clone(), "edit", input, params, &params["itemId"]);
                self.open.insert(id, (rpc_id, Open::Approval));
            }
            "item/tool/call" => {
                let name = params["tool"].as_str().unwrap_or_default().to_string();
                let arguments = params["arguments"].clone();
                let call_id = params["callId"].as_str().map(String::from);
                if self.allowed.contains(&name) {
                    self.open.insert(id.clone(), (rpc_id, Open::Tool));
                    self.call(id, name, arguments, call_id);
                } else {
                    self.ask(
                        id.clone(),
                        &name,
                        arguments.clone(),
                        params,
                        &params["callId"],
                    );
                    let gate = Open::Gate {
                        name,
                        arguments,
                        call_id,
                    };
                    self.open.insert(id, (rpc_id, gate));
                }
            }
            _ => {
                return vec![json!({"id": rpc_id,
                    "error": {"code": -32601, "message": "not supported by saturn"}})];
            }
        }
        Vec::new()
    }

    fn ask(&self, id: String, tool: &str, input: Value, params: &Value, item: &Value) {
        (self.emit)(AiEvent::PermissionRequest(PermissionRequest {
            id,
            tool_name: tool.to_string(),
            title: None,
            description: params["reason"].as_str().map(String::from),
            input,
            tool_use_id: item.as_str().map(String::from),
            suggestions: vec![json!("acceptForSession")],
            blocked_path: None,
        }));
    }

    fn call(&self, id: String, name: String, arguments: Value, tool_use_id: Option<String>) {
        (self.emit)(AiEvent::ToolCall {
            id,
            name,
            arguments,
            tool_use_id,
        });
    }

    fn on_permission(&mut self, id: String, decision: Permission) -> Vec<Value> {
        let Some((rpc_id, open)) = self.open.remove(&id) else {
            tracing::warn!("ai: no open permission request {id}");
            return Vec::new();
        };
        let result = match (open, decision) {
            (Open::Tool, _) => {
                tracing::warn!("ai: {id} is a tool call, not a permission request");
                self.open.insert(id, (rpc_id, Open::Tool));
                return Vec::new();
            }
            (Open::Approval, Permission::Allow { remember, .. }) => {
                let decision = if remember.is_empty() {
                    "accept"
                } else {
                    "acceptForSession"
                };
                json!({"decision": decision})
            }
            (Open::Approval, Permission::Deny { .. }) => json!({"decision": "decline"}),
            (
                Open::Gate {
                    name,
                    arguments,
                    call_id,
                },
                Permission::Allow {
                    updated_input,
                    remember,
                },
            ) => {
                if !remember.is_empty() {
                    self.allowed.insert(name.clone());
                }
                self.open.insert(id.clone(), (rpc_id, Open::Tool));
                self.call(id, name, updated_input.unwrap_or(arguments), call_id);
                return Vec::new();
            }
            (Open::Gate { .. }, Permission::Deny { message }) => {
                json!({"success": false,
                    "contentItems": [{"type": "inputText", "text": message}]})
            }
        };
        vec![json!({"id": rpc_id, "result": result})]
    }
}

/// The host's ids are strings; codex's are strings or numbers.
fn host_id(id: &Value) -> String {
    id.as_str()
        .map(String::from)
        .unwrap_or_else(|| id.to_string())
}

fn data_url(image: &Image) -> String {
    format!("data:{};base64,{}", image.media_type, image.data)
}

impl Protocol for Session {
    fn start(&mut self) -> Vec<Value> {
        let params = json!({
            "clientInfo": {"name": "saturn", "title": "saturn", "version": env!("CARGO_PKG_VERSION")},
            "capabilities": {"experimentalApi": true, "requestAttestation": false},
        });
        vec![self.request(Sent::Initialize, "initialize", params)]
    }

    fn logged_out(&self) -> bool {
        self.logged_out
    }

    fn emit(&self, ev: AiEvent) {
        (self.emit)(ev);
    }

    fn on_command(&mut self, cmd: AiCommand) -> Vec<Value> {
        match cmd {
            AiCommand::Send { text, images } => {
                let mut input = vec![json!({"type": "text", "text": text})];
                input.extend(
                    images
                        .iter()
                        .map(|i| json!({"type": "image", "url": data_url(i)})),
                );
                self.queue.push_back(input);
                self.pump()
            }
            AiCommand::Interrupt => self.interrupt(),
            AiCommand::SetModel(model) => {
                self.chosen = Some(model);
                self.announced = None;
                self.announce();
                Vec::new()
            }
            AiCommand::PermissionReply { id, decision } => self.on_permission(id, decision),
            AiCommand::ToolReply {
                id,
                content,
                is_error,
            } => {
                if !matches!(self.open.get(&id), Some((_, Open::Tool))) {
                    tracing::warn!("ai: no open tool call {id}");
                    return Vec::new();
                }
                let Some((rpc_id, _)) = self.open.remove(&id) else {
                    return Vec::new();
                };
                let items: Vec<Value> = content
                    .iter()
                    .map(|c| match c {
                        ToolContent::Text(text) => json!({"type": "inputText", "text": text}),
                        ToolContent::Image(i) => {
                            json!({"type": "inputImage", "imageUrl": data_url(i)})
                        }
                    })
                    .collect();
                vec![json!({"id": rpc_id,
                    "result": {"success": !is_error, "contentItems": items}})]
            }
            // Handled by `drive`: it ends the process.
            AiCommand::Shutdown => Vec::new(),
        }
    }

    fn on_line(&mut self, line: &str) -> Vec<Value> {
        let msg: Value = match serde_json::from_str(line) {
            Ok(msg) => msg,
            Err(e) => {
                let head: String = line.chars().take(200).collect();
                tracing::warn!("ai: bad line {head:?}: {e}");
                return Vec::new();
            }
        };
        let id = msg.get("id");
        match (msg["method"].as_str(), id) {
            (Some(method), Some(id)) => self.on_request(id.clone(), method, &msg["params"]),
            (Some(method), None) => self.on_notification(method, &msg["params"]),
            (None, Some(_)) => self.on_response(&msg),
            (None, None) => {
                tracing::warn!("ai: line is neither request nor response: {msg}");
                Vec::new()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::super::fixtures::{self, Row};
    use super::super::{Provider, ToolSpec};
    use super::*;

    type Events = Arc<Mutex<Vec<AiEvent>>>;

    fn session(config: AiConfig) -> (Session, Events) {
        let events = Events::default();
        let sink = events.clone();
        let session = Session::new(config, Box::new(move |ev| sink.lock().unwrap().push(ev)));
        (session, events)
    }

    fn feed(session: &mut Session, msg: Value) -> Vec<Value> {
        session.on_line(&msg.to_string())
    }

    /// A session with its handshake done, on thread `t`.
    fn ready() -> (Session, Events) {
        let (mut s, events) = session(AiConfig::new(Provider::Codex, "/work".into()));
        s.start();
        feed(&mut s, json!({"id": 1, "result": {}}));
        feed(
            &mut s,
            json!({"id": 5, "result": {"thread": {"id": "t"}, "model": "m"}}),
        );
        (s, events)
    }

    fn send(s: &mut Session, text: &str) -> Vec<Value> {
        s.on_command(AiCommand::Send {
            text: text.into(),
            images: Vec::new(),
        })
    }

    fn completed(s: &mut Session, status: &str, error: Value) -> Vec<Value> {
        feed(
            s,
            json!({"method": "turn/completed",
                "params": {"threadId": "t", "turn": {"status": status, "error": error}}}),
        )
    }

    /// The command that makes the session write the recorded line, if any.
    fn command_for(msg: &Value) -> Option<AiCommand> {
        if msg["method"] == "turn/start" {
            return Some(AiCommand::Send {
                text: msg["params"]["input"][0]["text"].as_str()?.into(),
                images: Vec::new(),
            });
        }
        if msg["result"]["decision"] == "decline" {
            return Some(AiCommand::PermissionReply {
                id: msg["id"].to_string(),
                decision: Permission::deny("no"),
            });
        }
        let text = msg["result"]["contentItems"][0]["text"].as_str()?;
        Some(AiCommand::ToolReply {
            id: msg["id"].to_string(),
            content: vec![ToolContent::Text(text.into())],
            is_error: false,
        })
    }

    #[test]
    fn replays_a_recorded_turn() {
        let mut config = AiConfig::new(Provider::Codex, "/work".into());
        config.effort = Some("low".into());
        config.system_prompt = Some("You are inside saturn.".into());
        config.allowed_tools = vec!["mcp__saturn__dummy".into()];
        config.tools = vec![ToolSpec {
            name: "dummy".into(),
            description: "Echo the given text back.".into(),
            input_schema: json!({"type": "object",
                "properties": {"text": {"type": "string"}}, "required": ["text"]}),
        }];
        let (mut s, events) = session(config);
        let mut written: VecDeque<Value> = s.start().into();
        for Row { from_cli, mut msg } in fixtures::load("codex/turn") {
            if from_cli {
                written.extend(feed(&mut s, msg));
                continue;
            }
            if let Some(cmd) = command_for(&msg) {
                written.extend(s.on_command(cmd));
            }
            if let Some(version) = msg.pointer_mut("/params/clientInfo/version") {
                *version = json!(env!("CARGO_PKG_VERSION"));
            }
            assert_eq!(written.pop_front(), Some(msg));
        }
        assert!(written.is_empty(), "{written:?}");

        let events = events.lock().unwrap();
        let mut text = String::new();
        let mut tools = Vec::new();
        for event in events.iter() {
            match event {
                AiEvent::TextDelta(t) => text.push_str(t),
                AiEvent::ToolStart { name, .. } => tools.push(name.clone()),
                AiEvent::ToolResult { is_error, text, .. } => {
                    tools.push(format!("{is_error} {text}"));
                }
                _ => {}
            }
        }
        assert_eq!(
            text,
            "I’ll call the dummy tool first.pong from saturnThe patch was rejected. \
             I stopped without creating `x.txt`."
        );
        assert_eq!(tools, ["dummy", "false pong from saturn", "edit", "true "]);
        assert!(matches!(
            events.last(),
            Some(AiEvent::TurnDone {
                outcome: TurnOutcome::Completed,
                usage: Usage {
                    context_tokens: 14563,
                    ..
                },
                ..
            })
        ));
    }

    #[test]
    fn unlisted_tool_asks_before_it_is_called() {
        let (mut s, events) = ready();
        events.lock().unwrap().clear();
        let written = feed(
            &mut s,
            json!({"id": 7, "method": "item/tool/call",
                "params": {"threadId": "t", "callId": "c", "tool": "run_cells", "arguments": {}}}),
        );
        assert!(written.is_empty());
        assert!(matches!(
            events.lock().unwrap()[..],
            [AiEvent::PermissionRequest(_)]
        ));
        s.on_command(AiCommand::PermissionReply {
            id: "7".into(),
            decision: Permission::allow(),
        });
        assert!(matches!(
            events.lock().unwrap().last(),
            Some(AiEvent::ToolCall { id, .. }) if id == "7"
        ));
    }

    #[test]
    fn spent_usage_limits_the_turn() {
        let (mut s, events) = ready();
        send(&mut s, "hi");
        feed(
            &mut s,
            json!({"method": "account/rateLimits/updated", "params": {"rateLimits":
                {"primary": {"usedPercent": 100, "resetsAt": 42}}}}),
        );
        events.lock().unwrap().clear();
        completed(
            &mut s,
            "failed",
            json!({"message": "out", "codexErrorInfo": "usageLimitExceeded"}),
        );
        assert!(matches!(
            &events.lock().unwrap()[..],
            [
                AiEvent::LimitReached {
                    resets_at: Some(42)
                },
                AiEvent::TurnDone { outcome: TurnOutcome::Limited(m), .. }
            ] if m == "out"
        ));
    }

    #[test]
    fn missing_account_is_not_logged_in() {
        let (mut s, events) = session(AiConfig::new(Provider::Codex, "/work".into()));
        s.start();
        feed(&mut s, json!({"id": 1, "result": {}}));
        feed(
            &mut s,
            json!({"id": 2, "result": {"account": null, "requiresOpenaiAuth": true}}),
        );
        assert!(s.logged_out());
        assert!(matches!(events.lock().unwrap()[..], [AiEvent::NotLoggedIn]));
    }

    #[test]
    fn message_sent_mid_turn_waits_for_the_next() {
        let (mut s, _) = ready();
        send(&mut s, "one");
        assert!(send(&mut s, "two").is_empty());
        let written = completed(&mut s, "completed", Value::Null);
        assert_eq!(written[0]["method"], "turn/start");
        assert_eq!(written[0]["params"]["input"][0]["text"], "two");
    }
}
