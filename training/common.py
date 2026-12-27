"""Shared helpers for the training scripts: JSONL I/O, the action vocabulary check and the privacy scrub.

Standard library only, so every script's dry-run works on a laptop without a GPU or any pip install.
"""
from __future__ import annotations

import json
import re
import sys
from pathlib import Path

REPO = Path(__file__).resolve().parents[1]
MANIFEST = REPO / "crates" / "ibos-model" / "manifest.json"

# The agent's action vocabulary (crates/ibos-agent/src/action.rs).
ACTIONS = {"go", "click", "type", "select", "scroll", "more", "back", "done"}

# What the agent shows or writes when private data is involved (crates/ibos-vault). An example that contains any of these is
# dropped whole: the label itself ("ssn", "iban", ...) says something about the person, so it must not be exported either.
PRIVATE_MARKERS = ("{{private:", "[private:", "Private values:")


def read_jsonl(path: Path) -> list[dict]:
    out = []
    with open(path, encoding="utf-8") as f:
        for n, line in enumerate(f, 1):
            line = line.strip()
            if not line:
                continue
            try:
                out.append(json.loads(line))
            except json.JSONDecodeError as e:
                raise SystemExit(f"{path}:{n}: not valid JSON ({e.msg})")
    return out


def write_jsonl(path: Path, rows: list[dict]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with open(path, "w", encoding="utf-8") as f:
        for r in rows:
            f.write(json.dumps(r, ensure_ascii=False) + "\n")


def parse_actions(reply: str) -> list[dict] | None:
    """The reply as a list of action objects, or None if it is not a valid action (or array of up to 10)."""
    try:
        v = json.loads(reply)
    except (json.JSONDecodeError, TypeError):
        return None
    items = v if isinstance(v, list) else [v]
    if not items or len(items) > 10:
        return None
    for a in items:
        if not isinstance(a, dict) or a.get("a") not in ACTIONS:
            return None
    return items


# ----------------------------------------------------------------------------------------------------------- privacy scrub
_CARD = re.compile(r"(?<![\d])(?:\d[ -]?){12,18}\d(?![\d])")


def _luhn(digits: str) -> bool:
    total, alt = 0, False
    for ch in reversed(digits):
        d = int(ch)
        if alt:
            d = d * 2 - 9 if d * 2 > 9 else d * 2
        total += d
        alt = not alt
    return total % 10 == 0


def mask_cards(text: str) -> str:
    """Replace payment-card-like digit runs (Luhn-valid, 13-19 digits) with [card]."""

    def repl(m: re.Match) -> str:
        digits = re.sub(r"\D", "", m.group(0))
        return "[card]" if 13 <= len(digits) <= 19 and _luhn(digits) else m.group(0)

    return _CARD.sub(repl, text)


def _variants(value: str) -> set[str]:
    v = value.strip().lower()
    digits = re.sub(r"\D", "", v)
    out = {v}
    if len(digits) >= 6:
        out.add(digits)
    return {x for x in out if len(x) >= 4}


class Scrubber:
    """Decides whether an example may be exported. `deny_values`: private values (from a file the user supplies; never read
    from the vault by this code). `deny_labels`: vault labels."""

    def __init__(self, deny_values: list[str] = (), deny_labels: list[str] = ()):
        self.values = set().union(*[_variants(v) for v in deny_values]) if deny_values else set()
        self.labels = [re.compile(rf"(?<![\w]){re.escape(l.strip())}(?![\w])", re.I) for l in deny_labels if l.strip()]

    def reason_to_drop(self, text: str) -> str | None:
        """Why the text must not be exported, or None. Never returns the offending content."""
        if any(m in text for m in PRIVATE_MARKERS):
            return "private-marker"
        low = text.lower()
        digits = re.sub(r"\D", "", text)
        for v in self.values:
            if v in low or (v.isdigit() and v in digits):
                return "private-value"
        if any(p.search(text) for p in self.labels):
            return "private-label"
        return None

    @staticmethod
    def clean(text: str) -> str:
        return mask_cards(text)


def info(msg: str) -> None:
    print(msg, file=sys.stderr)
