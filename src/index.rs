//! The tantivy index of all turns, kept in step with the transcript files.
//!
//! A manifest maps each indexed transcript to the (mtime, size) it had when indexed. A sync
//! re-indexes only the files whose entry differs. Transcripts are append-only, so that is mostly
//! the session in progress. The manifest is written only after the index commit, so a crash in
//! between just re-indexes those files again.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::ops::{Bound, Range};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use tantivy::collector::TopDocs;
use tantivy::columnar::Column;
use tantivy::directory::MmapDirectory;
use tantivy::query::{
    AllQuery, BooleanQuery, BoostQuery, FuzzyTermQuery, Occur, Query, RangeQuery, TermQuery,
};
use tantivy::schema::{
    Field, IndexRecordOption, Schema, TextFieldIndexing, TextOptions, Value, FAST, INDEXED, STORED,
    STRING,
};
use tantivy::tokenizer::TextAnalyzer;
use tantivy::{
    doc, DocAddress, Index, IndexWriter, Order, ReloadPolicy, Searcher, TantivyDocument,
    TantivyError, Term,
};

use crate::archive;
use crate::history;
use crate::snippet::{self, Match};
use crate::time;
use crate::tokenize::{self, IdentTokenizer};
use crate::transcript;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Bump when the schema or what goes into a turn changes: the index is then rebuilt.
const VERSION: u32 = 6;
const WRITER_HEAP: usize = 256 << 20;
const TITLE_BOOST: f32 = 2.0;
const PREFIX_BOOST: f32 = 0.7;
const TYPO_BOOST: f32 = 0.5;
/// Fuzzy and prefix variants searched per query word, besides the word itself.
const MAX_EXPANSIONS: usize = 16;
const SNIPPET_CHARS: usize = 240;
/// A turn from right now scores this much more than an old one, and half of it less with every
/// half-life: enough to order near-equal matches newest first, not to beat a better match.
const RECENCY_BOOST: f32 = 0.2;
const RECENCY_HALF_LIFE_DAYS: f32 = 30.0;
/// Matches looked at per result wanted, so the recency boost and the per-session cap have
/// something to choose from.
const POOL_FACTOR: usize = 5;
const MIN_POOL: usize = 50;
const WHEN: &str = "when";
const SESSION_KEY: &str = "skey";

struct Fields {
    path: Field,
    session: Field,
    id: Field,
    turn: Field,
    cwd: Field,
    title: Field,
    ts: Field,
    text: Field,
    /// "history" for a prompt kept only in the prompt history; unset for transcript turns.
    source: Field,
    /// `ts` as seconds since the epoch, 0 when unknown: to filter and rank by age.
    when: Field,
    /// A hash of `session`: to count hits per session without loading them.
    session_key: Field,
    /// What the `file:`, `tool:`, `branch:` and `pr:` filters look in: the files the turn's
    /// tool calls worked on, the tools it called, its git branch, its session's pull requests.
    files: Field,
    tools: Field,
    branch: Field,
    pr: Field,
}

const HISTORY: &str = "history";
/// The `source` of a turn kept after its transcript was deleted: see `archive`.
const ARCHIVED: &str = "archived";

fn schema() -> (Schema, Fields) {
    let ident = TextOptions::default()
        .set_indexing_options(
            TextFieldIndexing::default()
                .set_tokenizer(tokenize::NAME)
                .set_index_option(IndexRecordOption::WithFreqs),
        )
        .set_stored();
    let mut b = Schema::builder();
    let f = Fields {
        path: b.add_text_field("path", STRING | STORED),
        session: b.add_text_field("session", STRING | STORED),
        id: b.add_text_field("id", STRING | STORED),
        turn: b.add_u64_field("turn", STORED),
        cwd: b.add_text_field("cwd", ident.clone()),
        title: b.add_text_field("title", ident.clone()),
        ts: b.add_text_field("ts", STORED),
        text: b.add_text_field("text", ident.clone()),
        source: b.add_text_field("source", STORED),
        when: b.add_u64_field(WHEN, FAST | INDEXED),
        session_key: b.add_u64_field(SESSION_KEY, FAST),
        files: b.add_text_field("files", ident.clone()),
        tools: b.add_text_field("tools", ident.clone()),
        branch: b.add_text_field("branch", ident.clone()),
        pr: b.add_text_field("pr", ident),
    };
    (b.build(), f)
}

#[derive(Serialize, Deserialize, Default)]
struct Manifest {
    version: u32,
    /// path -> (mtime in ns, size)
    files: HashMap<String, (u64, u64)>,
    #[serde(default)]
    history: HistoryState,
    /// archived session file -> (mtime in ns, size), like `files`.
    #[serde(default)]
    archive: HashMap<String, (u64, u64)>,
    /// Sessions the user asked to forget: their prompts are not taken from the history either.
    #[serde(default)]
    forgotten: Vec<String>,
}

/// What was indexed from the prompt history.
#[derive(Serialize, Deserialize, Default, Clone)]
struct HistoryState {
    /// (mtime in ns, size) of history.jsonl when last read.
    stat: Option<(u64, u64)>,
    /// history::fingerprint of the prompts indexed.
    fingerprint: u64,
    /// The sessions those prompts belong to.
    sessions: Vec<String>,
}

pub struct Store {
    index: Index,
    f: Fields,
    manifest_path: PathBuf,
    manifest: Manifest,
    archive_dir: PathBuf,
    /// Keep the turns of a transcript that is deleted.
    archive: bool,
}

/// What to search for besides the query words.
pub struct Options<'a> {
    /// Keep turns whose working directory has all these words.
    pub project: Option<&'a str>,
    /// Drop this session: the one doing the search.
    pub exclude: Option<&'a str>,
    pub limit: usize,
    /// Keep turns from this moment on, in seconds since the epoch.
    pub since: Option<u64>,
    /// Newest first, instead of best first.
    pub by_date: bool,
    /// At most this many turns of one session, so that one long session does not fill the
    /// results; 0 for no cap.
    pub per_session: usize,
    pub filters: Filters,
}

/// The filters of `query`: each value is tokenized like text, and a turn is kept when the
/// field has all its words (`file: ["src/auth.rs"]` keeps a turn that touched
/// `/w/app/src/auth.rs`). Several values must all match.
#[derive(Default)]
pub struct Filters {
    pub file: Vec<String>,
    pub branch: Vec<String>,
    pub tool: Vec<String>,
    pub pr: Vec<String>,
    /// Words a turn's text must not have.
    pub not: Vec<String>,
    /// Keep turns up to this moment, in seconds since the epoch.
    pub until: Option<u64>,
}

impl Filters {
    pub fn is_empty(&self) -> bool {
        let lists = [&self.file, &self.branch, &self.tool, &self.pr, &self.not];
        lists.iter().all(|l| l.is_empty()) && self.until.is_none()
    }
}

impl Default for Options<'_> {
    fn default() -> Self {
        Options {
            project: None,
            exclude: None,
            limit: 10,
            since: None,
            by_date: false,
            per_session: 3,
            filters: Filters::default(),
        }
    }
}

#[derive(Default)]
pub struct Found {
    pub hits: Vec<Hit>,
    /// Matches left out by `Options::per_session`, among those looked at.
    pub held_back: usize,
}

pub struct Hit {
    pub id: String,
    pub session: String,
    pub turn: u64,
    /// The transcript, or the prompt history for a prompt-only hit.
    pub path: String,
    /// BM25 with the recency boost; 0 when sorted by date.
    pub score: f32,
    /// Only the prompt survives: the session's transcript was deleted.
    pub prompt_only: bool,
    /// The transcript was deleted, and this is the copy cloogle kept.
    pub archived: bool,
    pub cwd: String,
    pub title: String,
    pub ts: String,
    pub branch: String,
    pub files: Vec<String>,
    pub tools: Vec<String>,
    pub fragment: String,
    pub highlights: Vec<Range<usize>>,
}

pub struct TurnDoc {
    pub turn: u64,
    pub prompt_only: bool,
    pub archived: bool,
    pub cwd: String,
    pub title: String,
    pub ts: String,
    pub text: String,
}

impl Store {
    /// Opens the index in `cache`, starting over when `rebuild` is set or the index was made
    /// by another version of cloogle. With `archive`, the turns of transcripts that are
    /// deleted are kept (see `archive`), also those the index to start over from still has.
    pub fn open(cache: &Path, rebuild: bool, archive: bool) -> Result<Store> {
        private_dir(cache)?;
        let manifest_path = cache.join("manifest.json");
        let index_dir = cache.join("index");
        let mut manifest: Manifest = fs::read(&manifest_path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let archive_dir = cache.join("archive");
        if rebuild || manifest.version != VERSION {
            if index_dir.exists() {
                // The old index may be the only place left with the turns of transcripts deleted
                // since the last run: save them before it goes. It is closed again before the
                // directory is removed, which Windows needs.
                let gone: Vec<&str> =
                    manifest.files.keys().map(String::as_str).filter(|p| !Path::new(p).exists()).collect();
                if archive && !gone.is_empty() {
                    let saved = Index::open_in_dir(&index_dir)
                        .map_err(Into::into)
                        .and_then(|old| archive::save(&old, gone.iter().copied(), &archive_dir));
                    if let Err(e) = saved {
                        eprintln!("cloogle: could not keep {} deleted session(s) from the old index: {e}", gone.len());
                    }
                }
                fs::remove_dir_all(&index_dir)?;
            }
            // What was forgotten stays forgotten; everything else is read again.
            manifest = Manifest { version: VERSION, forgotten: manifest.forgotten, ..Manifest::default() };
        }
        private_dir(&index_dir)?;
        let (schema, f) = schema();
        let index = Index::open_or_create(MmapDirectory::open(&index_dir)?, schema)?;
        index
            .tokenizers()
            .register(tokenize::NAME, TextAnalyzer::builder(IdentTokenizer::default()).build());
        Ok(Store { index, f, manifest_path, manifest, archive_dir, archive })
    }

    /// Re-indexes the transcripts under `<config>/projects` that changed since the last sync.
    /// The turns of those that are gone move to the archive and stay searchable (or are
    /// dropped, without `archive`). Prompts in `<config>/history.jsonl` are indexed for the
    /// sessions that have neither a transcript nor an archived copy. Returns how many
    /// transcripts were indexed.
    /// When another cloogle is indexing right now, it does nothing and searches use the index
    /// as it is.
    ///
    /// The transcript of session `skip` is left as it was indexed: it is the session running
    /// this search, which changes on every turn and is excluded from the results anyway. A
    /// later sync from anywhere else picks it up.
    pub fn sync(&mut self, config: &Path, skip: Option<&str>) -> Result<usize> {
        let skipped = |p: &str| skip.is_some_and(|id| Path::new(p).file_stem().is_some_and(|s| s == id));
        let current = list_transcripts(&config.join("projects"))?;
        let changed: Vec<&String> = current
            .iter()
            .filter(|&(p, v)| self.manifest.files.get(p) != Some(v) && !skipped(p))
            .map(|(p, _)| p)
            .collect();
        let removed: Vec<&String> =
            self.manifest.files.keys().filter(|p| !current.contains_key(*p)).collect();

        // A transcript that is gone lives on as a file in the archive, written from what the
        // index has of it. Archived sessions are indexed from those files, like transcripts.
        // One whose transcript is back (restored from a backup, say) steps aside for it.
        if self.archive && !removed.is_empty() {
            archive::save(&self.index, removed.iter().map(|p| String::as_str(p)), &self.archive_dir)?;
        }
        let live: HashSet<&str> = current.keys().filter_map(|p| Path::new(p).file_stem()?.to_str()).collect();
        let stem = |p: &String| Path::new(p).file_stem().and_then(|s| s.to_str()).unwrap_or_default().to_string();
        let archived: HashMap<String, (u64, u64)> =
            archive::list(&self.archive_dir).into_iter().filter(|(p, _)| !live.contains(stem(p).as_str())).collect();
        let archive_changed: Vec<&String> =
            archived.iter().filter(|&(p, v)| self.manifest.archive.get(p) != Some(v)).map(|(p, _)| p).collect();
        let archive_removed: Vec<&String> =
            self.manifest.archive.keys().filter(|p| !archived.contains_key(*p)).collect();
        let archived_sessions: Vec<String> = archived.keys().map(stem).collect();

        // The history grows with every prompt typed, nearly always in sessions that have a
        // transcript. When it only grew, read just the new lines: if none is a prompt without a
        // transcript, nothing to index changed. Otherwise (it shrank, or transcripts came or
        // went) read it all, and re-index its prompts only when the ones without a transcript
        // changed.
        let history_path = config.join("history.jsonl");
        let history_file = history_path.to_string_lossy().into_owned();
        let history_stat = file_stat(&history_path);
        let transcripts_came_or_went = !removed.is_empty()
            || !archive_changed.is_empty()
            || !archive_removed.is_empty()
            || changed.iter().any(|p| !self.manifest.files.contains_key(*p));
        let mut history_state = None;
        let mut prompts = None;
        if history_stat != self.manifest.history.stat || transcripts_came_or_went {
            // Not to take from the history: sessions with their turns indexed, and forgotten ones.
            let with_transcript: HashSet<&str> = live
                .iter()
                .copied()
                .chain(archived_sessions.iter().map(String::as_str))
                .chain(self.manifest.forgotten.iter().map(String::as_str))
                .collect();
            let bytes = fs::read(&history_path).unwrap_or_default();
            let grown_from = match (self.manifest.history.stat, history_stat) {
                (Some((_, old)), Some((_, new))) if !transcripts_came_or_went && old <= new => {
                    Some(old as usize).filter(|&old| old <= bytes.len())
                }
                _ => None,
            };
            let only_prompts_with_transcripts_added = grown_from
                .is_some_and(|old| history::orphan_prompts(&bytes[old..], config, &with_transcript).is_empty());
            if only_prompts_with_transcripts_added {
                history_state = Some(HistoryState { stat: history_stat, ..self.manifest.history.clone() });
            } else {
                let orphans = history::orphan_prompts(&bytes, config, &with_transcript);
                let fingerprint = history::fingerprint(&orphans);
                let mut sessions: Vec<String> = orphans.iter().map(|p| p.session.clone()).collect();
                sessions.sort();
                sessions.dedup();
                if fingerprint != self.manifest.history.fingerprint {
                    prompts = Some(orphans);
                }
                history_state = Some(HistoryState { stat: history_stat, fingerprint, sessions });
            }
        }

        let archive_same = archive_changed.is_empty() && archive_removed.is_empty();
        if changed.is_empty() && removed.is_empty() && prompts.is_none() && archive_same {
            if let Some(state) = history_state {
                self.manifest.history = state;
                self.save_manifest()?;
            }
            return Ok(0);
        }
        let writer: IndexWriter = match self.index.writer(WRITER_HEAP) {
            Ok(w) => w,
            Err(TantivyError::LockFailure(..)) => return Ok(0),
            Err(e) => return Err(e.into()),
        };
        for p in removed.iter().chain(&changed).chain(&archive_removed).chain(&archive_changed) {
            writer.delete_term(Term::from_field_text(self.f.path, p));
        }
        let mut archive_indexed = HashMap::new();
        for &file in &archive_changed {
            if let Some(kept) = archive::load(Path::new(file)) {
                self.add_archived(&writer, file, &kept)?;
                archive_indexed.insert(file.clone(), archived[file]);
            }
        }
        if let Some(prompts) = &prompts {
            writer.delete_term(Term::from_field_text(self.f.path, &history_file));
            for p in prompts {
                self.add_prompt(&writer, &history_file, p)?;
            }
        }

        let next = AtomicUsize::new(0);
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
        let unreadable: Vec<&String> = std::thread::scope(|s| {
            let workers: Vec<_> = (0..threads)
                .map(|_| {
                    s.spawn(|| -> tantivy::Result<Vec<&String>> {
                        let mut unreadable = Vec::new();
                        loop {
                            let Some(&path) = changed.get(next.fetch_add(1, Ordering::Relaxed))
                            else {
                                return Ok(unreadable);
                            };
                            match fs::read(path) {
                                Ok(bytes) => self.add_transcript(&writer, path, &bytes)?,
                                Err(_) => unreadable.push(path),
                            }
                        }
                    })
                })
                .collect();
            workers.into_iter().map(|w| w.join().expect("indexing thread panicked")).collect::<tantivy::Result<Vec<_>>>()
        })?
        .into_iter()
        .flatten()
        .collect();

        let mut writer = writer;
        writer.commit()?;
        writer.wait_merging_threads()?;

        let unreadable: HashSet<&String> = unreadable.into_iter().collect();
        let indexed = changed.len() - unreadable.len();
        let mut files = HashMap::new();
        for (p, v) in &current {
            let indexed_as = if skipped(p) { self.manifest.files.get(p).copied() } else { Some(*v) };
            if let Some(v) = indexed_as.filter(|_| !unreadable.contains(p)) {
                files.insert(p.clone(), v);
            }
        }
        // An archived file that could not be read is left out, to be tried again next time.
        let archive_manifest: HashMap<String, (u64, u64)> = archived
            .iter()
            .filter(|&(p, v)| self.manifest.archive.get(p) == Some(v) || archive_indexed.contains_key(p))
            .map(|(p, v)| (p.clone(), *v))
            .collect();
        self.manifest.files = files;
        self.manifest.archive = archive_manifest;
        if let Some(state) = history_state {
            self.manifest.history = state;
        }
        self.save_manifest()?;
        Ok(indexed)
    }

    fn add_archived(&self, writer: &IndexWriter, file: &str, kept: &archive::Session) -> tantivy::Result<()> {
        let f = &self.f;
        for turn in &kept.turns {
            let mut doc = doc!(
                f.path => file,
                f.session => kept.session.as_str(),
                f.id => format!("{}:{}", kept.session, turn.turn),
                f.turn => turn.turn,
                f.cwd => kept.cwd.as_str(),
                f.title => kept.title.as_str(),
                f.ts => turn.ts.as_str(),
                f.text => turn.text.as_str(),
                f.source => ARCHIVED,
                f.when => time::epoch_secs(&turn.ts).unwrap_or(0),
                f.session_key => session_key(&kept.session),
            );
            self.tag(&mut doc, &turn.files, &turn.tools, &turn.branch, &kept.prs);
            writer.add_document(doc)?;
        }
        Ok(())
    }

    /// Drops the archived session `id` (and its subagents') for good, and keeps its prompts
    /// from coming back out of the prompt history. Only for a session without a transcript:
    /// cloogle does not delete Claude Code's files, and would index the transcript again.
    /// The index catches up at the next sync.
    pub fn forget(&mut self, id: &str) -> Result<usize> {
        let transcript = self.manifest.files.keys().find(|p| Path::new(p).file_stem().is_some_and(|s| s == id));
        if let Some(path) = transcript {
            return Err(format!("{id} still has its transcript, {path}: delete that first, cloogle only forgets what it alone keeps").into());
        }
        let gone = archive::forget(&self.archive_dir, id)?;
        if !self.manifest.forgotten.iter().any(|s| s == id) {
            self.manifest.forgotten.push(id.to_string());
        }
        // Have the next sync read the prompt history again, without this session.
        self.manifest.history.stat = None;
        self.save_manifest()?;
        Ok(gone)
    }

    fn add_prompt(&self, writer: &IndexWriter, history_file: &str, p: &history::Prompt) -> tantivy::Result<()> {
        let f = &self.f;
        writer.add_document(doc!(
            f.path => history_file,
            f.session => p.session.as_str(),
            f.id => format!("{}:{}", p.session, p.turn),
            f.turn => p.turn,
            f.cwd => p.project.as_str(),
            f.ts => p.ts.as_str(),
            f.text => p.text.as_str(),
            f.source => HISTORY,
            f.when => time::epoch_secs(&p.ts).unwrap_or(0),
            f.session_key => session_key(&p.session),
        ))?;
        Ok(())
    }

    fn add_transcript(&self, writer: &IndexWriter, path: &str, bytes: &[u8]) -> tantivy::Result<()> {
        let f = &self.f;
        let t = transcript::parse(bytes);
        let p = Path::new(path);
        let stem = p.file_stem().map(|s| s.to_string_lossy()).unwrap_or_default();
        let title = match subagent_parent(p) {
            Some(parent) => {
                format!("subagent of {} {}", &parent[..parent.len().min(8)], t.title).trim_end().to_string()
            }
            None => t.title,
        };
        for (i, turn) in t.turns.into_iter().enumerate() {
            let mut doc = doc!(
                f.path => path,
                f.session => stem.as_ref(),
                f.id => format!("{stem}:{i}"),
                f.turn => i as u64,
                f.cwd => t.cwd.as_str(),
                f.title => title.as_str(),
                f.when => time::epoch_secs(&turn.ts).unwrap_or(0),
                f.session_key => session_key(&stem),
                f.ts => turn.ts,
                f.text => turn.text,
            );
            self.tag(&mut doc, &turn.files, &turn.tools, &turn.branch, &t.prs);
            writer.add_document(doc)?;
        }
        Ok(())
    }

    /// Adds what the filters look in.
    fn tag(&self, doc: &mut TantivyDocument, files: &[String], tools: &[String], branch: &str, prs: &[String]) {
        for (field, values) in [(self.f.files, files), (self.f.tools, tools), (self.f.pr, prs)] {
            for value in values {
                doc.add_text(field, value);
            }
        }
        if !branch.is_empty() {
            doc.add_text(self.f.branch, branch);
        }
    }

    fn save_manifest(&self) -> Result<()> {
        // No fsync: the rename is atomic, and a manifest lost in a crash only costs a re-read or
        // a rebuild (an unreadable one makes the next run rebuild), never a wrong index.
        write_private(&self.manifest_path, &serde_json::to_vec(&self.manifest)?)
    }

    fn searcher(&self) -> Result<Searcher> {
        let reader = self.index.reader_builder().reload_policy(ReloadPolicy::Manual).try_into()?;
        Ok(reader.searcher())
    }

    /// Turns matching every query word come first, then turns matching some of them. Each word
    /// also matches its prefix extensions and near typos, scored lower. Within each group the
    /// best match comes first, a recent turn a little ahead of an equal old one, or the newest
    /// when `opts.by_date`. A query of filters alone lists what they keep, newest first.
    pub fn search(&self, query: &str, opts: &Options) -> Result<Found> {
        let searcher = self.searcher()?;
        let words = words(query);
        if words.is_empty() && opts.filters.is_empty() && opts.since.is_none() {
            return Ok(Found::default());
        }
        let by_date = opts.by_date || words.is_empty();
        let expansions = words
            .iter()
            .map(|w| expand(&searcher, self.f.text, w))
            .collect::<Result<Vec<_>>>()?;
        // Titles have their own, much smaller, vocabulary: a word of a title need not be in any text.
        let in_titles = words
            .iter()
            .map(|w| expand(&searcher, self.f.title, w))
            .collect::<Result<Vec<_>>>()?;
        let groups: Vec<Box<dyn Query>> =
            expansions.iter().zip(&in_titles).map(|(text, title)| self.word_query(text, title)).collect();
        let mut filter: Vec<(Occur, Box<dyn Query>)> = words_of(opts.project)
            .into_iter()
            .map(|w| (Occur::Must, term_query(self.f.cwd, &w)))
            .chain(opts.exclude.map(|id| {
                let q = TermQuery::new(Term::from_field_text(self.f.session, id), IndexRecordOption::Basic);
                (Occur::MustNot, Box::new(q) as Box<dyn Query>)
            }))
            .collect();
        let fl = &opts.filters;
        if opts.since.is_some() || fl.until.is_some() {
            let bound = |at: Option<u64>| {
                at.map_or(Bound::Unbounded, |at| Bound::Included(Term::from_field_u64(self.f.when, at)))
            };
            filter.push((Occur::Must, Box::new(RangeQuery::new(bound(opts.since), bound(fl.until)))));
        }
        let f = &self.f;
        for (field, values) in [(f.files, &fl.file), (f.branch, &fl.branch), (f.tools, &fl.tool), (f.pr, &fl.pr)] {
            for word in values.iter().flat_map(|v| self::words(v)) {
                filter.push((Occur::Must, term_query(field, &word)));
            }
        }
        for word in fl.not.iter().flat_map(|v| self::words(v)) {
            filter.push((Occur::MustNot, term_query(f.text, &word)));
        }
        if words.is_empty() {
            // Filters alone: every turn they keep. (A query needs something it must match.)
            filter.push((Occur::Must, Box::new(AllQuery)));
        }

        let every = BooleanQuery::new(
            groups.iter().map(|g| (Occur::Must, g.box_clone())).chain(filter.iter().map(|(o, q)| (*o, q.box_clone()))).collect(),
        );
        let some_words = BooleanQuery::new(groups.into_iter().map(|g| (Occur::Should, g)).collect());
        let some = BooleanQuery::new(
            std::iter::once((Occur::Must, Box::new(some_words) as Box<dyn Query>)).chain(filter).collect(),
        );

        // More matches than wanted are fetched, re-ranked by age, and thinned to a few per
        // session. Age and session come from fast fields: no document is loaded for this.
        let pool = opts.limit.saturating_mul(POOL_FACTOR).max(MIN_POOL);
        let now = time::now();
        let mut columns: HashMap<u32, (Column<u64>, Column<u64>)> = HashMap::new();
        let mut per_session: HashMap<u64, usize> = HashMap::new();
        let mut chosen: Vec<(DocAddress, f32)> = Vec::new();
        let mut held_back: HashSet<DocAddress> = HashSet::new();
        // Without words there is no "some of them" to fall back on.
        let tiers = if words.is_empty() { vec![&every] } else { vec![&every, &some] };
        for query in tiers {
            if chosen.len() >= opts.limit {
                break;
            }
            let found: Vec<(f32, DocAddress)> = if by_date {
                let newest = TopDocs::with_limit(pool).order_by_u64_field(WHEN, Order::Desc);
                searcher.search(query, &newest)?.into_iter().map(|(_, a)| (0.0, a)).collect()
            } else {
                searcher.search(query, &TopDocs::with_limit(pool).order_by_score())?
            };
            let mut ranked = Vec::with_capacity(found.len());
            for (score, a) in found {
                if let Entry::Vacant(slot) = columns.entry(a.segment_ord) {
                    let fast = searcher.segment_reader(a.segment_ord).fast_fields();
                    slot.insert((fast.u64(WHEN)?, fast.u64(SESSION_KEY)?));
                }
                let (when, session) = &columns[&a.segment_ord];
                let when = when.first(a.doc_id).unwrap_or(0);
                let score = if by_date { score } else { score * recency(now, when) };
                ranked.push((score, session.first(a.doc_id).unwrap_or(0), a));
            }
            if !by_date {
                ranked.sort_by(|a, b| b.0.total_cmp(&a.0));
            }
            for (score, session, a) in ranked {
                if chosen.len() >= opts.limit {
                    break;
                }
                if chosen.iter().any(|(c, _)| *c == a) {
                    continue;
                }
                let count = per_session.entry(session).or_default();
                if opts.per_session > 0 && *count >= opts.per_session {
                    held_back.insert(a);
                    continue;
                }
                *count += 1;
                chosen.push((a, score));
            }
        }

        // What each searched term means, for picking and marking the snippet.
        let mut terms: HashMap<String, Match> = HashMap::new();
        for (word, list) in expansions.into_iter().enumerate() {
            for (term, boost) in list {
                terms.entry(term).or_insert(Match { word, boost });
            }
        }
        // Each hit's snippet scans its whole turn, which can be hundreds of KB: the hits are
        // shared out over the cores, one thread each for the usual ten.
        let (searcher, terms) = (&searcher, &terms);
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
        let share = chosen.len().div_ceil(threads).max(1);
        std::thread::scope(|s| {
            let workers: Vec<_> = chosen
                .chunks(share)
                .map(|part| {
                    s.spawn(move || {
                        part.iter().map(|&(a, score)| self.hit(searcher, terms, a, score)).collect::<Result<Vec<Hit>>>()
                    })
                })
                .collect();
            let mut hits = Vec::with_capacity(chosen.len());
            for worker in workers {
                hits.extend(worker.join().expect("snippet thread panicked")?);
            }
            Ok(Found { hits, held_back: held_back.len() })
        })
    }

    fn hit(
        &self,
        searcher: &Searcher,
        terms: &HashMap<String, Match>,
        a: DocAddress,
        score: f32,
    ) -> Result<Hit> {
        let doc: TantivyDocument = searcher.doc(a)?;
        let text = doc.get_first(self.f.text).and_then(|v| v.as_str()).unwrap_or_default();
        let snippet = snippet::snippet(text, terms, SNIPPET_CHARS);
        Ok(Hit {
            id: self.str(&doc, self.f.id),
            session: self.str(&doc, self.f.session),
            turn: doc.get_first(self.f.turn).and_then(|v| v.as_u64()).unwrap_or_default(),
            path: self.str(&doc, self.f.path),
            score,
            prompt_only: self.str(&doc, self.f.source) == HISTORY,
            archived: self.str(&doc, self.f.source) == ARCHIVED,
            cwd: self.str(&doc, self.f.cwd),
            title: self.str(&doc, self.f.title),
            ts: self.str(&doc, self.f.ts),
            branch: self.str(&doc, self.f.branch),
            files: self.strs(&doc, self.f.files),
            tools: self.strs(&doc, self.f.tools),
            fragment: snippet.text,
            highlights: snippet.highlights,
        })
    }

    /// The word's terms (itself, its prefix extensions and typos) in the text or in the title.
    fn word_query(&self, text: &[(String, f32)], title: &[(String, f32)]) -> Box<dyn Query> {
        let in_text = text.iter().map(|(term, boost)| boosted(term_query(self.f.text, term), *boost));
        let in_title =
            title.iter().map(|(term, boost)| boosted(term_query(self.f.title, term), *boost * TITLE_BOOST));
        Box::new(BooleanQuery::new(in_text.chain(in_title).map(|q| (Occur::Should, q)).collect()))
    }

    /// The session or subagent whose id starts with `prefix`.
    pub fn resolve(&self, prefix: &str) -> Result<String> {
        let mut ids: Vec<String> = self
            .manifest
            .files
            .keys()
            .filter_map(|p| Path::new(p).file_stem()?.to_str())
            .chain(self.manifest.archive.keys().filter_map(|p| Path::new(p).file_stem()?.to_str()))
            .chain(self.manifest.history.sessions.iter().map(String::as_str))
            .filter(|s| s.starts_with(prefix))
            .map(str::to_string)
            .collect();
        ids.sort();
        ids.dedup();
        match ids.len() {
            0 => Err(format!("no session id starts with {prefix:?}").into()),
            1 => Ok(ids.pop().expect("one id")),
            n => Err(format!("{n} sessions start with {prefix:?}: {}", ids[..n.min(5)].join(", ")).into()),
        }
    }

    pub fn session(&self, id: &str) -> Result<Vec<TurnDoc>> {
        let searcher = self.searcher()?;
        let query = TermQuery::new(Term::from_field_text(self.f.session, id), IndexRecordOption::Basic);
        let mut turns = searcher
            .search(&query, &TopDocs::with_limit(1_000_000).order_by_score())?
            .into_iter()
            .map(|(_, a)| {
                let doc: TantivyDocument = searcher.doc(a)?;
                Ok(TurnDoc {
                    turn: doc.get_first(self.f.turn).and_then(|v| v.as_u64()).unwrap_or_default(),
                    prompt_only: self.str(&doc, self.f.source) == HISTORY,
                    archived: self.str(&doc, self.f.source) == ARCHIVED,
                    cwd: self.str(&doc, self.f.cwd),
                    title: self.str(&doc, self.f.title),
                    ts: self.str(&doc, self.f.ts),
                    text: self.str(&doc, self.f.text),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        turns.sort_by_key(|t| t.turn);
        Ok(turns)
    }

    fn strs(&self, doc: &TantivyDocument, field: Field) -> Vec<String> {
        doc.get_all(field).filter_map(|v| v.as_str()).map(str::to_string).collect()
    }

    fn str(&self, doc: &TantivyDocument, field: Field) -> String {
        doc.get_first(field).and_then(|v| v.as_str()).unwrap_or_default().to_string()
    }
}

/// 1 for a turn of unknown or great age, up to 1 + RECENCY_BOOST for one from right now.
fn recency(now: u64, when: u64) -> f32 {
    if when == 0 {
        return 1.0;
    }
    let age_days = now.saturating_sub(when) as f32 / 86_400.0;
    1.0 + RECENCY_BOOST * 0.5f32.powf(age_days / RECENCY_HALF_LIFE_DAYS)
}

/// FNV-1a: the same for a session on every run, unlike the standard hasher by contract.
fn session_key(session: &str) -> u64 {
    session.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3))
}

/// Writes a file only its owner can read, in one step: to a temporary name, then renamed.
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(&tmp)?.write_all(bytes)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

pub(crate) fn private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    // Elsewhere the directory gets the permissions of its parent, the user's own profile.
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

/// `.../<session>/subagents/agent-x.jsonl` -> `<session>`
fn subagent_parent(p: &Path) -> Option<String> {
    let dir = p.parent()?;
    (dir.file_name()? == "subagents").then(|| dir.parent()?.file_name()?.to_str().map(str::to_string))?
}

/// (mtime in ns, size) of a file, or None when it cannot be read.
pub(crate) fn file_stat(path: &Path) -> Option<(u64, u64)> {
    let meta = fs::metadata(path).ok()?;
    let mtime = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_nanos() as u64;
    Some((mtime, meta.len()))
}

/// Every `*.jsonl` under `root`, with its (mtime in ns, size).
fn list_transcripts(root: &Path) -> Result<HashMap<String, (u64, u64)>> {
    if !root.is_dir() {
        return Err(format!("no transcripts at {}", root.display()).into());
    }
    let mut out = HashMap::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else { continue };
            let path = entry.path();
            if kind.is_dir() {
                dirs.push(path);
            } else if kind.is_file() && path.extension().is_some_and(|e| e == "jsonl") {
                // Not entry.metadata(): on Windows that is the directory's copy of the size and
                // mtime, which lags behind while a writer holds the file open.
                let Ok(meta) = fs::metadata(&path) else { continue };
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_nanos() as u64);
                out.insert(path.to_string_lossy().into_owned(), (mtime, meta.len()));
            }
        }
    }
    Ok(out)
}

fn words(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    tokenize::tokenize(text, &mut tokens);
    let mut seen = HashSet::new();
    tokens.into_iter().map(|t| t.text).filter(|t| seen.insert(t.clone())).collect()
}

fn words_of(text: Option<&str>) -> Vec<String> {
    text.map(words).unwrap_or_default()
}

fn term_query(field: Field, word: &str) -> Box<dyn Query> {
    Box::new(TermQuery::new(Term::from_field_text(field, word), IndexRecordOption::WithFreqs))
}

fn boosted(q: Box<dyn Query>, boost: f32) -> Box<dyn Query> {
    if boost == 1.0 { q } else { Box::new(BoostQuery::new(q, boost)) }
}

/// The word itself, then the indexed terms it is a prefix of (from 3 letters) or a few edits
/// away from (1 edit from 4 letters, 2 from 8; a transposition counts as one), best and
/// shortest first. Both walk the term dictionary's FST: a range scan for the prefix and a
/// Levenshtein automaton for typos, so only matching branches are visited.
fn expand(searcher: &Searcher, field: Field, word: &str) -> Result<Vec<(String, f32)>> {
    let len = word.chars().count();
    let max_edits = match len {
        0..=3 => 0,
        4..=7 => 1,
        _ => 2,
    };
    let typos = match max_edits {
        0 => None,
        d => Some(FuzzyTermQuery::new(Term::from_field_text(field, word), d, true).automaton()?),
    };
    let mut found: HashMap<String, f32> = HashMap::new();
    let mut add = |key: &[u8], boost: f32| {
        if let Ok(term) = std::str::from_utf8(key)
            && term != word
        {
            let best = found.entry(term.to_string()).or_insert(boost);
            *best = best.max(boost);
        }
    };
    for segment in searcher.segment_readers() {
        let inverted = segment.inverted_index(field)?;
        if len >= 3 {
            let mut terms = inverted.terms().range().ge(word).into_stream()?;
            while terms.advance() && terms.key().starts_with(word.as_bytes()) {
                add(terms.key(), PREFIX_BOOST);
            }
        }
        if let Some(dfa) = &typos {
            let mut terms = inverted.terms().search(dfa).into_stream()?;
            while terms.advance() {
                add(terms.key(), TYPO_BOOST);
            }
        }
    }
    let mut out: Vec<(String, f32)> = found.into_iter().collect();
    out.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.len().cmp(&b.0.len())).then_with(|| a.0.cmp(&b.0)));
    out.truncate(MAX_EXPANSIONS);
    out.insert(0, (word.to_string(), 1.0));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find(store: &Store, query: &str, project: Option<&str>, exclude: Option<&str>, limit: usize) -> Result<Vec<Hit>> {
        Ok(store.search(query, &Options { project, exclude, limit, ..Options::default() })?.hits)
    }

    #[test]
    fn indexes_searches_and_resyncs() -> Result<()> {
        let tmp = std::env::temp_dir().join(format!("cloogle-test-{}", std::process::id()));
        let root = tmp.join("projects");
        let sub = root.join("-w/s1/subagents");
        fs::create_dir_all(&sub)?;
        let line = |kind: &str, text: &str| {
            format!(r#"{{"type":"{kind}","cwd":"/w/my-app","timestamp":"2026-01-01T10:00:00Z","message":{{"content":"{text}"}}}}"#)
        };
        fs::write(root.join("-w/s1.jsonl"), format!("{}\n{}\n", line("user", "pre-push fails"), line("assistant", "ByteBuddy does not support Java 25")))?;
        fs::write(sub.join("agent-a1.jsonl"), line("user", "look for certificates") + "\n")?;

        let mut store = Store::open(&tmp.join("cache"), false, false)?;
        assert_eq!(store.sync(&tmp, None)?, 2);
        assert_eq!(store.sync(&tmp, None)?, 0);

        let hits = find(&store, "bytebudy java", None, None, 5)?; // typo
        assert_eq!(hits[0].id, "s1:0");
        assert_eq!(find(&store, "cert", None, None, 5)?[0].title, "subagent of s1"); // prefix
        assert!(find(&store, "buddy", Some("other-project"), None, 5)?.is_empty());
        assert!(find(&store, "buddy", None, Some("s1"), 5)?.is_empty());
        assert_eq!(store.resolve("agent")?, "agent-a1");

        // An appended prompt becomes a new turn; a deleted file leaves the index.
        let mut f = fs::OpenOptions::new().append(true).open(root.join("-w/s1.jsonl"))?;
        writeln!(f, "{}", line("user", "now the gradle build"))?;
        fs::remove_file(sub.join("agent-a1.jsonl"))?;
        assert_eq!(store.sync(&tmp, None)?, 1);
        assert_eq!(store.session("s1")?.len(), 2);

        // The session doing the search is not re-indexed while it runs, but is caught up later.
        writeln!(f, "{}", line("user", "and the zebra test"))?;
        assert_eq!(store.sync(&tmp, Some("s1"))?, 0);
        assert!(find(&store, "zebra", None, None, 5)?.is_empty());
        assert_eq!(store.sync(&tmp, None)?, 1);
        assert_eq!(find(&store, "zebra", None, None, 5)?[0].id, "s1:2");
        assert!(find(&store, "certificates", None, None, 5)?.is_empty());

        // Prompts of a session without a transcript come from the history, once; a prompt of a
        // session with one is only in its turn. When a transcript goes, its prompts take over.
        let history = |entries: &[(&str, &str)]| -> String {
            entries.iter().map(|(s, d)| format!(r#"{{"display":"{d}","project":"/w/old","sessionId":"{s}","timestamp":0}}"#) + "\n").collect()
        };
        fs::write(tmp.join("history.jsonl"), history(&[("s1", "pre-push fails"), ("s9", "the walrus migration")]))?;
        assert_eq!(store.sync(&tmp, None)?, 0);
        let hits = find(&store, "walrus", None, None, 5)?;
        assert_eq!((hits[0].id.as_str(), hits[0].prompt_only), ("s9:0", true));
        assert_eq!(find(&store, "pre-push", None, None, 5)?.len(), 1);
        assert_eq!(store.resolve("s9")?, "s9");
        let mut h = fs::OpenOptions::new().append(true).open(tmp.join("history.jsonl"))?;
        write!(h, "{}", history(&[("s1", "typed in a live session")]))?;
        assert_eq!(store.sync(&tmp, None)?, 0);
        assert!(find(&store, "typed", None, None, 5)?.is_empty());
        write!(h, "{}", history(&[("s9", "the walrus again")]))?;
        store.sync(&tmp, None)?;
        assert_eq!(find(&store, "walrus again", None, None, 5)?[0].id, "s9:1");
        fs::remove_file(root.join("-w/s1.jsonl"))?;
        store.sync(&tmp, None)?;
        let hits = find(&store, "pre-push", None, None, 5)?;
        assert_eq!((hits.len(), hits[0].id.as_str(), hits[0].prompt_only), (1, "s1:0", true));

        fs::remove_dir_all(&tmp)?;
        Ok(())
    }

    #[test]
    fn filters_by_age_caps_sessions_and_sorts_by_date() -> Result<()> {
        let tmp = std::env::temp_dir().join(format!("cloogle-test-options-{}", std::process::id()));
        let root = tmp.join("projects").join("-w");
        fs::create_dir_all(&root)?;
        let line = |ts: &str, text: &str| {
            format!(r#"{{"type":"user","cwd":"/w","timestamp":"{ts}","message":{{"content":"{text}"}}}}"#) + "\n"
        };
        let old: String = (1..=4).map(|day| line(&format!("2020-01-0{day}T10:00:00Z"), "the walrus migration")).collect();
        fs::write(root.join("old.jsonl"), old)?;
        let titled = line("2026-06-01T10:00:00Z", "the walrus migration") + r#"{"type":"ai-title","aiTitle":"Certificates"}"# + "\n";
        fs::write(root.join("new.jsonl"), titled)?;

        let mut store = Store::open(&tmp.join("cache"), false, false)?;
        assert_eq!(store.sync(&tmp, None)?, 2);
        let ids = |query: &str, opts: Options| -> Result<Vec<String>> {
            Ok(store.search(query, &opts)?.hits.into_iter().map(|h| h.id).collect())
        };

        // Three turns of a session at most, unless asked otherwise.
        assert_eq!(ids("walrus", Options::default())?.len(), 4);
        assert_eq!(store.search("walrus", &Options::default())?.held_back, 1);
        assert_eq!(ids("walrus", Options { per_session: 1, ..Options::default() })?.len(), 2);
        assert_eq!(ids("walrus", Options { per_session: 0, ..Options::default() })?.len(), 5);

        let since = time::epoch_secs("2026-01-01");
        assert_eq!(ids("walrus", Options { since, ..Options::default() })?, ["new:0"]);
        let newest = Options { by_date: true, per_session: 0, ..Options::default() };
        assert_eq!(ids("walrus", newest)?, ["new:0", "old:3", "old:2", "old:1", "old:0"]);

        // A title is matched with typos too, though its word is in no turn's text.
        assert_eq!(ids("certificats", Options::default())?, ["new:0"]);

        drop(store);
        fs::remove_dir_all(&tmp)?;
        Ok(())
    }

    #[test]
    fn a_recent_turn_scores_a_little_more() {
        let now = 1_800_000_000;
        let day = 86_400;
        assert_eq!(recency(now, now), 1.0 + RECENCY_BOOST);
        assert!(recency(now, now - 30 * day) < recency(now, now - day));
        assert!(recency(now, now - 3650 * day) < 1.001);
        assert_eq!(recency(now, 0), 1.0);
        assert_eq!(session_key("a"), session_key("a"));
        assert_ne!(session_key("a"), session_key("b"));
    }

    #[test]
    fn keeps_the_turns_of_a_deleted_transcript_until_told_to_forget() -> Result<()> {
        let tmp = std::env::temp_dir().join(format!("cloogle-test-archive-{}", std::process::id()));
        let root = tmp.join("projects").join("-w");
        let sub = root.join("s1").join("subagents");
        fs::create_dir_all(&sub)?;
        let line = |text: &str| {
            format!(r#"{{"type":"user","cwd":"/w/my-app","timestamp":"2026-06-01T10:00:00Z","message":{{"content":"{text}"}}}}"#) + "\n"
        };
        fs::write(root.join("s1.jsonl"), line("the walrus migration") + r#"{"type":"ai-title","aiTitle":"Seals"}"# + "\n" + &line("and the zebra test"))?;
        fs::write(sub.join("agent-a1.jsonl"), line("look for certificates"))?;
        fs::write(root.join("s2.jsonl"), line("the gradle build"))?;
        // The prompt history has s1's first prompt too: it must not come up twice.
        fs::write(tmp.join("history.jsonl"), r#"{"display":"the walrus migration","project":"/w/my-app","sessionId":"s1","timestamp":0}"#.to_string() + "\n")?;
        let cache = tmp.join("cache");
        let ids = |store: &Store, query: &str| -> Result<Vec<(String, bool, bool)>> {
            let opts = Options { per_session: 0, ..Options::default() };
            Ok(store.search(query, &opts)?.hits.into_iter().map(|h| (h.id, h.archived, h.prompt_only)).collect())
        };
        let hit = |id: &str, archived: bool| (id.to_string(), archived, false);

        let mut store = Store::open(&cache, false, true)?;
        assert_eq!(store.sync(&tmp, None)?, 3);
        assert_eq!(ids(&store, "walrus")?, [hit("s1:0", false)]);

        // Claude Code cleans up s1 and its subagent: their turns stay, as they were.
        fs::remove_file(root.join("s1.jsonl"))?;
        fs::remove_dir_all(root.join("s1"))?;
        assert_eq!(store.sync(&tmp, None)?, 0);
        assert_eq!(ids(&store, "walrus")?, [hit("s1:0", true)]);
        assert_eq!(ids(&store, "zebra")?, [hit("s1:1", true)]);
        assert_eq!(ids(&store, "certificates")?, [hit("agent-a1:0", true)]);
        assert_eq!(ids(&store, "gradle")?, [hit("s2:0", false)]);
        let turns = store.session(&store.resolve("s1")?)?;
        assert_eq!((turns.len(), turns[0].title.as_str(), turns[0].archived), (2, "Seals", true));
        assert_eq!(turns[1].text, "USER: and the zebra test\n");
        assert_eq!(store.sync(&tmp, None)?, 0);
        assert_eq!(ids(&store, "walrus")?.len(), 1);

        // A rebuild reads the archive like the transcripts.
        drop(store);
        let mut store = Store::open(&cache, true, true)?;
        assert_eq!(store.sync(&tmp, None)?, 1);
        assert_eq!(ids(&store, "walrus")?, [hit("s1:0", true)]);

        // A transcript deleted since the last run is saved from the index a rebuild replaces.
        fs::remove_file(root.join("s2.jsonl"))?;
        drop(store);
        let mut store = Store::open(&cache, true, true)?;
        assert_eq!(store.sync(&tmp, None)?, 0);
        assert_eq!(ids(&store, "gradle")?, [hit("s2:0", true)]);

        // Forgetting drops a session and its subagents, and its prompts do not come back from
        // the history. A session with a transcript is not forgotten.
        assert_eq!(store.forget("s1")?, 2);
        store.sync(&tmp, None)?;
        assert!(ids(&store, "walrus")?.is_empty());
        assert!(ids(&store, "certificates")?.is_empty());
        assert!(store.resolve("s1").is_err());
        assert_eq!(ids(&store, "gradle")?, [hit("s2:0", true)]);
        fs::write(root.join("s3.jsonl"), line("the heron cache"))?;
        store.sync(&tmp, None)?;
        assert!(store.forget("s3").is_err());

        // Still forgotten after a rebuild.
        drop(store);
        let mut store = Store::open(&cache, true, true)?;
        store.sync(&tmp, None)?;
        assert!(ids(&store, "walrus")?.is_empty());

        // A transcript that is back takes over from its archived copy.
        fs::write(root.join("s2.jsonl"), line("the gradle build"))?;
        store.sync(&tmp, None)?;
        assert_eq!(ids(&store, "gradle")?, [hit("s2:0", false)]);

        drop(store);
        fs::remove_dir_all(&tmp)?;
        Ok(())
    }

    #[test]
    fn without_archiving_a_deleted_transcript_leaves_only_its_prompts() -> Result<()> {
        let tmp = std::env::temp_dir().join(format!("cloogle-test-noarchive-{}", std::process::id()));
        let root = tmp.join("projects").join("-w");
        fs::create_dir_all(&root)?;
        let line = r#"{"type":"user","cwd":"/w","timestamp":"2026-06-01T10:00:00Z","message":{"content":"the walrus migration"}}"#;
        fs::write(root.join("s1.jsonl"), format!("{line}\n"))?;
        let mut store = Store::open(&tmp.join("cache"), false, false)?;
        store.sync(&tmp, None)?;
        fs::remove_file(root.join("s1.jsonl"))?;
        store.sync(&tmp, None)?;
        assert!(store.search("walrus", &Options::default())?.hits.is_empty());
        assert!(!tmp.join("cache").join("archive").exists());
        drop(store);
        fs::remove_dir_all(&tmp)?;
        Ok(())
    }

    #[test]
    fn filters_by_file_branch_tool_pull_request_and_excluded_words() -> Result<()> {
        let tmp = std::env::temp_dir().join(format!("cloogle-test-filters-{}", std::process::id()));
        let root = tmp.join("projects").join("-w");
        fs::create_dir_all(&root)?;
        let user = |ts: &str, branch: &str, text: &str| {
            format!(r#"{{"type":"user","cwd":"/w","gitBranch":"{branch}","timestamp":"{ts}","message":{{"content":"{text}"}}}}"#) + "\n"
        };
        let tool = |name: &str, input: &str| {
            format!(r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","name":"{name}","input":{input}}}]}}}}"#) + "\n"
        };
        let s1 = user("2026-06-01T10:00:00Z", "feat/login", "fix the login bug")
            + &tool("Edit", r#"{"file_path":"/w/app/src/auth.rs"}"#)
            + &user("2026-06-02T10:00:00Z", "feat/login", "run the login tests in docker")
            + &tool("Bash", r#"{"command":"cargo test"}"#)
            + r#"{"type":"pr-link","prNumber":12,"prUrl":"https://github.com/o/r/pull/12","prRepository":"o/r"}"#
            + "\n";
        let s2 = user("2026-06-03T10:00:00Z", "main", "the login page copy") + &tool("Read", r#"{"file_path":"/w/app/README.md"}"#);
        fs::write(root.join("s1.jsonl"), s1)?;
        fs::write(root.join("s2.jsonl"), s2)?;

        let cache = tmp.join("cache");
        let mut store = Store::open(&cache, false, true)?;
        store.sync(&tmp, None)?;
        let ids = |store: &Store, query: &str| -> Result<Vec<String>> {
            let parsed = crate::query::parse(query, time::now())?;
            let opts = Options { since: parsed.since, filters: parsed.filters, ..Options::default() };
            Ok(store.search(&parsed.words, &opts)?.hits.into_iter().map(|h| h.id).collect())
        };

        assert_eq!(ids(&store, "login file:auth.rs")?, ["s1:0"]);
        assert_eq!(ids(&store, "login file:src/auth.rs")?, ["s1:0"]);
        assert!(ids(&store, "login file:lib/auth.rs")?.is_empty());
        assert_eq!(ids(&store, "login branch:main")?, ["s2:0"]);
        assert_eq!(ids(&store, "login tool:bash")?, ["s1:1"]);
        assert_eq!(ids(&store, "login -docker branch:feat/login")?, ["s1:0"]);
        assert_eq!(ids(&store, "login after:2026-06-02 before:2026-06-03")?, ["s1:1"]);
        // Filters alone: what they keep, newest first.
        assert_eq!(ids(&store, "pr:12")?, ["s1:1", "s1:0"]);
        assert_eq!(ids(&store, "pr:o/r#12 tool:edit")?, ["s1:0"]);
        assert_eq!(ids(&store, "file:readme.md")?, ["s2:0"]);
        assert_eq!(ids(&store, "-login")?, Vec::<String>::new());
        assert_eq!(ids(&store, "after:2026-06-02")?, ["s2:0", "s1:1"]);
        let hit = &store.search("copy", &Options::default())?.hits[0];
        assert_eq!((hit.branch.as_str(), hit.files.as_slice(), hit.tools.as_slice()), ("main", &["/w/app/README.md".to_string()][..], &["Read".to_string()][..]));

        // An archived session keeps what the filters look in.
        fs::remove_file(root.join("s1.jsonl"))?;
        store.sync(&tmp, None)?;
        assert_eq!(ids(&store, "login file:auth.rs branch:feat/login")?, ["s1:0"]);
        assert_eq!(ids(&store, "pr:12 tool:bash")?, ["s1:1"]);

        drop(store);
        fs::remove_dir_all(&tmp)?;
        Ok(())
    }
}