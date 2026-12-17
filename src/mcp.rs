//! `cloogle mcp`: a Model Context Protocol server, so that Claude can search past sessions
//! itself. The stdio transport is one JSON-RPC 2.0 message per line, requests on stdin and
//! replies on stdout, which is little enough to speak without a library.
//!
//! Two tools: `search_sessions` finds turns, `get_session` lists a session's turns or returns
//! one in full. The index is brought up to date before each call, as on every command-line run.

use std::io::{BufRead, Write};
use std::path::Path;

use serde_json::{Value, json};

use crate::index::{Options, Result, Store};
use crate::{json as out, query, time};

/// Answered when the client names no protocol version of its own.
const PROTOCOL: &str = "2025-06-18";
const MAX_LIMIT: u64 = 50;
/// A turn in full can be hundreds of KB: past this, its head and tail are returned.
const TURN_BYTES: usize = 24_000;

const PARSE_ERROR: i64 = -32700;
const METHOD_NOT_FOUND: i64 = -32601;

const INSTRUCTIONS: &str = "Search the user's past Claude Code sessions on this machine. Use \
search_sessions when the user refers to earlier work (\"like we did last week\", \"how did I fix \
X\", \"which session touched this file\") or when a problem may have been solved before; then get_session with a hit's session and \
turn to read how it went.";

/// Serves until stdin closes. `current` is the session this server runs in, left out of the
/// results and not re-indexed while it runs.
pub fn serve(store: &mut Store, config: &Path, current: Option<&str>) -> Result<()> {
    let mut stdout = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(message) => handle(store, config, current, &message),
            Err(e) => Some(error(Value::Null, PARSE_ERROR, &format!("not JSON: {e}"))),
        };
        if let Some(reply) = reply {
            writeln!(stdout, "{reply}")?;
            stdout.flush()?;
        }
    }
    Ok(())
}

/// The reply to a request, or None for a notification or a reply of the client's (neither is
/// answered).
fn handle(store: &mut Store, config: &Path, current: Option<&str>, message: &Value) -> Option<Value> {
    let id = message.get("id")?.clone();
    let method = message.get("method")?.as_str()?;
    let params = message.get("params").unwrap_or(&Value::Null);
    let result = match method {
        "initialize" => json!({
            // Tools are the same in every version so far: agree to the client's.
            "protocolVersion": params.get("protocolVersion").and_then(Value::as_str).unwrap_or(PROTOCOL),
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "cloogle", "version": env!("CARGO_PKG_VERSION") },
            "instructions": INSTRUCTIONS,
        }),
        "ping" => json!({}),
        "tools/list" => json!({ "tools": tools() }),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or_default();
            let args = params.get("arguments").unwrap_or(&Value::Null);
            // A failed call is a result the model can read and act on, not a protocol error.
            match call(store, config, current, name, args) {
                Ok(value) => json!({ "content": [{ "type": "text", "text": value.to_string() }] }),
                Err(e) => json!({ "content": [{ "type": "text", "text": e.to_string() }], "isError": true }),
            }
        }
        _ => return Some(error(id, METHOD_NOT_FOUND, &format!("no method {method:?}"))),
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

fn error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn tools() -> Value {
    json!([
        {
            "name": "search_sessions",
            "description": "Full-text search over the user's past Claude Code sessions: prompts, \
replies, tool calls and tool results. Typo-tolerant; identifiers like load_config.yaml or \
PROJ-123 match exactly. Returns the best turns, each with its session, turn number, time, \
working directory, session title and a snippet. Turns matching every word come first. A hit \
marked archived is from a session whose transcript was deleted: its turns are a kept copy and \
the session cannot be resumed. A hit marked prompt_only is from a deleted session of which only \
the user's prompts are left.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Words to look for: error messages, identifiers, file names, topics. May hold filters too, or only filters: file:auth.rs branch:feat/x tool:bash pr:123 after:7d before:2026-11-03 -word. Without words the newest turns the filters keep are returned." },
                    "file": { "type": "string", "description": "Keep turns whose tool calls read or wrote this file: a name or the end of a path, e.g. auth.rs or src/auth.rs." },
                    "branch": { "type": "string", "description": "Keep turns that ran on this git branch." },
                    "tool": { "type": "string", "description": "Keep turns that called this tool, e.g. Bash, Edit, or an MCP server's name." },
                    "project": { "type": "string", "description": "Keep turns whose working directory contains all these words, e.g. a repository name." },
                    "since": { "type": "string", "description": "Keep turns from then on: an age (12h, 7d, 2w) or a date (2026-11-03)." },
                    "sort": { "type": "string", "enum": ["score", "date"], "description": "score (default): best first. date: newest first." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": MAX_LIMIT, "description": "How many turns to return (default 10)." },
                    "per_session": { "type": "integer", "minimum": 0, "description": "At most this many turns of one session (default 3, 0 for no cap)." }
                },
                "required": []
            }
        },
        {
            "name": "get_session",
            "description": "Read a past session found with search_sessions. Without turn: the \
session's title, working directory and the first line of each turn. With turn: that turn in \
full (the prompt, replies, tool calls and results; a very long one keeps its head and tail).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string", "description": "A session id, or any unique prefix of one." },
                    "turn": { "type": "integer", "minimum": 0, "description": "The turn to return in full." }
                },
                "required": ["session"]
            }
        }
    ])
}

fn call(store: &mut Store, config: &Path, current: Option<&str>, name: &str, args: &Value) -> Result<Value> {
    let text = |key: &str| args.get(key).and_then(Value::as_str).filter(|s| !s.is_empty());
    let number = |key: &str| args.get(key).and_then(Value::as_u64);
    store.sync(config, current)?;
    match name {
        "search_sessions" => {
            let now = time::now();
            let mut parsed = query::parse(text("query").unwrap_or_default(), now)?;
            parsed.filters.file.extend(text("file").map(str::to_string));
            parsed.filters.branch.extend(text("branch").map(str::to_string));
            parsed.filters.tool.extend(text("tool").map(str::to_string));
            if parsed.words.is_empty() && parsed.filters.is_empty() && parsed.since.is_none() && text("since").is_none() {
                return Err("give a query, or a filter: file, branch, tool or since".into());
            }
            let mut opts =
                Options { project: text("project"), exclude: current, since: parsed.since, ..Options::default() };
            if let Some(limit) = number("limit") {
                opts.limit = limit.clamp(1, MAX_LIMIT) as usize;
            }
            if let Some(per_session) = number("per_session") {
                opts.per_session = per_session as usize;
            }
            if let Some(since) = text("since") {
                let from = time::since(since, now);
                opts.since = Some(from.ok_or_else(|| format!("bad since {since:?}: use 12h, 7d, 2w or 2026-11-03"))?);
            }
            opts.by_date = text("sort") == Some("date");
            opts.filters = parsed.filters;
            let found = store.search(&parsed.words, &opts)?;
            let hits: Vec<Value> = found.hits.iter().map(out::hit).collect();
            Ok(json!({ "hits": hits, "held_back_by_per_session": found.held_back }))
        }
        "get_session" => {
            let id = store.resolve(text("session").ok_or("session is required")?)?;
            out::session(&id, &store.session(&id)?, number("turn"), TURN_BYTES)
        }
        _ => Err(format!("no tool {name:?}").into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn answers_requests_and_ignores_notifications() -> Result<()> {
        let tmp = std::env::temp_dir().join(format!("cloogle-test-mcp-{}", std::process::id()));
        let root = tmp.join("projects").join("-w");
        fs::create_dir_all(&root)?;
        let line = r#"{"type":"user","cwd":"/w/my-app","timestamp":"2026-06-01T10:00:00Z","message":{"content":"the walrus migration"}}"#;
        fs::write(root.join("s1.jsonl"), format!("{line}\n"))?;
        let mut store = Store::open(&tmp.join("cache"), false, true)?;
        let mut ask = |message: Value| handle(&mut store, &tmp, None, &message);

        let hello = ask(json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2024-11-05" } }))
            .expect("a reply");
        assert_eq!(hello["id"], 1);
        assert_eq!(hello["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(hello["result"]["serverInfo"]["name"], "cloogle");
        assert!(ask(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).is_none());

        let listed = ask(json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" })).expect("a reply");
        let names: Vec<&str> =
            listed["result"]["tools"].as_array().expect("tools").iter().filter_map(|t| t["name"].as_str()).collect();
        assert_eq!(names, ["search_sessions", "get_session"]);

        // The transcript is indexed by the call itself; the result is JSON in a text block.
        let call = |name: &str, arguments: Value| {
            json!({ "jsonrpc": "2.0", "id": "c", "method": "tools/call", "params": { "name": name, "arguments": arguments } })
        };
        let payload = |reply: &Value| -> Value {
            serde_json::from_str(reply["result"]["content"][0]["text"].as_str().expect("text")).expect("JSON")
        };
        let found = ask(call("search_sessions", json!({ "query": "walrus", "project": "my-app" }))).expect("a reply");
        assert_eq!(found["id"], "c");
        assert_eq!(payload(&found)["hits"][0]["id"], "s1:0");
        let turn = ask(call("get_session", json!({ "session": "s", "turn": 0 }))).expect("a reply");
        assert_eq!(payload(&turn)["text"], "USER: the walrus migration\n");
        let list = ask(call("get_session", json!({ "session": "s1" }))).expect("a reply");
        assert_eq!(payload(&list)["turns"][0]["summary"], "USER: the walrus migration");

        // A tool that fails says so in its result; an unknown method is a protocol error.
        let failed = ask(call("search_sessions", json!({ "query": "walrus", "since": "soon" }))).expect("a reply");
        assert_eq!(failed["result"]["isError"], true);
        let unknown = ask(json!({ "jsonrpc": "2.0", "id": 3, "method": "resources/list" })).expect("a reply");
        assert_eq!(unknown["error"]["code"], METHOD_NOT_FOUND);

        drop(store);
        fs::remove_dir_all(&tmp)?;
        Ok(())
    }
}
