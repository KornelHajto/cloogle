//! Claude Code session transcripts (`~/.claude/projects/**/*.jsonl`) turned into turns of plain text.
//!
//! A turn is one user prompt plus everything that follows it (replies, tool calls, tool results)
//! until the next prompt. What Claude Code injects as a user record (`isMeta`) stays in the turn
//! it lands in, and compaction summaries (`isCompactSummary`) are left out. The same rendering
//! is used for indexing and for display, so what you search is what you see.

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
    /// A user record written by Claude Code, not typed: a system reminder, a command caveat,
    /// an attached image's path.
    #[serde(rename = "isMeta", default)]
    is_meta: bool,
    /// The summary that replaces the conversation so far when the context is compacted.
    #[serde(rename = "isCompactSummary", default)]
    is_compact_summary: bool,
    #[serde(rename = "gitBranch")]
    git_branch: Option<String>,
    /// On a `pr-link` record: the pull request the session opened or was linked to.
    #[serde(rename = "prUrl")]
    pr_url: Option<String>,
    #[serde(rename = "prNumber")]
    pr_number: Option<u64>,
    #[serde(rename = "prRepository")]
    pr_repository: Option<String>,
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

#[derive(Default)]
pub struct Turn {
    pub ts: String,
    pub text: String,
    /// The files its tool calls read or wrote, as given to the tools.
    pub files: Vec<String>,
    /// The tools it called.
    pub tools: Vec<String>,
    /// The git branch it ran on, when the working directory was a repository.
    pub branch: String,
}

#[derive(Default)]
pub struct Transcript {
    pub cwd: String,
    pub title: String,
    /// The session's pull requests, each as `owner/repo number url`.
    pub prs: Vec<String>,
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
        if t.cwd.is_empty()
            && let Some(cwd) = rec.cwd
        {
            t.cwd = cwd;
        }
        match rec.kind.as_str() {
            "ai-title" => t.title = rec.ai_title.unwrap_or(t.title),
            "custom-title" => custom_title = rec.custom_title.or(custom_title),
            "pr-link" => {
                let number = rec.pr_number.map(|n| n.to_string()).unwrap_or_default();
                let pr = [rec.pr_repository.unwrap_or_default(), number, rec.pr_url.unwrap_or_default()].join(" ");
                if !pr.trim().is_empty() && !t.prs.contains(&pr) {
                    t.prs.push(pr);
                }
            }
            "user" | "assistant" => {
                let Some(msg) = rec.message else { continue };
                // A compaction summary retells turns that are indexed already, in this
                // transcript or the one it continues: it would only add a second, vaguer hit.
                if rec.is_compact_summary {
                    continue;
                }
                let is_user = rec.kind == "user";
                // Not every injected record is flagged: some are known by how they open.
                let is_meta = is_user && (rec.is_meta || msg.content.is_injected());
                // What Claude Code injects mid-session belongs to the turn it lands in. Only a
                // prompt that was typed starts a new one.
                let is_prompt = is_user && !is_meta && !msg.content.has_tool_result();
                if is_prompt || t.turns.is_empty() {
                    t.turns.push(Turn { ts: rec.timestamp.unwrap_or_default(), ..Turn::default() });
                }
                let who = match (is_user, is_meta) {
                    (true, true) => "META",
                    (true, false) => "USER",
                    (false, _) => "CLAUDE",
                };
                let turn = t.turns.last_mut().expect("pushed above");
                if turn.branch.is_empty() {
                    turn.branch = rec.git_branch.unwrap_or_default();
                }
                render(who, &msg.content, turn);
            }
            _ => {}
        }
    }
    if let Some(title) = custom_title {
        t.title = title;
    }
    t
}

/// How a user record opens when Claude Code wrote it: a reminder, a background task's
/// result, the output of a local command. A `<command-name>` record is not one of them: it
/// is the slash command the user typed.
const INJECTED: &[&str] =
    &["<system-reminder>", "<task-notification>", "<local-command-stdout>", "<local-command-caveat>", "Caveat: "];

impl Content {
    fn is_injected(&self) -> bool {
        let text = match self {
            Content::Text(s) => s.as_str(),
            Content::Blocks(blocks) => match blocks.first() {
                Some(Block::Text { text }) => text.as_str(),
                _ => return false,
            },
        };
        INJECTED.iter().any(|open| text.trim_start().starts_with(open))
    }

    fn has_tool_result(&self) -> bool {
        matches!(self, Content::Blocks(bs) if bs.iter().any(|b| matches!(b, Block::ToolResult { .. })))
    }
}

/// The keys of a tool's input that name the file it works on.
const FILE_KEYS: &[&str] = &["file_path", "notebook_path"];

fn render(who: &str, content: &Content, turn: &mut Turn) {
    let out = &mut turn.text;
    match content {
        Content::Text(s) => push(out, who, s, TEXT_CAP),
        Content::Blocks(blocks) => {
            for b in blocks {
                match b {
                    Block::Text { text } => push(out, who, text, TEXT_CAP),
                    Block::Thinking { thinking } => push(out, "THINKING", thinking, TEXT_CAP),
                    Block::ToolUse { name, input } => {
                        push(out, &format!("TOOL {name}"), &summarize(input), TOOL_CAP);
                        if !turn.tools.contains(name) {
                            turn.tools.push(name.clone());
                        }
                        for file in FILE_KEYS.iter().filter_map(|key| input.get(key)?.as_str()) {
                            if !turn.files.iter().any(|f| f == file) {
                                turn.files.push(file.to_string());
                            }
                        }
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
    fn injected_records_do_not_start_turns_and_compaction_summaries_are_dropped() {
        let jsonl = concat!(
            r#"{"type":"user","timestamp":"t1","message":{"content":"fix the build"}}"#,
            "\n",
            r#"{"type":"user","isMeta":true,"timestamp":"t2","message":{"content":"<system-reminder>be brief</system-reminder>"}}"#,
            "\n",
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"done"}]}}"#,
            "\n",
            r#"{"type":"user","isCompactSummary":true,"timestamp":"t3","message":{"content":"This session is being continued: the build was fixed"}}"#,
            "\n",
            r#"{"type":"user","timestamp":"t3","message":{"content":[{"type":"text","text":"<task-notification>build finished</task-notification>"}]}}"#,
            "\n",
            r#"{"type":"user","timestamp":"t4","message":{"content":"now the tests"}}"#,
            "\n",
        );
        let t = parse(jsonl.as_bytes());
        assert_eq!(t.turns.len(), 2);
        assert_eq!(
            t.turns[0].text,
            "USER: fix the build\nMETA: <system-reminder>be brief</system-reminder>\nCLAUDE: done\nMETA: <task-notification>build finished</task-notification>\n"
        );
        assert_eq!((t.turns[1].ts.as_str(), t.turns[1].text.as_str()), ("t4", "USER: now the tests\n"));
    }

    #[test]
    fn an_injected_prompt_that_opens_a_session_is_its_first_turn() {
        let jsonl = concat!(
            r#"{"type":"user","isMeta":true,"timestamp":"t1","message":{"content":"continue the setup"}}"#,
            "\n",
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"on it"}]}}"#,
            "\n",
        );
        let t = parse(jsonl.as_bytes());
        assert_eq!(t.turns.len(), 1);
        assert_eq!(t.turns[0].text, "META: continue the setup\nCLAUDE: on it\n");
    }

    #[test]
    fn notes_the_files_tools_branch_and_pull_requests() {
        let jsonl = concat!(
            r#"{"type":"user","gitBranch":"feat/login","message":{"content":"fix the login"}}"#,
            "\n",
            r#"{"type":"assistant","gitBranch":"feat/login","message":{"content":[{"type":"tool_use","name":"Read","input":{"file_path":"/w/src/auth.rs"}},{"type":"tool_use","name":"Edit","input":{"file_path":"/w/src/auth.rs","old_string":"a","new_string":"b"}},{"type":"tool_use","name":"Bash","input":{"command":"cargo test"}}]}}"#,
            "\n",
            r#"{"type":"pr-link","prNumber":12,"prUrl":"https://github.com/o/r/pull/12","prRepository":"o/r"}"#,
            "\n",
            r#"{"type":"user","gitBranch":"main","message":{"content":"thanks"}}"#,
            "\n",
        );
        let t = parse(jsonl.as_bytes());
        assert_eq!(t.prs, ["o/r 12 https://github.com/o/r/pull/12"]);
        assert_eq!(t.turns[0].files, ["/w/src/auth.rs"]);
        assert_eq!(t.turns[0].tools, ["Read", "Edit", "Bash"]);
        assert_eq!(t.turns[0].branch, "feat/login");
        assert_eq!(t.turns[1].branch, "main");
        assert!(t.turns[1].files.is_empty() && t.turns[1].tools.is_empty());
    }

    #[test]
    fn clip_respects_char_boundaries() {
        let s = "é".repeat(100);
        let c = clip(&s, 51);
        assert!(c.contains('…'));
    }
}
