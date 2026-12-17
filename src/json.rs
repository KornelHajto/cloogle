//! Results as JSON: what `--json` prints and what the MCP server returns.

use serde_json::{Value, json};

use crate::index::{Hit, Result, TurnDoc};
use crate::transcript::clip;

/// First line of a turn shown when listing a session.
const SUMMARY_CHARS: usize = 200;

pub fn hit(hit: &Hit) -> Value {
    json!({
        "id": hit.id,
        "session": hit.session,
        "turn": hit.turn,
        "ts": hit.ts,
        "cwd": hit.cwd,
        "title": hit.title,
        "branch": hit.branch,
        "files": hit.files,
        "tools": hit.tools,
        "prompt_only": hit.prompt_only,
        "archived": hit.archived,
        "path": hit.path,
        "score": hit.score,
        "snippet": hit.fragment,
    })
}

/// A session with the first line of each of its turns, or with one `turn` in full. A turn
/// longer than `cap` bytes keeps its head and tail.
pub fn session(id: &str, turns: &[TurnDoc], turn: Option<u64>, cap: usize) -> Result<Value> {
    let first = turns.first().ok_or_else(|| format!("{id} has no turns"))?;
    let mut session = json!({
        "session": id,
        "title": first.title,
        "cwd": first.cwd,
        "prompt_only": first.prompt_only,
        "archived": first.archived,
    });
    match turn {
        None => {
            let list: Vec<Value> = turns
                .iter()
                .map(|t| {
                    let line = t.text.lines().next().unwrap_or_default();
                    json!({ "turn": t.turn, "ts": t.ts, "summary": crate::clip_chars(line, SUMMARY_CHARS) })
                })
                .collect();
            session["turns"] = json!(list);
        }
        Some(n) => {
            let t = turns.iter().find(|t| t.turn == n).ok_or_else(|| format!("{id} has no turn {n}"))?;
            session["turn"] = json!(t.turn);
            session["ts"] = json!(t.ts);
            session["text"] = json!(clip(&t.text, cap));
        }
    }
    Ok(session)
}
