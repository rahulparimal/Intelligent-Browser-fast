<#
Local test harness for a Windows laptop. Same steps as local-harness.sh, in an isolated folder ($env:HARNESS_DIR, default
~\intelli-harness); your real config and documents are not touched.
  1 check    2 no-model path    3 browser (if Edge/Chrome is found)    4 local model (only with -WithModel)
  .\scripts\local-harness.ps1                  build from source, then run 1-3
  .\scripts\local-harness.ps1 -Bin C:\path\intelli-rust.exe
  .\scripts\local-harness.ps1 -WithModel       also step 4 (asks before downloading; needs llama-server)
NOT TESTED ON WINDOWS: written alongside local-harness.sh, which has been run on Linux only.
#>
param([string]$Bin = "", [switch]$WithModel)
$ErrorActionPreference = "Continue"
$Harness = if ($env:HARNESS_DIR) { $env:HARNESS_DIR } else { Join-Path $HOME "intelli-harness" }
$Repo = Split-Path -Parent $PSScriptRoot
$script:pass = 0; $script:fail = 0; $script:skip = 0
function Ok($m)   { $script:pass++; Write-Host "  [pass] $m" }
function Bad($m)  { $script:fail++; Write-Host "  [FAIL] $m" }
function Skp($m)  { $script:skip++; Write-Host "  [skip] $m" }
function Step($m) { Write-Host ""; Write-Host "== $m" }

New-Item -ItemType Directory -Force "$Harness\bin", "$Harness\home", "$Harness\docs" | Out-Null
$env:INTELLI_HOME = "$Harness\home"
Remove-Item Env:INTELLI_LOG, Env:ANTHROPIC_API_KEY, Env:OPENAI_API_KEY -ErrorAction SilentlyContinue

Step "install into $Harness"
if (-not $Bin) {
  if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) { Write-Error "cargo not found: install Rust (https://rustup.rs) or pass -Bin"; exit 1 }
  Push-Location $Repo; cargo build --release -p ibos-cli; $built = $LASTEXITCODE; Pop-Location
  if ($built -ne 0) { Write-Error "build failed"; exit 1 }
  $Bin = Join-Path $Repo "target\release\intelli-rust.exe"
}
if (-not (Test-Path $Bin)) { Write-Error "no binary at $Bin"; exit 1 }
Copy-Item $Bin "$Harness\bin\intelli-rust.exe" -Force; Ok "installed $Harness\bin\intelli-rust.exe"
$IR = "$Harness\bin\intelli-rust.exe"

Step "1. check"
$v = & $IR --version; if ($LASTEXITCODE -eq 0) { Ok "version: $v" } else { Bad "version" }
$doctor = (& $IR doctor 2>&1) -join "`n"; $doctor -split "`n" | ForEach-Object { "    $_" }
if ($doctor -match "search index") { Ok "doctor ran" } else { Bad "doctor" }
$st = (& $IR model status --json) -join "`n"; if ($st -match '"models"') { Ok "model status" } else { Bad "model status" }

Step "2. no-model path"
Set-Content "$Harness\docs\leave.md" "Employees receive twenty five days of annual leave per year. Carry over is capped at five days."
Set-Content "$Harness\docs\security.md" "All laptops must use disk encryption. Multi-factor authentication is mandatory for e-mail and VPN."
& $IR index "$Harness\docs" *> $null; if ($LASTEXITCODE -eq 0) { Ok "indexed sample documents" } else { Bad "index" }
if ((& $IR search "annual leave days" 2>&1) -match "leave") { Ok "search finds the leave policy" } else { Bad "search" }
# dummy keys: a refusal below must come from the confidentiality guard, not from "no key"
$env:ANTHROPIC_API_KEY = "sk-harness-dummy-not-a-key"; $env:OPENAI_API_KEY = "sk-harness-dummy-not-a-key"
$defaultPinned = [bool](($st | ConvertFrom-Json).models | Where-Object { $_.default -and $_.pinned })
if ($defaultPinned) {
  $o = (& $IR model install < $null 2>&1) -join "`n"
  if ($LASTEXITCODE -eq 0) { Bad "model install ran without consent" } elseif ($o -match "needs your consent") { Ok "model install refuses without consent" } else { Bad "model install refused for another reason: $o" }
} else { Skp "consent for model install: not testable while the default model has no pinned checksum (the refusal seen is 'no pinned checksum')" }
$o = (& $IR run "x" --confidential --model anthropic --headless 2>&1) -join "`n"
if ($LASTEXITCODE -eq 0) { Bad "confidential run accepted a hosted model" } elseif ($o -match "would send the task off this machine") { Ok "confidential task refuses a hosted model (with an API key set)" } else { Bad "refused for another reason: $o" }
$o = (& $IR run "x" --confidential --headless 2>&1) -join "`n"
if ($LASTEXITCODE -eq 0) { Bad "confidential run started without a local model" } elseif ($o -match "is not installed") { Ok "confidential task without a local model fails closed (and does not use the key)" } else { Bad "failed for another reason: $o" }

Step "3. browser (needs Edge, Chrome or Chromium)"
if ($doctor -match "\[ok  \] browser") {
  $page = Join-Path $Repo "fixtures\pages\login.html"
  if (Test-Path $page) { if ((& $IR distill $page 2>$null) -match "Email") { Ok "distill shows the login page's fields" } else { Bad "distill" } } else { Skp "fixture page missing (run from a source checkout)" }
  if ((Get-Command python -ErrorAction SilentlyContinue) -and (Test-Path "$Repo\training\evaluate.py")) {
    $env:INTELLI_BIN = $IR
    if ((& python "$Repo\training\evaluate.py" --stand-in oracle --runs 1 2>$null) -match '"overall_success_rate": 1.0') { Ok "4 benchmark tasks pass with the scripted stand-in model (not a language model)" } else { Bad "benchmark tasks with the stand-in" }
  } else { Skp "python or training\evaluate.py not available" }
} else { Skp "no browser found: install Edge/Chrome or set INTELLI_BROWSER" }

Step "4. local model"
if (-not $WithModel) { Skp "not requested (pass -WithModel)" }
elseif (-not (Get-Command llama-server -ErrorAction SilentlyContinue) -and -not $env:IBOS_LLAMA_SERVER) { Skp "llama-server not found: install llama.cpp (winget install llama.cpp) or set IBOS_LLAMA_SERVER" }
elseif (-not $defaultPinned) { Skp "the default model is not published yet (no pinned checksum in this build). See docs\MODEL-TRAINING.md" }
else {
  & $IR model install; if ($LASTEXITCODE -eq 0) { Ok "model installed and verified" } else { Bad "model install" }
  $p = Start-Process $IR -ArgumentList "model","serve" -RedirectStandardOutput "$Harness\serve.log" -RedirectStandardError "$Harness\serve.err" -PassThru -WindowStyle Hidden
  $url = $null
  1..120 | ForEach-Object { if (-not $url -and (Test-Path "$Harness\serve.log")) { $m = Select-String -Path "$Harness\serve.log" -Pattern 'http://127.0.0.1:\d+/v1' | Select-Object -First 1; if ($m) { $url = $m.Matches[0].Value } }; if (-not $url) { Start-Sleep 1 } }
  if ($url) { Ok "model server is up on $url (loopback only)" } else { Bad "model server did not start (see $Harness\serve.err)" }
  Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue
  $page = Join-Path $Repo "fixtures\pages\login.html"
  if ((Test-Path $page) -and ($doctor -match "\[ok  \] browser")) {
    $o = (& $IR run "open file://$page and say what the page title is" --confidential --headless --max-steps 5 2>&1) -join "`n"
    if ($o -match "confidential task: local model only") { Ok "confidential task ran with the local model (whether it solved the task is not judged here)" } else { Bad "confidential run with the model: $o" }
  } else { Skp "confidential run with the model: needs a browser and the fixture page" }
}

Write-Host ""; Write-Host "passed: $script:pass   failed: $script:fail   skipped: $script:skip"
if ($script:fail -gt 0) { exit 1 }
