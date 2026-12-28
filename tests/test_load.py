from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import time
from pathlib import Path
from typing import Any

CLI = Path(sys.executable).parent / "cc-transcript"
FIXTURE = Path(__file__).resolve().parent / "testdata" / "load_fixture.jsonl"


def run_load(*args: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run([str(CLI), "load", *args], capture_output=True, text=True)


def run_load_measured(path: Path) -> tuple[int, str, str, float, int]:
    start = time.perf_counter()
    proc = subprocess.Popen(
        [str(CLI), "load", str(path), "--json"],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    assert proc.stdout is not None and proc.stderr is not None
    stdout = proc.stdout.read()
    stderr = proc.stderr.read()
    proc.stdout.close()
    proc.stderr.close()
    _, status, usage = os.wait4(proc.pid, 0)
    elapsed = time.perf_counter() - start
    code = os.waitstatus_to_exitcode(status)
    proc.returncode = code
    rss_bytes = usage.ru_maxrss if sys.platform == "darwin" else usage.ru_maxrss * 1024
    return code, stdout, stderr, elapsed, rss_bytes


def sources_by_name(section: dict[str, Any]) -> dict[str, dict[str, Any]]:
    return {row["source"]: row for row in section["sources"]}


def test_load_fixture_json_matches_known_totals() -> None:
    result = run_load(str(FIXTURE), "--json")
    assert result.returncode == 0, result.stderr
    assert result.stderr == ""

    payload = json.loads(result.stdout)
    assert (payload["files"], payload["starts"], payload["compactions"], payload["turns"]) == (1, 1, 1, 2)

    assert payload["start"]["total_bytes"] == 1720
    assert payload["start"]["total_tokens"] == 430
    assert payload["start"]["avg_bytes"] == 1720
    assert payload["start"]["avg_tokens"] == 430
    start = sources_by_name(payload["start"])
    assert {name: row["bytes"] for name, row in start.items()} == {
        "instructions": 600,
        "skill_listing": 320,
        "agent_listing": 240,
        "mcp_instructions": 200,
        "deferred_tools": 160,
        "output_style": 120,
        "hook:SessionStart": 80,
    }

    assert payload["compaction"]["total_bytes"] == 1860
    assert payload["compaction"]["total_tokens"] == 465
    assert payload["compaction"]["avg_bytes"] == 1860
    assert payload["compaction"]["avg_tokens"] == 465
    compaction = sources_by_name(payload["compaction"])
    assert {name: row["bytes"] for name, row in compaction.items()} == {
        "instructions": 600,
        "compact_summary": 500,
        "skill_listing": 320,
        "invoked_skill:alpha": 280,
        "invoked_skill:beta": 160,
    }

    assert payload["per_turn"]["total_bytes"] == 360
    assert payload["per_turn"]["total_tokens"] == 90
    assert payload["per_turn"]["avg_bytes"] == 180
    assert payload["per_turn"]["avg_tokens"] == 45
    per_turn = sources_by_name(payload["per_turn"])
    assert {name: (row["count"], row["bytes"]) for name, row in per_turn.items()} == {
        "UserPromptSubmit": (2, 160),
        "linter:PostToolUse:Bash": (1, 120),
        "output_style_reminder": (2, 80),
    }


def test_load_fixture_table_renders_sections() -> None:
    result = run_load(str(FIXTURE))
    assert result.returncode == 0, result.stderr
    assert result.stderr == ""
    assert "files 1  starts 1  compactions 1  turns 2" in result.stdout
    assert "session start (1)" in result.stdout
    assert "compaction (1)" in result.stdout
    assert "per turn (2 turns)" in result.stdout
    assert "invoked_skill:alpha" in result.stdout
    assert "linter:PostToolUse:Bash" in result.stdout
    assert "1.7KB" in result.stdout
    assert "1.8KB" in result.stdout


def test_load_aggregates_newest_n_transcripts(tmp_path: Path) -> None:
    project_dir = tmp_path / "projects" / "-Users-dev-proj"
    project_dir.mkdir(parents=True)

    oldest = project_dir / "oldest.jsonl"
    oldest.write_text(
        json.dumps(
            {
                "type": "attachment",
                "attachment": {"type": "instructions"},
                "rendered": [{"content": "z" * 9999}],
            }
        )
        + "\n"
    )
    middle = project_dir / "middle.jsonl"
    shutil.copyfile(FIXTURE, middle)

    newest = project_dir / "newest.jsonl"
    newest_records = [
        {
            "type": "attachment",
            "attachment": {"type": "instructions"},
            "rendered": [{"content": "a" * 1000}],
        },
        {"type": "user", "message": {"role": "user", "content": "one"}},
        {
            "type": "attachment",
            "attachment": {
                "type": "hook_additional_context",
                "hookEvent": "UserPromptSubmit",
                "hookName": "UserPromptSubmit",
                "content": ["u" * 20],
            },
        },
        {"type": "system", "subtype": "compact_boundary"},
        {
            "type": "user",
            "isCompactSummary": True,
            "message": {"role": "user", "content": "c" * 300},
        },
        {
            "type": "attachment",
            "attachment": {"type": "instructions"},
            "rendered": [{"content": "b" * 200}],
        },
        {"type": "user", "message": {"role": "user", "content": "two"}},
        {
            "type": "attachment",
            "attachment": {
                "type": "hook_additional_context",
                "hookEvent": "UserPromptSubmit",
                "hookName": "UserPromptSubmit",
                "content": ["v" * 20],
            },
        },
    ]
    newest.write_text("\n".join(json.dumps(row) for row in newest_records) + "\n")

    os.utime(oldest, (1_800_000_100, 1_800_000_100))
    os.utime(middle, (1_800_000_200, 1_800_000_200))
    os.utime(newest, (1_800_000_300, 1_800_000_300))

    root = str(tmp_path / "projects")
    limited = run_load("--root", root, "--limit", "2", "--json")
    assert limited.returncode == 0, limited.stderr
    payload = json.loads(limited.stdout)
    assert (payload["files"], payload["starts"], payload["compactions"], payload["turns"]) == (2, 2, 2, 4)
    assert payload["start"]["total_bytes"] == 2720
    assert payload["start"]["avg_bytes"] == 1360
    assert payload["start"]["avg_tokens"] == 340
    assert sources_by_name(payload["start"])["instructions"]["avg_bytes"] == 800
    assert payload["compaction"]["total_bytes"] == 2360
    assert payload["compaction"]["avg_bytes"] == 1180
    assert payload["compaction"]["avg_tokens"] == 295
    assert payload["per_turn"]["total_bytes"] == 400
    assert payload["per_turn"]["avg_bytes"] == 100
    assert payload["per_turn"]["avg_tokens"] == 25

    table = run_load("--root", root, "--limit", "2")
    assert table.returncode == 0, table.stderr
    assert "avg/start" in table.stdout
    assert "avg/compact" in table.stdout
    assert "searched 2 of 3 transcripts — use --all" in table.stdout

    all_files = run_load("--root", root, "--project", "dev-proj", "--all", "--json")
    assert all_files.returncode == 0, all_files.stderr
    assert json.loads(all_files.stdout)["files"] == 3


def test_load_streams_large_transcript_in_bounded_time_and_memory(tmp_path: Path) -> None:
    large = tmp_path / "large.jsonl"
    pad8k = "x" * (8 * 1024)
    pad512k = "y" * (512 * 1024)
    turn_chunk = "".join(
        [
            json.dumps({"type": "user", "message": {"role": "user", "content": "run"}}) + "\n",
            json.dumps(
                {
                    "type": "assistant",
                    "message": {"role": "assistant", "content": [{"type": "text", "text": pad8k}]},
                }
            )
            + "\n",
            json.dumps(
                {
                    "type": "user",
                    "message": {
                        "role": "user",
                        "content": [{"type": "tool_result", "tool_use_id": "t1", "content": pad8k}],
                    },
                }
            )
            + "\n",
            json.dumps(
                {
                    "type": "attachment",
                    "attachment": {
                        "type": "hook_additional_context",
                        "hookEvent": "UserPromptSubmit",
                        "hookName": "UserPromptSubmit",
                        "content": ["h" * 50],
                    },
                }
            )
            + "\n",
            json.dumps(
                {
                    "type": "attachment",
                    "attachment": {
                        "type": "hook_success",
                        "hookEvent": "PostToolUse",
                        "hookName": "PostToolUse:Bash",
                        "content": "",
                    },
                }
            )
            + "\n",
        ]
    )
    compact_chunk = "".join(
        [
            json.dumps({"type": "system", "subtype": "compact_boundary"}) + "\n",
            json.dumps(
                {
                    "type": "user",
                    "isCompactSummary": True,
                    "message": {"role": "user", "content": "c" * 400},
                }
            )
            + "\n",
            json.dumps(
                {
                    "type": "attachment",
                    "attachment": {
                        "type": "invoked_skills",
                        "skills": [{"name": "alpha", "content": "k" * 200}],
                    },
                }
            )
            + "\n",
        ]
    )
    with large.open("w", encoding="utf-8") as handle:
        handle.write(
            json.dumps(
                {
                    "type": "attachment",
                    "attachment": {"type": "instructions"},
                    "rendered": [{"content": "a" * 600}],
                }
            )
            + "\n"
        )
        handle.write(
            json.dumps(
                {
                    "type": "attachment",
                    "attachment": {"type": "skill_listing", "content": "s" * 320},
                }
            )
            + "\n"
        )
        for _ in range(2000):
            handle.write(turn_chunk)
        handle.write(
            json.dumps(
                {
                    "type": "assistant",
                    "message": {"role": "assistant", "content": [{"type": "text", "text": pad512k}]},
                }
            )
            + "\n"
        )
        handle.write(compact_chunk)
        for _ in range(2000):
            handle.write(turn_chunk)
        handle.write(compact_chunk)

    file_size = large.stat().st_size
    assert file_size > 64 * 1024 * 1024

    base_code, _, base_stderr, _, base_rss = run_load_measured(FIXTURE)
    assert base_code == 0, base_stderr

    code, stdout, stderr, elapsed, large_rss = run_load_measured(large)
    assert code == 0, stderr
    assert stderr == ""
    assert elapsed < 15.0, f"load took {elapsed:.2f}s on {file_size} bytes"
    assert max(0, large_rss - base_rss) < file_size // 2, (
        f"RSS grew by {large_rss - base_rss} bytes for {file_size}-byte file"
    )

    payload = json.loads(stdout)
    assert (payload["files"], payload["starts"], payload["compactions"], payload["turns"]) == (1, 1, 2, 4000)
    assert payload["start"]["total_bytes"] == 920
    assert payload["start"]["total_tokens"] == 230
    assert payload["compaction"]["total_bytes"] == 1200
    assert payload["compaction"]["avg_bytes"] == 600
    assert payload["compaction"]["avg_tokens"] == 150
    assert payload["per_turn"]["total_bytes"] == 200_000
    assert payload["per_turn"]["avg_bytes"] == 50
    assert payload["per_turn"]["avg_tokens"] == 13
