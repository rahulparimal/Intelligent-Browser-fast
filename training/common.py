"""Shared helpers for the training scripts: JSONL I/O, the action vocabulary check and the privacy scrub.

Standard library only, so every script's dry-run works on a laptop without a GPU or any pip install.
"""
from __future__ import annotations

import base64
import html
import json
import re
import sys
import urllib.parse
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
_SEP = r"[ \-.\u00a0\t\r\n]{0,2}"
_CARD_RUN = re.compile(rf"\d(?:{_SEP}\d)*")
MIN_VALUE_LEN = 4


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
    """Replace payment-card-like digit stretches (Luhn-valid, 13-19 digits, any space, dot, dash or line break between digits) with
    [card]. Every stretch inside a longer run of digits is tried, so a card beside an expiry date, a CVV or a quantity is found too."""

    def repl(m: re.Match) -> str:
        run = m.group(0)
        pos = [i for i, ch in enumerate(run) if ch.isdigit()]
        out, i, last = [], 0, 0
        while i + 13 <= len(pos):
            for n in range(min(19, len(pos) - i), 12, -1):
                if _luhn("".join(run[p] for p in pos[i:i + n])):
                    out.append(run[last:pos[i]] + "[card]")
                    last = pos[i + n - 1] + 1
                    i += n
                    break
            else:
                i += 1
        return "".join(out) + run[last:]

    return _CARD_RUN.sub(repl, text)


def _json_unescape(s: str) -> str:
    def f(m: re.Match) -> str:
        c = m.group(1)
        if c[0] == "u" and len(c) == 5:
            return chr(int(c[1:], 16))
        return {"n": "\n", "r": "\r", "t": "\t", "b": "\b", "f": "\f"}.get(c, c)

    return re.sub(r"\\(u[0-9a-fA-F]{4}|.)", f, s, flags=re.S)


def _squash(s: str) -> str:
    return re.sub(r"\s+", " ", s.lower()).strip()


def _b64_tokens(s: str) -> set[str]:
    out = set()
    for tok in re.findall(r"[A-Za-z0-9+/_-]{8,}={0,2}", s):
        t = tok.rstrip("=")
        t += "=" * (-len(t) % 4)
        for dec in (base64.b64decode, base64.urlsafe_b64decode):
            try:
                out.add(dec(t).decode("utf-8"))
            except (ValueError, UnicodeDecodeError):
                pass
    return out


def forms(text: str) -> set[str]:
    """The text as it appears when typed, HTML-escaped, percent-encoded, JSON-escaped or base64 (also nested twice), lower-cased,
    white space collapsed. A private value is searched for in every one of these."""
    seen, todo = set(), {text}
    for _ in range(3):
        nxt = set()
        for t in todo:
            for u in (html.unescape(t), urllib.parse.unquote(t), urllib.parse.unquote_plus(t), _json_unescape(t)) + tuple(_b64_tokens(t)):
                if u not in seen and u != t:
                    nxt.add(u)
        seen |= todo
        todo = nxt
    seen |= todo
    return {_squash(t) for t in seen}


def _variants(value: str) -> set[str]:
    v = _squash(value)
    if len(v) < MIN_VALUE_LEN:
        raise SystemExit(f"a private value of fewer than {MIN_VALUE_LEN} characters cannot be searched for safely "
                         f"(it would match everywhere or nowhere): remove it from the deny list or make the match explicit")
    digits = re.sub(r"\D", "", v)
    out = {v}
    if len(digits) >= 6:
        out.add(digits)
    return out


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
        if self.values:
            for f in forms(text):
                digits = re.sub(r"\D", "", f)
                if any(v in f or (v.isdigit() and v in digits) for v in self.values):
                    return "private-value"
        if any(p.search(text) for p in self.labels):
            return "private-label"
        return None

    @staticmethod
    def clean(text: str) -> str:
        return mask_cards(text)


def info(msg: str) -> None:
    print(msg, file=sys.stderr)
