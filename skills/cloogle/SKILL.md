---
name: cloogle
description: Search the user's past Claude Code sessions with cloogle. Use when the user refers to earlier work ("like we did last week", "how did I fix X", "what was that command"), asks what was done in a project before, or when the problem at hand has probably been solved in an earlier session.
---

# Searching past sessions with cloogle

cloogle is a full-text search engine over every Claude Code session on this machine. It
searches prompts, replies, tool calls and tool results. A result is a turn, which is one user
prompt and everything that followed it until the next prompt.

## How to search

If the cloogle MCP server is registered, use its `search_sessions` and `get_session` tools.
Otherwise run the command line with `--json`:

```
cloogle <query words> --json                  # one JSON object per hit, one per line
cloogle show <session> --json                 # the session's turns, first line of each
cloogle show <session>:<turn> --json          # one turn in full
```

These options are the same in both forms:

| Option | Tool argument | Effect |
|---|---|---|
| `-p <words>` | `project` | only turns whose working directory contains these words |
| `--since 7d` | `since` | only turns from then on, given as `12h`, `7d`, `2w` or `2026-11-03` |
| `--sort date` | `sort: "date"` | newest first instead of best first |
| `-n <n>` | `limit` | number of hits, 10 by default |
| `--per-session <n>` | `per_session` | turns per session, 3 by default, 0 for all |

Filters go inside the query, next to its words or on their own. The tool also takes `file`,
`branch` and `tool` as arguments.

| Filter | Keeps turns |
|---|---|
| `file:auth.rs`, `file:src/auth.rs` | whose tool calls read or wrote that file |
| `branch:feat/login` | that ran on that git branch |
| `tool:bash` | that called that tool |
| `pr:123` | of a session linked to that pull request |
| `after:7d`, `before:2026-11-03` | of that time |
| `-word` | without that word |

To answer "which session changed `auth.rs`?", search for `file:auth.rs` alone. With no
words, cloogle returns the newest matching turns.

## Writing a good query

- Search for what the session would contain in writing. That is the distinctive words of an
  error message, an identifier, a file name, a ticket number or a library. `load_config.yaml`,
  `PROJ-123` and `1.4.6` match as exact terms.
- cloogle tolerates typos and prefixes, so `cert` finds `certificate`. Do not try other
  spellings.
- Use two to four words. Turns with every word come first. If no turn has them all, turns
  with some of them follow. When the hits are wrong, change the words, not their number.
- Use `project` when the user means one repository, and `since` when they give a time.

## Using the results

1. Read the snippets and pick the hit that is about the user's question. A higher `score`
   means a better match, which may still be the wrong turn.
2. Read that turn in full before you state what was done. Use `get_session` with `session`
   and `turn`, or `cloogle show <session>:<turn> --json`. A snippet is 240 characters and can
   mislead. The neighbouring turns often contain the cause or the final fix.
3. Tell the user what you found and where. Give the session's title, its date and its
   working directory. To continue that session they can run `claude --resume <session>` in
   that directory.

A hit with `archived: true` comes from a session whose transcript Claude Code deleted. Its
turns are the copy cloogle kept. Read them as usual. The session cannot be resumed, and long
tool output is cut to its first and last 1 KB.

A hit with `prompt_only: true` comes from a deleted session of which only the user's prompts
are left. cloogle does not have what was done. Say so, and do not guess the outcome.

Past sessions record what was tried then, not how things are now. Check a file, command or
setting they mention before you rely on it.
