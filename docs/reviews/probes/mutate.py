"""Mutation check of the privacy and safety fixes of rounds 2 and 3 (successor of mut.py, for the code after the round 3 fixes).

Run it from a *separate checkout* (a git worktree), never from the working tree you are editing: it rewrites files under crates/ and
runs `git checkout -q crates` after every mutant.

    git worktree add ../mutwt HEAD && cd ../mutwt && CARGO_INCREMENTAL=0 CARGO_TARGET_DIR=<shared target> \
        python3 docs/reviews/probes/mutate.py [name-prefix ...]

Each mutant takes one fix out and runs the tests of the crates concerned. `caught` means a test failed; `SURVIVED` means the fix
could be taken out with every test passing. Expected: 48 caught, and `changed target: reason not cleaned` survives (that text never
holds page text, see C104 in critic-findings.csv). Look at the names of the failed tests too: `caught` by a test that has nothing to
do with the mutant is a flaky test, not a check. NOAPPLY means the text to mutate was not found (the script is out of date).
"""

import re
import subprocess
import sys

A = "crates/ibos-agent/src/agent.rs"
RD = "crates/ibos-agent/src/redact.rs"
P = "crates/ibos-cdp/src/page.rs"
V = "crates/ibos-vault/src/lib.rs"
L = "crates/ibos-vault/src/loose.rs"
O = "crates/ibos-ctx/src/observe.rs"
E = "crates/ibos-ctx/src/engine.rs"
R = "crates/ibos-retrieval/src/lib.rs"

ag = ["ibos-agent"]
agv = ["ibos-agent", "ibos-vault"]

M = [
    ("C88 dialog text kept to 200 characters in the page", [(P, "const MAX_DIALOG: usize = 8000;", "const MAX_DIALOG: usize = 200;")], agv + ["ibos-cdp"]),
    (
        "C88 dialogs not cleaned together",
        [(A, "let clean = self.red.pieces(Layer::Dialogs, &messages, used, false, Some(200));", "let clean: Vec<String> = messages.iter().map(|m| self.red.for_prompt(Layer::Dialogs, m, used, Some(200))).collect();")],
        ag,
    ),
    (
        "C88 dialog cut before it is cleaned",
        [(A, "let clean = self.red.pieces(Layer::Dialogs, &messages, used, false, Some(200));", "let clean: Vec<String> = messages.iter().map(|m| self.red.for_prompt(Layer::Dialogs, &m.chars().take(200).collect::<String>(), used, None)).collect();")],
        ag,
    ),
    ("C45 step text not cleaned", [(A, "let text = self.redact(Layer::StepText, &text, &used_labels);", "let text = text;")], ag),
    ("C45 final log text not cleaned", [(A, "log.outcome = self.red.for_log(Layer::StepLog, &outcome, Some(300));", "log.outcome = outcome.chars().take(300).collect();")], ag),
    ("C45 step and final", [(A, "let text = self.redact(Layer::StepText, &text, &used_labels);", "let text = text;"), (A, "log.outcome = self.red.for_log(Layer::StepLog, &outcome, Some(300));", "log.outcome = outcome.chars().take(300).collect();")], ag),
    ("C47 audit walk off", [(A, "self.guard.audit(step, &walk(entry, &|s| self.redact_all(Layer::Audit, s)));", "self.guard.audit(step, &walk(entry, &|s| s.to_owned()));")], ag),
    (
        "C47 refusal reason not cleaned",
        [(A, "                    let reason = self.redact(Layer::Denied, &reason, &used_labels);\n                    self.audit(n", "                    self.audit(n")],
        ag,
    ),
    (
        "C47 prepare error not cleaned",
        [(A, "                            let reason = self.redact(Layer::NotPrepared, &reason, &used_labels);\n                            self.audit(n", "                            self.audit(n")],
        ag,
    ),
    ("C47 fatal error text not cleaned", [(A, "self.redact(Layer::StopText, &e.to_string(), used)", "{ let _ = used; e.to_string() }")], ag),
    ("C47 lookup_full name not cleaned", [(A, ".map(|(_, e)| self.redact(Layer::Lookup, &format!(\"{} {}\", e.role, e.text), used))", ".map(|(_, e)| format!(\"{} {}\", e.role, e.text))")], ag),
    ("C47 queued name not cleaned", [(A, "let now = self.redact(Layer::TargetName, &now, &used_labels);", "let now = now;")], ag),
    ("C48 distiller hook off", [(A, "DistillOptions { redact, ..base.clone() }", "{ let _ = redact; base.clone() }")], ag),
    ("C50 across elements off in the step", [(A, "                    redact_across(&v, &mut dist.snapshot);\n", "                    let _ = v;\n")], ag),
    ("C50 across elements off in more", [(A, "        if let Some(r) = self.redactor_for(Layer::MoreAcross, used) {\n            redact_across(&r, &mut full.snapshot);\n        }\n        let query", "        let query")], ag),
    ("C50 across elements off in lookup", [(A, "        if let Some(r) = self.redactor_for(Layer::LookupAcross, used) {\n            redact_across(&r, &mut full.snapshot);\n        }\n        // the name", "        // the name")], ag),
    ("C52 history rewrite off", [(E, "self.history.map_text(f);", "let _ = f;")], ag + ["ibos-ctx"]),
    ("C53 task not cleaned for the log", [(A, "let description = self.redact_all(Layer::ActionText, &action.describe());", "let description = action.describe();")], ag),
    ("C100 task not cleaned for the prompt", [(A, "let redacted_task = self.red.for_prompt(Layer::Task, task, &std::collections::HashSet::new(), None);", "let redacted_task = task.to_owned();")], ag),
    ("action text not cleaned", [(A, "log.action = self.redact_all(Layer::ActionText, &action.describe());", "log.action = action.describe();")], ag),
    ("note of more not cleaned", [(A, "*n = self.redact(Layer::Note, n, &used_labels);", "let _ = &n;")], ag),
    ("page text not cleaned", [(A, "                            e.text = v.apply(&e.text);\n", "")], ag),
    ("page title not cleaned", [(A, "dist.snapshot.title = v.apply(&dist.snapshot.title);", "")], ag),
    ("changed target: reason not cleaned", [(A, "let why = self.redact(Layer::Refused, &refused.unwrap_or_default(), &used_labels);", "let why = refused.unwrap_or_default();")], ag),
    ("C51 base64 exact forms off", [(V, "    v.extend(loose::base64_forms(value));\n", "")], agv),
    ("C94 hex exact forms off", [(V, "        v.extend(loose::hex_forms(value));\n", "")], agv),
    ("C94 base64 inside a longer text off", [(V, "keys.extend(loose::base64_inside(&e.value).iter().filter_map(|d| loose::Key::new(d, &marker, 8)));", "")], agv),
    ("C94 hex loose off", [(V, "keys.extend(loose::hex_forms(&e.value).iter().filter_map(|d| loose::Key::new(d, &marker, 8)));", "")], agv),
    ("C93 halves off", [(V, "            keys.extend(part(0, n.div_ceil(2)));\n            keys.extend(part(n.div_ceil(2), n));\n", "")], agv),
    ("C94 swapped names off", [(V, "keys.extend(loose::swapped_name(&e.value).iter().filter_map(|d| loose::Key::new(d, &marker, 7)));", "")], agv),
    ("C94 date forms off", [(V, "keys.extend(loose::date_forms(&e.value).iter().filter_map(|d| loose::Key::new(d, &marker, 6)));", "")], agv),
    ("C94 dashes visible", [(L, "'+' | '-' | '\\u{ad}'", "'+' | '\\u{ad}'")], agv),
    ("C94 full width off", [(L, "if ('\\u{ff01}'..='\\u{ff5e}').contains(&c) {", "if false && ('\\u{ff01}'..='\\u{ff5e}').contains(&c) {")], agv),
    ("C94 json escapes off", [(L, "if c == '\\\\'\n            && b.get(i + 1)", "if false && b.get(i + 1)")], agv),
    ("C94 encoded twice off", [(L, "while q + 3 < b.len() && &b[q..q + 2] == b\"25\"", "while false && &b[q..q + 2] == b\"25\"")], agv),
    ("C94 dots in a number off", [(V, "b' ' | b'-' | b'.' => {}", "b' ' | b'-' => {}"), (V, "matches!(chars[j], ' ' | '-' | '.')", "matches!(chars[j], ' ' | '-')")], agv),
    ("C105 short numbers found in other spacings", [(V, "let short_number = e.value.len() < 8 && e.value.bytes().all(|b| b.is_ascii_digit());", "let short_number = false;")], agv),
    ("C105 parts of a match need letters or 3 characters", [(RD, "if !(letter || big) {", "if false && !(letter || big) {")], ag),
    ("C54 access check in passages off", [(R, "WHERE c.rowid IN ({marks}) AND {vis}", "WHERE c.rowid IN ({marks}) AND (1 OR {vis})")], ["ibos-retrieval", "ibos-server"]),
    ("C54 current_vectors off", [(R, "Some(ids) => Some(self.current_vectors(&ids)?)", "Some(ids) => Some(ids)")], ["ibos-retrieval", "ibos-server"]),
    ("C46 hit test off", [(P, "if verdict != \"ok\" {", "if false && verdict != \"ok\" {")], ag + ["ibos-cdp"]),
    ("C63/C90 target identity not compared", [(A, "Sameness::Different(why) => Err(refuse(&why)),", "Sameness::Different(_) => Ok(None),")], ag),
    ("C90 first action not checked", [(A, "match self.check_target(&action, &baseline).await {", "match Ok::<Option<String>, String>(None) {")], ag),
    ("C91 rewritten row passes", [(P, "if replaced(&self.text, &now.text) || (no_text && replaced(&self.values, &now.values)) {", "if false && (replaced(&self.text, &now.text) || (no_text && replaced(&self.values, &now.values))) {")], ag),
    ("C90 renamed target judged by old name", [(A, "Sameness::Renamed { .. } => Ok(Some(format!(\"{} {}\", now.role, now.name))),", "Sameness::Renamed { .. } => Ok(None),")], ag),
    ("C64 dialog does not end the batch", [(A, "dialog_shown = !dialog_note.is_empty();", "dialog_shown = false;")], ag),
    ("C108 dialog before a queued action not looked at", [(A, "if self.page.has_dialogs() {\n            pending.clear();", "if false && self.page.has_dialogs() {\n            pending.clear();")], ag),
    ("C67 begin_action off", [(P, "*self.baseline.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = now;", "let _ = now;")], ag + ["ibos-cdp"]),
    ("C62 imitation not quoted", [(O, "} else if imitates_the_view(&r.text) {", "} else if false && imitates_the_view(&r.text) {")], ag + ["ibos-ctx"]),
]

sel = sys.argv[1:]
for name, eds, crates in M:
    if sel and not any(name.startswith(s) for s in sel):
        continue
    subprocess.run(["git", "checkout", "-q", "crates"])
    bad = False
    for edit in eds:
        f, a, b = edit
        s = open(f).read()
        if s.count(a) == 0:
            print("NOAPPLY", name, f, a[:70], flush=True)
            bad = True
            break
        open(f, "w").write(s.replace(a, b))
    if bad:
        continue
    cmd = ["cargo", "test", "--no-fail-fast", "--lib", "--tests"] + sum([["-p", c] for c in crates], [])
    r = subprocess.run(cmd, capture_output=True, text=True)
    out = r.stdout + r.stderr
    if "could not compile" in out:
        print("NOCOMPILE", name, re.findall(r"error.*", out)[:3], flush=True)
        continue
    failed = sorted(set(re.findall(r"^test (\S+) \.\.\. FAILED", out, re.M)))
    n = sum(int(x) for x in re.findall(r"(\d+) passed", out))
    print(("caught  " if failed else "SURVIVED"), name, "|", n, "passed |", ", ".join(failed)[:200], flush=True)
subprocess.run(["git", "checkout", "-q", "crates"])
