//! Claude Code session transcripts (`~/.claude/projects/**/*.jsonl`) turned into turns of plain text.
//!
//! A turn is one user prompt plus everything that follows it (replies, tool calls, tool results)
//! until the next prompt. The same rendering is used for indexing and for display, so what you
//! search is what you see.

use serde::Deserialize;
use serde_json::Value;

const TEXT_CAP: usize = 20_000;
const TOOL_CAP: usize = 4_000;
const RESULT_CAP: usize = 2_000;

#[derive(Deserialize)]
struct Record {
    #[serde(rename = "type", default)]
    kind: String,
    message: Option<Message>,
    timestamp: Option<String>,
    cwd: Option<String>,
    #[serde(rename = "aiTitle")]
    ai_title: Option<String>,
    #[serde(rename = "customTitle")]
    custom_title: Option<String>,
}

#[derive(Deserialize)]
struct Message {
    #[serde(default)]
    content: Content,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Content {
    Text(String),
    Blocks(Vec<Block>),
}

impl Default for Content {
    fn default() -> Self {
        Content::Blocks(Vec::new())
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Block {
    Text {
        #[serde(default)]
        text: String,
    },
    Thinking {
        #[serde(default)]
        thinking: String,
    },
    ToolUse {
        #[serde(default)]
        name: String,
        #[serde(default)]
        input: Value,
    },
    ToolResult {
        #[serde(default)]
        content: Value,
    },
    #[serde(other)]
    Other,
}

pub struct Turn {
    pub ts: String,
    pub text: String,
}

#[derive(Default)]
pub struct Transcript {
    pub cwd: String,
    pub title: String,
    pub turns: Vec<Turn>,
}

/// Parses a transcript. Lines that are not valid records, and record types we do not know,
/// are skipped: the format is not a stable public one.
pub fn parse(bytes: &[u8]) -> Transcript {
    let mut t = Transcript::default();
    let mut custom_title = None;
    for line in bytes.split(|&b| b == b'\n') {
        let Ok(rec) = serde_json::from_slice::<Record>(line) else {
            continue;
        };
        if t.cwd.is_empty() {
            if let Some(cwd) = rec.cwd {
                t.cwd = cwd;
            }
        }
        match rec.kind.as_str() {
            "ai-title" => t.title = rec.ai_title.unwrap_or(t.title),
            "custom-title" => custom_title = rec.custom_title.or(custom_title),
            "user" | "assistant" => {
                let Some(msg) = rec.message else { continue };
                let is_user = rec.kind == "user";
                if (is_user && !msg.content.has_tool_result()) || t.turns.is_empty() {
                    t.turns.push(Turn {
                        ts: rec.timestamp.unwrap_or_default(),
                        text: String::new(),
                    });
                }
                let turn = t.turns.last_mut().expect("pushed above");
                render(is_user, &msg.content, &mut turn.text);
            }
            _ => {}
        }
    }
    if let Some(title) = custom_title {
        t.title = title;
    }
    t
}

impl Content {
    fn has_tool_result(&self) -> bool {
        matches!(self, Content::Blocks(bs) if bs.iter().any(|b| matches!(b, Block::ToolResult { .. })))
    }
}

fn render(is_user: bool, content: &Content, out: &mut String) {
    let who = if is_user { "USER" } else { "CLAUDE" };
    match content {
        Content::Text(s) => push(out, who, s, TEXT_CAP),
        Content::Blocks(blocks) => {
            for b in blocks {
                match b {
                    Block::Text { text } => push(out, who, text, TEXT_CAP),
                    Block::Thinking { thinking } => push(out, "THINKING", thinking, TEXT_CAP),
                    Block::ToolUse { name, input } => {
                        push(out, &format!("TOOL {name}"), &summarize(input), TOOL_CAP)
                    }
                    Block::ToolResult { content } => {
                        push(out, "RESULT", &result_text(content), RESULT_CAP)
                    }
                    Block::Other => {}
                }
            }
        }
    }
}

fn push(out: &mut String, label: &str, s: &str, cap: usize) {
    let s = s.trim();
    if s.is_empty() {
        return;
    }
    out.push_str(label);
    out.push_str(": ");
    out.push_str(&clip(s, cap));
    out.push('\n');
}

/// Tool input as its values: `{"command": "ls", "description": "List"}` -> `ls | List`.
fn summarize(input: &Value) -> String {
    match input {
        Value::Object(map) => map
            .values()
            .filter(|v| !v.is_null())
            .map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .collect::<Vec<_>>()
            .join(" | "),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn result_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(|i| i.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Keeps the head and tail of a long string: errors tend to sit at the end of an output.
pub fn clip(s: &str, cap: usize) -> std::borrow::Cow<'_, str> {
    if s.len() <= cap {
        return s.into();
    }
    let head = floor_boundary(s, cap / 2);
    let mut tail = s.len() - cap / 2;
    while !s.is_char_boundary(tail) {
        tail += 1;
    }
    format!("{}\n…\n{}", &s[..head], &s[tail..]).into()
}

pub fn floor_boundary(s: &str, mut i: usize) -> usize {
    if i >= s.len() {
        return s.len();
    }
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_turns_at_prompts_and_keeps_tool_results_inside() {
        let jsonl = concat!(
            r#"{"type":"user","cwd":"/w","timestamp":"t1","message":{"content":"fix the ByteBuddy crash"}}"#,
            "\n",
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"mvn test"}}]}}"#,
            "\n",
            r#"{"type":"user","message":{"content":[{"type":"tool_result","content":"BUILD FAILURE"}]}}"#,
            "\n",
            r#"{"type":"attachment","whatever":1}"#,
            "\n",
            "not json\n",
            r#"{"type":"ai-title","aiTitle":"Maven"}"#,
            "\n",
            r#"{"type":"user","timestamp":"t2","message":{"content":[{"type":"text","text":"thanks"}]}}"#,
            "\n",
            r#"{"type":"custom-title","customTitle":"Mine"}"#,
            "\n",
        );
        let t = parse(jsonl.as_bytes());
        assert_eq!(t.cwd, "/w");
        assert_eq!(t.title, "Mine");
        assert_eq!(t.turns.len(), 2);
        assert_eq!(
            t.turns[0].text,
            "USER: fix the ByteBuddy crash\nTOOL Bash: mvn test\nRESULT: BUILD FAILURE\n"
        );
        assert_eq!(t.turns[1].ts, "t2");
    }

    #[test]
    fn clip_respects_char_boundaries() {
        let s = "é".repeat(100);
        let c = clip(&s, 51);
        assert!(c.contains('…'));
    }
}
