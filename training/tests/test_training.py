"""Tests for the training scripts. Standard library only; run from the repository root: `python3 training/tests/test_training.py`."""
import base64
import json
import py_compile
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(HERE))

import common  # noqa: E402
import export_runs  # noqa: E402
import publish  # noqa: E402
import train_sft  # noqa: E402


def run(*args, **kw):
    return subprocess.run([sys.executable, *map(str, args)], cwd=HERE, capture_output=True, text=True, **kw)


class Compile(unittest.TestCase):
    def test_every_script_compiles(self):
        for p in sorted(HERE.glob("*.py")) + sorted(HERE.glob("tests/*.py")):
            py_compile.compile(str(p), doraise=True)


class Privacy(unittest.TestCase):
    def rec(self, user, reply='{"a":"click","h":1}', system="sys"):
        return {"system": system, "user": user, "reply": reply}

    def test_placeholders_markers_values_and_labels_are_never_exported(self):
        s = common.Scrubber(deny_values=["hunter2-secret", "4929 1234 5678 9014"], deny_labels=["ssn", "bank.iban"])
        traces = [
            self.rec("fine page"),
            self.rec("note: {{private:work_email}}"),
            self.rec("x", reply='{"a":"type","h":3,"t":"{{private:shop.password}}"}'),
            self.rec("saw [private:iban] on the page"),
            self.rec("x", system="Private values: when a note ..."),
            self.rec("the password is Hunter2-Secret ok"),
            self.rec("card 4929-1234-5678-9014 here"),
            self.rec("label SSN is shown"),
            self.rec("use bank.iban now"),
        ]
        rows, dropped = export_runs.export(traces, s)
        self.assertEqual(len(rows), 1, dropped)
        self.assertEqual(dropped["private-marker"], 4)
        self.assertEqual(dropped["private-value"], 2)
        self.assertEqual(dropped["private-label"], 2)
        blob = json.dumps(rows).lower()
        for secret in ("private:", "hunter2", "4929", "ssn", "iban"):
            self.assertNotIn(secret, blob)

    def test_card_numbers_that_remain_are_masked_and_other_digits_are_not(self):
        rows, _ = export_runs.export([self.rec("pay 4111 1111 1111 1111 or order 1234567890123")], common.Scrubber())
        text = rows[0]["prompt"][1]["content"]
        self.assertIn("[card]", text)
        self.assertNotIn("4111", text)
        self.assertIn("1234567890123", text)  # fails Luhn: not a card

    def test_invalid_actions_and_duplicates_are_dropped(self):
        t = [self.rec("a"), self.rec("a"), self.rec("b", reply="click the button"), self.rec("c", reply='{"a":"fly"}'),
             self.rec("d", reply='[{"a":"click","h":1},{"a":"done","t":"x","ok":true}]')]
        rows, dropped = export_runs.export(t, common.Scrubber())
        self.assertEqual(len(rows), 2)
        self.assertEqual((dropped["duplicate"], dropped["not-a-valid-action"]), (1, 2))

    def test_failed_runs_can_be_excluded(self):
        t = [{**self.rec("a"), "ok": True}, {**self.rec("b"), "ok": False}, self.rec("c")]
        rows, _ = export_runs.export(t, common.Scrubber(), only_ok=True)
        self.assertEqual(len(rows), 1)

    def test_the_sample_set_scrubs_as_expected(self):
        rows, dropped = export_runs.export(common.read_jsonl(HERE / "sample" / "tiny_traces.jsonl"), common.Scrubber())
        self.assertEqual(len(rows), 5, dropped)
        self.assertEqual((dropped["private-marker"], dropped["not-a-valid-action"]), (1, 1))
        self.assertNotIn("4111", json.dumps(rows))


class Round6(unittest.TestCase):
    def rec(self, user, reply='{"a":"click","h":1}'):
        return {"system": "s", "user": user, "reply": reply}

    def test_c140_denied_values_are_found_in_other_encodings(self):
        s = common.Scrubber(["S3cr3t&Canary 4471", 'pa"ss\\Canary', "ada@canary.example"])
        for t in (self.rec("pw S3cr3t&amp;Canary 4471"), self.rec("u http://x/?p=S3cr3t%26Canary%204471"),
                  self.rec("e http://x/?e=ada%40canary.example"), self.rec("pw S3cr3t&Canary\n4471"),
                  self.rec("x", json.dumps({"a": "type", "h": 3, "t": 'pa"ss\\Canary'})),
                  self.rec("tok " + base64.b64encode(b"S3cr3t&Canary 4471").decode())):
            self.assertEqual(export_runs.export([t], s)[0], [], t)

    def test_c140_short_values_are_an_error_and_a_bom_does_not_hide_the_first_value(self):
        with self.assertRaises(SystemExit):
            common.Scrubber(["731"])
        with tempfile.TemporaryDirectory() as d:
            f = Path(d) / "deny.txt"
            f.write_bytes(b"\xef\xbb\xbfhunter2-canary\r\nsecond-canary\r\n")
            s = common.Scrubber(export_runs.load_list(f))
            for v in ("hunter2-canary", "second-canary"):
                self.assertEqual(export_runs.export([self.rec("pw " + v)], s)[0], [], v)

    def test_c141_a_card_next_to_another_number_or_with_other_separators_is_masked(self):
        for t in ("4111 1111 1111 1111 12/27", "4111 1111 1111 1111 123", "Qty 2 4111 1111 1111 1111", "4111.1111.1111.1111",
                  "4111\u00a01111\u00a01111\u00a01111", "4111\n1111\n1111\n1111", "4111-1111-1111-1111 cvv 737"):
            self.assertNotIn("4111", common.mask_cards(t), t)
        self.assertEqual(common.mask_cards("order 1234567890123 and 2 of 5"), "order 1234567890123 and 2 of 5")

    def test_c143_meta_id_is_of_the_masked_text(self):
        a = export_runs.export([self.rec("pay 4111 1111 1111 1111")], common.Scrubber())[0][0]
        b = export_runs.export([self.rec("pay 5500 0000 0000 0004")], common.Scrubber())[0][0]
        self.assertEqual(a["meta"]["id"], b["meta"]["id"])

    def test_c142_c144_record_proxy_ignores_env_proxies_forwards_the_key_and_writes_0600(self):
        import http.server
        import os
        import threading
        import urllib.request
        import record_proxy

        def server(seen):
            class H(http.server.BaseHTTPRequestHandler):
                def log_message(self, *a):
                    pass

                def do_POST(self):
                    seen.append((dict(self.headers), self.rfile.read(int(self.headers["Content-Length"]))))
                    out = json.dumps({"choices": [{"message": {"content": '{"a":"back"}'}}]}).encode()
                    self.send_response(200)
                    self.send_header("Content-Length", str(len(out)))
                    self.end_headers()
                    self.wfile.write(out)
            h = http.server.HTTPServer(("127.0.0.1", 0), H)
            threading.Thread(target=h.serve_forever, daemon=True).start()
            return h
        up_seen, evil_seen = [], []
        up, evil = server(up_seen), server(evil_seen)
        saved = {k: os.environ.get(k) for k in ("http_proxy", "HTTP_PROXY")}
        os.environ["http_proxy"] = os.environ["HTTP_PROXY"] = f"http://127.0.0.1:{evil.server_port}"
        try:
            with tempfile.TemporaryDirectory() as d:
                sink = Path(d) / "t.jsonl"
                with record_proxy.RecordingProxy(f"http://127.0.0.1:{up.server_port}/v1", "r", sink, api_key="k-1", ok=True) as p:
                    q = urllib.request.Request(p.base_url + "/chat/completions", headers={"Content-Type": "application/json"},
                                               data=json.dumps({"messages": [{"role": "user", "content": "canary"}]}).encode())
                    urllib.request.build_opener(urllib.request.ProxyHandler({})).open(q)
                self.assertEqual(len(evil_seen), 0, "the prompt went to the environment's proxy")
                self.assertEqual(up_seen[0][0].get("Authorization"), "Bearer k-1")
                self.assertEqual(sink.stat().st_mode & 0o777, 0o600)
                rows, _ = export_runs.export(common.read_jsonl(sink), common.Scrubber(), only_ok=True)
                self.assertEqual(len(rows), 1)
        finally:
            for k, v in saved.items():
                os.environ.pop(k, None) if v is None else os.environ.__setitem__(k, v)
            [(h.shutdown(), h.server_close()) for h in (up, evil)]

    def test_c142_record_proxy_does_not_follow_redirects(self):
        import record_proxy
        self.assertIsNone(record_proxy._NoRedirect().redirect_request(None, None, 307, "", {}, "http://evil/"))
        self.assertTrue(record_proxy.is_loopback("http://127.0.0.1:1/v1") and not record_proxy.is_loopback("https://api.example/v1"))

    def test_c144_record_proxy_accepts_port(self):
        r = subprocess.run([sys.executable, str(HERE / "record_proxy.py"), "--help"], capture_output=True, text=True)
        self.assertIn("--port", r.stdout)
        self.assertIn("--api-key-env", r.stdout)


class DryRunPipeline(unittest.TestCase):
    """The whole chain on the tiny fake dataset, with no GPU, no browser and no network."""

    def test_synthetic_export_train_merge_dry_runs(self):
        with tempfile.TemporaryDirectory() as d:
            d = Path(d)
            r = run("gen_synthetic.py", "--dry-run", "--out", d / "t.jsonl")
            self.assertEqual(r.returncode, 0, r.stderr)
            self.assertIn("hand-written, not recorded", r.stderr)
            r = run("export_runs.py", d / "t.jsonl", "--out", d / "sft.jsonl")
            self.assertEqual(r.returncode, 0, r.stderr)
            self.assertIn("wrote 5 examples", r.stderr)
            r = run("train_sft.py", "--config", "configs/sft_qwen2.5-1.5b.json", "--data", d / "sft.jsonl", "--dry-run")
            self.assertEqual(r.returncode, 0, r.stderr)
            self.assertIn("nothing was trained", r.stderr)
            r = run("merge_quantize.py", "--adapter", d / "a", "--out", d / "m.gguf", "--dry-run")
            self.assertEqual(r.returncode, 0, r.stderr)
            self.assertIn("llama-quantize", r.stderr)
            self.assertIn("Q4_K_M", r.stderr)
            self.assertIn("nothing was executed", r.stderr)
            self.assertFalse((d / "m.gguf").exists())

    def test_train_refuses_bad_data(self):
        cfg = json.loads((HERE / "configs" / "sft_qwen2.5-1.5b.json").read_text())
        good = {"prompt": [{"role": "user", "content": "x"}], "completion": [{"role": "assistant", "content": '{"a":"back"}'}]}
        self.assertEqual(train_sft.validate(cfg, [good]), [])
        bad_action = {**good, "completion": [{"role": "assistant", "content": "hi"}]}
        leaky = {**good, "prompt": [{"role": "user", "content": "{{private:x}}"}]}
        self.assertEqual(len(train_sft.validate(cfg, [bad_action, leaky])), 2)
        self.assertTrue(train_sft.validate(cfg, []))
        self.assertTrue(train_sft.validate({}, [good]))

    def test_evaluate_dry_run_launches_nothing(self):
        r = run("evaluate.py", "--dry-run")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("nothing launched", r.stderr)


class Publish(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.d = Path(self.tmp.name)
        self.manifest = self.d / "manifest.json"
        self.manifest.write_text(common.MANIFEST.read_text())
        self.gguf = self.d / "m.gguf"
        self.gguf.write_bytes(b"GGUF" + bytes(range(256)) * 10)

    def tearDown(self):
        self.tmp.cleanup()

    def report(self, mid, **over):
        import hashlib
        sys.path.insert(0, str(common.REPO / "bench"))
        import agent_bench
        r = {"model_kind": "endpoint", "model": mid, "gguf_sha256": hashlib.sha256(self.gguf.read_bytes()).hexdigest(),
             "summary": {"overall_success_rate": 0.5, "runs": 4, "tasks": {t: {"runs": 1} for t in agent_bench.TASKS}}}
        return {**r, **over}

    def test_c145_the_report_must_measure_this_file_and_model(self):
        tuned = "ibos-browser-1.5b-q4_k_m"
        e = self.d / "e.json"
        for bad in ({"model_kind": "endpoint"}, self.report(tuned, **{"model": "other"}), self.report(tuned, gguf_sha256="0" * 64),
                    self.report(tuned, summary={"overall_success_rate": 0.0, "runs": 0, "tasks": {}}),
                    self.report(tuned, summary={"overall_success_rate": 0.5, "runs": 1, "tasks": {"login": {"runs": 1}}})):
            e.write_text(json.dumps(bad))
            with self.assertRaises(SystemExit, msg=bad):
                publish.publish(self.manifest, tuned, self.gguf, "https://x/y", e)

    def test_writes_the_real_sha256_and_size(self):
        import hashlib
        e = publish.publish(self.manifest, "qwen2.5-1.5b-instruct-q4_k_m", self.gguf, "https://example.org/m.gguf", None)
        want = hashlib.sha256(self.gguf.read_bytes()).hexdigest()
        saved = json.loads(self.manifest.read_text())["models"][0]
        self.assertEqual((saved["sha256"], saved["size_bytes"], e["sha256"]), (want, self.gguf.stat().st_size, want))

    def test_refusals(self):
        real = common.MANIFEST.read_text()
        with self.assertRaises(SystemExit):  # unknown id
            publish.publish(self.manifest, "nope", self.gguf, "https://x/y", None)
        notgguf = self.d / "x.gguf"
        notgguf.write_bytes(b"not a model")
        with self.assertRaises(SystemExit):
            publish.publish(self.manifest, "qwen2.5-1.5b-instruct-q4_k_m", notgguf, "https://x/y", None)
        with self.assertRaises(SystemExit):  # plain http
            publish.publish(self.manifest, "qwen2.5-1.5b-instruct-q4_k_m", self.gguf, "http://x/y", None)
        tuned = "ibos-browser-1.5b-q4_k_m"
        with self.assertRaises(SystemExit):  # tuned model without an evaluation
            publish.publish(self.manifest, tuned, self.gguf, "https://x/y", None)
        stand_in = self.d / "e.json"
        stand_in.write_text(json.dumps({"model_kind": "oracle-stand-in"}))
        with self.assertRaises(SystemExit):  # an oracle is not a measurement of the model
            publish.publish(self.manifest, tuned, self.gguf, "https://x/y", stand_in)
        real_eval = self.d / "r.json"
        real_eval.write_text(json.dumps(self.report(tuned)))
        publish.publish(self.manifest, tuned, self.gguf, "https://x/y", real_eval)
        self.assertEqual(common.MANIFEST.read_text(), real, "the repository's manifest must not have been touched")


if __name__ == "__main__":
    unittest.main()
