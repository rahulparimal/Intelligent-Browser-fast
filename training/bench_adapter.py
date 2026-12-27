"""Reuses the repository's agent benchmark (bench/agent_bench.py): its local test site, its tasks, its pass/fail check and its
deterministic oracle. Nothing here is a model: the oracle is a script that knows the right action for each page."""
from __future__ import annotations

import os
import sys
import tempfile
import time
from pathlib import Path

from common import REPO

sys.path.insert(0, str(REPO / "bench"))
import agent_bench as ab  # noqa: E402  (reads fixtures/pages at import)

from record_proxy import RecordingProxy  # noqa: E402

RUST = Path(os.environ.get("INTELLI_BIN", ab.RUST))


def available() -> str | None:
    """None if a real run is possible, else why not."""
    if not RUST.exists():
        return f"{RUST} not built (cargo build --release -p ibos-cli)"
    return None


def run_task(task: str, base: str, upstream: str, run_id: str, model_name: str = "stand-in") -> dict:
    """One real `intelli-rust run` of a benchmark task against `upstream` (an OpenAI-compatible base URL), through a recording
    proxy. Returns the result and the recorded steps."""
    tmp = Path(tempfile.mkdtemp())
    ab.Site.events.clear()
    env = {**os.environ, "INTELLI_NO_SANDBOX": "1", "INTELLI_HOME": str(tmp), "OPENAI_API_KEY": "x",
           "PLAYWRIGHT_BROWSERS_PATH": os.environ.get("PLAYWRIGHT_BROWSERS_PATH", "/opt/pw-browsers")}
    with RecordingProxy(upstream, run_id) as proxy:
        m = ab.measure([str(RUST), "run", ab.TASKS[task].format(base=base), "--model", f"compat:{model_name}", "--base-url", proxy.base_url,
                        "--headless", "--confirm", "off", "--max-steps", "40"], env)
        recs = list(proxy.records)
    answer = m["stdout"].strip()
    ok = m["code"] == 0 and ab.check(task, answer)
    prompt = sum(r["usage"].get("prompt_tokens", 0) for r in recs)
    completion = sum(r["usage"].get("completion_tokens", 0) for r in recs)
    for r in recs:
        r["task"], r["ok"], r["source"] = task, ok, "oracle-stand-in" if model_name == "oracle" else "model"
    return {"task": task, "ok": ok, "calls": len(recs), "prompt_tokens": prompt, "completion_tokens": completion,
            "wall_s": round(m["wall_s"], 2), "answer": answer[:80], "stderr_tail": m["stderr"][-300:] if not ok else "", "records": recs}


def oracle_upstream(task: str, base: str) -> str:
    """A fresh oracle conversation for one run of `task`: its base URL."""
    rid = f"r{time.time_ns()}"
    ab.Oracle.runs[rid] = {"task": task, "base": base, "calls": []}
    return f"{oracle_server()}/{rid}/v1"


_oracle: str | None = None


def oracle_server() -> str:
    global _oracle
    if _oracle is None:
        _oracle = ab.start_oracle()
    return _oracle
