# cloogle

Search engine for your Claude Code sessions. It indexes every transcript under
`~/.claude/projects` (subagents included) and finds the turn where something was
solved, typo-tolerant and in milliseconds. Sessions whose transcript Claude Code cleaned
up stay searchable from the copy cloogle kept, marked `[archived]`.

```
$ cloogle load_config
 1. 2026-12-15 09:41  ~/code/my-app  Fix config loading on startup
    0a1b2c3d-4e5f-6789-abcd-ef0123456789:10
    the tests read `load_config.yaml` from the current working dir, not the repo root …

$ cloogle show 0a1b2c3d        # list the session's turns, with a resume command
$ cloogle show 0a1b2c3d:10     # print that turn in full
```

## Install

```
cargo install --path .
```

Builds on Linux, macOS and Windows.

## Usage

```
cloogle [search] <query...> [-p <project>] [-n <limit>] [--since <when>] [--sort date]
                           [--per-session <n>] [--json]
cloogle show <session>          list a session's turns
cloogle show <session>:<turn>   print one turn
cloogle index                   rebuild the index from scratch
cloogle forget <session>        drop a session kept after its transcript was deleted
cloogle mcp                     serve searches to Claude (see below)
```

- `<session>` is any unique prefix of a session (or subagent) id.
- `-p my-app` keeps turns whose working directory contains those words.
- `--since 7d` keeps turns from the last week: `12h`, `7d`, `2w`, or a date like `2026-11-03`.
- `--sort date` lists the newest matches first, instead of the best.
- At most 3 turns of one session are shown, so a long session does not fill the results;
  `--per-session 0` lifts the cap.
- `--json` prints one JSON object per result, one per line: `id`, `session`, `turn`, `ts`,
  `cwd`, `title`, `branch`, `files`, `tools`, `prompt_only`, `archived`, `path`, `score`,
  `snippet`. `show` takes `--json` too.

### Filters

Filters are written in the query, next to its words:

```
cloogle login bug file:auth.rs           # turns that read or wrote auth.rs
cloogle flaky test branch:feat/login     # turns that ran on that git branch
cloogle tool:bash -docker after:7d       # called Bash, no "docker", last week
cloogle pr:123                           # the session linked to pull request 123
cloogle file:src/auth.rs                 # no words: the newest turns that touched it
```

| Filter | Keeps turns |
|---|---|
| `file:<name or end of path>` | whose tool calls read or wrote that file |
| `branch:<name>` | that ran on that git branch |
| `tool:<name>` | that called that tool (`bash`, `edit`, an MCP server's name) |
| `pr:<number, owner/repo or URL>` | of a session linked to that pull request |
| `after:<when>`, `before:<when>` | of that time: `12h`, `7d`, `2w` or a date |
| `-<word>` | without that word |

A filter's value is split into words like any text, and the turn must have them all, so
`file:auth.rs` finds `/home/me/app/src/auth.rs`. Anything else with a colon (`std::fs`, a URL)
and `--flags` are searched as words.
- Run inside Claude Code, the current session (`$CLAUDE_CODE_SESSION_ID`) is left out of
  results, since it would match its own query. It is not re-indexed while it runs either; the
  next search from anywhere else catches it up.

## Let Claude search

Claude Code can search your past sessions itself, when you say "like we did last week" or
hit a problem you have solved before. There are two ways, and they work together.

**MCP server.** `cloogle mcp` speaks the Model Context Protocol on stdin/stdout and offers
two tools: `search_sessions` (the search, with `project`, `since`, `sort`, `limit` and
`per_session`) and `get_session` (a session's turns, or one turn in full). Register it once:

```
claude mcp add --scope user cloogle -- cloogle mcp
```

**Skill.** [skills/cloogle/SKILL.md](skills/cloogle/SKILL.md) tells Claude when to search,
how to write a query and how to read the results. It uses the tools above when the server is
registered, and `cloogle --json` otherwise. Copy the directory to your skills:

```
cp -r skills/cloogle ~/.claude/skills/
```

## How it works

- **Unit of search: a turn.** One user prompt and everything until the next one: replies,
  tool calls (as their inputs) and tool results (first and last 1 KB, where errors are).
  What Claude Code injects mid-session (system reminders, command caveats) stays in the turn
  it lands in, and compaction summaries are left out: they retell turns already indexed.
- **Tokenizer for identifiers.** Lowercased runs of letters and digits, also split at
  camelCase and letter/digit boundaries (`ByteBuddy` → `bytebuddy byte buddy`). Words joined
  by `_ - .` are also kept whole (`load_config.yaml`, `proj-123`, `1.4.6`), so an exact
  identifier is one rare, high-scoring term.
- **Ranking.** [tantivy](https://github.com/quickwit-oss/tantivy) BM25. Each query word also
  matches its prefix extensions (`cert` → `certificate`) and typos (1 edit from 4 letters,
  2 from 8; a transposition is one edit), scored lower. Both are found by walking the term
  dictionary's FST, with a range scan and a Levenshtein automaton, not by scanning every term.
  Turns matching every word come before turns matching some. A session's title is matched
  the same way and counts double. A recent turn scores up to 20% more than an old one (the
  bonus halves every 30 days): enough to put the newer of two equal matches first.
- **Snippets.** The shown window is the one covering the most different query words (a
  sliding window over the matches), not the one repeating one word most. The tokenizer scans
  bytes with an ASCII fast path and allocates nothing per token, and the hits' snippets are
  built in parallel.
- **Prompt history.** Claude Code deletes transcripts after `cleanupPeriodDays`, but
  `~/.claude/history.jsonl` keeps every prompt you typed. Prompts of sessions without a
  transcript are indexed as `[prompt only]` turns, with the text you pasted (inline, or from
  `paste-cache/` while it lasts). Prompts of sessions that still have a transcript are only
  indexed in it. The history grows with every prompt, so a sync reads just its new lines, and
  re-indexes it only when the prompt-only set changed.
- **Always fresh.** A manifest records each transcript's mtime and size. Every run
  re-indexes only what changed, normally just the session in progress.

The index lives in `$XDG_CACHE_HOME/cloogle`: by default `~/.cache/cloogle` (mode 0700), on
Windows `%LOCALAPPDATA%\cloogle`. It holds transcript text, which can
include secrets, so keep it local. This repo must never contain transcripts or index files;
tests use synthetic data.

Transcripts and the prompt history are read from `$CLAUDE_CONFIG_DIR` (default `~/.claude`).

## Deleted sessions stay searchable

Claude Code deletes transcripts older than `cleanupPeriodDays` (default 30), without a word.
cloogle keeps what it indexed of them: when a transcript is gone, its turns are written to
`archive/<session>.json` in the cache directory and stay searchable, marked `[archived]`.
`cloogle show` prints them like any session.

- What is kept is the text cloogle searches (long tool output clipped to its first and last
  1 KB), about 1% of the size of the transcripts. It is enough to read what was done, not to
  resume the session: raise `cleanupPeriodDays` in `settings.json` for that.
- The archive survives `cloogle index` and upgrades of cloogle. A session is archived the
  first time cloogle runs after its transcript went, so it must have run at least once while
  the transcript existed.
- `cloogle forget <session>` deletes an archived session, and its subagents', for good.
- `CLOOGLE_ARCHIVE=0` turns archiving off: deleted sessions then leave only your prompts,
  from the prompt history, marked `[prompt only]`.
- Anything secret in a session now stays in the cache directory until you forget it.