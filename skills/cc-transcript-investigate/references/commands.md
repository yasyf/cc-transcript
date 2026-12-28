# Command cheat-sheet: more command groups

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
