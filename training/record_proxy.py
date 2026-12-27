#!/usr/bin/env python3
"""A recording OpenAI-compatible proxy: put it between `intelli-rust run` and any model server to capture what the model was shown
and what it answered. The agent itself does not store prompts (its audit log has actions only), so this is how "recorded runs" are made.

    python training/record_proxy.py --upstream http://127.0.0.1:8080/v1 --out traces.jsonl --port 8099
    intelli-rust run "..." --model compat:any --base-url http://127.0.0.1:8099/v1

Listens on 127.0.0.1 only. Each line of the output: {"run","step","system","user","reply","usage","upstream"}.
The traces contain page text and anything typed: treat them as private; `export_runs.py` scrubs them before training.
"""
from __future__ import annotations

import argparse
import json
import threading
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


class RecordingProxy:
    def __init__(self, upstream: str, run_id: str = "run", sink: Path | None = None):
        self.upstream = upstream.rstrip("/")
        self.run_id = run_id
        self.sink = sink
        self.records: list[dict] = []
        self._lock = threading.Lock()
        proxy = self

        class H(BaseHTTPRequestHandler):
            def log_message(self, *a):  # quiet
                pass

            def do_POST(self):
                body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
                req = urllib.request.Request(
                    proxy.upstream + "/" + self.path.split("/v1/", 1)[-1], data=body,
                    headers={"Content-Type": "application/json"}, method="POST")
                try:
                    with urllib.request.urlopen(req, timeout=600) as r:
                        data, code = r.read(), r.status
                except urllib.error.HTTPError as e:
                    data, code = e.read(), e.code
                if code == 200:
                    proxy._record(json.loads(body), json.loads(data))
                self.send_response(code)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

        self.httpd = ThreadingHTTPServer(("127.0.0.1", 0), H)
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)

    def _record(self, req: dict, resp: dict) -> None:
        msgs = req.get("messages", [])
        system = next((m["content"] for m in msgs if m.get("role") == "system"), "")
        user = "\n".join(m["content"] for m in msgs if m.get("role") == "user" and isinstance(m.get("content"), str))
        reply = resp.get("choices", [{}])[0].get("message", {}).get("content") or ""
        rec = {"run": self.run_id, "step": len(self.records), "system": system, "user": user, "reply": reply,
               "usage": resp.get("usage", {}), "upstream": self.upstream}
        with self._lock:
            self.records.append(rec)
            if self.sink:
                with open(self.sink, "a", encoding="utf-8") as f:
                    f.write(json.dumps(rec, ensure_ascii=False) + "\n")

    @property
    def base_url(self) -> str:
        return f"http://127.0.0.1:{self.httpd.server_port}/v1"

    def __enter__(self):
        self.thread.start()
        return self

    def __exit__(self, *a):
        self.httpd.shutdown()
        self.httpd.server_close()


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--upstream", required=True, help="OpenAI-compatible base URL to forward to, e.g. http://127.0.0.1:8080/v1")
    ap.add_argument("--out", required=True, type=Path)
    ap.add_argument("--run-id", default="run")
    a = ap.parse_args()
    with RecordingProxy(a.upstream, a.run_id, a.out) as p:
        print(f"recording proxy on {p.base_url} -> {a.upstream}; Ctrl-C to stop")
        try:
            threading.Event().wait()
        except KeyboardInterrupt:
            pass


if __name__ == "__main__":
    main()
