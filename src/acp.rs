//! Asking Claude to work on the notes, through the Agent Client Protocol (ACP).
//!
//! Plinx is the ACP *client*. It starts an agent (by default the Claude adapter, see
//! [`DEFAULT_AGENT_COMMAND`]), talks newline-delimited JSON-RPC 2.0 (ACP v1) over its
//! stdin and stdout, opens a session, sends it prompts one after the other (the user can
//! answer Claude's questions), and serves what the agent asks for meanwhile: file reads and
//! writes, and permissions for its own tools, both limited by a [`Sandbox`].

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::config::expand_home;
use crate::plaud::{Result, find_program, node_command};

/// Runs Claude Code as an ACP agent (it reuses the login of the `claude` CLI).
pub const DEFAULT_AGENT_COMMAND: &str = "npx -y @agentclientprotocol/claude-agent-acp";
/// The Claude model, by default. Without the user's settings, the agent's own default may
/// be a model that the account cannot use.
pub const DEFAULT_MODEL: &str = "opus";
const PROTOCOL_VERSION: u64 = 1;
/// The only Claude Code tools Plinx gives Claude: reading, searching and editing files, and
/// its to-do list. No shell, no web, no subagents: whatever they do is out of Plinx's sight.
const CLAUDE_TOOLS: [&str; 6] = ["Read", "Glob", "Grep", "Edit", "Write", "TodoWrite"];
/// The permission mode in which Claude Code asks before each edit.
const ASKING_MODE: &str = "default";
/// How long the agent has to end its turn after a cancel.
const CANCEL_GRACE: Duration = Duration::from_secs(10);
/// How long the agent has to exit once its input is closed, before it is killed.
const EXIT_GRACE: Duration = Duration::from_secs(3);

/// Something that happened while the agent worked, for the conversation panel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// About the connection, such as the agent's name.
    Info(String),
    /// A piece of the agent's answer.
    Text(String),
    /// A piece of the agent's reasoning.
    Thought(String),
    /// The agent's plan, one line per entry.
    Plan(Vec<String>),
    /// A tool call started or changed.
    Tool {
        id: String,
        title: String,
        kind: String,
        status: String,
    },
    /// A file the agent read through Plinx.
    Read(PathBuf),
    /// A file the agent wrote through Plinx.
    Wrote(PathBuf),
    /// A permission Plinx gave.
    Allowed(String),
    /// A request Plinx refused, and why.
    Refused(String),
}

/// How to start a session.
#[derive(Clone, Debug)]
pub struct SessionConfig {
    pub sandbox: Sandbox,
    /// The Claude model (such as `opus`), if not the agent's default. Other agents ignore it.
    pub model: Option<String>,
}

/// Something that starts agent sessions: the ACP agent, or a mock in tests.
pub trait Assistant: Send + Sync + 'static {
    /// Starts a session in which the agent may touch what `config.sandbox` allows.
    fn start(
        &self,
        config: SessionConfig,
        on_event: &mut dyn FnMut(Event),
    ) -> Result<Box<dyn Session>>;
}

/// A conversation with the agent. Dropping it stops the agent.
pub trait Session: Send {
    /// Sends `prompt` and serves the agent until its turn ends, reporting what happens to
    /// `on_event`; returns its final answer. Setting `cancel` stops the turn.
    fn prompt(
        &mut self,
        prompt: &str,
        cancel: &AtomicBool,
        on_event: &mut dyn FnMut(Event),
    ) -> Result<String>;
}

/// What the agent may touch: it reads anything under the root, and writes only the files
/// and folders it is given.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sandbox {
    root: PathBuf,
    writable: Vec<PathBuf>,
}

impl Sandbox {
    /// `writable` paths are relative to `root`: files, or folders for everything in them.
    pub fn new(root: &Path, writable: &[&Path]) -> Self {
        let root = normalize(&root.canonicalize().unwrap_or_else(|_| root.to_owned()));
        let writable = writable.iter().map(|w| normalize(&root.join(w))).collect();
        Self { root, writable }
    }

    /// The root, without symbolic links: the agent's working folder.
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn can_read(&self, path: &Path) -> bool {
        path.is_absolute() && normalize(path).starts_with(&self.root)
    }

    pub fn can_write(&self, path: &Path) -> bool {
        let path = normalize(path);
        path.is_absolute() && self.writable.iter().any(|w| path.starts_with(w))
    }

    /// What can be written, for messages.
    fn writable_text(&self) -> String {
        let names: Vec<String> = self
            .writable
            .iter()
            .map(|w| w.display().to_string())
            .collect();
        names.join(", ")
    }
}

/// Removes `.` and `..` without touching the disk (the file may not exist yet).
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

/// The program and arguments of the agent command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
}

impl AgentCommand {
    /// Splits `command` like a shell would (quotes and backslashes, nothing else). A bare
    /// program name is looked up on PATH, then in nvm, like `plaud`.
    pub fn parse(command: &str) -> Result<Self> {
        let mut words = split_words(command)?.into_iter();
        let program = words.next().ok_or("the agent command is empty")?;
        let program = if program.contains('/') || program.starts_with('~') {
            expand_home(&program)
        } else {
            find_program(&program)
        };
        Ok(Self {
            program,
            args: words.collect(),
        })
    }
}

fn split_words(command: &str) -> Result<Vec<String>> {
    let (mut words, mut word, mut in_word) = (Vec::new(), String::new(), false);
    let mut quote: Option<char> = None;
    let mut chars = command.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('"') | None, '\\') => {
                word.extend(chars.next());
                in_word = true;
            }
            (Some(_), c) => word.push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                in_word = true;
            }
            (None, c) if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            (None, c) => {
                word.push(c);
                in_word = true;
            }
        }
    }
    if quote.is_some() {
        return Err("unclosed quote in the agent command".to_owned());
    }
    if in_word {
        words.push(word);
    }
    Ok(words)
}

/// The agent started from a command, such as [`DEFAULT_AGENT_COMMAND`].
pub struct AcpAgent {
    command: AgentCommand,
}

impl AcpAgent {
    pub fn new(command: &str) -> Result<Self> {
        Ok(Self {
            command: AgentCommand::parse(command)?,
        })
    }
}

impl Assistant for AcpAgent {
    fn start(
        &self,
        config: SessionConfig,
        on_event: &mut dyn FnMut(Event),
    ) -> Result<Box<dyn Session>> {
        let program = &self.command.program;
        let mut child = node_command(program)
            .args(&self.command.args)
            .current_dir(config.sandbox.root())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("cannot start `{}`: {e}", program.display()))?;
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            let _ = child.kill();
            return Err("cannot talk to the agent".to_owned());
        };
        // The last lines of its error output explain why it stopped, if it does.
        let stderr_tail = Arc::new(Mutex::new(VecDeque::new()));
        {
            let tail = Arc::clone(&stderr_tail);
            std::thread::spawn(move || {
                for line in BufReader::new(stderr)
                    .lines()
                    .map_while(std::io::Result::ok)
                {
                    let mut tail = tail.lock().expect("stderr tail poisoned");
                    if tail.len() == 5 {
                        tail.pop_front();
                    }
                    tail.push_back(line);
                }
            });
        }
        let mut session = AcpSession {
            connection: None,
            child: Some(child),
            stderr_tail,
        };
        let connection =
            open_session(stdout, stdin, config, on_event).map_err(|e| session.explain(e))?;
        session.connection = Some(connection);
        Ok(Box::new(session))
    }
}

const AGENT_STOPPED: &str = "the agent stopped";

/// A session with an agent process, which is stopped when the session is dropped.
struct AcpSession {
    connection: Option<Connection<ChildStdin>>,
    child: Option<Child>,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
}

impl AcpSession {
    /// Adds the end of the agent's error output to `error` when it stopped.
    fn explain(&self, error: String) -> String {
        let tail = self.stderr_tail.lock().expect("stderr tail poisoned");
        if error.ends_with(AGENT_STOPPED) && !tail.is_empty() {
            let lines: Vec<&str> = tail.iter().map(String::as_str).collect();
            format!("{error}: {}", lines.join(" / "))
        } else {
            error
        }
    }
}

impl Session for AcpSession {
    fn prompt(
        &mut self,
        prompt: &str,
        cancel: &AtomicBool,
        on_event: &mut dyn FnMut(Event),
    ) -> Result<String> {
        let connection = self.connection.as_mut().ok_or(AGENT_STOPPED)?;
        let result = connection.prompt(prompt, cancel, on_event);
        result.map_err(|e| self.explain(e))
    }
}

impl Drop for AcpSession {
    fn drop(&mut self) {
        let connection = self.connection.take();
        let Some(mut child) = self.child.take() else {
            return;
        };
        // In the background, not to hold up the interface: close its input, give it a
        // moment to exit by itself (so that what `npx` started exits too), then stop it.
        std::thread::spawn(move || {
            drop(connection);
            let deadline = Instant::now() + EXIT_GRACE;
            while child.try_wait().ok().flatten().is_none() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = child.kill();
            let _ = child.wait();
        });
    }
}

/// Opens an ACP session: `reader` is the agent's output, `writer` its input.
pub fn open_session<W: Write>(
    reader: impl Read + Send + 'static,
    writer: W,
    config: SessionConfig,
    on_event: &mut dyn FnMut(Event),
) -> Result<Connection<W>> {
    let mut connection = Connection {
        writer,
        incoming: read_lines(reader),
        next_id: 0,
        session_id: String::new(),
        sandbox: config.sandbox,
        tools: HashMap::new(),
        reply: String::new(),
    };
    connection.open(config.model.as_deref(), on_event)?;
    Ok(connection)
}

/// Sends each line of `reader` on a channel, which disconnects at the end of the input.
fn read_lines(reader: impl Read + Send + 'static) -> Receiver<String> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        for line in BufReader::new(reader)
            .lines()
            .map_while(std::io::Result::ok)
        {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    rx
}

/// A JSON-RPC error: from the agent, or local (code 0).
struct RpcError {
    code: i64,
    message: String,
}

impl RpcError {
    fn local(message: impl Into<String>) -> Self {
        Self {
            code: 0,
            message: message.into(),
        }
    }
}

/// What is known of a tool call, merged from its updates.
#[derive(Clone, Debug, Default)]
struct ToolInfo {
    title: String,
    kind: String,
    status: String,
    paths: Vec<PathBuf>,
}

/// An open ACP session.
pub struct Connection<W: Write> {
    writer: W,
    incoming: Receiver<String>,
    next_id: u64,
    session_id: String,
    sandbox: Sandbox,
    tools: HashMap<String, ToolInfo>,
    /// What the agent said since its last tool call.
    reply: String,
}

/// Never set: the start of a session cannot be cancelled.
static NO_CANCEL: AtomicBool = AtomicBool::new(false);

impl<W: Write> Connection<W> {
    fn open(&mut self, model: Option<&str>, on_event: &mut dyn FnMut(Event)) -> Result<()> {
        let params = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "clientCapabilities": {
                "fs": {"readTextFile": true, "writeTextFile": true},
                "terminal": false,
            },
            "clientInfo": {"name": "plinx", "title": "Plinx", "version": env!("CARGO_PKG_VERSION")},
        });
        let init = self
            .call("initialize", params, &NO_CANCEL, on_event)
            .map_err(|e| format!("the agent did not start: {}", e.message))?;
        let version = init["protocolVersion"].as_u64();
        if version != Some(PROTOCOL_VERSION) {
            return Err(format!(
                "the agent speaks ACP version {}, Plinx speaks version {PROTOCOL_VERSION}",
                init["protocolVersion"]
            ));
        }
        let info = &init["agentInfo"];
        if let Some(name) = info["title"].as_str().or(info["name"].as_str()) {
            let version = info["version"].as_str().unwrap_or_default();
            on_event(Event::Info(format!("Connected to {name} {version}")));
        }

        // The Claude adapter does not read and write files through the client: Claude's own
        // tools do, and Plinx only sees them through permission requests. So give Claude no
        // shell, and none of the user's Claude Code settings, whose rules could allow edits
        // without asking. Other agents ignore this.
        let mut claude_options = json!({"tools": CLAUDE_TOOLS, "settingSources": []});
        if let Some(model) = model {
            claude_options["model"] = json!(model);
        }
        let params = json!({
            "cwd": self.sandbox.root(),
            "mcpServers": [],
            "_meta": {"claudeCode": {"options": claude_options}},
        });
        let session = self
            .call("session/new", params, &NO_CANCEL, on_event)
            .map_err(|e| match e.code {
                -32000 => format!(
                    "Claude is not logged in: run `claude` in a terminal and log in with \
                     /login ({})",
                    e.message
                ),
                _ => format!("the agent could not start a session: {}", e.message),
            })?;
        self.session_id = session["sessionId"]
            .as_str()
            .ok_or("the agent gave no session id")?
            .to_owned();
        self.ask_before_edits(&session["modes"], on_event)
    }

    /// Sends `prompt` and serves the agent until its turn ends; returns its final answer:
    /// what it said after its last tool call.
    pub fn prompt(
        &mut self,
        prompt: &str,
        cancel: &AtomicBool,
        on_event: &mut dyn FnMut(Event),
    ) -> Result<String> {
        self.reply.clear();
        let params = json!({
            "sessionId": self.session_id,
            "prompt": [{"type": "text", "text": prompt}],
        });
        let result = self
            .call("session/prompt", params, cancel, on_event)
            .map_err(|e| e.message)?;
        match result["stopReason"].as_str().unwrap_or("end_turn") {
            "end_turn" => Ok(self.reply.trim().to_owned()),
            "cancelled" => Err("cancelled".to_owned()),
            "refusal" => Err("Claude refused to do this".to_owned()),
            other => Err(format!("Claude stopped before the end ({other})")),
        }
    }

    /// Puts the session in the mode where the agent asks before each edit (the Claude
    /// adapter may start in `auto`, where Claude approves its own tool calls). An agent
    /// without modes is left as it is.
    fn ask_before_edits(&mut self, modes: &Value, on_event: &mut dyn FnMut(Event)) -> Result<()> {
        let Some(available) = modes["availableModes"].as_array() else {
            return Ok(());
        };
        if modes["currentModeId"] == ASKING_MODE {
            return Ok(());
        }
        if !available.iter().any(|m| m["id"] == ASKING_MODE) {
            return Err(format!(
                "the agent has no “{ASKING_MODE}” mode, where it asks before changing files: \
                 Plinx cannot keep it to the notes it may change"
            ));
        }
        let params = json!({"sessionId": self.session_id, "modeId": ASKING_MODE});
        self.call("session/set_mode", params, &NO_CANCEL, on_event)
            .map_err(|e| format!("cannot make the agent ask before edits: {}", e.message))?;
        let previous = modes["currentModeId"].as_str().unwrap_or("?");
        on_event(Event::Info(format!(
            "Switched from mode “{previous}” to “{ASKING_MODE}”"
        )));
        Ok(())
    }

    fn send(&mut self, message: Value) -> std::result::Result<(), RpcError> {
        writeln!(self.writer, "{message}")
            .and_then(|()| self.writer.flush())
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::BrokenPipe => RpcError::local(AGENT_STOPPED),
                _ => RpcError::local(format!("cannot write to the agent: {e}")),
            })
    }

    /// Sends a request and serves the agent until its answer comes.
    fn call(
        &mut self,
        method: &str,
        params: Value,
        cancel: &AtomicBool,
        on_event: &mut dyn FnMut(Event),
    ) -> std::result::Result<Value, RpcError> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        let mut cancel_deadline: Option<Instant> = None;
        loop {
            if cancel_deadline.is_none()
                && cancel.load(Ordering::Relaxed)
                && !self.session_id.is_empty()
            {
                let params = json!({"sessionId": self.session_id});
                self.send(json!({"jsonrpc": "2.0", "method": "session/cancel", "params": params}))?;
                cancel_deadline = Some(Instant::now() + CANCEL_GRACE);
            }
            if cancel_deadline.is_some_and(|d| Instant::now() > d) {
                return Err(RpcError::local("cancelled"));
            }
            let line = match self.incoming.recv_timeout(Duration::from_millis(100)) {
                Ok(line) => line,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return Err(RpcError::local(AGENT_STOPPED)),
            };
            let Ok(message) = serde_json::from_str::<Value>(&line) else {
                continue; // not a message: some log line
            };
            let params = &message["params"];
            match (message["method"].as_str(), message.get("id")) {
                (Some(method), Some(request_id)) => {
                    let response = match self.handle_request(method, params, on_event) {
                        Ok(result) => json!({"jsonrpc": "2.0", "id": request_id, "result": result}),
                        Err((code, message)) => json!({
                            "jsonrpc": "2.0",
                            "id": request_id,
                            "error": {"code": code, "message": message},
                        }),
                    };
                    self.send(response)?;
                }
                (Some(method), None) => self.handle_notification(method, params, on_event),
                (None, Some(response_id)) if response_id.as_u64() == Some(id) => {
                    if let Some(error) = message.get("error") {
                        let mut text = error["message"].as_str().unwrap_or("error").to_owned();
                        if let Some(data) = error.get("data").filter(|d| !d.is_null()) {
                            text += &format!(" ({data})");
                        }
                        return Err(RpcError {
                            code: error["code"].as_i64().unwrap_or(0),
                            message: text,
                        });
                    }
                    return Ok(message.get("result").cloned().unwrap_or(Value::Null));
                }
                _ => {} // an answer to something else
            }
        }
    }

    fn handle_request(
        &mut self,
        method: &str,
        params: &Value,
        on_event: &mut dyn FnMut(Event),
    ) -> std::result::Result<Value, (i64, String)> {
        const INVALID: i64 = -32602;
        const FAILED: i64 = -32603;
        let path = || {
            params["path"]
                .as_str()
                .map(PathBuf::from)
                .ok_or((INVALID, "no path".to_owned()))
        };
        match method {
            "fs/read_text_file" => {
                let path = path()?;
                if !self.sandbox.can_read(&path) {
                    on_event(Event::Refused(format!(
                        "reading {}: outside the notes folder",
                        path.display()
                    )));
                    return Err((
                        INVALID,
                        format!(
                            "Plinx only gives access to the notes folder {}",
                            self.sandbox.root().display()
                        ),
                    ));
                }
                let text = std::fs::read_to_string(&path)
                    .map_err(|e| (FAILED, format!("cannot read {}: {e}", path.display())))?;
                let text = slice_lines(&text, params["line"].as_u64(), params["limit"].as_u64());
                on_event(Event::Read(path));
                Ok(json!({"content": text}))
            }
            "fs/write_text_file" => {
                let path = path()?;
                if !self.sandbox.can_write(&path) {
                    on_event(Event::Refused(format!(
                        "writing {}: only {} may be changed",
                        path.display(),
                        self.sandbox.writable_text()
                    )));
                    return Err((
                        INVALID,
                        format!(
                            "Plinx only lets you change {}",
                            self.sandbox.writable_text()
                        ),
                    ));
                }
                let content = params["content"].as_str().unwrap_or_default();
                if let Some(dir) = path.parent() {
                    std::fs::create_dir_all(dir)
                        .map_err(|e| (FAILED, format!("cannot create {}: {e}", dir.display())))?;
                }
                std::fs::write(&path, content)
                    .map_err(|e| (FAILED, format!("cannot write {}: {e}", path.display())))?;
                on_event(Event::Wrote(path));
                Ok(json!({}))
            }
            "session/request_permission" => Ok(self.permission(params, on_event)),
            _ => Err((-32601, format!("Plinx does not support {method}"))),
        }
    }

    /// Answers a permission request: reads in the notes folder and edits of the writable
    /// paths are allowed, everything else (commands, web access, other files) refused.
    fn permission(&mut self, params: &Value, on_event: &mut dyn FnMut(Event)) -> Value {
        let call = &params["toolCall"];
        let tool = self.update_tool(call);
        let title = if tool.title.is_empty() {
            "a tool".to_owned()
        } else {
            tool.title.clone()
        };
        let sandbox = &self.sandbox;
        let refusal = match tool.kind.as_str() {
            "read" | "search" | "think" => (!tool.paths.iter().all(|p| sandbox.can_read(p)))
                .then(|| "outside the notes folder".to_owned()),
            "edit" => (tool.paths.is_empty() || !tool.paths.iter().all(|p| sandbox.can_write(p)))
                .then(|| format!("only {} may be changed", sandbox.writable_text())),
            "" => Some("unknown tool".to_owned()),
            kind => Some(format!("{kind} tools are not allowed")),
        };
        let kinds: &[&str] = match refusal {
            None => &["allow_once", "allow_always"],
            Some(_) => &["reject_once", "reject_always"],
        };
        let options = params["options"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let option = kinds
            .iter()
            .find_map(|kind| options.iter().find(|o| o["kind"] == *kind))
            .and_then(|o| o["optionId"].as_str());
        on_event(match refusal {
            None => Event::Allowed(title),
            Some(why) => Event::Refused(format!("{title}: {why}")),
        });
        match option {
            Some(id) => json!({"outcome": {"outcome": "selected", "optionId": id}}),
            None => json!({"outcome": {"outcome": "cancelled"}}),
        }
    }

    /// Merges a tool call or tool call update into what is known of it.
    fn update_tool(&mut self, update: &Value) -> ToolInfo {
        let id = update["toolCallId"].as_str().unwrap_or_default().to_owned();
        let tool = self.tools.entry(id).or_default();
        for (field, value) in [
            (&mut tool.title, &update["title"]),
            (&mut tool.kind, &update["kind"]),
            (&mut tool.status, &update["status"]),
        ] {
            if let Some(v) = value.as_str() {
                *field = v.to_owned();
            }
        }
        let mut paths: Vec<PathBuf> = update["locations"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|l| l["path"].as_str().map(PathBuf::from))
            .collect();
        for key in ["file_path", "path", "notebook_path"] {
            if let Some(p) = update["rawInput"][key].as_str() {
                paths.push(PathBuf::from(p));
            }
        }
        if !paths.is_empty() {
            tool.paths = paths;
        }
        tool.clone()
    }

    fn handle_notification(
        &mut self,
        method: &str,
        params: &Value,
        on_event: &mut dyn FnMut(Event),
    ) {
        if method != "session/update" {
            return;
        }
        let update = &params["update"];
        let text = update["content"]["text"].as_str();
        match update["sessionUpdate"].as_str().unwrap_or_default() {
            "agent_message_chunk" => {
                if let Some(text) = text {
                    self.reply.push_str(text);
                    on_event(Event::Text(text.to_owned()));
                }
            }
            "agent_thought_chunk" => {
                if let Some(text) = text {
                    on_event(Event::Thought(text.to_owned()));
                }
            }
            kind @ ("tool_call" | "tool_call_update") => {
                if kind == "tool_call" {
                    self.reply.clear();
                }
                let tool = self.update_tool(update);
                on_event(Event::Tool {
                    id: update["toolCallId"].as_str().unwrap_or_default().to_owned(),
                    title: tool.title,
                    kind: tool.kind,
                    status: tool.status,
                });
            }
            "plan" => {
                let entries = update["entries"].as_array().into_iter().flatten();
                let lines = entries
                    .map(|e| {
                        let mark = match e["status"].as_str() {
                            Some("completed") => "☑",
                            Some("in_progress") => "▸",
                            _ => "☐",
                        };
                        format!("{mark} {}", e["content"].as_str().unwrap_or_default())
                    })
                    .collect();
                on_event(Event::Plan(lines));
            }
            _ => {}
        }
    }
}

/// Lines `line` (1-based) to `line + limit` of `text`, all of it by default.
fn slice_lines(text: &str, line: Option<u64>, limit: Option<u64>) -> String {
    if line.is_none() && limit.is_none() {
        return text.to_owned();
    }
    let skip = usize::try_from(line.unwrap_or(1).saturating_sub(1)).unwrap_or(usize::MAX);
    let take = limit.map_or(usize::MAX, |l| usize::try_from(l).unwrap_or(usize::MAX));
    text.split_inclusive('\n').skip(skip).take(take).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{PipeReader, PipeWriter};

    #[test]
    fn splits_commands() {
        assert_eq!(
            split_words(r#"npx -y "@scope/pkg name" 'a b' c\ d"#).unwrap(),
            ["npx", "-y", "@scope/pkg name", "a b", "c d"]
        );
        assert_eq!(split_words(r#"x "" y"#).unwrap(), ["x", "", "y"]);
        assert!(split_words("x 'open").is_err());
        assert!(AgentCommand::parse("  ").is_err());
        let command = AgentCommand::parse("/opt/agent --acp").unwrap();
        assert_eq!(command.program, Path::new("/opt/agent"));
        assert_eq!(command.args, ["--acp"]);
    }

    #[test]
    fn sandbox_limits_reads_and_writes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let sandbox = Sandbox::new(&root, &[Path::new("A/summary.md"), Path::new("notes")]);
        assert!(sandbox.can_read(&root.join("B/transcript.txt")));
        assert!(!sandbox.can_read(Path::new("/etc/passwd")));
        assert!(!sandbox.can_read(&root.join("../outside")));
        assert!(!sandbox.can_read(Path::new("relative")));
        assert!(sandbox.can_write(&root.join("A/summary.md")));
        assert!(sandbox.can_write(&root.join("notes/projects/x.md")));
        assert!(sandbox.can_write(&root.join("B/../notes/x.md")));
        assert!(!sandbox.can_write(&root.join("A/transcript.txt")));
        assert!(!sandbox.can_write(&root.join("notes/../A/transcript.txt")));
    }

    #[test]
    fn slices_lines() {
        assert_eq!(slice_lines("a\nb\nc\n", None, None), "a\nb\nc\n");
        assert_eq!(slice_lines("a\nb\nc\n", Some(2), Some(1)), "b\n");
        assert_eq!(slice_lines("a\nb\nc", Some(2), None), "b\nc");
    }

    /// The agent side of a connection, for tests.
    struct FakeAgent {
        lines: std::io::Lines<BufReader<PipeReader>>,
        output: PipeWriter,
    }

    impl FakeAgent {
        fn recv(&mut self) -> Value {
            serde_json::from_str(&self.lines.next().unwrap().unwrap()).unwrap()
        }

        fn send(&mut self, message: Value) {
            writeln!(self.output, "{message}").unwrap();
        }

        fn update(&mut self, update: Value) {
            self.send(json!({"jsonrpc": "2.0", "method": "session/update",
                "params": {"sessionId": "s1", "update": update}}));
        }

        /// Sends a request and returns the client's answer.
        fn request(&mut self, id: u64, method: &str, params: Value) -> Value {
            self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
            let answer = self.recv();
            assert_eq!(answer["id"], id);
            answer
        }

        /// Answers `initialize` and `session/new`; returns the prompt request.
        fn start(&mut self, root: &Path) -> Value {
            let init = self.recv();
            assert_eq!(init["method"], "initialize");
            assert_eq!(init["params"]["protocolVersion"], 1);
            assert_eq!(
                init["params"]["clientCapabilities"]["fs"]["writeTextFile"],
                true
            );
            self.send(json!({"jsonrpc": "2.0", "id": init["id"], "result": {
                "protocolVersion": 1, "agentInfo": {"name": "fake", "version": "1.0"}}}));
            let new = self.recv();
            assert_eq!(new["method"], "session/new");
            assert_eq!(new["params"]["cwd"], json!(root));
            let options = &new["params"]["_meta"]["claudeCode"]["options"];
            assert_eq!(options["settingSources"], json!([]));
            assert_eq!(options["model"], "opus");
            assert!(
                !options["tools"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("Bash"))
            );
            self.send(json!({"jsonrpc": "2.0", "id": new["id"], "result": {"sessionId": "s1"}}));
            let prompt = self.recv();
            assert_eq!(prompt["method"], "session/prompt");
            assert_eq!(prompt["params"]["sessionId"], "s1");
            prompt
        }
    }

    /// What a test session needs.
    struct Task {
        prompts: Vec<&'static str>,
        sandbox: Sandbox,
        cancel: Arc<AtomicBool>,
    }

    /// Runs `script` as the agent of a session for `task`, which sends its prompts one
    /// after the other; returns the last answer.
    fn with_agent(
        task: &Task,
        script: impl FnOnce(FakeAgent) + Send + 'static,
    ) -> (Result<String>, Vec<Event>) {
        let (client_in, agent_out) = std::io::pipe().unwrap();
        let (agent_in, client_out) = std::io::pipe().unwrap();
        let agent = std::thread::spawn(move || {
            script(FakeAgent {
                lines: BufReader::new(agent_in).lines(),
                output: agent_out,
            });
        });
        let mut events = Vec::new();
        let on_event = &mut |e| events.push(e);
        let config = SessionConfig {
            sandbox: task.sandbox.clone(),
            model: Some("opus".to_owned()),
        };
        let result = open_session(client_in, client_out, config, on_event).and_then(|mut c| {
            let mut answer = Ok(String::new());
            for prompt in &task.prompts {
                answer = Ok(c.prompt(prompt, &task.cancel, on_event)?);
            }
            answer
        });
        agent.join().unwrap();
        (result, events)
    }

    fn task(root: &Path, writable: &[&Path]) -> Task {
        Task {
            prompts: vec!["check the note"],
            sandbox: Sandbox::new(root, writable),
            cancel: Arc::default(),
        }
    }

    #[test]
    fn serves_the_agent_within_the_sandbox() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("Note")).unwrap();
        std::fs::write(root.join("Note/summary.md"), "line1\nline2\nline3\n").unwrap();
        let task = task(&root, &[Path::new("Note/summary.md")]);
        let summary = root.join("Note/summary.md");
        let other = root.join("Other/summary.md");

        let script = {
            let (root, summary, other) = (root.clone(), summary.clone(), other.clone());
            move |mut agent: FakeAgent| {
                let prompt = agent.start(&root);
                assert_eq!(prompt["params"]["prompt"][0]["text"], "check the note");
                writeln!(agent.output, "some log line, not JSON").unwrap();
                agent.update(json!({"sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "Let me read it."}}));
                agent.update(json!({"sessionUpdate": "tool_call", "toolCallId": "t1",
                    "title": "Read summary", "kind": "read", "status": "pending"}));

                let read = agent.request(
                    100,
                    "fs/read_text_file",
                    json!({"sessionId": "s1", "path": summary, "line": 2, "limit": 1}),
                );
                assert_eq!(read["result"]["content"], "line2\n");
                let read = agent.request(
                    101,
                    "fs/read_text_file",
                    json!({"sessionId": "s1", "path": "/etc/passwd"}),
                );
                assert!(
                    read["error"]["message"]
                        .as_str()
                        .unwrap()
                        .contains("notes folder")
                );

                let options = json!([
                    {"optionId": "yes", "name": "Allow", "kind": "allow_once"},
                    {"optionId": "no", "name": "Reject", "kind": "reject_once"}]);
                let outside = agent.request(
                    102,
                    "session/request_permission",
                    json!({
                    "sessionId": "s1", "options": options,
                    "toolCall": {"toolCallId": "t2", "title": "Edit other", "kind": "edit",
                        "locations": [{"path": other}]}}),
                );
                assert_eq!(outside["result"]["outcome"]["optionId"], "no");
                let command = agent.request(
                    103,
                    "session/request_permission",
                    json!({
                    "sessionId": "s1", "options": options,
                    "toolCall": {"toolCallId": "t3", "title": "rm -rf /", "kind": "execute"}}),
                );
                assert_eq!(command["result"]["outcome"]["optionId"], "no");
                // Known from an earlier tool_call: the request only names its id.
                agent.update(json!({"sessionUpdate": "tool_call", "toolCallId": "t4",
                    "title": "Edit summary", "kind": "edit",
                    "rawInput": {"file_path": summary}}));
                let edit = agent.request(
                    104,
                    "session/request_permission",
                    json!({
                    "sessionId": "s1", "options": options, "toolCall": {"toolCallId": "t4"}}),
                );
                assert_eq!(edit["result"]["outcome"]["optionId"], "yes");

                let write = agent.request(
                    105,
                    "fs/write_text_file",
                    json!({"sessionId": "s1", "path": summary, "content": "fixed\n"}),
                );
                assert_eq!(write["result"], json!({}));
                let write = agent.request(
                    106,
                    "fs/write_text_file",
                    json!({"sessionId": "s1", "path": other, "content": "no"}),
                );
                assert!(write.get("error").is_some());
                let terminal = agent.request(107, "terminal/create", json!({"command": "ls"}));
                assert_eq!(terminal["error"]["code"], -32601);

                agent.update(json!({"sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "Fixed one "}}));
                agent.update(json!({"sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "term."}}));
                agent.send(json!({"jsonrpc": "2.0", "id": prompt["id"],
                    "result": {"stopReason": "end_turn"}}));
            }
        };
        let (result, events) = with_agent(&task, script);

        assert_eq!(result.unwrap(), "Fixed one term.");
        assert_eq!(std::fs::read_to_string(&summary).unwrap(), "fixed\n");
        assert!(!other.exists());
        assert_eq!(events[0], Event::Info("Connected to fake 1.0".to_owned()));
        assert!(events.contains(&Event::Read(summary.clone())));
        assert!(events.contains(&Event::Wrote(summary)));
        assert!(events.contains(&Event::Allowed("Edit summary".to_owned())));
        let refused = events
            .iter()
            .filter(|e| matches!(e, Event::Refused(_)))
            .count();
        assert_eq!(refused, 4); // /etc/passwd, edit of other, the command, the write of other
    }

    #[test]
    fn cancels_the_turn() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let task = task(&root, &[]);
        task.cancel.store(true, Ordering::Relaxed);
        let script = move |mut agent: FakeAgent| {
            let prompt = agent.start(&root);
            let cancel = agent.recv();
            assert_eq!(cancel["method"], "session/cancel");
            assert_eq!(cancel["params"]["sessionId"], "s1");
            agent.send(json!({"jsonrpc": "2.0", "id": prompt["id"],
                "result": {"stopReason": "cancelled"}}));
        };
        let (result, _) = with_agent(&task, script);
        assert_eq!(result.unwrap_err(), "cancelled");
    }

    #[test]
    fn reports_login_and_early_exit() {
        let tmp = tempfile::tempdir().unwrap();
        let task = task(tmp.path(), &[]);
        let script = |mut agent: FakeAgent| {
            let init = agent.recv();
            agent.send(
                json!({"jsonrpc": "2.0", "id": init["id"], "result": {"protocolVersion": 1}}),
            );
            let new = agent.recv();
            agent.send(json!({"jsonrpc": "2.0", "id": new["id"],
                "error": {"code": -32000, "message": "Authentication required"}}));
        };
        let (result, _) = with_agent(&task, script);
        assert!(result.unwrap_err().contains("not logged in"));

        let (result, _) = with_agent(&task, |agent: FakeAgent| drop(agent));
        assert!(result.unwrap_err().contains(AGENT_STOPPED));
    }

    /// Answers `initialize`, then `session/new` with `modes`.
    fn start_with_modes(agent: &mut FakeAgent, modes: Value) {
        let init = agent.recv();
        agent.send(json!({"jsonrpc": "2.0", "id": init["id"], "result": {"protocolVersion": 1}}));
        let new = agent.recv();
        agent.send(json!({"jsonrpc": "2.0", "id": new["id"],
            "result": {"sessionId": "s1", "modes": modes}}));
    }

    #[test]
    fn makes_the_agent_ask_before_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let task = task(tmp.path(), &[]);
        let script = |mut agent: FakeAgent| {
            start_with_modes(
                &mut agent,
                json!({"currentModeId": "auto", "availableModes": [
                {"id": "auto", "name": "Auto"}, {"id": "default", "name": "Default"}]}),
            );
            let set = agent.recv();
            assert_eq!(set["method"], "session/set_mode");
            assert_eq!(
                set["params"],
                json!({"sessionId": "s1", "modeId": "default"})
            );
            agent.send(json!({"jsonrpc": "2.0", "id": set["id"], "result": {}}));
            let prompt = agent.recv();
            assert_eq!(prompt["method"], "session/prompt");
            agent.send(json!({"jsonrpc": "2.0", "id": prompt["id"],
                "result": {"stopReason": "end_turn"}}));
        };
        let (result, events) = with_agent(&task, script);
        assert_eq!(result.unwrap(), "");
        assert!(events.contains(&Event::Info(
            "Switched from mode “auto” to “default”".to_owned()
        )));

        // No mode that asks: nothing is sent to Claude.
        let script = |mut agent: FakeAgent| {
            start_with_modes(
                &mut agent,
                json!({"currentModeId": "auto", "availableModes": [
                {"id": "auto", "name": "Auto"}]}),
            );
        };
        let (result, _) = with_agent(&task, script);
        assert!(result.unwrap_err().contains("asks before changing files"));
    }

    #[test]
    fn reports_a_missing_program() {
        let tmp = tempfile::tempdir().unwrap();
        let agent = AcpAgent::new("/no/such/agent --acp").unwrap();
        let config = SessionConfig {
            sandbox: Sandbox::new(tmp.path(), &[]),
            model: None,
        };
        let err = agent.start(config, &mut |_| {}).err().unwrap();
        assert!(err.contains("cannot start `/no/such/agent`"), "{err}");
    }

    #[test]
    fn keeps_the_session_for_the_next_prompts() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let mut task = task(&root, &[]);
        task.prompts = vec!["first", "second"];
        let script = move |mut agent: FakeAgent| {
            let first = agent.start(&root);
            assert_eq!(first["params"]["prompt"][0]["text"], "first");
            agent.update(json!({"sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "## Questions\n1. Who?"}}));
            agent.send(json!({"jsonrpc": "2.0", "id": first["id"],
                "result": {"stopReason": "end_turn"}}));
            let second = agent.recv();
            assert_eq!(second["method"], "session/prompt");
            assert_eq!(second["params"]["sessionId"], "s1");
            assert_eq!(second["params"]["prompt"][0]["text"], "second");
            agent.update(json!({"sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "Thanks."}}));
            agent.send(json!({"jsonrpc": "2.0", "id": second["id"],
                "result": {"stopReason": "end_turn"}}));
        };
        let (result, events) = with_agent(&task, script);
        // Each answer starts afresh.
        assert_eq!(result.unwrap(), "Thanks.");
        assert!(events.contains(&Event::Text("## Questions\n1. Who?".to_owned())));
    }
}
