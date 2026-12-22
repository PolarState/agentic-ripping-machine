//! The tool server the agent talks to: MCP (JSON-RPC 2.0 over stdio, newline-delimited).
//!
//! The ACP client hands this command to the agent in session/new; the agent starts it. Configured by
//! environment:
//!   RIP_RUN_DIR   run folder (tool log, images, answers)
//!   RIP_ROLE      identifier | reviewer (default identifier)
//!   RIP_CAPTURE   the disc image this run is about
//! See `tools::Settings` for the rest (RIP_NO_RECORD, RIP_DISCDB, RIP_DROP_TOOLS).

use crate::tools::Runner;
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::path::PathBuf;

pub const SERVER_NAME: &str = "rip";
pub const DEFAULT_PROTOCOL: &str = "2025-06-18";

pub fn serve() -> anyhow::Result<()> {
    let run_dir: PathBuf = std::env::var_os("RIP_RUN_DIR").ok_or_else(|| anyhow::anyhow!("RIP_RUN_DIR is not set"))?.into();
    let role = std::env::var("RIP_ROLE").ok().filter(|r| !r.is_empty()).unwrap_or_else(|| "identifier".into());
    let mut runner = Runner::new(&run_dir, &role)?;
    let stdin = std::io::stdin().lock();
    let mut stdout = std::io::stdout().lock();
    for line in stdin.lines() {
        let line = line?;
        if let Some(reply) = handle_line(&mut runner, &line) {
            writeln!(stdout, "{reply}")?;
            stdout.flush()?;
        }
    }
    Ok(())
}

/// One line in, at most one reply out (none for a notification or a blank line).
pub fn handle_line(runner: &mut Runner, line: &str) -> Option<Value> {
    if line.trim().is_empty() {
        return None;
    }
    match serde_json::from_str::<Value>(line) {
        Ok(req) => handle(runner, &req),
        Err(e) => Some(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": format!("parse error: {e}")}})),
    }
}

/// One JSON-RPC message. Notifications (no id, e.g. notifications/initialized) get no reply.
pub fn handle(runner: &mut Runner, req: &Value) -> Option<Value> {
    let id = req.get("id").filter(|v| !v.is_null())?.clone();
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or(Value::Null);
    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": params.get("protocolVersion").and_then(Value::as_str).unwrap_or(DEFAULT_PROTOCOL),
            "capabilities": {"tools": {"listChanged": false}},
            "serverInfo": {"name": SERVER_NAME, "version": env!("CARGO_PKG_VERSION")}
        })),
        "tools/list" => Ok(json!({"tools": runner.definitions()})),
        "tools/call" => match params.get("name").and_then(Value::as_str) {
            Some(name) => {
                let args = params.get("arguments").filter(|a| !a.is_null()).cloned().unwrap_or_else(|| json!({}));
                let (parts, is_error) = runner.call(name, &args);
                Ok(json!({"content": parts, "isError": is_error}))
            }
            None => Err((-32602, "tools/call needs a tool `name`".to_string())),
        },
        "ping" => Ok(json!({})),
        _ => Err((-32601, format!("method not found: {method}"))),
    };
    Some(match result {
        Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
        Err((code, message)) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::tests::runner;

    #[test]
    fn initialize_list_call() {
        let d = tempfile::tempdir().unwrap();
        let mut r = runner(d.path(), "identifier", Some("CAP"), false);
        let init = handle_line(&mut r, r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#).unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(init["result"]["serverInfo"]["name"], "rip");
        assert!(handle_line(&mut r, r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).is_none());
        assert!(handle_line(&mut r, "  ").is_none());
        let list = handle_line(&mut r, r#"{"jsonrpc":"2.0","id":"a","method":"tools/list"}"#).unwrap();
        let names: Vec<&str> = list["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names.len(), 12);
        assert!(names.contains(&"identify") && names.contains(&"menus") && !names.contains(&"approve"));
        assert_eq!(list["id"], "a");
        assert!(list["result"]["tools"][0]["inputSchema"]["properties"].is_object());
        let call = handle_line(
            &mut r,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"identify","arguments":{"kind":"unknown","confidence":0,"evidence":[],"notes":"n"}}}"#,
        )
        .unwrap();
        assert_eq!(call["result"]["isError"], false);
        assert_eq!(call["result"]["content"][0]["text"], "Noted. The run is over: stop here.");
        let scan = handle_line(&mut r, r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"scan","arguments":{}}}"#).unwrap();
        assert_eq!(scan["result"]["content"][1]["type"], "image");
    }

    #[test]
    fn errors() {
        let d = tempfile::tempdir().unwrap();
        let mut r = runner(d.path(), "identifier", None, false);
        assert_eq!(handle_line(&mut r, "{nope").unwrap()["error"]["code"], -32700);
        assert_eq!(handle_line(&mut r, r#"{"jsonrpc":"2.0","id":1,"method":"resources/list"}"#).unwrap()["error"]["code"], -32601);
        assert_eq!(handle_line(&mut r, r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{}}"#).unwrap()["error"]["code"], -32602);
        let unknown = handle_line(&mut r, r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"rm"}}"#).unwrap();
        assert_eq!(unknown["result"]["isError"], true);
    }
}
