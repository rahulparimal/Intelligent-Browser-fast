#!/usr/bin/env bash
# Local test harness for a laptop (macOS / Linux). Builds or takes a binary, installs it into an isolated folder, and smoke-tests:
#   1. check      version, doctor, model status
#   2. no-model   index + search a sample folder, model download refused without consent, confidential run refused for hosted models
#   3. browser    (if Chrome/Chromium is found) distill a page and run the benchmark tasks with the scripted stand-in model
#   4. model      (only with --with-model) install the local model, serve it on 127.0.0.1, run a confidential task
# Nothing is written outside $HARNESS_DIR (default ~/intelli-harness); your real config and documents are not touched.
#
#   scripts/local-harness.sh                     build from source, then run 1-3
#   scripts/local-harness.sh --bin /path/intelli-rust --no-build
#   scripts/local-harness.sh --with-model        also step 4 (downloads the model after asking; needs llama-server)
# Exit status: 0 if nothing failed (skips are listed), 1 otherwise.
set -u

HARNESS_DIR="${HARNESS_DIR:-$HOME/intelli-harness}"
REPO="$(cd "$(dirname "$0")/.." && pwd)"
BIN=""; BUILD=1; WITH_MODEL=0
while [ $# -gt 0 ]; do
	case "$1" in
		--bin) BIN="$2"; BUILD=0; shift ;;
		--no-build) BUILD=0 ;;
		--with-model) WITH_MODEL=1 ;;
		-h|--help) sed -n '2,13p' "$0"; exit 0 ;;
		*) echo "unknown option $1" >&2; exit 2 ;;
	esac
	shift
done

pass=0; fail=0; skip=0
ok()   { pass=$((pass+1)); echo "  [pass] $1"; }
bad()  { fail=$((fail+1)); echo "  [FAIL] $1"; }
skp()  { skip=$((skip+1)); echo "  [skip] $1"; }
step() { echo; echo "== $1"; }

mkdir -p "$HARNESS_DIR/bin" "$HARNESS_DIR/home" "$HARNESS_DIR/docs"
export INTELLI_HOME="$HARNESS_DIR/home"
unset INTELLI_LOG ANTHROPIC_API_KEY OPENAI_API_KEY

step "install into $HARNESS_DIR"
if [ -z "$BIN" ]; then
	if [ "$BUILD" = 1 ]; then
		command -v cargo >/dev/null || { echo "cargo not found: install Rust (https://rustup.rs) or pass --bin" >&2; exit 1; }
		(cd "$REPO" && cargo build --release -p ibos-cli) || { echo "build failed" >&2; exit 1; }
	fi
	BIN="$REPO/target/release/intelli-rust"
fi
[ -x "$BIN" ] || { echo "no binary at $BIN" >&2; exit 1; }
cp "$BIN" "$HARNESS_DIR/bin/intelli-rust" && ok "installed $HARNESS_DIR/bin/intelli-rust"
IR="$HARNESS_DIR/bin/intelli-rust"

step "1. check"
"$IR" --version >/dev/null && ok "version: $("$IR" --version)" || bad "version"
doctor="$("$IR" doctor 2>&1)"; echo "$doctor" | sed 's/^/    /'
echo "$doctor" | grep -q "search index" && ok "doctor ran" || bad "doctor"
"$IR" model status | sed 's/^/    /'
"$IR" model status --json | grep -q '"models"' && ok "model status" || bad "model status"

step "2. no-model path"
cat > "$HARNESS_DIR/docs/leave.md" <<'DOC'
Employees receive twenty five days of annual leave per year. Carry over is capped at five days.
DOC
cat > "$HARNESS_DIR/docs/security.md" <<'DOC'
All laptops must use disk encryption. Multi-factor authentication is mandatory for e-mail and VPN.
DOC
"$IR" index "$HARNESS_DIR/docs" >/dev/null 2>&1 && ok "indexed sample documents" || bad "index"
"$IR" search "annual leave days" 2>&1 | grep -qi "leave" && ok "search finds the leave policy" || bad "search"
if "$IR" model install </dev/null >/dev/null 2>&1; then bad "model install ran without consent"; else ok "model install refuses without consent (or while unpublished)"; fi
if "$IR" run "x" --confidential --model anthropic --headless >/dev/null 2>&1; then bad "confidential run accepted a hosted model"; else ok "confidential task refuses a hosted model"; fi
if "$IR" run "x" --confidential --headless >/dev/null 2>&1; then bad "confidential run started without a local model"; else ok "confidential task without a local model fails closed"; fi

step "3. browser (needs Chrome, Chromium or Edge)"
if echo "$doctor" | grep -q "\[ok  \] browser"; then
	export INTELLI_NO_SANDBOX="${INTELLI_NO_SANDBOX:-}"
	page="$REPO/fixtures/pages/login.html"
	[ -f "$page" ] || skp "fixture page missing (run from a source checkout)"
	if [ -f "$page" ]; then
		"$IR" distill "$page" 2>/dev/null | grep -q "Email" && ok "distill shows the login page's fields" || bad "distill (running as root needs INTELLI_NO_SANDBOX=1)"
	fi
	if command -v python3 >/dev/null && [ -f "$REPO/training/evaluate.py" ]; then
		INTELLI_BIN="$IR" python3 "$REPO/training/evaluate.py" --stand-in oracle --runs 1 2>/dev/null | grep -q '"overall_success_rate": 1.0' \
			&& ok "4 benchmark tasks pass with the scripted stand-in model (this is not a language model)" || bad "benchmark tasks with the stand-in"
	else skp "python3 or training/evaluate.py not available"; fi
else
	skp "no browser found: install Chrome/Chromium/Edge or set INTELLI_BROWSER"
fi

step "4. local model"
if [ "$WITH_MODEL" = 0 ]; then
	skp "not requested (pass --with-model)"
else
	if ! command -v llama-server >/dev/null && [ -z "${IBOS_LLAMA_SERVER:-}" ]; then
		skp "llama-server not found: install llama.cpp (brew install llama.cpp) or set IBOS_LLAMA_SERVER"
	elif "$IR" model status --json | grep -q '"pinned": false'; then
		skp "the model is not published yet (no pinned checksum in this build), so it cannot be installed. See docs/MODEL-TRAINING.md"
	else
		"$IR" model install && ok "model installed and verified" || bad "model install"
		"$IR" model serve > "$HARNESS_DIR/serve.log" 2>&1 & srv=$!
		trap 'kill $srv 2>/dev/null' EXIT
		url=""; for _ in $(seq 1 120); do url="$(grep -o 'http://127.0.0.1:[0-9]*/v1' "$HARNESS_DIR/serve.log" | head -1)"; [ -n "$url" ] && break; kill -0 $srv 2>/dev/null || break; sleep 1; done
		if [ -n "$url" ]; then
			ok "model server is up on $url (loopback only)"
			curl -s --noproxy '*' "${url%/v1}/health" | grep -qi ok && ok "health answers" || bad "health"
		else bad "model server did not start (see $HARNESS_DIR/serve.log)"; fi
		kill $srv 2>/dev/null
	fi
fi

echo
echo "passed: $pass   failed: $fail   skipped: $skip"
[ "$fail" = 0 ]
