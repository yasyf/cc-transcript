from __future__ import annotations

import os
import time
from collections.abc import Iterable
from hashlib import sha256
from pathlib import Path

from cc_transcript.models import UserEvent
from cc_transcript.parser import parse, parse_events_from_bytes
from cc_transcript.snapshots import CallContext, CancellationToken, TranscriptStore

FIXTURE = Path(__file__).parent / "testdata" / "scheduled_fires.jsonl"

CLASSIFIER = {"id": "native", "version": "1"}
LIMITS = {
    "max_read_bytes": 8 * 1024 * 1024,
    "max_source_read_bytes": 8 * 1024 * 1024,
    "max_events": 1000,
    "max_items": 256,
    "max_output_bytes": 1024 * 1024,
    "max_discovery_entries": 1000,
    "max_sources": 100,
}


def _users_by_uuid(events: Iterable[object]) -> dict[str, UserEvent]:
    return {event.meta.uuid: event for event in events if isinstance(event, UserEvent)}


def _assert_fixture_users(users: dict[str, UserEvent]) -> None:
    idle_fire = users["d87a1d73-8d79-45f5-a9d6-2f9b76e24496"]
    assert idle_fire.is_scheduled_fire is True
    assert idle_fire.scheduled_task_id == "7f1befa3"
    assert idle_fire.prompt_source == "system"
    assert idle_fire.queue_priority == "later"

    retyped_after_consumed = users["11111111-1111-4111-8111-111111111111"]
    assert retyped_after_consumed.is_scheduled_fire is False
    assert retyped_after_consumed.scheduled_task_id is None

    typed = users["cc8e8b10-9700-4136-85a1-378149aff7e5"]
    assert typed.is_scheduled_fire is False
    assert typed.scheduled_task_id is None
    assert typed.prompt_source == "typed"

    mid_turn_fire = users["204b94cd-9b07-434d-b86b-376679ba7313"]
    assert mid_turn_fire.meta.parent_uuid == "aba0fd73-dd62-45f7-9fea-79c6abb44076"
    assert mid_turn_fire.is_scheduled_fire is True
    assert mid_turn_fire.scheduled_task_id == "27eb9165"

    slash_wakeup = users["87a960b4-d606-4313-8c82-eb9b5fdf2c62"]
    assert slash_wakeup.prompt_source is None
    assert slash_wakeup.queue_priority == "later"
    assert slash_wakeup.is_scheduled_fire is True
    assert slash_wakeup.scheduled_task_id == "07fdc67f"

    peer_notice = users["d0573fb3-570a-4ae1-864c-67f69dd5d9d0"]
    assert peer_notice.queue_priority == "later"
    assert peer_notice.turn_origin == "peer"
    assert peer_notice.turn_prompt_id == "d216f0ee-8936-49de-845a-a01573250914"
    assert peer_notice.origin == {
        "kind": "peer",
        "from": "waiter",
        "senderTaskId": "awaiter-08a73bd5b7e67e59",
        "name": "waiter",
        "body": "ACK LEAD-TO-TEAMMATE-TEST",
    }
    assert peer_notice.is_scheduled_fire is False
    assert peer_notice.scheduled_task_id is None

    explicit = users["22222222-2222-4222-8222-222222222222"]
    assert explicit.turn_origin == "scheduled"
    assert explicit.scheduled_task_id == "task-explicit"
    assert explicit.scheduled_fire_id == "fire-explicit"
    assert explicit.wakeup_source == "schedule_wakeup"
    assert explicit.origin == {"kind": "scheduled-trigger", "taskId": "task-explicit"}
    assert explicit.turn_prompt_id == "tp-explicit"
    assert explicit.is_scheduled_fire is True


def test_parse_scheduled_fires_fixture() -> None:
    transcript = parse(FIXTURE)
    _assert_fixture_users(_users_by_uuid(transcript.events))
    _assert_fixture_users(_users_by_uuid(parse_events_from_bytes(FIXTURE.read_bytes())))


def test_snapshot_store_preserves_scheduled_fire_fields_across_chunks() -> None:
    context: CallContext = {
        "claimant": "test",
        "admission": "hook",
        "authority": {"kind": "user", "effective_uid": str(os.geteuid())},
        "registry_generation": sha256(b"{}").hexdigest(),
    }
    store = TranscriptStore({"max_read_bytes_per_step": 512, "max_events_per_step": 1})
    token = CancellationToken()
    deadline = int(time.time() * 1000) + 30_000
    reply = store.request(
        {
            "schema": "cc-transcript.snapshot/1",
            "id": "scheduled-fires",
            "operation": "acquire",
            "path": str(FIXTURE),
            "classifier": CLASSIFIER,
            "limits": LIMITS,
            "deadline_unix_ms": deadline,
        },
        cancellation=token,
        context=context,
    )
    for _ in range(100):
        if reply["status"] != "incomplete":
            assert reply["status"] == "ok", reply
            break
        reply = store.request(
            {
                "schema": "cc-transcript.snapshot/1",
                "id": "scheduled-fires",
                "operation": "resume",
                "cursor": reply["cursor"],
            },
            cancellation=token,
            context=context,
        )
    else:
        raise AssertionError("preparation failed to finish")

    with store.borrow_snapshot(
        reply["data"]["description"]["handle"],
        context=context,
        cancellation=token,
        limits=LIMITS,
        deadline_unix_ms=deadline,
    ) as snapshot:
        _assert_fixture_users(_users_by_uuid(snapshot.events))
