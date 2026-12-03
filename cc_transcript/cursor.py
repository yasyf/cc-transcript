"""The Cursor transcript surface: IDE discovery, subagents, and Cloud Agent ingestion.

A sync facade over the native Cursor functions, mirroring
:mod:`cc_transcript.codex` for ``~/.cursor/projects`` and adding Cloud Agent
remote ingestion (``transcript.json``, REST v0 conversation JSON, and REST v1
SSE streams) over :class:`~cc_transcript.models.Transcript`.

Local Cursor IDE transcripts (``~/.cursor/projects/<project>/agent-transcripts/``)
and Cloud Agent ``transcript.json`` files are also provider-transparent through
:func:`cc_transcript.parse`. This module exposes explicit discovery, subagent
lookup, and remote ingestion with ``bc_id`` / ``fetched_at`` attribution.
"""

from __future__ import annotations

import os
import urllib.request
from dataclasses import dataclass
from datetime import UTC, datetime
from pathlib import Path
from typing import TYPE_CHECKING

from cc_transcript.filterspec import spec_to_json

if TYPE_CHECKING:
    from cc_transcript.filterspec import FilterSpec
    from cc_transcript.ids import SessionId
    from cc_transcript.models import Transcript

PROJECTS_ROOT = Path.home() / ".cursor" / "projects"
CLOUD_TRANSCRIPTS_ROOT = Path("/tmp/cursor/cloud-agent-transcripts")
DEFAULT_CLOUD_API_BASE = "https://api.cursor.com"


@dataclass(frozen=True, slots=True)
class CursorTranscript:
    """A transcript found in the Cursor projects or Cloud Agent cache tree.

    Attributes:
        path: The transcript file's path on disk.
        session_id: The conversation, subagent, or Cloud Agent (``bc-...``) id.
        project: The Cursor project directory name (or batch directory for Cloud).
        is_subagent: Whether this transcript sits under a ``subagents/`` directory.
        parent_session_id: The parent conversation id for a subagent transcript, else None.
    """

    path: Path
    session_id: str
    project: str
    is_subagent: bool
    parent_session_id: str | None


def projects_root(root: Path | None = None) -> Path:
    """The Cursor IDE projects root, defaulting to ``~/.cursor/projects``."""
    return root or PROJECTS_ROOT


def cloud_transcripts_root(root: Path | None = None) -> Path:
    """The local Cloud Agent transcript cache root."""
    return root or CLOUD_TRANSCRIPTS_ROOT


def discover(root: Path | None = None) -> tuple[CursorTranscript, ...]:
    """Every Cursor IDE transcript under ``root``, newest first.

    Scans ``<root>/<project>/agent-transcripts/<conversation_id>/<conversation_id>.jsonl``
    and ``.../subagents/<subagent_id>.jsonl``.
    """
    from cc_transcript import _native

    return tuple(CursorTranscript(*item) for item in _native.cursor_discover(projects_root(root)))


def discover_cloud(root: Path | None = None) -> tuple[CursorTranscript, ...]:
    """Every locally cached Cursor Cloud Agent ``transcript.json`` under ``root``, newest first."""
    from cc_transcript import _native

    return tuple(CursorTranscript(*item) for item in _native.cursor_discover_cloud(cloud_transcripts_root(root)))


def find_transcript(session_id: SessionId, root: Path | None = None) -> Path | None:
    """Locates ``session_id``'s Cursor IDE transcript under ``root`` (or ``CURSOR_TRANSCRIPT_PATH``)."""
    from cc_transcript import _native

    return _native.cursor_resolve(session_id, projects_root(root))


def subagents_of(session_id: SessionId, *, root: Path | None = None) -> tuple[CursorTranscript, ...]:
    """Direct subagent transcripts spawned by Cursor conversation ``session_id``."""
    from cc_transcript import _native

    return tuple(CursorTranscript(*item) for item in _native.cursor_subagents_of(session_id, projects_root(root)))


def subagent_paths(path: Path) -> tuple[Path, ...]:
    """Subagent JSONL files adjacent to a Cursor IDE transcript at ``path``."""
    from cc_transcript import _native

    return tuple(_native.cursor_subagent_paths(path))


def is_subagent_path(path: Path) -> bool:
    """Whether ``path`` matches the Cursor IDE ``agent-transcripts/<id>/subagents/<sub_id>.jsonl`` layout."""
    from cc_transcript import _native

    return bool(_native.cursor_is_subagent_path(path))


def parse_remote(
    bc_id: str,
    body: bytes | str,
    *,
    fetched_at: str | None = None,
    drop: FilterSpec | None = None,
) -> Transcript:
    """Parses a Cursor Cloud Agent payload (``transcript.json``, v0 JSON, or v1 SSE) via Rust core.

    Args:
        bc_id: The Cloud Agent identifier (for example ``bc-<uuid>``), used as
            the fallback session id when the payload does not carry one.
        body: Raw payload bytes or UTF-8 string.
        fetched_at: Optional RFC 3339 timestamp used as fallback when individual
            events omit timestamps.
        drop: Optional :class:`~cc_transcript.FilterSpec` applied during parsing.

    Returns:
        The parsed :class:`~cc_transcript.models.Transcript` with ``provider == "cursor_cloud"``.
    """
    from cc_transcript import _native

    raw = body.encode("utf-8") if isinstance(body, str) else body
    spec_json = spec_to_json(drop) if drop is not None else None
    return _native.parse_remote_transcript(bc_id, raw, fetched_at, spec_json)


def parse_cloud_transcript(
    path: Path,
    *,
    bc_id: str | None = None,
    fetched_at: str | None = None,
    drop: FilterSpec | None = None,
) -> Transcript:
    """Reads a locally saved Cloud Agent transcript file and parses it as ``cursor_cloud``.

    When ``bc_id`` is omitted, it is inferred from the parent directory name if
    the file is named ``transcript.json``, otherwise from ``path.stem``.
    """
    inferred_id = bc_id or (path.parent.name if path.name == "transcript.json" else path.stem)
    return parse_remote(
        inferred_id,
        path.read_bytes(),
        fetched_at=fetched_at,
        drop=drop,
    )


def fetch_cloud_conversation(
    bc_id: str,
    *,
    api_key: str | None = None,
    base_url: str = DEFAULT_CLOUD_API_BASE,
    stream: bool = False,
    timeout: float = 30.0,
    drop: FilterSpec | None = None,
) -> Transcript:
    """Fetches a Cursor Cloud Agent conversation over HTTP and parses it natively.

    Calls ``GET /v0/agents/{bc_id}/conversation`` (or ``GET /v1/agents/{bc_id}/stream``
    when ``stream=True``) using ``api_key`` (defaulting to ``CURSOR_API_KEY``),
    and hands the raw response body straight to :func:`parse_remote`.
    """
    token = api_key or os.environ.get("CURSOR_API_KEY")
    endpoint = (
        f"{base_url.rstrip('/')}/v1/agents/{bc_id}/stream"
        if stream
        else f"{base_url.rstrip('/')}/v0/agents/{bc_id}/conversation"
    )
    headers = {"Accept": "text/event-stream" if stream else "application/json"}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    request = urllib.request.Request(endpoint, headers=headers)
    fetched_at = datetime.now(UTC).isoformat().replace("+00:00", "Z")
    with urllib.request.urlopen(request, timeout=timeout) as response:
        body = response.read()
    return parse_remote(bc_id, body, fetched_at=fetched_at, drop=drop)
