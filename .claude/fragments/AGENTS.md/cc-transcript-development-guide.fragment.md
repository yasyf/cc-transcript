# cc-transcript Development Guide

Typed events for Claude Code transcripts: discovery, a superset JSONL parser — one native Rust core under a light, typed Python API — session-activity queries, durable context windows, mining/judging/sentiment domain tiers, and a transcript-investigation CLI. Published to PyPI as `cc-transcript`; the CLI is `cc-transcript`, run as `uvx cc-transcript`.

## Repository Structure

```
cc-transcript/
├── cc_transcript/      # The package
│   ├── __init__.py     # The platform façade: the one-spine public API re-exports
│   ├── models.py       # Typed superset event model (the central contract)
│   ├── ids.py          # Identity primitives shared by every layer of the platform
│   ├── literals.py     # Typed accessors over the native embedded_literals manifest
│   ├── discovery.py    # Locating transcript files under ~/.claude/projects
│   ├── watch.py        # Live transcript tailing: drain each event freshly appended to the projects tree
│   ├── parser.py       # parse + stream — the native parse entry points (path or bytes → Transcript views)
│   ├── filterspec.py   # Declarative FilterSpec: typed predicate clauses the native core compiles, plus the CC-protocol text layer (denial/interrupt markers)
│   ├── builders.py     # Composable spec builders (keep_only, drop_junk, NOISE_SPEC, …)
│   ├── tools.py        # The single typed tool-call hierarchy (stdlib-only by contract)
│   ├── command.py      # Parsed bash command lines: Command/CommandLine/CommandLineQuery, tree-sitter-backed
│   ├── facts.py        # Tool-call analytics substrate lifted from session activity
│   ├── activity.py     # Session activity lifted from parsed transcript events
│   ├── activity_probe.py # Disk-only is_waiting oracle over one transcript (captain-hook's probe)
│   ├── notifications.py # Harness notification-delivery queue, replayed from a session's events
│   ├── query.py        # Session-level queries over lifted activity
│   ├── context.py      # Durable context windows: refs plus previews that re-hydrate
│   ├── evidence.py     # Evidence harvest around a feedback anchor
│   ├── ledger.py       # ConnectionActor + AsyncLedger: the async sqlite actor tier under decisions.py and heartbeats.py
│   ├── decisions.py    # The unified decision ledger shared by hook and gate writers
│   ├── heartbeats.py   # HeartbeatLog — dispatch-heartbeat upserts in decisions.db
│   ├── corrections.py  # The shared code-correction ledger every consumer reads and writes
│   ├── disktruth.py    # What actually hit disk, per cc-review's turn ledger
│   ├── cost.py         # Token-usage → USD cost model (cost_of, PRICING)
│   ├── render.py       # The one renderer — every cut happens here, under a Budget
│   ├── nlp.py          # The UDPipe-backed NLP substrate: typed tokens with POS, offsets, and negation
│   ├── mining/         # Feedback-mining domain: detectors, confidence, the composed feedback store
│   ├── judge/          # LLM verdict passes over mined feedback
│   ├── extract/        # LLM-grounded correction extractor: evidence + judge, one pick
│   └── sentiment/      # Sentiment domain: event buckets + composable score spec
├── rust/               # Rust workspace: core, the _native extension, and the cc-transcript CLI
├── rust-swift/         # swift-bridge crate (cc_transcript_swift) over the Rust core
├── swift/              # Generated Swift package: bridge sources + the committed macos-arm64 xcframework
├── tests/              # Pytest suite
├── docs/               # Guide and getting-started sources for the docs site
├── great-docs.yml      # Great Docs site config: hero, doc sections, and the curated API reference
├── scripts/            # Maintenance scripts: lexicon data, golden generators, the bench harness, the Swift package build
├── .claude-plugin/     # Claude Code plugin + marketplace manifests
├── skills/             # cc-transcript-investigate skill (CLI-driven transcript investigation)
├── .github/            # CI, docs, and PyPI release workflows
├── Package.swift       # Root SPM manifest: CCTranscript over the committed xcframework
├── AGENTS.md           # This file — shared conventions
└── README.md           # Project overview
```
