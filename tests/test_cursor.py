from __future__ import annotations

import json
import os
import subprocess
import sys
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from cc_transcript import cursor
from cc_transcript.activity import SessionActivity
from cc_transcript.activity_probe import session_activity_probe
from cc_transcript.discovery import TRANSCRIPT_MEMO, is_subagent_path, resolve, subagent_paths
from cc_transcript.ids import SessionId, is_valid_session_id, validate_session_id
from cc_transcript.models import AssistantEvent, ToolUseBlock, UserEvent
from cc_transcript.parser import parse
from cc_transcript.query import Session, deep_session_at, stamp_of
from cc_transcript.tools import (
    BashCall,
    EditCall,
    GlobCall,
    ReadCall,
    SpanEditCall,
    WriteCall,
    expand_tool_names,
    file_path_of,
    mcp_parts,
    parse_tool_call,
    tool_name_matches,
)

if TYPE_CHECKING:
    from collections.abc import Iterator

FIXTURES = Path(__file__).parent / "testdata" / "cursor"


@pytest.fixture(autouse=True)
def clear_memo() -> Iterator[None]:
    TRANSCRIPT_MEMO.clear()
    yield
    TRANSCRIPT_MEMO.clear()


def test_parse_cursor_ide_jsonl_golden() -> None:
    path = FIXTURES / "ide_session.jsonl"
    transcript = parse(path)
    assert transcript.provider == "cursor_ide"
    assert len(transcript.events) == 8
    assert isinstance(transcript.events[0], UserEvent)
    assert isinstance(transcript.events[1], AssistantEvent)

    activity = SessionActivity.from_events(SessionId("conv-cursor-ide-0001"), transcript.events)
    session = Session.from_activity(activity, path=path)
    assert [u.call.name for u in session.tool_calls] == ["Read", "StrReplace", "Shell"]
    assert isinstance(session.tool_calls.items[0].call, ReadCall)
    assert session.tool_calls.items[0].call.file_path == "src/app.py"
    assert isinstance(session.tool_calls.items[1].call, EditCall)
    assert session.tool_calls.items[1].call.file_path == "src/app.py"
    assert isinstance(session.tool_calls.items[2].call, BashCall)
    assert session.tool_calls.items[2].call.command == "uv run pytest -q"
    assert session.commands() == ("uv run pytest -q",)
    assert [f.path for f in session.edited_files] == ["src/app.py"]


def test_parse_cursor_agent_stream_json_golden() -> None:
    path = FIXTURES / "stream_json_session.jsonl"
    transcript = parse(path)
    assert transcript.provider == "cursor_ide"

    session = Session.from_activity(
        SessionActivity.from_events(SessionId("cursor-agent-stream-01"), transcript.events),
        path=path,
    )
    assert [u.call.name for u in session.tool_calls] == ["Delete", "Shell"]
    assert isinstance(session.tool_calls.items[0].call, SpanEditCall)
    assert session.tool_calls.items[0].call.file_path == "stale.txt"
    assert session.tool_calls.items[0].call.new is None
    assert session.commands() == ("git status --short",)

    probe = session_activity_probe(path)
    assert not probe.mid_tool
    assert not probe.is_waiting


def test_parse_cursor_cloud_v0_and_v1_sse_and_transcript_json() -> None:
    v0 = cursor.parse_cloud_transcript(FIXTURES / "cloud_v0_conversation.json")
    assert v0.provider == "cursor_cloud"
    assert len(v0.events) == 2
    assert v0.events[0].meta.session_id == "bc-11111111-2222-3333-4444-555555555555"

    sse_bytes = (FIXTURES / "cloud_v1_sse.txt").read_bytes()
    sse = cursor.parse_remote(
        "bc-sse-9999",
        sse_bytes,
        fetched_at="2026-12-02T13:01:00Z",
    )
    assert sse.provider == "cursor_cloud"
    tool_uses = [
        b for e in sse.events if isinstance(e, AssistantEvent) for b in e.blocks if isinstance(b, ToolUseBlock)
    ]
    assert [tu.name for tu in tool_uses] == ["WriteCanvas"]
    assert sse.events[1].meta.session_id == "bc-sse-9999"

    # Provider-transparent parse(Path) also detects Cloud Agent transcript.json
    cloud_path = FIXTURES / "cloud_transcript.json"
    cloud = parse(cloud_path)
    assert cloud.provider == "cursor_cloud"
    session = Session.from_activity(
        SessionActivity.from_events(
            SessionId("bc-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"),
            cloud.events,
        ),
        path=cloud_path,
    )
    assert [f.path for f in session.edited_files] == ["README.md"]


def test_conservative_activity_probe_for_cursor_subagent(tmp_path: Path) -> None:
    # Subagent transcript with no tool_result entries must NOT falsely flag mid_tool
    sub_path = FIXTURES / "ide_subagent_no_results.jsonl"
    probe = session_activity_probe(sub_path)
    assert not probe.mid_tool
    assert not probe.is_waiting

    # Even if a subagent transcript stops right after a tool_use with zero tool_results ever emitted
    in_progress_sub = tmp_path / "sub-checkpoint.jsonl"
    in_progress_sub.write_text(
        '{"role":"user","message":{"content":[{"type":"text","text":"scan"}]}}\n'
        '{"role":"assistant","message":{"content":[{"type":"tool_use","id":"c1","name":"Read","input":{"path":"a.py"}}]}}\n'
    )
    sub_probe = session_activity_probe(in_progress_sub)
    assert not sub_probe.mid_tool
    assert not sub_probe.is_waiting

    # Transcript that DOES emit tool_results flags a genuinely trailing unanswered Shell call
    active = tmp_path / "active.jsonl"
    active.write_text(
        '{"role":"user","message":{"content":[{"type":"text","text":"test"}]}}\n'
        '{"role":"assistant","message":{"content":[{"type":"tool_use","id":"c1","name":"Read","input":{"path":"a.py"}}]}}\n'
        '{"role":"user","message":{"content":[{"type":"tool_result","tool_use_id":"c1","content":"ok"}]}}\n'
        '{"role":"assistant","message":{"content":[{"type":"tool_use","id":"c2","name":"Shell","input":{"command":"pytest"}}]}}\n'
    )
    active_probe = session_activity_probe(active)
    assert active_probe.mid_tool
    assert not active_probe.is_waiting
    assert [p.name for p in active_probe.pending] == ["Shell"]


def test_cursor_tool_normalization() -> None:
    assert tool_name_matches("Shell", "Bash")
    assert tool_name_matches("StrReplace", "Edit|Write")
    assert tool_name_matches("Delete", "Edit|Write")
    assert tool_name_matches("WriteCanvas", "Write")
    assert tool_name_matches("ReadCanvas", "Read")
    assert tool_name_matches("AskQuestion", "AskUserQuestion")
    assert "AskQuestion" in expand_tool_names("AskUserQuestion")

    shell = parse_tool_call("Shell", {"command": "echo hi", "block_until_ms": 1000})
    assert isinstance(shell, BashCall)
    assert shell.command == "echo hi"
    assert shell.timeout == 1000

    edit = parse_tool_call("StrReplace", {"path": "x.py", "old_string": "a", "new_string": "b"})
    assert isinstance(edit, EditCall)
    assert file_path_of(edit) == "x.py"

    write = parse_tool_call("Write", {"path": "y.py", "contents": "body"})
    assert isinstance(write, WriteCall)
    assert write.file_path == "y.py"
    assert write.content == "body"

    read = parse_tool_call("Read", {"path": "y.py"})
    assert isinstance(read, ReadCall)
    assert read.file_path == "y.py"

    glob = parse_tool_call("Glob", {"glob_pattern": "*.py", "target_directory": "src"})
    assert isinstance(glob, GlobCall)
    assert glob.pattern == "*.py"
    assert glob.path == "src"

    delete = parse_tool_call("Delete", {"path": "old.py"})
    assert isinstance(delete, SpanEditCall)
    assert file_path_of(delete) == "old.py"
    assert delete.new is None

    assert mcp_parts("MCP:github:search_code") == ("github", "search_code")


def test_cursor_discovery_and_resolve_fallback(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    claude_root = tmp_path / "claude"
    claude_root.mkdir()
    codex_root = tmp_path / "codex"
    codex_root.mkdir()
    cursor_root = tmp_path / "cursor"

    conv_id = SessionId("conv-cursor-9999")
    sub_id = SessionId("sub-cursor-8888")
    main = cursor_root / "my-proj" / "agent-transcripts" / conv_id / f"{conv_id}.jsonl"
    sub = cursor_root / "my-proj" / "agent-transcripts" / conv_id / "subagents" / f"{sub_id}.jsonl"
    main.parent.mkdir(parents=True)
    sub.parent.mkdir(parents=True)
    main.write_text((FIXTURES / "ide_session.jsonl").read_text())
    sub.write_text((FIXTURES / "ide_subagent_no_results.jsonl").read_text())

    found = cursor.discover(cursor_root)
    assert len(found) == 2
    assert {item.session_id for item in found} == {conv_id, sub_id}
    assert len(cursor.subagents_of(conv_id, root=cursor_root)) == 1
    assert subagent_paths(main) == (sub,)
    assert is_subagent_path(sub)
    assert not is_subagent_path(main)

    monkeypatch.setattr("cc_transcript.codex.SESSIONS_ROOT", codex_root)
    monkeypatch.setattr("cc_transcript.cursor.PROJECTS_ROOT", cursor_root)
    assert resolve(conv_id, root=claude_root) == main.resolve()
    assert resolve(sub_id, root=claude_root) == sub.resolve()


def test_resolve_claude_hit_does_not_import_cursor(tmp_path: Path) -> None:
    sid = "0c8e6f54-aaaa-bbbb-cccc-d1d2d3d4d5d6"
    cc = tmp_path / "proj" / f"{sid}.jsonl"
    cc.parent.mkdir(parents=True)
    cc.write_text("{}\n")
    probe = f"""
import sys
from pathlib import Path
from cc_transcript.discovery import resolve
from cc_transcript.ids import SessionId

hit = resolve(SessionId({sid!r}), root=Path({str(tmp_path)!r}))
assert hit == Path({str(cc.resolve())!r})
assert "cc_transcript.codex" not in sys.modules
assert "cc_transcript.cursor" not in sys.modules
"""
    subprocess.run([sys.executable, "-c", probe], check=True, capture_output=True, text=True)


def test_session_id_validation_generalized() -> None:
    assert is_valid_session_id("0c8e6f54-aaaa-bbbb-cccc-d1d2d3d4d5d6")
    assert is_valid_session_id("bc-a749da2b-c4bf-526c-abfd-cabaa7bad589")
    assert is_valid_session_id("conv_cursor.123-abc")
    assert validate_session_id("bc-1234") == SessionId("bc-1234")

    for bad in ("", " ", "../escape", "a/b", "a\\b", "-leading-dash", "has space"):
        assert not is_valid_session_id(bad)
        with pytest.raises(ValueError, match="invalid session id"):
            validate_session_id(bad)


def test_deep_lift_handles_cursor_ide_and_cloud_transcripts(tmp_path: Path) -> None:
    ide_copy = tmp_path / "ide.jsonl"
    ide_copy.write_bytes((FIXTURES / "ide_session.jsonl").read_bytes())
    deep_ide, _, settled = deep_session_at(ide_copy, 1, None, stamp_of(ide_copy.stat()), hold=True)
    assert settled
    assert deep_ide.provider == "cursor_ide"
    assert deep_ide.session.commands() == ("uv run pytest -q",)

    # Append a new turn to Cursor IDE transcript -> cold relift succeeds without error
    with ide_copy.open("ab") as fh:
        fh.write(b'{"role":"assistant","message":{"content":[{"type":"text","text":"Follow-up"}]}}\n')
    grown_ide, _, _ = deep_session_at(ide_copy, 1, None, stamp_of(ide_copy.stat()), hold=True)
    assert grown_ide.provider == "cursor_ide"

    # Pretty-printed Cloud Agent JSON without trailing newline must lift cleanly
    cloud_copy = tmp_path / "transcript.json"
    cloud_copy.write_bytes((FIXTURES / "cloud_transcript.json").read_bytes().rstrip(b"\n"))
    deep_cloud, _, settled_cloud = deep_session_at(cloud_copy, 1, None, stamp_of(cloud_copy.stat()), hold=True)
    assert settled_cloud
    assert deep_cloud.provider == "cursor_cloud"
    assert [f.path for f in deep_cloud.session.edited_files] == ["README.md"]

    cursor_main = tmp_path / "proj" / "agent-transcripts" / "conv-walk" / "conv-walk.jsonl"
    cursor_sub = cursor_main.parent / "subagents" / "sub-walk.jsonl"
    cursor_sub.parent.mkdir(parents=True)
    cursor_main.write_bytes((FIXTURES / "ide_session.jsonl").read_bytes())
    cursor_sub.write_bytes((FIXTURES / "ide_subagent_no_results.jsonl").read_bytes())
    walked = list(Session.from_path(cursor_main).walk())
    assert len(walked) == 1
    assert walked[0].path == cursor_sub
    assert walked[0].provider == "cursor_ide"


def test_cli_list_cursor_provider(tmp_path: Path) -> None:
    cursor_root = tmp_path / "cursor-projects"
    main = cursor_root / "repo-a" / "agent-transcripts" / "conv-1" / "conv-1.jsonl"
    main.parent.mkdir(parents=True)
    main.write_bytes((FIXTURES / "ide_session.jsonl").read_bytes())

    cli = Path(sys.executable).parent / "cc-transcript"
    env = dict(os.environ)
    proc = subprocess.run(
        [
            str(cli),
            "list",
            "--provider",
            "cursor",
            "--cursor-root",
            str(cursor_root),
            "--json",
        ],
        capture_output=True,
        text=True,
        env=env,
        check=True,
    )
    rows = [json.loads(line) for line in proc.stdout.strip().splitlines()]
    assert len(rows) == 1
    assert rows[0]["provider"] == "cursor_ide"
    assert rows[0]["session_id"] == "conv-1"
    assert rows[0]["project"] == "repo-a"

    show_proc = subprocess.run(
        [str(cli), "show", str(main), "--width", "100"],
        capture_output=True,
        text=True,
        env=env,
        check=True,
    )
    assert "src/app.py" in show_proc.stdout
    assert "Shell" in show_proc.stdout


def test_cursor_plugin_manifest_exposes_skill() -> None:
    manifest_path = Path(__file__).resolve().parent.parent / ".cursor-plugin" / "plugin.json"
    data = json.loads(manifest_path.read_text())
    assert data["name"] == "cc-transcript"
    assert data["skills"] == "./skills/"
    skill_dir = manifest_path.parent.parent / "skills" / "cc-transcript-investigate"
    assert (skill_dir / "SKILL.md").is_file()
