---
name: cc-transcript-investigate
description: Investigates the user's past Claude Code sessions via the cc-transcript CLI. Triggers on questions like "what did I ask Claude yesterday", "analyze my past sessions", "find the session where we fixed X", "every time I mentioned X", "how often do I interrupt", "which tools do I use most", and on debugging hooks, session resume, compaction, sidechains, or token blowups from transcript evidence. Rule, never read a raw .jsonl transcript directly — use list, stats, grep, then show; for a sweep across many sessions, corpus then grep --corpus.
allowed-tools: Bash(uvx cc-transcript:*), Bash(uvx cc-transcript@latest:*)
---

# cc-transcript (investigate)

Investigate Claude Code `.jsonl` transcripts under `~/.claude/projects/` (past prompts, tool usage, interrupts, hook firings, compaction, sidechains, token blowups) using the `cc-transcript` CLI.

## The one rule

**Never read a raw `.jsonl` transcript with `cat`, `Read`, `head`, or `tail`. Never recursively `rg` the projects tree.** A single transcript routinely exceeds 1 MB of dense JSON and blows the context window. Every question is answerable through `cc-transcript` subcommands, which parse, filter, and truncate before emitting output — and `corpus` handles tree-wide sweeps. Narrow to a project first, pass an explicit path to `grep` when you know the session, and use `corpus` for repeated queries across many sessions:

```bash
uvx cc-transcript list --project monorepo --limit 10
uvx cc-transcript grep 'pattern' /path/to/session.jsonl --max-matches 10 --timeout-ms 5000
```

## Command cheat-sheet

Commands taking `[PATHS]…` default to `~/.claude/projects` (override with `--root`), filter with `--project <substr>` and `--contains <substr>`, and — except `corpus` — search only the newest 50 unless you pass `--limit N` or `--all` (reported in the `searched N of M transcripts` trailer). `grep` also accepts a directory (e.g. `<session>/subagents`) and skips non-transcript files such as `agent-<id>.meta.json` with a warning.

### Investigate one session

| Command | What it does | Key flags |
|---|---|---|
| `list` | List transcripts, newest first, with mtime + size. | `--project`, `--contains`, `--limit N` (default 50), `--all`, `--provider claude\|codex\|all` (`--codex-root`), `--json` |
| `stats [PATHS]…` | Histograms (kinds/models/tools/attachments), char totals (text/thinking/tool io), sessions, time span, interrupts, tool errors, slowest tools, sidechain count. | `--per-file`, `--json` |
| `grep PATTERN [PATHS]…` | Regex search over events with per-file `==` headers and raw event indexes. **Exit 1 = no match.** Stops at 20 matches by default (warns on stderr). | `--kind user\|assistant\|system\|mode\|other\|attachment` (repeatable), `--tool <name>`, `--errors`, `-i`, `-C N`, `--where text\|thinking\|tools`, `--max-matches N` (0 = uncapped), `--with-result`, `--width N`, `--uuids`, `--json` |
| `show PATH` | One compact line per event: `index tag hh:mm:ss payload` (`*` = sidechain). Defaults to last 200 events. | `--head N`, `--tail N`, `--range A:B` (raw half-open indexes; `A:` / `:B` work), `--all`, `--kind`, `--signal`, `--no-junk`, `--errors`, `--thinking`, `--width N` (default 100, 0 = uncut), `--uuids`, `--json` |

### Sweep many sessions

| Command | What it does | Key flags |
|---|---|---|
| `corpus PATTERN [PATHS]… -o FILE` | Sweep all matching transcripts once into a deduped extract (one line per hit, `--window` chars either side). **Unlimited transcripts by default**; stderr prints scan/window/dedupe counts; stdout is empty. **Exit 1 = zero windows** (empty file still written). | `-o/--out FILE` (required), `--window N` (default 200 chars), `--where text\|thinking\|tools`, `-i`, `--project`, `--contains`, `--limit N` |
| `grep --corpus FILE PATTERN` | Search a corpus extract verbatim, uncapped by default. **Exit 1 = no match.** Transcript/event flags (`PATHS`, `--root`, `--project`, `--contains`, `--limit`, `--all`, `--kind`, `--tool`, `--errors`, `--where`, `-C`, `--width`, `--uuids`, `--with-result`, `--json`) exit 2. | `-i`, `--max-matches N` |
| `tools [PATHS]…` | Every tool call, one line each: time, session prefix, tool (`server/tool` for MCP), Bash command prefixes, `[denied]`/`[err]`. | `--tool <name>`, `--file <glob>`, `--since`/`--until` (RFC 3339, `YYYY-MM-DD`, or `2d`), `--json` |
| `commands [PATHS]…` | Tally of Bash command prefixes, most frequent first. | `--json` |
| `permissions [PATHS]…` | Denied tool uses with the user's replacement instruction. | `--json` |
| `mcp [PATHS]…` | MCP server and tool usage summary. | `--json` |

### Attribute a working-tree file

| Command | What it does | Key flags |
|---|---|---|
| `blame PATH` | Sessions that wrote a file, newest first: last-write time, session, `main`/`worktree:<name>`, write count, tools, opening prompt. **Exit 1 = none.** | `--all-projects`, `--since`/`--until`, `--limit N`, `--json` |
| `attribute PATH` | Classify a file: `claude:<session>`, `generated:<sessions>` (mtime inside a session with Bash activity), or `external`. | `--all-projects`, `--json` |

### Live tail and integration surfaces

| Command | What it does | Key flags |
|---|---|---|
| `watch` | Tail transcripts live, one line per newly appended event. | `--root` (repeatable), `--poll <seconds>` (default 1), `--from-start`, `--json` (NDJSON) |
| `slice --session UUID --since T --until T` | One session window's tool calls as `cc-transcript.slice/1` JSONL (RFC 3339; `--since` inclusive, `--until` exclusive). | `--root` |
| `scratchpad --session UUID` | Print a session's scratchpad directory (`--session` defaults to `CLAUDE_CODE_SESSION_ID`). | |
| `digest` | Generate or verify (`--check FILE`) the tool-digest fixture corpus (test-fixture tool). | `--check FILE` |
| `corrections add\|query\|sql` | Shared code-correction ledger (`add` requires `--session`, `--source`, `--anchor`, `--incorrect-file`; `query` filters by `--session`, `--repo`, `--digest`, `--since`, `--source`; `sql` runs raw SQL). | `corrections <cmd> --help` |

## Funnels and corpus sweeps

- **One session or a handful:** `list` → `stats` → `grep` → `show --range`.
- **Many sessions ("every time", "how often", across a project):** confirm the project filter with `list --project <substr> --limit 5`, sweep once with `corpus`, then run as many `grep --corpus` queries as needed:

```bash
uvx cc-transcript corpus 'slop-cop' --project monorepo -o /tmp/slop-cop.corpus
uvx cc-transcript grep --corpus /tmp/slop-cop.corpus -i 'plainify' --max-matches 5
```

`corpus` windows the rendered haystack (text, thinking, tool I/O) rather than raw JSONL, escapes line breaks as literal `\n` (one window per line), and exact-dedupes in first-seen order — collapsing repeated `CLAUDE.md` boilerplate. To jump from a corpus window back to its transcript, lift a distinctive phrase into a structured `grep`, then `show --range` around the raw index.

> **Delegation boundary.** When delegating mining over an existing corpus file, pass subagents only the extract path and `grep --corpus` — never also hand them a raw-tree `grep` or `rg` recipe.

## Token efficiency & key semantics

- **Raw indexes are stable.** Event indexes printed by `grep` and `show` are positions in the unfiltered file — `--kind` and `--signal` never renumber, so a `grep` hit at `142` maps directly to `show <path> --range 130:155`.
- **Use `--signal` for conversation.** Keeps substantive user/assistant turns and drops structural junk, synthetic events, sidechains, and empty turns.
- **Stay compact; widen `--width` before `--json`.** Use `--width 300` (or `--width 0` on a tight `--range`) before reaching for full-fidelity `--json`; never `--json` a whole transcript.
- **Watch the default caps.** `grep` stops at 20 matches (`--max-matches 0` or `corpus` for uncapped), and non-`corpus` commands scan only the newest 50 transcripts unless `--all` is passed.

## Quick recipes

```bash
# Past user prompts in a session
uvx cc-transcript show ~/.claude/projects/<project>/<session>.jsonl --kind user --signal --tail 100

# Find a session and inspect around a hit
uvx cc-transcript grep -i 'login' --kind user
uvx cc-transcript show ~/.claude/projects/<project>/<session>.jsonl --range 130:180

# Tool/command/permission patterns across all sessions
uvx cc-transcript stats --all
uvx cc-transcript commands --all
uvx cc-transcript permissions --all

# Debug hooks, compaction, resume, or sidechains (*-tagged in show)
uvx cc-transcript grep 'stop_hook' --kind system -C 2
```

## Troubleshooting

- **Missing subcommands or stale uvx cache** — requires `cc-transcript >= 0.9.0`; run `uvx cc-transcript@latest --help`.
- **`0 transcripts under ~/.claude/projects` (exit 0)** — clean empty result (no recorded sessions or empty `--root`); report it rather than retrying.
- **`grep` / `corpus` exit 1** — zero matches, not an error; loosen the pattern or widen with `--all` / `--project`.
- **`error: unexpected argument '-U' found`** — project dir names start with `-` (e.g. `-Users-…`), which clap reads as a flag. Pass `./-Users-…`, put `--` before it, or use the absolute path `list` prints.
