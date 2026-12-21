//! A minimal Agent Client Protocol (ACP) client: run one prompt through any ACP agent with our MCP tool server.
//!
//! ACP (https://agentclientprotocol.com) is how editors drive coding agents: JSON-RPC 2.0 over the agent's
//! stdin/stdout, one message per line. The same client drives Claude (claude-agent-acp), Codex (codex-acp),
//! Gemini CLI (`gemini --acp`), OpenCode and others, each signed in by its own user through its own vendor's
//! login. This client never sees or handles a credential: whatever the agent's own login left on disk, or the
//! key in its environment, is the agent's.
//!
//! One run: initialize -> session/new (cwd, our MCP tool server, the system prompt, built-in tools off where
//! the agent supports it) -> session/prompt -> a stream of session/update until the prompt returns a
//! stopReason. The agent asks permission before a tool call; only our tool server's tools are allowed,
//! anything else is refused, and so is every fs/* and terminal/* request. Every message both ways is logged
//! to `<run_dir>/acp.<role>.jsonl`.

use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const PROTOCOL_VERSION: u64 = 1;
/// Our MCP server's name in session/new; the agent names its tools after it (`mcp__rip__disc_titles`).
pub const TOOL_SERVER: &str = "rip";

#[derive(Debug)]
pub enum AcpError {
    /// No answer within the time limit.
    Timeout(String),
    /// The agent answered with a JSON-RPC error.
    Rpc(String),
    /// The agent's stdout closed (it exited) or its stdin did.
    Gone(String),
}

impl fmt::Display for AcpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AcpError::Timeout(s) | AcpError::Rpc(s) | AcpError::Gone(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for AcpError {}

/// One line of the transcript: when, which way, the message.
fn transcript_line(dir: &str, msg: &Value) -> String {
    let t = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
    let mut line = serde_json::Map::new();
    line.insert("t".into(), json!((t * 1000.0).round() / 1000.0));
    line.insert(dir.into(), msg.clone());
    format!("{}\n", Value::Object(line))
}

/// The name of the tool a session/request_permission asks about: claude-agent-acp puts the real tool name in
/// `_meta.claudeCode.toolName`; other agents only give a title.
pub fn permission_tool_name(params: &Value) -> String {
    let call = params.get("toolCall").unwrap_or(&Value::Null);
    call.pointer("/_meta/claudeCode/toolName")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| call.get("title").and_then(Value::as_str))
        .unwrap_or("")
        .to_string()
}

/// Whether a tool name belongs to our tool server, however the agent spells the server prefix.
pub fn is_our_tool(name: &str) -> bool {
    [format!("mcp__{TOOL_SERVER}__"), format!("{TOOL_SERVER}__"), format!("{TOOL_SERVER}."), format!("{TOOL_SERVER}/")]
        .iter()
        .any(|p| name.starts_with(p.as_str()))
}

/// The answer to a session/request_permission, and the record of it: allow our tools once (or always),
/// reject anything else; cancelled if the agent offered no fitting option.
pub fn permission_answer(params: &Value) -> (Value, Value) {
    let name = permission_tool_name(params);
    let ours = is_our_tool(&name);
    let want: &[&str] = if ours { &["allow_once", "allow_always"] } else { &["reject_once", "reject_always"] };
    let opts = params.get("options").and_then(Value::as_array).cloned().unwrap_or_default();
    let pick = want.iter().find_map(|k| opts.iter().find(|o| o.get("kind").and_then(Value::as_str) == Some(k)));
    let option_id = pick.and_then(|o| o.get("optionId")).cloned();
    let outcome = match &option_id {
        Some(id) => json!({"outcome": "selected", "optionId": id}),
        None => json!({"outcome": "cancelled"}),
    };
    (json!({"outcome": outcome}), json!({"tool": name, "allowed": ours, "option": option_id}))
}

/// What the client answers to a request from the agent: Ok(result) or Err((code, message)).
/// No file system or terminal for the agent: our tools are its only way to touch anything.
pub fn answer_request(method: &str, params: &Value, permissions: &Mutex<Vec<Value>>) -> Result<Value, (i64, String)> {
    if method == "session/request_permission" {
        let (result, record) = permission_answer(params);
        permissions.lock().unwrap().push(record);
        return Ok(result);
    }
    Err((-32601, format!("{method} is not offered by this client")))
}

struct Io {
    to_agent: Option<Box<dyn Write + Send>>,
    log: Box<dyn Write + Send>,
}

struct Pending {
    waiting: HashMap<u64, Sender<Value>>,
    closed: bool,
}

struct Shared {
    io: Mutex<Io>,
    pending: Mutex<Pending>,
    updates: Mutex<Vec<Value>>,
    permissions: Mutex<Vec<Value>>,
}

impl Shared {
    fn write(&self, msg: &Value) -> Result<(), AcpError> {
        let mut io = self.io.lock().unwrap();
        io.log.write_all(transcript_line("out", msg).as_bytes()).ok();
        io.log.flush().ok();
        let Some(w) = io.to_agent.as_mut() else { return Err(AcpError::Gone("agent stdin is closed".into())) };
        w.write_all(format!("{msg}\n").as_bytes()).and_then(|_| w.flush()).map_err(|e| AcpError::Gone(format!("writing to the agent: {e}")))
    }

    fn log_in(&self, msg: &Value) {
        let mut io = self.io.lock().unwrap();
        io.log.write_all(transcript_line("in", msg).as_bytes()).ok();
        io.log.flush().ok();
    }

    fn read_loop(&self, from_agent: impl BufRead) {
        for line in from_agent.lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
            self.log_in(&msg);
            let method = msg.get("method").and_then(Value::as_str);
            let id = msg.get("id").filter(|v| !v.is_null());
            match (method, id) {
                (Some(m), Some(id)) => {
                    let params = msg.get("params").cloned().unwrap_or(Value::Null);
                    let reply = match answer_request(m, &params, &self.permissions) {
                        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
                        Err((code, message)) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}),
                    };
                    self.write(&reply).ok();
                }
                (Some("session/update"), None) => {
                    if let Some(u) = msg.pointer("/params/update") {
                        self.updates.lock().unwrap().push(u.clone());
                    }
                }
                (Some(_), None) => {}
                (None, Some(id)) => {
                    if let Some(tx) = id.as_u64().and_then(|n| self.pending.lock().unwrap().waiting.remove(&n)) {
                        tx.send(msg).ok();
                    }
                }
                (None, None) => {}
            }
        }
        // The agent is gone: every request still waiting fails at once.
        let mut p = self.pending.lock().unwrap();
        p.closed = true;
        p.waiting.clear();
    }
}

/// A JSON-RPC connection to an ACP agent.
pub struct Client {
    shared: Arc<Shared>,
    next_id: AtomicU64,
    child: Option<Child>,
}

impl Client {
    /// Start the agent: `command` with exactly `env`, in `cwd`, its stderr into `stderr`, the transcript
    /// appended to `log`.
    pub fn spawn(command: &[String], env: &BTreeMap<String, String>, log: &Path, stderr: &Path, cwd: &Path) -> anyhow::Result<Client> {
        let (prog, args) = command.split_first().ok_or_else(|| anyhow::anyhow!("empty agent command"))?;
        let mut child = Command::new(prog)
            .args(args)
            .env_clear()
            .envs(env)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(File::create(stderr)?)
            .spawn()
            .map_err(|e| anyhow::anyhow!("{prog}: {e}"))?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let log = std::fs::OpenOptions::new().create(true).append(true).open(log)?;
        let mut c = Client::over(BufReader::new(stdout), Box::new(stdin), Box::new(log));
        c.child = Some(child);
        Ok(c)
    }

    /// A connection over any pair of streams (tests).
    pub fn over(from_agent: impl BufRead + Send + 'static, to_agent: Box<dyn Write + Send>, log: Box<dyn Write + Send>) -> Client {
        let shared = Arc::new(Shared {
            io: Mutex::new(Io { to_agent: Some(to_agent), log }),
            pending: Mutex::new(Pending { waiting: HashMap::new(), closed: false }),
            updates: Mutex::new(Vec::new()),
            permissions: Mutex::new(Vec::new()),
        });
        let s = shared.clone();
        std::thread::spawn(move || s.read_loop(from_agent));
        Client { shared, next_id: AtomicU64::new(0), child: None }
    }

    /// Send a request and wait for its answer (`None`: no limit).
    pub fn request(&self, method: &str, params: Value, timeout: Option<Duration>) -> Result<Value, AcpError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let (tx, rx) = mpsc::channel();
        {
            let mut p = self.shared.pending.lock().unwrap();
            if p.closed {
                return Err(AcpError::Gone(format!("{method}: the agent has exited")));
            }
            p.waiting.insert(id, tx);
        }
        self.shared.write(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        let msg = match timeout {
            Some(t) => rx.recv_timeout(t).map_err(|e| match e {
                RecvTimeoutError::Timeout => AcpError::Timeout(format!("{method}: no answer in {} s", t.as_secs())),
                RecvTimeoutError::Disconnected => AcpError::Gone(format!("{method}: the agent exited")),
            }),
            None => rx.recv().map_err(|_| AcpError::Gone(format!("{method}: the agent exited"))),
        };
        let msg = msg.inspect_err(|_| {
            self.shared.pending.lock().unwrap().waiting.remove(&id);
        })?;
        if let Some(err) = msg.get("error") {
            return Err(AcpError::Rpc(format!("{method}: {err}")));
        }
        Ok(msg.get("result").cloned().unwrap_or(Value::Null))
    }

    pub fn notify(&self, method: &str, params: Value) -> Result<(), AcpError> {
        self.shared.write(&json!({"jsonrpc": "2.0", "method": method, "params": params}))
    }

    /// The session/update payloads so far.
    pub fn updates(&self) -> Vec<Value> {
        self.shared.updates.lock().unwrap().clone()
    }

    /// The permission requests answered so far.
    pub fn permissions(&self) -> Vec<Value> {
        self.shared.permissions.lock().unwrap().clone()
    }

    /// Close the agent's stdin, give it ten seconds to exit, then kill it.
    pub fn close(&mut self) {
        self.shared.io.lock().unwrap().to_agent = None;
        if let Some(mut child) = self.child.take() {
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(10) {
                if let Ok(Some(_)) = child.try_wait() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            child.kill().ok();
            child.wait().ok();
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.close();
    }
}

/// One agent run.
pub struct RunSpec<'a> {
    pub command: &'a [String],
    pub env: &'a BTreeMap<String, String>,
    pub run_dir: &'a Path,
    pub role: &'a str,
    pub system_prompt: &'a str,
    pub prompt: &'a str,
    /// Our MCP tool server: an absolute command and its arguments.
    pub tool_server: &'a [String],
    pub tool_env: &'a BTreeMap<String, String>,
    pub model: &'a str,
    pub timeout: Duration,
}

/// claude-agent-acp only (other agents ignore `_meta`): replace Claude Code's own system prompt, no built-in
/// tools, no settings files, only our tool server's tools, nothing persisted. Without strictMcpConfig and
/// ENABLE_CLAUDEAI_MCP_SERVERS=false the user's claude.ai connectors join the session.
pub fn claude_session_meta(system_prompt: &str, model: &str) -> Value {
    let mut options = json!({
        "settingSources": [],
        "allowedTools": [format!("mcp__{TOOL_SERVER}__*")],
        "persistSession": false,
        "strictMcpConfig": true,
        "env": {"ENABLE_CLAUDEAI_MCP_SERVERS": "false"}
    });
    if !model.is_empty() {
        options["model"] = json!(model);
    }
    json!({"systemPrompt": system_prompt, "disableBuiltInTools": true, "claudeCode": {"options": options}})
}

/// The MCP server entry for session/new.
pub fn mcp_server_entry(tool_server: &[String], tool_env: &BTreeMap<String, String>) -> Value {
    json!({
        "type": "stdio",
        "name": TOOL_SERVER,
        "command": tool_server.first().cloned().unwrap_or_default(),
        "args": tool_server.get(1..).unwrap_or_default(),
        "env": tool_env.iter().map(|(k, v)| json!({"name": k, "value": v})).collect::<Vec<_>>()
    })
}

/// The run record from what the agent streamed: its text (last 4000 characters), tool call titles,
/// the last usage_update and the cost it reports.
pub fn summarize_updates(out: &mut serde_json::Map<String, Value>, updates: &[Value]) {
    let kind = |u: &Value, k: &str| u.get("sessionUpdate").and_then(Value::as_str) == Some(k);
    let text: String = updates.iter().filter(|u| kind(u, "agent_message_chunk")).filter_map(|u| u.pointer("/content/text").and_then(Value::as_str)).collect();
    out.insert("agent_text".into(), json!(crate::util::tail(&text, 4000)));
    out.insert("tool_calls".into(), json!(updates.iter().filter(|u| kind(u, "tool_call")).map(|u| u.get("title").cloned().unwrap_or(Value::Null)).collect::<Vec<_>>()));
    if let Some(u) = updates.iter().rev().find(|u| kind(u, "usage_update")) {
        out.insert("usage_update".into(), u.clone());
        if let Some(c) = u.pointer("/cost/amount") {
            out.insert("cost_usd".into(), c.clone());
        }
    }
}

fn utc_z() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// One prompt through an ACP agent. Returns what happened: stop reason (or `error`), the agent's text, tool
/// calls seen, permissions asked, usage and cost if the agent reported them.
pub fn run(spec: &RunSpec) -> anyhow::Result<Value> {
    std::fs::create_dir_all(spec.run_dir)?;
    let log: PathBuf = spec.run_dir.join(format!("acp.{}.jsonl", spec.role));
    let stderr = spec.run_dir.join(format!("agent.{}.stderr.txt", spec.role));
    let t0 = Instant::now();
    let mut out = serde_json::Map::new();
    out.insert("role".into(), json!(spec.role));
    out.insert("agent".into(), json!(spec.command.first()));
    out.insert("started".into(), json!(utc_z()));
    let mut client = Client::spawn(spec.command, spec.env, &log, &stderr, spec.run_dir)?;
    if let Err(e) = session(&client, spec, &mut out) {
        out.insert("error".into(), json!(e.to_string()));
    }
    client.close();
    out.insert("seconds".into(), json!(t0.elapsed().as_secs()));
    summarize_updates(&mut out, &client.updates());
    out.insert("permissions".into(), json!(client.permissions()));
    Ok(Value::Object(out))
}

fn session(client: &Client, spec: &RunSpec, out: &mut serde_json::Map<String, Value>) -> Result<(), AcpError> {
    let init = client.request(
        "initialize",
        json!({
            "protocolVersion": PROTOCOL_VERSION,
            "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false},
            "clientInfo": {"name": "disc-ripper", "version": env!("CARGO_PKG_VERSION")}
        }),
        Some(Duration::from_secs(120)),
    )?;
    let agent_info = init.get("agentInfo").cloned().unwrap_or(Value::Null);
    out.insert("agent_info".into(), agent_info.clone());
    if init.get("authMethods").is_some_and(|m| m.as_array().is_some_and(|a| !a.is_empty()))
        && let Some(method) = std::env::var("DR_ACP_AUTHENTICATE").ok().filter(|m| !m.is_empty()) {
        client.request("authenticate", json!({"methodId": method}), Some(Duration::from_secs(300)))?;
    }
    let caps = init.get("agentCapabilities").cloned().unwrap_or(Value::Null);
    let program = Path::new(spec.command.first().map(String::as_str).unwrap_or("")).file_name().and_then(|n| n.to_str()).unwrap_or("");
    let claude = agent_info.to_string().to_lowercase().contains("claude") || program.contains("claude");

    let mut new = json!({
        "cwd": spec.run_dir.to_string_lossy(),
        "mcpServers": [mcp_server_entry(spec.tool_server, spec.tool_env)],
        "_meta": claude_session_meta(spec.system_prompt, spec.model),
    });
    let mut text = spec.prompt.to_string();
    let offered = |v: Option<&Value>| match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Object(o)) => !o.is_empty(),
        Some(_) => true,
    };
    if offered(caps.get("systemPrompt")) || offered(caps.pointer("/sessionCapabilities/systemPrompt")) {
        new["systemPrompt"] = json!({"mode": "override", "content": [{"type": "text", "text": spec.system_prompt}]});
    } else if !claude {
        // No way to set a system prompt: it goes in front of the prompt.
        text = format!("<instructions>\n{}\n</instructions>\n\n{}", spec.system_prompt, spec.prompt);
    }
    let sess = client.request("session/new", new, Some(Duration::from_secs(300)))?;
    let sid = sess.get("sessionId").cloned().ok_or_else(|| AcpError::Rpc("session/new: no sessionId".into()))?;
    out.insert("session_id".into(), sid.clone());
    if !spec.model.is_empty() && !claude
        && let Err(e) = client.request("session/set_model", json!({"sessionId": sid, "modelId": spec.model}), Some(Duration::from_secs(60))) {
        out.insert("set_model_error".into(), json!(e.to_string()));
    }
    match client.request("session/prompt", json!({"sessionId": sid, "prompt": [{"type": "text", "text": text}]}), Some(spec.timeout)) {
        Ok(res) => {
            out.insert("stop_reason".into(), res.get("stopReason").cloned().unwrap_or(Value::Null));
            let usage = res.get("usage").filter(|u| !u.is_null()).or_else(|| res.pointer("/_meta/usage")).cloned().unwrap_or(Value::Null);
            out.insert("usage".into(), usage);
        }
        Err(AcpError::Timeout(_)) => {
            client.notify("session/cancel", json!({"sessionId": sid})).ok();
            out.insert("stop_reason".into(), json!("timeout"));
        }
        Err(e) => return Err(e),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufReader, PipeReader, PipeWriter};

    fn perm(name: Option<&str>, title: &str, kinds: &[&str]) -> Value {
        let opts: Vec<Value> = kinds.iter().map(|k| json!({"kind": k, "optionId": format!("id-{k}"), "name": k})).collect();
        let mut call = json!({"toolCallId": "t1", "title": title});
        if let Some(n) = name {
            call["_meta"] = json!({"claudeCode": {"toolName": n}});
        }
        json!({"sessionId": "s", "toolCall": call, "options": opts})
    }

    #[test]
    fn permissions_allow_only_our_tools() {
        let all = ["allow_always", "allow_once", "reject_once"];
        let (a, r) = permission_answer(&perm(Some("mcp__rip__scan"), "scan", &all));
        assert_eq!(a, json!({"outcome": {"outcome": "selected", "optionId": "id-allow_once"}}));
        assert_eq!(r["allowed"], true);
        let (a, r) = permission_answer(&perm(Some("Bash"), "mcp__rip__fake", &all));
        assert_eq!(a["outcome"]["optionId"], "id-reject_once");
        assert_eq!(r["tool"], "Bash");
        let (a, _) = permission_answer(&perm(None, "rip/disc_titles", &["allow_always"]));
        assert_eq!(a["outcome"]["optionId"], "id-allow_always");
        let (a, r) = permission_answer(&perm(None, "Write /etc/passwd", &["allow_once"]));
        assert_eq!(a, json!({"outcome": {"outcome": "cancelled"}}));
        assert_eq!(r["allowed"], false);
        assert!(!is_our_tool("mcp__ripper__x") && !is_our_tool("riptide"));
    }

    #[test]
    fn fs_and_terminal_are_refused() {
        let p = Mutex::new(Vec::new());
        for m in ["fs/read_text_file", "fs/write_text_file", "terminal/create", "x/other"] {
            assert_eq!(answer_request(m, &json!({}), &p).unwrap_err().0, -32601);
        }
        assert!(p.lock().unwrap().is_empty());
    }

    #[test]
    fn claude_meta_is_strict() {
        let m = claude_session_meta("SYS", "haiku");
        assert_eq!(m["systemPrompt"], "SYS");
        assert_eq!(m["disableBuiltInTools"], true);
        let o = &m["claudeCode"]["options"];
        assert_eq!(o["strictMcpConfig"], true);
        assert_eq!(o["settingSources"], json!([]));
        assert_eq!(o["allowedTools"], json!(["mcp__rip__*"]));
        assert_eq!(o["env"]["ENABLE_CLAUDEAI_MCP_SERVERS"], "false");
        assert_eq!(o["persistSession"], false);
        assert_eq!(o["model"], "haiku");
        assert!(claude_session_meta("S", "")["claudeCode"]["options"].get("model").is_none());
        let env = BTreeMap::from([("RIP_ROLE".to_string(), "identifier".to_string())]);
        let e = mcp_server_entry(&["/bin/x".into(), "mcp-server".into()], &env);
        assert_eq!(e, json!({"type": "stdio", "name": "rip", "command": "/bin/x", "args": ["mcp-server"], "env": [{"name": "RIP_ROLE", "value": "identifier"}]}));
    }

    #[derive(Clone, Default)]
    struct Buf(Arc<Mutex<Vec<u8>>>);
    impl Write for Buf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A scripted agent on the other end of two pipes: answers each request it reads with `script`.
    fn fake_agent(script: impl Fn(&Value, &mut PipeWriter, &mut BufReader<PipeReader>) + Send + 'static) -> (Client, Buf) {
        let (c_read, mut a_write) = std::io::pipe().unwrap();
        let (a_read, c_write) = std::io::pipe().unwrap();
        std::thread::spawn(move || {
            let mut r = BufReader::new(a_read);
            let mut line = String::new();
            while r.read_line(&mut line).unwrap_or(0) > 0 {
                let msg: Value = serde_json::from_str(&line).unwrap();
                line.clear();
                script(&msg, &mut a_write, &mut r);
            }
        });
        let log = Buf::default();
        (Client::over(BufReader::new(c_read), Box::new(c_write), Box::new(log.clone())), log)
    }

    fn send(w: &mut PipeWriter, v: Value) {
        writeln!(w, "{v}").unwrap();
    }

    #[test]
    fn framing_requests_updates_and_agent_requests() {
        let (client, log) = fake_agent(|msg, w, r| {
            let id = msg["id"].clone();
            match msg["method"].as_str() {
                Some("initialize") => send(w, json!({"jsonrpc": "2.0", "id": id, "result": {"protocolVersion": 1, "agentInfo": {"name": "fake"}}})),
                Some("session/prompt") => {
                    send(w, json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s", "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Hel"}}}}));
                    w.write_all(b"\n   \nnot json\n").unwrap();
                    send(w, json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s", "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "lo"}}}}));
                    send(w, json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s", "update": {"sessionUpdate": "tool_call", "title": "mcp__rip__disc_titles"}}}));
                    send(w, json!({"jsonrpc": "2.0", "id": "p1", "method": "session/request_permission", "params": perm(Some("Bash"), "Bash", &["allow_once", "reject_once"])}));
                    send(w, json!({"jsonrpc": "2.0", "id": 77, "method": "fs/read_text_file", "params": {"path": "/etc/passwd"}}));
                    // Wait for both answers before finishing the prompt.
                    let mut answers = Vec::new();
                    let mut line = String::new();
                    while answers.len() < 2 && r.read_line(&mut line).unwrap() > 0 {
                        answers.push(serde_json::from_str::<Value>(&line).unwrap());
                        line.clear();
                    }
                    assert_eq!(answers[0]["id"], "p1");
                    assert_eq!(answers[0]["result"]["outcome"]["optionId"], "id-reject_once");
                    assert_eq!(answers[1]["id"], 77);
                    assert_eq!(answers[1]["error"]["code"], -32601);
                    send(w, json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s", "update": {"sessionUpdate": "usage_update", "used": 5, "size": 10, "cost": {"amount": 0.0123, "currency": "USD"}}}}));
                    send(w, json!({"jsonrpc": "2.0", "id": id, "result": {"stopReason": "end_turn"}}));
                }
                Some("bad") => send(w, json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32600, "message": "no"}})),
                _ => {}
            }
        });
        let init = client.request("initialize", json!({}), Some(Duration::from_secs(5))).unwrap();
        assert_eq!(init["agentInfo"]["name"], "fake");
        let res = client.request("session/prompt", json!({"sessionId": "s"}), Some(Duration::from_secs(5))).unwrap();
        assert_eq!(res["stopReason"], "end_turn");
        assert!(matches!(client.request("bad", json!({}), Some(Duration::from_secs(5))), Err(AcpError::Rpc(_))));
        assert!(matches!(client.request("silent", json!({}), Some(Duration::from_millis(100))), Err(AcpError::Timeout(_))));
        let mut out = serde_json::Map::new();
        summarize_updates(&mut out, &client.updates());
        assert_eq!(out["agent_text"], "Hello");
        assert_eq!(out["tool_calls"], json!(["mcp__rip__disc_titles"]));
        assert_eq!(out["cost_usd"], 0.0123);
        assert_eq!(client.permissions(), vec![json!({"tool": "Bash", "allowed": false, "option": "id-reject_once"})]);
        let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        let lines: Vec<Value> = log.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert!(lines.iter().all(|l| l["t"].is_f64() && (l.get("in").is_some() ^ l.get("out").is_some())));
        assert_eq!(lines[0]["out"]["method"], "initialize");
        assert_eq!(lines[0]["out"]["jsonrpc"], "2.0");
    }

    #[test]
    fn agent_exit_fails_waiting_requests() {
        let (c_read, a_write) = std::io::pipe().unwrap();
        let (_a_read, c_write) = std::io::pipe().unwrap();
        let client = Client::over(BufReader::new(c_read), Box::new(c_write), Box::new(Buf::default()));
        let t = std::thread::spawn(move || client.request("initialize", json!({}), Some(Duration::from_secs(10))));
        std::thread::sleep(Duration::from_millis(100));
        drop(a_write);
        assert!(matches!(t.join().unwrap(), Err(AcpError::Gone(_))));
    }
    /// Live: the real agent (DR_LIVE_AGENT, a JSON command list) with the tool server in DR_TOOL_SERVER, model
    /// haiku. Asks the agent to name its tools without calling any, to check it sees only ours.
    /// `cargo test live_tool_inventory -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_tool_inventory() {
        let command: Vec<String> = serde_json::from_str(&std::env::var("DR_LIVE_AGENT").unwrap()).unwrap();
        let server: Vec<String> = serde_json::from_str(&std::env::var("DR_TOOL_SERVER").unwrap()).unwrap();
        let dir = std::env::var("DR_LIVE_DIR").map(PathBuf::from).unwrap_or_else(|_| std::env::temp_dir().join("acp-live"));
        let env = crate::identify::agent_env();
        let tenv = BTreeMap::new();
        let res = run(&RunSpec {
            command: &command,
            env: &env,
            run_dir: &dir,
            role: "inventory",
            system_prompt: "You are a test harness probe. Answer briefly.",
            prompt: "List the exact name of every tool you can call, one per line, nothing else. Do not call any tool.",
            tool_server: &server,
            tool_env: &tenv,
            model: "haiku",
            timeout: Duration::from_secs(180),
        })
        .unwrap();
        println!("{}", crate::tools::pretty(&res));
        assert_eq!(res["stop_reason"], "end_turn");
        let text = res["agent_text"].as_str().unwrap();
        for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
            let name = line.trim_start_matches(['-', '*', ' ', '`']).trim_end_matches('`');
            let ours = crate::tools::role_tools("identifier", &Default::default());
            assert!(ours.iter().any(|t| name.ends_with(t)) && (!name.starts_with("mcp__") || is_our_tool(name)), "unexpected tool: {line}");
        }
    }
}
