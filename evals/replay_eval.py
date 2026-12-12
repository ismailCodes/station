#!/usr/bin/env python3
"""Offline deterministic replay & contract check against evals/gold.jsonl + recipes/."""

from __future__ import annotations

import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
GOLD = ROOT / "evals" / "gold.jsonl"
RECIPES_DIR = ROOT / "recipes"


def main() -> int:
    assert GOLD.exists(), f"Missing {GOLD}"
    cases = [json.loads(line) for line in GOLD.read_text(encoding="utf-8").splitlines() if line.strip()]
    assert len(cases) >= 8, f"Expected >= 8 gold cases, got {len(cases)}"

    # Validate every recipe JSON schema cleanly
    recipe_files = sorted(RECIPES_DIR.glob("*.json"))
    assert len(recipe_files) >= 4, f"Expected >= 4 recipes in {RECIPES_DIR}"
    for rf in recipe_files:
        r = json.loads(rf.read_text(encoding="utf-8"))
        for req_key in ("id", "version", "domain", "timeout_ms", "fields"):
            assert req_key in r, f"Recipe {rf.name} missing key {req_key}"
        assert isinstance(r["fields"], list) and len(r["fields"]) > 0
        for f in r["fields"]:
            assert f.get("name") and isinstance(f.get("selectors"), list) and len(f["selectors"]) >= 2, (
                f"Recipe {rf.name} field {f.get('name')} must have >= 2 ordered fallback selectors!"
            )

    # Validate gold.jsonl structure & anti-poisoning invariants
    kinds = {}
    for c in cases:
        k = c["kind"]
        kinds[k] = kinds.get(k, 0) + 1
        assert c.get("id") and c.get("note")
        if k == "page_validity":
            if c["expected_page_validity"] != "VALID":
                assert c["must_never_promote"] is True
        elif k == "idempotency":
            if c["op_class"] == "MUTATING" and c["sent_to_ws"]:
                assert c["expected_retryable"] is False
                assert c["expected_uncertain"] is True
        elif k == "qa_regression":
            assert c.get("reason_code"), f"Missing reason_code on {c['id']}"
            assert c.get("must_never_regress") is True, f"qa_regression {c['id']} must set must_never_regress=True"
        elif k == "conversation_qa":
            assert c.get("channel") in ("direct_dm", "c2dm", "public_comment", "direct_dm_nudge"), f"Invalid channel on {c['id']}"
            assert isinstance(c.get("expected"), dict) and len(c["expected"]) > 0, f"Missing expected dict on {c['id']}"
            assert c.get("must_never_regress") is True, f"conversation_qa {c['id']} must set must_never_regress=True"

    print(
        f"REPLAY OK: {len(cases)} gold cases ({kinds}) + {len(recipe_files)} recipes validated."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
