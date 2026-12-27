#!/usr/bin/env python3
"""A recording OpenAI-compatible proxy: put it between `intelli-rust run` and any model server to capture what the model was shown
and what it answered. The agent itself does not store prompts (its audit log has actions only), so this is how "recorded runs" are made.

    python training/record_proxy.py --upstream http://127.0.0.1:8080/v1 --out traces.jsonl --port 8099
    intelli-rust run "..." --model compat:any --base-url http://127.0.0.1:8099/v1

Listens on 127.0.0.1 only. Each line of the output: {"run","step","system","user","reply","usage","upstream"} (+ "ok": true with --ok).
The upstream's API key is taken from the environment variable named by --api-key-env (never from the command line) and sent as
`Authorization: Bearer`. HTTP_PROXY/HTTPS_PROXY are ignored for a loopback upstream, and redirects are never followed.
The traces contain page text and anything typed: treat them as private; `export_runs.py` scrubs them before training.
"""
from __future__ import annotations

import argparse
import ipaddress
import json
import os
import threading
import urllib.error
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *a, **k):
        return None  # a redirect would send the prompt somewhere the user did not name


def is_loopback(url: str) -> bool:
    host = urllib.parse.urlparse(url).hostname or ""
    if host == "localhost":
        return True
    try:
        return ipaddress.ip_address(host).is_loopback
    except ValueError:
        return False


def opener_for(url: str) -> urllib.request.OpenerDirector:
    """Never via an environment proxy for a loopback upstream (the page text would go to the proxy); never follows redirects."""
    handlers: list = [_NoRedirect()]
    if is_loopback(url):
        handlers.append(urllib.request.ProxyHandler({}))
    return urllib.request.build_opener(*handlers)


class RecordingProxy:
    def __init__(self, upstream: str, run_id: str = "run", sink: Path | None = None, port: int = 0,
                 api_key: str | None = None, ok: bool | None = None):
        self.upstream = upstream.rstrip("/")
        self.run_id = run_id
        self.sink = sink
        self.ok = ok
        self._opener = opener_for(self.upstream)
        if sink is not None and not Path(sink).exists():
            os.close(os.open(sink, os.O_WRONLY | os.O_CREAT, 0o600))  # traces hold page text: owner only
        self.records: list[dict] = []
        self._lock = threading.Lock()
        proxy = self

        class H(BaseHTTPRequestHandler):
            def log_message(self, *a):  # quiet
                pass

            def do_GET(self):
                # `intelli-rust run --confidential` asks GET /models and refuses a server that carries this header: a relay
                body = b'{"object":"list","data":[]}'
                self.send_response(200)
                self.send_header("X-Intelli-Relay", "record_proxy")
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def do_POST(self):
                body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
                headers = {"Content-Type": "application/json"}
                if api_key:
                    headers["Authorization"] = f"Bearer {api_key}"
                req = urllib.request.Request(
                    proxy.upstream + "/" + self.path.split("/v1/", 1)[-1], data=body,
                    headers=headers, method="POST")
                try:
                    with proxy._opener.open(req, timeout=600) as r:
                        data, code = r.read(), r.status
                except urllib.error.HTTPError as e:
                    data, code = e.read(), e.code
                if code == 200:
                    proxy._record(json.loads(body), json.loads(data))
                self.send_response(code)
                self.send_header("X-Intelli-Relay", "record_proxy")
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

        self.httpd = ThreadingHTTPServer(("127.0.0.1", port), H)
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)

    def _record(self, req: dict, resp: dict) -> None:
        msgs = req.get("messages", [])
        system = next((m["content"] for m in msgs if m.get("role") == "system"), "")
        user = "\n".join(m["content"] for m in msgs if m.get("role") == "user" and isinstance(m.get("content"), str))
        reply = resp.get("choices", [{}])[0].get("message", {}).get("content") or ""
        rec = {"run": self.run_id, "step": len(self.records), "system": system, "user": user, "reply": reply,
               "usage": resp.get("usage", {}), "upstream": self.upstream}
        if self.ok is not None:
            rec["ok"] = self.ok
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
    ap.add_argument("--port", type=int, default=0, help="port on 127.0.0.1 (default: any free one, printed at start)")
    ap.add_argument("--api-key-env", help="name of the environment variable that holds the upstream's API key")
    ap.add_argument("--ok", action="store_true", help='mark every step recorded here as from a successful run ("ok": true), '
                    "so export_runs.py --only-ok keeps it; only use this for runs you checked")
    a = ap.parse_args()
    key = None
    if a.api_key_env:
        key = os.environ.get(a.api_key_env)
        if not key:
            raise SystemExit(f"environment variable {a.api_key_env} is not set")
    with RecordingProxy(a.upstream, a.run_id, a.out, a.port, key, True if a.ok else None) as p:
        print(f"recording proxy on {p.base_url} -> {a.upstream}; Ctrl-C to stop")
        try:
            threading.Event().wait()
        except KeyboardInterrupt:
            pass


if __name__ == "__main__":
    main()
