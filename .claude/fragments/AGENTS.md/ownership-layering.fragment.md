## Ownership & Layering

- **Parse once, at the parsing layer.** Interpreting a tool input after the fact goes
  through the typed layer: `ToolUseBlock.call` / `tools.parse_tool_call` for tool calls,
  `command.CommandLine` for bash. Never regex or split a raw command string or `input`
  dict at a call site — if the typed layer can't answer the question, extend it.
- **One owner module per concept.** Before writing a detector, predicate, or projection,
  find the existing implementation (`ccx code search`, LSP) and extend it. Two implementations of
  one semantic are a bug even while both are correct.
- **The Rust core is the implementation — new domains included.** Semantic
  computation (parsing, detection, scoring, selection, sampling, transformation —
  anything that decides, ranks, matches, or derives) lands in the Rust workspace:
  `rust/crates/core` for a new domain, or whichever crate already owns the domain
  it extends (`score` and `lexicon` live in `rust/crates/py`). This binds the
  *first* implementation, not just changes to existing domains: a new capability is
  Rust-first from birth, never staged in Python "to port later" — the port is the
  implementation. Each change lands with its re-pinned goldens and the regenerated
  `_native.pyi` stub in the same commit; the Python facades only rehydrate what the
  core computes. Shared literals (protocol markers, mining ids/separators/floors,
  command tables, the corrections DDL) are hand-owned Rust source in
  `rust/crates/core/src/literals/`: to change one, edit the Rust source and
  rebuild. Python binds each value through `_native.embedded_literals()` via the
  typed accessors in `cc_transcript/literals.py` and never re-declares it.
  `tests/test_literals_parity.py` is the drift gate — mirror equality, full
  manifest coverage, and no re-declaration. Hand-written `// Parity:` comments cite
  the Python reference a port reproduces by symbol name
  (`command.py CommandLine.splice`), never line numbers.
- **Python keeps exactly four shapes.** (1) LLM orchestration via spawnllm;
  (2) policy declared as frozen spec dataclasses with a JSON contract; (3) FFI
  marshalling and rehydration around `_native` calls; (4) I/O composition —
  filesystem, subprocess, and ML-library inference calls (model2vec, UDPipe): the
  call itself, never the math over its results. Anything else under
  `cc_transcript/` is misplaced; when unsure which side owns a computation, it is
  Rust's. Before writing a helper, check `_native.pyi` — recomputing anything the
  native surface already computes (or composes internally without a binding) is
  the bug; expose the binding instead.
- **The store tier is native.** `feedback.db` and the corrections ledger are owned by
  Rust engines (`rust/crates/core/src/{feedback,corrections}.rs`) — one SQLite library
  per file per process. Python composes, never subclasses: a consumer holds a
  `mining.FeedbackStore` configured by a frozen `StoreSchema` (one complete exact
  v1 DDL, event columns, verdict naming, event filter) and the required SQLite
  extensions supplied at open; consumers add their domain methods
  around it. The domain layering law follows the same split: policy is declared in
  Python as frozen spec dataclasses with a JSON contract, the Rust core is the sole
  executor, and only LLM orchestration (spawnllm) plus policy declaration stay Python.
- **Build on the lifted layers.** New analysis features consume `activity`/`query`/
  `facts` or a domain package — never re-parse raw events — unless the feature *is*
  the raw layer. The fences in `tests/test_fence.py` and `tests/test_import_weight.py`
  are release contracts; a change that trips one is wrong until proven otherwise.

## Python Style

Target Python 3.13+. Run `uv sync --extra dev`, `uv run pytest`, and `uv build`.

**Docstrings on the public API only.** User-facing surfaces carry Google-style docstrings; they render into the docs site via Great Docs. Internal helpers get none. No comments except TODOs, non-obvious workarounds, or disabled code.

@STYLEGUIDE.md

## General Rules

**Type checker & lint.** CI and pre-commit hooks own `ruff` formatting and import order; `ty` runs warnings-only — don't widen types, add `cast(...)` / narrowing-only `assert isinstance(...)`, or add blanket ignores to quiet checker noise.

**Docs.** Any public API change must keep the docs build green: `uv sync --group docs`, then `uv run --with "git+https://github.com/yasyf/cc-skills@main#subdirectory=tools/gd-build" gd-build build` — the exact command docs CI runs. Never bare `great-docs build`: it misses the pre_render titles script gd-build materializes into the gitignored `docs/scripts/.gd-build/`, and a large API reference can hang the render for an hour without it (pandoc #11687).

**Git.** Commits should be atomic and scoped. One logical change per commit.

**Releases.** Tagging `v*` triggers `.github/workflows/release-pypi.yml`, which builds, publishes to PyPI via trusted publishing, and cuts a GitHub release. The version comes from the tag.
