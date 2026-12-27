"""Tests for the training scripts. Standard library only; run from the repository root: `python3 training/tests/test_training.py`."""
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
        real_eval.write_text(json.dumps({"model_kind": "endpoint"}))
        publish.publish(self.manifest, tuned, self.gguf, "https://x/y", real_eval)
        self.assertEqual(common.MANIFEST.read_text(), real, "the repository's manifest must not have been touched")


if __name__ == "__main__":
    unittest.main()
