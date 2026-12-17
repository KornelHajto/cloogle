---
name: cloogle
description: Search the user's past Claude Code sessions with cloogle. Use when the user refers to earlier work ("like we did last week", "how did I fix X", "what was that command"), asks what was done in a project before, or when the problem at hand has probably been solved in an earlier session.
---

# Searching past sessions with cloogle

cloogle is a full-text search engine over every Claude Code session on this machine: prompts,
replies, tool calls and tool results. A result is a *turn*: one user prompt and everything
that followed it until the next prompt.

## How to search

If the `search_sessions` and `get_session` tools are available (the cloogle MCP server), use
them. Otherwise run the command line with `--json`:

```
cloogle <query words> --json                  # one JSON object per hit, one per line
cloogle show <session> --json                 # the session's turns, first line of each
cloogle show <session>:<turn> --json          # one turn in full
```

Useful options, the same in both forms:

| Option | Tool argument | Effect |
|---|---|---|
| `-p <words>` | `project` | only turns whose working directory contains these words |
| `--since 7d` | `since` | only turns from then on: `12h`, `7d`, `2w` or `2026-11-03` |
| `--sort date` | `sort: "date"` | newest first instead of best first |
| `-n <n>` | `limit` | number of hits (default 10) |
| `--per-session <n>` | `per_session` | turns per session (default 3, 0 for all) |

Filters go inside the query, next to its words or on their own (the tool also takes `file`,
`branch` and `tool` as arguments):

| Filter | Keeps turns |
|---|---|
| `file:auth.rs`, `file:src/auth.rs` | whose tool calls read or wrote that file |
| `branch:feat/login` | that ran on that git branch |
| `tool:bash` | that called that tool |
| `pr:123` | of a session linked to that pull request |
| `after:7d`, `before:2026-11-03` | of that time |
| `-word` | without that word |

"Which session changed `auth.rs`?" is `file:auth.rs` alone: with no words, the newest
matching turns come back.

## Writing a good query

- Search for what would be *written* in the session: an error message's distinctive words,
  an identifier, a file name, a ticket number, a library. `load_config.yaml`, `PROJ-123` and
  `1.4.6` match as exact terms.
- Typos and prefixes are tolerated (`cert` finds `certificate`), so do not try spellings.
- Two to four words is best. Turns with every word come first; if nothing has them all,
  turns with some of them follow. When the hits are off, change the words, not their number.
- Narrow with `project` when the user means one repository, and `since` when they give a time.

## Using the results

1. Read the snippets and pick the hit that is about the user's question: a higher `score` is
   a better match, not necessarily the right one.
2. Read that turn in full (`get_session` with `session` and `turn`, or `cloogle show
   <session>:<turn> --json`) before stating what was done. A snippet is 240 characters and can
   mislead. The neighbouring turns often hold the cause or the final fix.
3. Tell the user what you found and where: the session's title, its date and its working
   directory. To continue that session they can run `claude --resume <session>` in that
   directory.

A hit with `archived: true` comes from a session whose transcript Claude Code deleted. Its
turns are the copy cloogle kept: read them as usual, but the session cannot be resumed, and
long tool output is clipped.

A hit with `prompt_only: true` comes from a deleted session of which only what the user typed
is left, not what was done. Say so rather than guessing the outcome.

Past sessions are a record of what was tried then, not of how things are now: check a file,
command or setting they mention before relying on it.
