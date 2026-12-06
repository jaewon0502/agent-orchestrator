"""Tests for orch.ids (DESIGN §3.1 v4, §18.1)."""

import pytest

from orch.ids import Kind, find_ids, format_id, is_id, parse_id


def test_format_and_parse_round_trip():
    assert format_id(Kind.CARD, 123) == "C00123"
    assert format_id(Kind.LINEAGE, 42) == "L42"
    assert parse_id("C00123") == (Kind.CARD, 123)
    assert parse_id("A221", Kind.ATTEMPT) == (Kind.ATTEMPT, 221)


@pytest.mark.parametrize("bad", ["C12", "L0", "l42", "L42x", "G", "", "R-1"])
def test_parse_refuses_non_ids(bad):
    assert not is_id(bad)


def test_find_ids_in_korean_text():
    # Hangul is a word character for \b; ids followed by a particle must still be found (§18.1).
    assert find_ids("L42를 풀어 줘, C00001에 G3 A221") == ["L42", "C00001", "G3", "A221"]
    assert find_ids("XL42 L42x C12 L0") == []
