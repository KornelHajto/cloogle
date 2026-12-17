//! Sessions kept after Claude Code deleted their transcript.
//!
//! The index holds the text of every turn, but it is a cache: it is thrown away and rebuilt
//! from the transcripts when cloogle's format changes. So when a transcript is gone, the turns
//! the index has of it are written to a file of their own, `<cache>/archive/<session>.json`,
//! and indexed from there from then on, like a transcript that never changes. What is kept is
//! the turns as rendered for searching (long tool output clipped), not the transcript itself:
//! enough to find and read what was done, not to resume the session.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tantivy::collector::TopDocs;
use tantivy::query::TermQuery;
use tantivy::schema::{IndexRecordOption, Value};
use tantivy::{Index, ReloadPolicy, TantivyDocument, Term};

use crate::index::{Result, file_stat, private_dir, write_private};

#[derive(Serialize, Deserialize)]
pub struct Session {
    pub session: String,
    /// Where the transcript was.
    pub path: String,
    pub cwd: String,
    pub title: String,
    #[serde(default)]
    pub prs: Vec<String>,
    pub turns: Vec<Turn>,
}

#[derive(Serialize, Deserialize)]
pub struct Turn {
    pub turn: u64,
    pub ts: String,
    pub text: String,
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default)]
    pub branch: String,
}

/// Archiving is on unless `CLOOGLE_ARCHIVE=0`.
pub fn enabled() -> bool {
    std::env::var_os("CLOOGLE_ARCHIVE").is_none_or(|v| v != "0")
}

/// Writes to `dir` what `index` holds of each transcript in `paths`, one file per session, and
/// returns how many were written. The fields are looked up by name, so that an index made by
/// another version of cloogle can be saved from before it is rebuilt.
pub fn save<'a>(index: &Index, paths: impl IntoIterator<Item = &'a str>, dir: &Path) -> Result<usize> {
    let schema = index.schema();
    let field = |name: &str| schema.get_field(name);
    let (path_field, turn, cwd, title, ts, text) =
        (field("path")?, field("turn")?, field("cwd")?, field("title")?, field("ts")?, field("text")?);
    // Newer fields, which an index from an older cloogle does not have.
    let (files, tools, branch, pr) =
        (field("files").ok(), field("tools").ok(), field("branch").ok(), field("pr").ok());
    let searcher = index.reader_builder().reload_policy(ReloadPolicy::Manual).try_into()?.searcher();
    let mut saved = 0;
    for path in paths {
        let Some(session) = Path::new(path).file_stem().and_then(|s| s.to_str()) else { continue };
        let query = TermQuery::new(Term::from_field_text(path_field, path), IndexRecordOption::Basic);
        let mut kept = Session {
            session: session.to_string(),
            path: path.to_string(),
            cwd: String::new(),
            title: String::new(),
            prs: Vec::new(),
            turns: Vec::new(),
        };
        for (_, address) in searcher.search(&query, &TopDocs::with_limit(1_000_000).order_by_score())? {
            let doc: TantivyDocument = searcher.doc(address)?;
            let str = |f| doc.get_first(f).and_then(|v| v.as_str()).unwrap_or_default().to_string();
            let all = |f: Option<_>| -> Vec<String> {
                f.map(|f| doc.get_all(f).filter_map(|v| v.as_str()).map(str::to_string).collect()).unwrap_or_default()
            };
            (kept.cwd, kept.title, kept.prs) = (str(cwd), str(title), all(pr));
            kept.turns.push(Turn {
                turn: doc.get_first(turn).and_then(|v| v.as_u64()).unwrap_or_default(),
                ts: str(ts),
                text: str(text),
                files: all(files),
                tools: all(tools),
                branch: all(branch).pop().unwrap_or_default(),
            });
        }
        if kept.turns.is_empty() {
            continue;
        }
        kept.turns.sort_by_key(|t| t.turn);
        private_dir(dir)?;
        write_private(&file_of(dir, session), &serde_json::to_vec(&kept)?)?;
        saved += 1;
    }
    Ok(saved)
}

pub fn file_of(dir: &Path, session: &str) -> PathBuf {
    dir.join(format!("{session}.json"))
}

/// Every archived session's file in `dir`, with its (mtime in ns, size).
pub fn list(dir: &Path) -> HashMap<String, (u64, u64)> {
    let Ok(entries) = fs::read_dir(dir) else { return HashMap::new() };
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .filter_map(|p| Some((p.to_string_lossy().into_owned(), file_stat(&p)?)))
        .collect()
}

pub fn load(file: &Path) -> Option<Session> {
    serde_json::from_slice(&fs::read(file).ok()?).ok()
}

/// Deletes the archived `session` and its subagents' sessions. Returns how many files went.
pub fn forget(dir: &Path, session: &str) -> Result<usize> {
    let mut gone = 0;
    for file in list(dir).into_keys().map(PathBuf::from) {
        let own = file.file_stem().is_some_and(|s| s == session);
        // A subagent's transcript was at `.../<session>/subagents/agent-x.jsonl`.
        let subagent_of = || {
            let kept = load(&file)?;
            let parent = Path::new(&kept.path).parent()?.parent()?.file_name()?.to_str()?.to_string();
            Some(parent)
        };
        if own || subagent_of().is_some_and(|parent| parent == session) {
            fs::remove_file(&file)?;
            gone += 1;
        }
    }
    Ok(gone)
}
