from __future__ import annotations

import re
from pathlib import Path

import pytest

SKILLS = Path(__file__).parents[1] / "skills"
DESCRIPTION_BYTES = 300
ENTRY_BYTES = {"cc-transcript-investigate": 5436}


@pytest.mark.parametrize("name", sorted(entry.parent.name for entry in SKILLS.glob("*/SKILL.md")))
def test_skill_entry_stays_within_bounds(name: str) -> None:
    text = (SKILLS / name / "SKILL.md").read_bytes()
    assert len(re.search(rb"^description: (.*)$", text, re.M)[1]) <= DESCRIPTION_BYTES
    assert len(text) <= ENTRY_BYTES[name]
