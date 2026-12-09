# scripts/release.ps1
# One-shot gate sequence for everything that must be green before a tag is
# cut or a crate is published (Windows flavor; parity with
# scripts/release.sh).
#
# Steps (full run):
#   1. cargo fmt --check
#   2. clippy on all targets/features with -D warnings
#   3. cargo doc with -D warnings (the docs are a published surface)
#   4. full suite INCLUDING doctests + the count gate (one run)
#   5. architectural compile gates (+ the gate verdict)
#   6. release ignored lanes: pool storms + breaker churn, termination storm,
#      rollback wedge canary
#   7. release identity gate (Cargo.toml vs latest tag vs CHANGELOG.md)
#   8. cargo publish --dry-run
#
# Usage:
#   powershell -File scripts/release.ps1               # full sequence
#   powershell -File scripts/release.ps1 -Mode fast    # steps 1-5 only
#   powershell -File scripts/release.ps1 -Mode nopublish  # steps 1-7
#   powershell -File scripts/release.ps1 -Mode parity  # fingerprint only
#
# TEST_JOBS=2 caps the cargo parallelism (small-RAM box): the .sh flavor
# reads the same environment variable.
#
# Run the full sequence on a CLEAN tree: the dry-run step refuses a dirty
# package. Exit codes: 0 green, 1 a named step failed.
#
# The FINGERPRINT line below is the parity contract: the .sh and the .ps1
# flavor must publish the SAME line, or the two rule sets have drifted.

param([string]$Mode = "full")

$ErrorActionPreference = "Continue"
$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Definition
$RepoRoot = Resolve-Path (Join-Path $ScriptDir "..")
Set-Location $RepoRoot

$LogDir = Join-Path $RepoRoot "target\release-gate"
New-Item -ItemType Directory -Force -Path $LogDir | Out-Null

$Step = 0
$Total = 8
function Step([string]$title) {
    $script:Step++
    Write-Host ""
    Write-Host ("== {0}/{1} {2} ==" -f $script:Step, $Total, $title)
}
function Die([string]$msg) {
    Write-Host "FAIL: $msg" -ForegroundColor Red
    exit 1
}

# The parity fingerprint: the two flavors must print it identically.
Write-Host "PARITY: steps=fmt,clippy,doc,suite,count,gates,lanes,identity,dryrun lanes=3"
if ($Mode -eq "parity") { exit 0 }

if ($Mode -ne "full" -and $Mode -ne "fast" -and $Mode -ne "nopublish") {
    Write-Host "usage: release.ps1 [-Mode full|fast|nopublish|parity]" -ForegroundColor Red
    exit 2
}
if ($Mode -eq "fast") { $Total = 5 }
if ($Mode -eq "nopublish") { $Total = 7 }

# The small-RAM box needs a job cap (LNK1102 / error 1455 are environmental).
$Jobs = @()
if ($env:TEST_JOBS) { $Jobs = @("-j", $env:TEST_JOBS) }

# A green "0 passed" on an ignored lane means the lane never ran (a renamed
# test, a cfg'd-out module, a target-filter typo) -- a silent hole in the
# release gate. Require executed tests (passed + failed) > 0.
function Require-Executed([string]$log, [string]$lane, [int]$executed) {
    if ($executed -eq 0) {
        Die "ignored lane '$lane' executed 0 tests (log: $log)"
    }
    Write-Host "lane $lane : executed $executed test(s)"
}

Step "cargo fmt --check"
cargo fmt --check
if ($LASTEXITCODE -ne 0) { Die "formatting drift (run: cargo fmt)" }

Step "clippy (-D warnings, all targets/features)"
cargo clippy @Jobs --locked --all-targets --all-features -- -D warnings
if ($LASTEXITCODE -ne 0) { Die "clippy" }

Step "cargo doc (-D warnings)"
$env:RUSTDOCFLAGS = "-D warnings"
cargo doc --locked --no-deps --all-features
$DocExit = $LASTEXITCODE
Remove-Item Env:RUSTDOCFLAGS -ErrorAction SilentlyContinue
if ($DocExit -ne 0) { Die "cargo doc" }

Step "full suite + doctests + count gate"
$SuiteLog = Join-Path $LogDir "suite.log"
cargo test @Jobs --locked --all-features --color never 2>&1 | Out-File -Encoding utf8 $SuiteLog
if ($LASTEXITCODE -ne 0) {
    Get-Content $SuiteLog -Tail 40 | ForEach-Object { Write-Host $_ }
    Die "test suite (log: $SuiteLog)"
}
& powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $ScriptDir "check_test_count.ps1") $SuiteLog
if ($LASTEXITCODE -ne 0) { Die "count gate (log: $SuiteLog)" }

Step "architectural compile gates"
$GatesLog = Join-Path $LogDir "gates.log"
& powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $ScriptDir "check_compile_gates.ps1") 2>&1 | Out-File -Encoding utf8 $GatesLog
$GatesExit = $LASTEXITCODE
Get-Content $GatesLog -Tail 6 | ForEach-Object { Write-Host $_ }
& powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $ScriptDir "release_gate_verdict.ps1") $GatesLog $GatesExit
if ($LASTEXITCODE -ne 0) { Die "compile gates (log: $GatesLog)" }
$ParityLine = Select-String -Path $GatesLog -Pattern '^PARITY:' | Select-Object -Last 1
if (-not $ParityLine) { Die "compile gates printed no PARITY fingerprint (log: $GatesLog)" }

if ($Mode -eq "fast") {
    Write-Host ""
    Write-Host "FAST GATES GREEN (lanes, identity and publish dry-run skipped)"
    exit 0
}

Step "release ignored lanes"
$env:STRESS_TARGET_KILLS = if ($env:STRESS_TARGET_KILLS) { $env:STRESS_TARGET_KILLS } else { "50" }

# The lane ARGUMENTS must reach cargo. The parameter is NOT named `$args`:
# `$args` is the AUTOMATIC variable of a PowerShell function, and a splat of
# it expands to nothing -- so `cargo test --release` ran with no target
# filter and executed the WHOLE suite. The log then said "executed 874
# tests" and the lane looked green, while the stress lane never ran: a
# green gate that gates nothing. The lane log must NAME its target now.
function Run-Lane([string]$name, [string[]]$laneArgs, [string]$expect) {
    $log = Join-Path $LogDir ("lane_" + $name + ".log")
    cargo test @Jobs --locked --release @laneArgs 2>&1 | Out-File -Encoding utf8 $log
    if ($LASTEXITCODE -ne 0) {
        Get-Content $log -Tail 40 | ForEach-Object { Write-Host $_ }
        Die "release ignored lane $name failed (log: $log)"
    }
    $passed = 0; $failed = 0
    foreach ($line in Get-Content $log) {
        if ($line -match '^test result:\s+(?:ok|FAILED)\.\s+(\d+) passed;\s+(\d+) failed') {
            $passed += [int]$Matches[1]
            $failed += [int]$Matches[2]
        }
    }
    Require-Executed $log $name ($passed + $failed)
    # The lane must have RUN the target it names: "executed 874 tests" can
    # also mean the whole suite ran (a broken argument splat), and then the
    # stress lane never ran at all.
    foreach ($target in ($expect -split ',')) {
        if (-not (Select-String -Path $log -SimpleMatch -Pattern $target -Quiet)) {
            Die "ignored lane '$name' never ran '$target' (log: $log)"
        }
    }
}

Run-Lane "storms" @("--test", "supervisor_pool_stress", "--test", "supervisor_pool_stress_lease", "--test", "supervisor_pool_stress_mixed", "--test", "stress_breaker_churn", "--", "--ignored") "supervisor_pool_stress.rs,supervisor_pool_stress_lease.rs,supervisor_pool_stress_mixed.rs,stress_breaker_churn.rs"
Run-Lane "termination" @("--test", "supervisor_termination", "--", "--ignored") "supervisor_termination.rs"
Run-Lane "rollback" @("--test", "rollback_guardrails", "--", "--ignored") "rollback_guardrails.rs"

Step "release identity (Cargo.toml vs tag vs CHANGELOG)"
& powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $ScriptDir "check_release_tag.ps1")
if ($LASTEXITCODE -ne 0) { Die "release identity" }

if ($Mode -eq "nopublish") {
    Write-Host ""
    Write-Host "RELEASE GATES GREEN (publish dry-run skipped)"
    exit 0
}

Step "cargo publish --dry-run"
cargo publish --dry-run --locked
if ($LASTEXITCODE -ne 0) { Die "publish dry-run (dirty tree or package error)" }

Write-Host ""
Write-Host "RELEASE GATES GREEN"
Write-Host "Next, only on an explicit order: git tag -a vX.Y.Z -m ""..."", push the tag, cargo publish."
exit 0
