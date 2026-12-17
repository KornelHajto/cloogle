mod history;
mod index;
mod snippet;
mod tokenize;
mod transcript;

use std::env;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use index::{Hit, Result, Store};

const USAGE: &str = "\
cloogle: search your Claude Code sessions

usage:
  cloogle [search] <query...> [-p <project>] [-n <limit>]
  cloogle show <session>          list a session's turns
  cloogle show <session>:<turn>   print one turn
  cloogle index                   rebuild the index from scratch

<session> is any unique prefix of a session (or subagent) id.
-p keeps turns whose working directory contains all words of <project>.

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
    let mut project = None;
    let mut limit = 10;
    let mut words = Vec::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-p" | "--project" => project = Some(it.next().ok_or("-p needs a value")?.as_str()),
            "-n" | "--limit" => limit = it.next().ok_or("-n needs a value")?.parse()?,
            _ => words.push(arg.as_str()),
        }
    }
    if words.is_empty() {
        return Err(format!("nothing to search for\n\n{USAGE}").into());
    }

    let hits = store.search(&words.join(" "), project, exclude, limit)?;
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
    Ok(())
}

fn show(store: &Store, args: &[String]) -> Result<()> {
    let arg = args.first().ok_or("show needs a session id")?;
    let (prefix, turn) = match arg.rsplit_once(':') {
        Some((p, n)) => (p, Some(n.parse::<u64>().map_err(|_| format!("bad turn number {n:?}"))?)),
        None => (arg.as_str(), None),
    };
    let id = store.resolve(prefix)?;
    let turns = store.session(&id)?;
    let first = turns.first().ok_or_else(|| format!("{id} has no turns"))?;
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
