# cloogle

cloogle is a search engine for your Claude Code sessions. It indexes every transcript under
`~/.claude/projects`, subagents included, and finds the turn where you solved something. It
tolerates typos and answers in milliseconds. When Claude Code deletes a transcript, cloogle
keeps a copy of its turns and marks them `[archived]` in the results.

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

cloogle builds on Linux, macOS and Windows.

## Usage

```
cloogle [search] <query...> [-p <project>] [-n <limit>] [--since <when>] [--sort date]
                           [--per-session <n>] [--json]
cloogle show <session>          list a session's turns
cloogle show <session>:<turn>   print one turn
cloogle index                   rebuild the index from scratch
cloogle forget <session>        drop a session kept after its transcript was deleted
cloogle mcp                     serve searches to Claude
```

- `<session>` is any unique prefix of a session id or a subagent id.
- `-p my-app` keeps turns whose working directory contains those words.
- `--since 7d` keeps turns from the last week. It takes `12h`, `7d`, `2w`, or a date like
  `2026-11-03`.
- `--sort date` lists the newest matches first, instead of the best.
- cloogle shows at most 3 turns of one session, so that a long session does not fill the
  results. `--per-session 0` removes the cap.
- `--json` prints one JSON object per result, one per line, with these keys: `id`, `session`,
  `turn`, `ts`, `cwd`, `title`, `branch`, `files`, `tools`, `prompt_only`, `archived`, `path`,
  `score`, `snippet`. `show` takes `--json` too.
- Inside Claude Code, cloogle leaves the current session, `$CLAUDE_CODE_SESSION_ID`, out of
  the results, because that session would match its own query. cloogle does not re-index the
  session while it runs. The next search from anywhere else indexes it.

### Filters

Write filters in the query, next to its words:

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
| `tool:<name>` | that called that tool, such as `bash`, `edit` or an MCP server's name |
| `pr:<number, owner/repo or URL>` | of a session linked to that pull request |
| `after:<when>`, `before:<when>` | of that time, given as `12h`, `7d`, `2w` or a date |
| `-<word>` | without that word |

cloogle splits a filter's value into words like any text, and the turn must have all of
them. `file:auth.rs` therefore finds `/home/me/app/src/auth.rs`. cloogle searches anything
else that has a colon, such as `std::fs` or a URL, as words. It does the same with `--flags`.

## Let Claude search

Claude Code can search your past sessions itself, when you say "like we did last week" or
meet a problem you have solved before. There are two ways, and they work together.

**MCP server.** `cloogle mcp` serves the Model Context Protocol on stdin and stdout. It
offers two tools. `search_sessions` is the search, and takes `project`, `since`, `sort`,
`limit`, `per_session`, `file`, `branch` and `tool`. `get_session` returns a session's turns,
or one turn in full. Register the server once:

```
claude mcp add --scope user cloogle -- cloogle mcp
```

**Skill.** [skills/cloogle/SKILL.md](skills/cloogle/SKILL.md) describes when to search, how
to write a query and how to read the results. Claude uses the tools above when the server is
registered, and `cloogle --json` otherwise. Copy the directory to your skills:

```
cp -r skills/cloogle ~/.claude/skills/
```

## How it works

- **The unit of search is a turn.** A turn is one user prompt and everything until the next
  one. That covers the replies, the inputs of tool calls and the tool results. cloogle keeps
  the first and last 1 KB of a tool result, because errors are at its start or its end. What
  Claude Code injects mid-session, such as system reminders and command caveats, stays in
  the turn where it arrives. cloogle skips compaction summaries, because they retell turns it
  has indexed already.
- **The tokenizer is made for identifiers.** A token is a lowercased run of letters and
  digits. The tokenizer also splits at camelCase and at boundaries between letters and
  digits, so `ByteBuddy` becomes `bytebuddy`, `byte` and `buddy`. It also keeps words joined
  by `_`, `-` or `.` whole, for example `load_config.yaml`, `proj-123` and `1.4.6`. An exact
  identifier is then one rare term with a high score.
- **Ranking.** cloogle ranks with BM25 from
  [tantivy](https://github.com/quickwit-oss/tantivy). Each query word also matches the words
  it is a prefix of, so `cert` matches `certificate`. It also matches typos, with 1 edit
  allowed from 4 letters and 2 from 8. A transposition is one edit. Prefix and typo matches
  score lower than exact ones. cloogle finds them with a range scan and a Levenshtein
  automaton over the term dictionary, not by reading every term. Turns that match every word
  come before turns that match some. cloogle matches a session's title the same way, with
  twice the weight. A recent turn scores up to 20% more than an old one, and that bonus
  halves every 30 days. The bonus is enough to put the newer of two equal matches first.
- **Snippets.** The snippet is the window that covers the most different query words, not
  the one that repeats one word most. cloogle finds it with a sliding window over the
  matches. The tokenizer scans bytes, has a fast path for ASCII and allocates nothing per
  token. cloogle builds the snippets of the hits in parallel.
- **Prompt history.** Claude Code deletes transcripts after `cleanupPeriodDays`, but
  `~/.claude/history.jsonl` keeps every prompt you typed. cloogle indexes the prompts of a
  session that has no transcript and no archived copy as `[prompt only]` turns. Such a turn
  includes the text you pasted, taken from the history line or from `paste-cache/` while
  that file exists. cloogle indexes the prompts of a session that has a transcript only from
  the transcript. The history grows with every prompt, so a sync reads only its new lines.
  A sync re-indexes the history only when the set of prompt-only sessions changed.
- **Always up to date.** A manifest records the modification time and size of each
  transcript. Every run re-indexes only what changed, which is usually the session in
  progress.

The index is in `$XDG_CACHE_HOME/cloogle`. The default is `~/.cache/cloogle`, with mode
0700, and on Windows `%LOCALAPPDATA%\cloogle`. The index contains transcript text, which can
include secrets, so keep it on your machine. This repository must never contain transcripts
or index files. Tests use synthetic data.

cloogle reads transcripts and the prompt history from `$CLAUDE_CONFIG_DIR`, by default
`~/.claude`.

## Deleted sessions stay searchable

Claude Code deletes transcripts older than `cleanupPeriodDays`, 30 by default, and does not
tell you. cloogle keeps what it indexed of them. When a transcript is gone, cloogle writes
its turns to `archive/<session>.json` in the cache directory. The turns stay searchable,
marked `[archived]`, and `cloogle show` prints them like any session.

- cloogle keeps the text it searches, with long tool output cut to its first and last 1 KB.
  That text is about 1% of the size of the transcripts. You can read what was done, but you
  cannot resume the session. To keep sessions resumable, raise `cleanupPeriodDays` in
  `settings.json`.
- The archive survives `cloogle index` and upgrades of cloogle.
- cloogle archives a session the first time it runs after the transcript is gone. cloogle
  must therefore have run at least once while the transcript existed.
- `cloogle forget <session>` deletes an archived session and its subagents. You cannot undo
  it.
- `CLOOGLE_ARCHIVE=0` turns archiving off. Deleted sessions then leave only your prompts,
  from the prompt history, marked `[prompt only]`.
- A secret in a session stays in the cache directory until you forget that session.
