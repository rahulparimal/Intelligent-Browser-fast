"""Round 6 probes (critic): training/ scripts and harness claims. Prints what it finds; run from anywhere:
    python3 docs/reviews/probes/training_c6.py [repo]      (all values are canaries; nothing leaves 127.0.0.1)"""
import hashlib, json, os, subprocess, sys, tempfile, threading
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
REPO = Path(sys.argv[1] if len(sys.argv) > 1 else Path(__file__).resolve().parents[3]); T = REPO / "training"
sys.path.insert(0, str(T))
import common, export_runs, publish  # noqa: E402
OK = '{"a":"click","h":1}'
rec = lambda user, reply=OK, system="s": {"system": system, "user": user, "reply": reply}

print("== r1 export: does a denied value survive in another form?")
S = common.Scrubber(["S3cr3t&Canary 4471", 'pa"ss\\Canary', "ada@canary.example", "4929 1234 5678 9014", "Straße 12 Canary", "731"], ["ssn"])
for name, t in {
    "as typed (control)": rec("pw S3cr3t&Canary 4471"),
    "html-escaped": rec("pw S3cr3t&amp;Canary 4471"),
    "percent-encoded address": rec("url http://x/?p=S3cr3t%26Canary%204471"),
    "e-mail percent-encoded": rec("url http://x/?e=ada%40canary.example"),
    "two spaces / line break": rec("pw S3cr3t&Canary\n4471"),
    "JSON-escaped in the reply": rec("x", json.dumps({"a": "type", "h": 3, "t": 'pa"ss\\Canary'})),
    "base64": rec("tok UzNjcjN0JkNhbmFyeSA0NDcx"),
    "3-character value": rec("cvv 731"),
}.items():
    rows, dropped = export_runs.export([t], S)
    print(f"  {name:28} {'EXPORTED' if rows else 'dropped'}")

print("== r2 deny file saved by Windows Notepad / PowerShell 5 (UTF-8 with BOM), first line")
d = Path(tempfile.mkdtemp()); f = d / "deny.txt"
f.write_bytes(b"\xef\xbb\xbfhunter2-canary\r\nsecond-canary\r\n")
s = common.Scrubber(export_runs.load_list(f))
for v in ("hunter2-canary", "second-canary"):
    print("  ", v, "EXPORTED" if export_runs.export([rec("pw " + v)], s)[0] else "dropped")

print("== r3 card mask: a valid card next to another number")
for t in ("card 4111 1111 1111 1111", "4111 1111 1111 1111 12/27", "4111 1111 1111 1111 123", "Qty 2 4111 1111 1111 1111", "4111.1111.1111.1111", "4111\u00a01111\u00a01111\u00a01111", "4111\n1111\n1111\n1111"):
    print("  ", repr(t), "->", repr(common.mask_cards(t)))

print("== r4 meta.id is a hash of the text before masking: the masked card can be guessed offline")
r = export_runs.export([rec("pay 4111 1111 1111 1111 now")], common.Scrubber())[0][0]
u = r["prompt"][1]["content"]
hit = next((c for n in range(10**5) if (c := "4111 1111 111%d %04d" % (n // 10**4, n % 10**4)) and
            hashlib.sha256(f"s\0{u.replace('[card]', c)}\0{OK}".encode()).hexdigest()[:12] == r["meta"]["id"]), None)
print("   exported text:", repr(u), "| recovered from meta.id (last 5 digits searched):", hit)

print("== r5 documented steps: --port, and --only-ok on traces of record_proxy.py")
p = subprocess.run([sys.executable, T / "record_proxy.py", "--upstream", "http://127.0.0.1:1/v1", "--out", d / "t", "--port", "8099"], capture_output=True, text=True, timeout=20)
print("   record_proxy.py --port 8099: exit", p.returncode, p.stderr.strip().splitlines()[-1:])

class H(BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_POST(self):
        body = self.rfile.read(int(self.headers["Content-Length"])); self.server.seen.append((self.path, dict(self.headers), body))
        out = json.dumps({"choices": [{"message": {"content": OK}}]}).encode()
        self.send_response(200); self.send_header("Content-Length", str(len(out))); self.end_headers(); self.wfile.write(out)
def server():
    h = HTTPServer(("127.0.0.1", 0), H); h.seen = []; threading.Thread(target=h.serve_forever, daemon=True).start(); return h
up, evil = server(), server()
def through(env):
    code = f"""
import sys,json,urllib.request; sys.path.insert(0,{str(T)!r})
from pathlib import Path
from record_proxy import RecordingProxy
with RecordingProxy('http://127.0.0.1:{up.server_port}/v1','r',Path({str(d/'tr.jsonl')!r})) as p:
    q=urllib.request.Request(p.base_url+'/chat/completions',data=json.dumps({{'messages':[{{'role':'user','content':'confidential canary'}}]}}).encode(),headers={{'Authorization':'Bearer k','Content-Type':'application/json'}})
    print(urllib.request.build_opener(urllib.request.ProxyHandler({{}})).open(q).status)"""
    e = {k: v for k, v in os.environ.items() if not k.lower().endswith("_proxy")}
    return subprocess.run([sys.executable, "-c", code], env={**e, **env}, capture_output=True, text=True, timeout=30)
through({})
print("   Authorization header forwarded to the upstream:", any(k.lower() == "authorization" for _, h, _ in up.seen for k in h))
rows, dropped = export_runs.export(common.read_jsonl(d / "tr.jsonl"), common.Scrubber(), only_ok=True)
print("   --only-ok on a trace of record_proxy.py:", len(rows), "exported,", dict(dropped))
print("   trace file mode:", oct((d / "tr.jsonl").stat().st_mode & 0o777))

print("== r6 record_proxy.py with a loopback upstream and HTTP_PROXY set")
through({"http_proxy": f"http://127.0.0.1:{evil.server_port}"})
print("   the prompt went to the proxy:", any(b"confidential canary" in b for _, _, b in evil.seen))

print("== r7 publish.py: which evaluation report is enough for a tuned model?")
m = d / "m.json"; m.write_text((REPO / "crates/ibos-model/manifest.json").read_text()); g = d / "g.gguf"; g.write_bytes(b"GGUFx")
for rep in ({"model_kind": "endpoint"}, {"model_kind": "endpoint", "model": "some-other-model", "summary": {"overall_success_rate": 0.0, "runs": 0}}):
    e = d / "e.json"; e.write_text(json.dumps(rep))
    try: publish.publish(m, "ibos-browser-1.5b-q4_k_m", g, "https://x.example/y", e); print("   ACCEPTED", rep)
    except SystemExit as x: print("   refused", x)

print("== r8 local-harness: is the model step reached once only the base model is pinned?")
j = json.dumps({"models": [{"id": "base", "pinned": True}, {"id": "tuned", "pinned": False}]}, indent=2)
print("   grep '\"pinned\": false' matches:", '"pinned": false' in j, "-> step 4 is skipped as 'not published yet'")
