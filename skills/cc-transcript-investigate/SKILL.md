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

For the other command groups, read [references/commands.md](references/commands.md) when the question needs one:

- **Sweep many sessions** — `corpus`, `grep --corpus`, `tools`, `commands`, `permissions`, `mcp`.
- **Attribute a working-tree file** — `blame`, `attribute`.
- **Live tail and integration surfaces** — `watch`, `slice`, `scratchpad`, `digest`, `corrections`.

## Funnels and corpus sweeps

- **One session or a handful:** `list` → `stats` → `grep` → `show --range`.
- **Many sessions ("every time", "how often", across a project):** confirm the project filter with `list --project <substr> --limit 5`, sweep once with `corpus`, then run as many `grep --corpus` queries as needed:

```bash
uvx cc-transcript corpus 'slop-cop' --project monorepo -o /tmp/slop-cop.corpus
uvx cc-transcript grep --corpus /tmp/slop-cop.corpus -i 'plainify' --max-matches 5
```

Before relying on `corpus` output, read [references/corpus.md](references/corpus.md) for how it windows and dedupes and how to jump from a window back to its transcript.

> **Delegation boundary.** When delegating mining over an existing corpus file, pass subagents only the extract path and `grep --corpus` — never also hand them a raw-tree `grep` or `rg` recipe.

## Token efficiency & key semantics

- **Raw indexes are stable.** Event indexes printed by `grep` and `show` are positions in the unfiltered file — `--kind` and `--signal` never renumber, so a `grep` hit at `142` maps directly to `show <path> --range 130:155`.
- **Use `--signal` for conversation.** Keeps substantive user/assistant turns and drops structural junk, synthetic events, sidechains, and empty turns.
- **Stay compact; widen `--width` before `--json`.** Use `--width 300` (or `--width 0` on a tight `--range`) before reaching for full-fidelity `--json`; never `--json` a whole transcript.
- **Watch the default caps.** `grep` stops at 20 matches (`--max-matches 0` or `corpus` for uncapped), and non-`corpus` commands scan only the newest 50 transcripts unless `--all` is passed.

## More

- **Worked command recipes** (past prompts, inspecting around a hit, cross-session tool patterns, hook/compaction debugging): read [references/recipes.md](references/recipes.md).
- **A command errors, exits 1, returns nothing, or a subcommand is missing:** read the Troubleshooting section of [references/recipes.md](references/recipes.md).
