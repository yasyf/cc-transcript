# Corpus sweeps

`corpus` windows the rendered haystack (text, thinking, tool I/O) rather than raw JSONL, escapes line breaks as literal `\n` (one window per line), and exact-dedupes in first-seen order — collapsing repeated `CLAUDE.md` boilerplate. To jump from a corpus window back to its transcript, lift a distinctive phrase into a structured `grep`, then `show --range` around the raw index.
