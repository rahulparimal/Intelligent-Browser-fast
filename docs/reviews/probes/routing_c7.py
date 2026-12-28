"""Round 7 probe (critic): per-step routing of the built program against fake endpoints on 127.0.0.1. Black box:
    INTELLI_NO_SANDBOX=1 python3 docs/reviews/probes/routing_c7.py target/debug/intelli-rust
Prints what it finds; asserts nothing. No request leaves the computer."""
import json, os, subprocess, sys, tempfile, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
BIN = os.path.abspath(sys.argv[1]); CANARY = "routing-canary-7731"
class H(BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_GET(self): self.server.seen.append(("GET", self.path, None, dict(self.headers))); self.send_error(404)
    def do_POST(self):
        b = json.loads(self.rfile.read(int(self.headers.get("Content-Length", 0)))); s = self.server
        s.seen.append(("POST", self.path, b, dict(self.headers)))
        status, out = s.answer(b, sum(1 for x in s.seen if x[0] == "POST"))
        out = json.dumps(out).encode()
        self.send_response(status); self.send_header("Content-Type", "application/json"); self.send_header("Content-Length", str(len(out))); self.end_headers(); self.wfile.write(out)
def ok(text, fin="stop", think=0): return 200, {"choices": [{"message": {"content": text}, "finish_reason": fin}], "usage": {"prompt_tokens": 1000, "completion_tokens": 20 + think}}
def err(status, msg): return status, {"error": {"message": msg}}
DONE = '{"a":"done","t":"x","ok":true}'; BAD = '{"a":"go","url":"http://blocked.example/"}'
srv = ThreadingHTTPServer(("127.0.0.1", 0), H); srv.seen = []; srv.answer = lambda b, n: ok(DONE)
threading.Thread(target=srv.serve_forever, daemon=True).start(); URL = f"http://127.0.0.1:{srv.server_port}/v1"
def run(name, args, answer=lambda b, n: ok(DONE), env=(), file=None, task=CANARY, extra=("--allow-domain", "127.0.0.1")):
    srv.seen.clear(); srv.answer = answer
    e = {k: v for k, v in os.environ.items() if not k.lower().endswith("_proxy") and not k.startswith("INTELLI_ROUTE")}
    e.update({"OPENAI_API_KEY": "sk-canary-openai", "OPENAI_BASE_URL": URL}); e.update(env)
    with tempfile.TemporaryDirectory() as home:
        e["INTELLI_HOME"] = home
        if file is not None: open(os.path.join(home, "routing.json"), "w").write(file)
        log = os.path.join(home, "audit.jsonl")
        r = subprocess.run([BIN, "run", task, "--headless", "--audit-log", log, *extra, *args], env=e, capture_output=True, text=True, timeout=180)
        audit = open(log).read() if os.path.exists(log) else ""
    posts = [x[2] for x in srv.seen if x[0] == "POST"]
    print(f"\n== {name}: exit {r.returncode}, {len(posts)} requests: " + ", ".join(f"{b['model']}/{b.get('reasoning_effort', '-')}/{b.get('max_completion_tokens', b.get('max_tokens'))}" for b in posts))
    print("   " + "\n   ".join((r.stdout.strip() + "\n" + r.stderr.strip()).strip().splitlines()[-6:]))
    return posts, audit, r
R = {f"INTELLI_ROUTE_{s}": "hosted-canary:high" for s in ("ESCALATED", "PLANNING", "VISION", "MULTISTEP", "DEFAULT")}
print("---- confidential")
for args in (["--model", "openai:auto"], ["--model", "openai", "--route", "auto"], ["--route", "auto"], [], ["--model", "local"], ["--model", "local", "--route", "auto"], ["--model", "openai:auto", "--base-url", URL], ["--model", "ollama:auto"], ["--model", "compat:auto", "--base-url", URL], ["--model", "compat:m", "--base-url", URL], ["--plan"]):
    p, a, r = run(f"--confidential {args}", ["--confidential", *args], env=R, file='{"default":"file-canary"}')
    if any(CANARY in json.dumps(b) for b in p): print("   (the task went to", {b["model"] for b in p}, ")")
print("\n---- other providers with the variables set")
run("compat:m", ["--model", "compat:m", "--base-url", URL], env=R)
run("compat:auto (a gateway's own name)", ["--model", "compat:auto", "--base-url", URL])
run("openai:gpt-4o", ["--model", "openai:gpt-4o"], env=R)
print("\n---- names")
for v in ("gpt-5:medum", "gpt-5:xhigh", "gpt-5:none", "x\",\"stream\":true,\"y\":\"", "a\x1b[31mred", "a\u202eb", "m" * 5000, "gpt 5"):
    p, a, r = run(f"DEFAULT={v[:30]!r}", ["--model", "openai:auto"], env={"INTELLI_ROUTE_DEFAULT": v})
    if p: print("   body keys", sorted(p[0]), "control characters printed as they are:", any(c in v and v in r.stderr for c in "\x1b\u202e"))
run("INTELLI_ROUTE_MULTI_STEP and INTELLI_ROUTE_ESCALATE (misspelt)", ["--model", "openai:auto"], env={"INTELLI_ROUTE_MULTI_STEP": "mine", "INTELLI_ROUTE_ESCALATE": "mine"})
run("null in the file", ["--model", "openai:auto"], file='{"default":null}')
print("\n---- a run that fails twice and escalates")
esc = lambda last: (lambda b, n: ok(BAD) if n <= 2 else last(b, n))
p, a, r = run("the escalated name does not exist (404)", ["--model", "openai:auto"], esc(lambda b, n: err(404, "The model does not exist") if "sol" in b["model"] else ok(DONE)))
p, a, r = run("thinking uses up the limit at effort high", ["--model", "openai:auto"], esc(lambda b, n: ok("", "length", b.get("max_completion_tokens", 0)) if b.get("reasoning_effort") == "high" else ok(DONE)))
p, a, r = run("control: same, no routing", ["--model", "openai:gpt-6-luna"], esc(lambda b, n: ok(DONE)))
print("\n---- a server that does not take reasoning_effort")
def refuse(status, msg): return lambda b, n: err(status, msg) if "reasoning_effort" in b else ok(BAD)
for st, msg in ((400, "Unrecognized request argument supplied: reasoning_effort"), (422, "body.reasoning_effort: Extra inputs are not permitted"), (400, "Unsupported parameter: 'reasoning.effort'"), (400, "reasoning is not supported by this model")):
    p, a, r = run(f"{st} {msg}", ["--model", "openai:auto", "--max-steps", "5"], refuse(st, msg))
    print("   audit:", [(x["effort"]) for x in (json.loads(l).get("entry", json.loads(l)).get("model_call") for l in a.splitlines()) if x])
p, a, r = run("documented override gpt-4o-mini (not a reasoning name)", ["--model", "openai:auto"], env={"INTELLI_ROUTE_DEFAULT": "gpt-4o-mini"})
print("   audit:", [l for l in a.splitlines() if "model_call" in l])
print("   task or answer in model_call lines:", any(CANARY in l for l in a.splitlines() if "model_call" in l))
