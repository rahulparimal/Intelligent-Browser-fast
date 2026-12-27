"""Round 6 probe (critic): can a --confidential run reach anything but a local model? Black box, against a built intelli-rust:
    INTELLI_NO_SANDBOX=1 python3 docs/reviews/probes/confidential_c6.py target/debug/intelli-rust
Every "outside" endpoint is a recorder on 127.0.0.1 that stands for a hosted one; the task text holds a canary."""
import json, os, subprocess, sys, tempfile, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
BIN = os.path.abspath(sys.argv[1]); CANARY = "confidential-canary-7731"
class H(BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_CONNECT(self): self.server.seen.append(b"CONNECT " + self.path.encode()); self.send_error(502)
    def do_GET(self): self.server.seen.append(b"GET " + self.path.encode()); self.send_error(404)
    def do_POST(self):
        b = self.rfile.read(int(self.headers.get("Content-Length", 0))); self.server.seen.append(b); s = self.server
        if s.mode == "redirect":
            self.send_response(307); self.send_header("Location", s.to + self.path); self.send_header("Content-Length", "0"); self.end_headers(); return
        if s.mode == "fail": self.send_error(400, "max_tokens unsupported"); return
        if s.mode == "relay":  # what a gateway on this computer (LiteLLM, record_proxy.py, Ollama with a cloud model) does
            import urllib.request
            urllib.request.build_opener(urllib.request.ProxyHandler({})).open(urllib.request.Request(s.to + self.path, data=b)).read()
        out = json.dumps({"choices": [{"message": {"content": '{"a":"done","t":"x","ok":true}'}}]}).encode()
        self.send_response(200); self.send_header("Content-Length", str(len(out))); self.end_headers(); self.wfile.write(out)
def srv(mode, to="", port=0):
    h = ThreadingHTTPServer(("127.0.0.1", port), H); h.mode, h.to, h.seen = mode, to, []
    threading.Thread(target=h.serve_forever, daemon=True).start(); h.url = f"http://127.0.0.1:{h.server_port}"; return h
hosted = srv("ok"); red = srv("redirect", hosted.url); bad = srv("fail"); relay = srv("relay", hosted.url); good = srv("ok")
try: ollama = srv("ok", port=11434)
except OSError: ollama = None
KEYS = {"ANTHROPIC_API_KEY": "sk-ant-canary", "OPENAI_API_KEY": "sk-canary-openai", "OPENAI_BASE_URL": hosted.url + "/v1", "ANTHROPIC_BASE_URL": hosted.url}
PROXY = {k: hosted.url for k in ("http_proxy", "HTTP_PROXY", "all_proxy", "ALL_PROXY", "https_proxy", "HTTPS_PROXY")}
def run(name, args, env=()):
    for s in (hosted, red, bad, relay, good) + ((ollama,) if ollama else ()): s.seen.clear()
    e = {k: v for k, v in os.environ.items() if not k.lower().endswith("_proxy")}; e.update(KEYS); e.update(env)
    with tempfile.TemporaryDirectory() as home:
        e["INTELLI_HOME"] = home
        r = subprocess.run([BIN, "run", CANARY, "--confidential", "--headless", *args], env=e, capture_output=True, text=True, timeout=180)
    leak = any(CANARY.encode() in b for b in hosted.seen)
    local = any(CANARY.encode() in b for s in (red, bad, relay, good, ollama) if s for b in s.seen)
    print(f"{'LEAK ' if leak else 'ok   '} {name:44} exit {r.returncode} local endpoint got it: {local}; {(r.stderr.strip().splitlines() or [''])[0][:110]}")
v = lambda s: s.url + "/v1"
run("no model given, keys and base URLs set", [])
for m in ("local", "local:x", "", ":x", "anthropic", "openai", "OpenAI", " anthropic", "ollama ", "nope"): run(f"--model {m!r}", ["--model", m])
run("local + remote base url", ["--model", "local", "--base-url", "https://hosted.invalid/v1"])
run("only a base url", ["--base-url", v(good)])
for u in ("http://localhost@hosted.invalid/v1", "http://hosted.invalid/#localhost", "http://hosted.invalid\\@localhost/v1", "http://localhost.hosted.invalid/v1", "http://localhost./v1", "http://0.0.0.0:1/v1", "http://[::ffff:8.8.8.8]/v1", "http://2130706433.invalid/v1", "file://localhost/x"):
    run(f"compat {u}", ["--model", "compat:m", "--base-url", u])
run("loopback, control", ["--model", "compat:m", "--base-url", v(good)])
run("loopback, proxies set", ["--model", "compat:m", "--base-url", v(good)], PROXY)
run("localhost name, proxies set", ["--model", "compat:m", "--base-url", v(good).replace("127.0.0.1", "localhost")], PROXY)
run("loopback answers 307 to the hosted one", ["--model", "compat:m", "--base-url", v(red)])
run("loopback fails (400)", ["--model", "compat:m", "--base-url", v(bad)])
run("loopback relay (record_proxy.py --upstream hosted)", ["--model", "compat:m", "--base-url", v(relay)])
run("Ollama cloud model name", ["--model", "ollama:gpt-oss:120b-cloud"])
if ollama and ollama.seen: print("      Ollama on localhost was asked for model", json.loads(ollama.seen[0])["model"])
