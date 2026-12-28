# Recipes and troubleshooting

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
