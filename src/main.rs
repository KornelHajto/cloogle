mod history;
mod index;
mod snippet;
mod time;
mod tokenize;
mod transcript;

use std::env;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use index::{Hit, Options, Result, Store};
use serde_json::json;

const USAGE: &str = "\
cloogle: search your Claude Code sessions

usage:
  cloogle [search] <query...> [options]
  cloogle show <session>          list a session's turns
  cloogle show <session>:<turn>   print one turn
  cloogle index                   rebuild the index from scratch

search options:
  -p, --project <words>   keep turns whose working directory contains all these words
  -n, --limit <n>         how many results (default 10)
      --since <when>      keep turns from then on: 12h, 7d, 2w, or a date like 2026-11-03
      --sort date         newest first, instead of best first
      --per-session <n>   at most n turns of one session (default 3, 0 for no cap)
      --json              one JSON object per result, one per line

<session> is any unique prefix of a session (or subagent) id. show takes --json too.

Transcripts are read from $CLAUDE_CONFIG_DIR/projects (default ~/.claude/projects), and
prompts whose transcript was cleaned up from $CLAUDE_CONFIG_DIR/history.jsonl.
The index is kept in $XDG_CACHE_HOME/cloogle (default ~/.cache/cloogle, on Windows
%LOCALAPPDATA%\\cloogle) and brought up to date on every run.";

fn main() {
    if let Err(e) = run() {
        eprintln!("cloogle: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    let (cmd, rest) = match args.first().map(String::as_str) {
        None | Some("-h" | "--help" | "help") => {
            println!("{USAGE}");
            return Ok(());
        }
        Some(cmd @ ("search" | "show" | "index")) => (cmd, &args[1..]),
        Some(_) => ("search", &args[..]),
    };

    let mut store = Store::open(&cache_dir()?, cmd == "index")?;
    let started = Instant::now();
    // Inside Claude Code, the session running cloogle changes on every turn and would match its
    // own query: it is neither re-indexed nor shown.
    let current = env::var("CLAUDE_CODE_SESSION_ID").ok().filter(|s| !s.is_empty());
    let indexed = store.sync(&config_dir()?, current.as_deref())?;
    if cmd == "index" || started.elapsed() > Duration::from_secs(1) {
        eprintln!("indexed {indexed} transcript(s) in {:.1}s", started.elapsed().as_secs_f32());
    }

    match cmd {
        "index" => Ok(()),
        "show" => show(&store, rest),
        _ => search(&store, rest, current.as_deref()),
    }
}

fn search(store: &Store, args: &[String], exclude: Option<&str>) -> Result<()> {
    let mut opts = Options { exclude, ..Options::default() };
    let mut as_json = false;
    let mut words = Vec::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut value = || it.next().map(String::as_str).ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "-p" | "--project" => opts.project = Some(value()?),
            "-n" | "--limit" => opts.limit = value()?.parse()?,
            "--per-session" => opts.per_session = value()?.parse()?,
            "--since" => {
                let v = value()?;
                let since = time::since(v, time::now());
                opts.since = Some(since.ok_or_else(|| format!("bad --since {v:?}: use 12h, 7d, 2w or 2026-11-03"))?);
            }
            "--sort" => {
                opts.by_date = match value()? {
                    "date" => true,
                    "score" => false,
                    v => return Err(format!("bad --sort {v:?}: use date or score").into()),
                }
            }
            "--json" => as_json = true,
            _ => words.push(arg.as_str()),
        }
    }
    if words.is_empty() {
        return Err(format!("nothing to search for\n\n{USAGE}").into());
    }

    let found = store.search(&words.join(" "), &opts)?;
    let hits = found.hits;
    if as_json {
        for hit in &hits {
            println!(
                "{}",
                json!({
                    "id": hit.id,
                    "session": hit.session,
                    "turn": hit.turn,
                    "ts": hit.ts,
                    "cwd": hit.cwd,
                    "title": hit.title,
                    "prompt_only": hit.prompt_only,
                    "path": hit.path,
                    "score": hit.score,
                    "snippet": hit.fragment,
                })
            );
        }
        return Ok(());
    }
    if hits.is_empty() {
        println!("no results");
    }
    let style = Style::new();
    for (i, hit) in hits.iter().enumerate() {
        println!(
            "{:>2}. {}  {}  {}",
            i + 1,
            when(&hit.ts),
            style.bold(&home_to_tilde(&hit.cwd)),
            if hit.prompt_only { style.dim(PROMPT_ONLY) } else { hit.title.clone() }
        );
        println!("    {}", style.dim(&hit.id));
        println!("    {}\n", highlight(hit, &style));
    }
    if found.held_back > 0 {
        let more = format!(
            "{} more from the sessions above (at most {} each): --per-session 0 shows them",
            found.held_back, opts.per_session
        );
        println!("{}", style.dim(&more));
    }
    Ok(())
}

fn show(store: &Store, args: &[String]) -> Result<()> {
    let as_json = args.iter().any(|a| a == "--json");
    let arg = args.iter().find(|a| *a != "--json").ok_or("show needs a session id")?;
    let (prefix, turn) = match arg.rsplit_once(':') {
        Some((p, n)) => (p, Some(n.parse::<u64>().map_err(|_| format!("bad turn number {n:?}"))?)),
        None => (arg.as_str(), None),
    };
    let id = store.resolve(prefix)?;
    let turns = store.session(&id)?;
    let first = turns.first().ok_or_else(|| format!("{id} has no turns"))?;
    if as_json {
        let mut session = json!({
            "session": id,
            "title": first.title,
            "cwd": first.cwd,
            "prompt_only": first.prompt_only,
        });
        match turn {
            None => {
                let list: Vec<_> = turns
                    .iter()
                    .map(|t| json!({ "turn": t.turn, "ts": t.ts, "summary": clip_chars(t.text.lines().next().unwrap_or_default(), 200) }))
                    .collect();
                session["turns"] = json!(list);
            }
            Some(n) => {
                let t = turns.iter().find(|t| t.turn == n).ok_or_else(|| format!("{id} has no turn {n}"))?;
                session["turn"] = json!(t.turn);
                session["ts"] = json!(t.ts);
                session["text"] = json!(t.text);
            }
        }
        println!("{session}");
        return Ok(());
    }
    let style = Style::new();
    let title = if first.prompt_only { style.dim(PROMPT_ONLY) } else { first.title.clone() };
    println!("{}  {title}", style.bold(&id));
    println!("{}", home_to_tilde(&first.cwd));
    if first.prompt_only {
        println!("{}", style.dim("the transcript was cleaned up: only your prompts were kept"));
    } else if !id.starts_with("agent-") {
        println!("{}", style.dim(&resume_hint(&first.cwd, &id)));
    }
    println!();
    match turn {
        None => {
            for t in &turns {
                let line = t.text.lines().next().unwrap_or_default();
                println!("{:>4}  {}  {}", t.turn, when(&t.ts), clip_chars(line, 100));
            }
        }
        Some(n) => {
            let t = turns.iter().find(|t| t.turn == n).ok_or_else(|| format!("{id} has no turn {n}"))?;
            println!("{}", style.dim(&format!("--- turn {n} · {}", when(&t.ts))));
            print!("{}", t.text);
        }
    }
    Ok(())
}

/// How to get back into a session. On Windows no one-liner works in every shell (`&&` is not
/// PowerShell 5.1, `;` is not cmd), so the directory and the command are given apart.
fn resume_hint(cwd: &str, id: &str) -> String {
    if cfg!(windows) {
        format!("resume: claude --resume {id}   (run in {cwd})")
    } else {
        format!("resume: cd {cwd} && claude --resume {id}")
    }
}

/// Marks hits from the prompt history, whose transcript is gone.
const PROMPT_ONLY: &str = "[prompt only]";

fn config_dir() -> Result<PathBuf> {
    match env::var_os("CLAUDE_CONFIG_DIR").filter(|v| !v.is_empty()) {
        Some(dir) => Ok(PathBuf::from(dir)),
        None => Ok(home()?.join(".claude")),
    }
}

fn cache_dir() -> Result<PathBuf> {
    match env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        Some(dir) => Ok(PathBuf::from(dir).join("cloogle")),
        None => match env::var_os("LOCALAPPDATA").filter(|v| cfg!(windows) && !v.is_empty()) {
            Some(dir) => Ok(PathBuf::from(dir).join("cloogle")),
            None => Ok(home()?.join(".cache").join("cloogle")),
        },
    }
}

fn home() -> Result<PathBuf> {
    // Where Claude Code itself looks: on Windows the profile directory, USERPROFILE, even when
    // a Unix-like shell sets HOME to something else.
    let names: &[&str] = if cfg!(windows) { &["USERPROFILE", "HOME"] } else { &["HOME"] };
    names
        .iter()
        .find_map(|name| env::var_os(name).filter(|v| !v.is_empty()))
        .map(PathBuf::from)
        .ok_or_else(|| "neither HOME nor USERPROFILE is set".into())
}

fn home_to_tilde(path: &str) -> String {
    match home() {
        Ok(home) => match Path::new(path).strip_prefix(&home) {
            Ok(rest) if rest.as_os_str().is_empty() => "~".to_string(),
            Ok(rest) => format!("~{}{}", std::path::MAIN_SEPARATOR, rest.display()),
            Err(_) => path.to_string(),
        },
        Err(_) => path.to_string(),
    }
}

/// `2026-11-03T14:22:11.123Z` -> `2026-11-03 14:22` (UTC)
fn when(ts: &str) -> String {
    match (ts.get(..10), ts.get(11..16)) {
        (Some(day), Some(time)) => format!("{day} {time}"),
        _ => ts.to_string(),
    }
}

fn clip_chars(s: &str, n: usize) -> String {
    match s.char_indices().nth(n) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

/// The snippet on one line, matches highlighted.
fn highlight(hit: &Hit, style: &Style) -> String {
    let flat = hit.fragment.replace(['\n', '\r', '\t'], " "); // same byte offsets
    let mut out = String::new();
    let mut at = 0;
    for r in &hit.highlights {
        if r.start < at || r.end > flat.len() {
            continue;
        }
        out.push_str(&flat[at..r.start]);
        out.push_str(&style.mark(&flat[r.clone()]));
        at = r.end;
    }
    out.push_str(&flat[at..]);
    out
}

struct Style {
    color: bool,
}

impl Style {
    fn new() -> Style {
        Style { color: std::io::stdout().is_terminal() && env::var_os("NO_COLOR").is_none() }
    }

    fn paint(&self, code: &str, s: &str) -> String {
        if self.color { format!("\x1b[{code}m{s}\x1b[0m") } else { s.to_string() }
    }

    fn bold(&self, s: &str) -> String {
        self.paint("1", s)
    }

    fn dim(&self, s: &str) -> String {
        self.paint("2", s)
    }

    fn mark(&self, s: &str) -> String {
        self.paint("1;33", s)
    }
}
