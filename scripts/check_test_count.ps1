# scripts/check_test_count.ps1
# Suite health gate (Windows flavor): the test run that actually happened must
# be green, the suite must still hold its registered tests, and the README must
# not turn the count into a public number.
#
# THE COUNT COMES FROM "cargo test -- --list", NEVER FROM THE "test result:"
# LINES. A captured run can repeat a suite's summary: tests/rotation.rs printed
# its 13 tests three times in one run, so the "test result:" sum overcounted
# the suite by 26. The --list output enumerates the registered tests once, so it
# is the number the suite really has.
#
# The "tests-N passed" badge was removed on 2026-10-27 (owner's call): a test
# count is a CI-log fact, not a landing-page fact. This gate therefore guards
# the ABSENCE of a numeric test claim.
#
# Parity with scripts/check_test_count.sh: same floor, same ignored ceiling,
# same README claim patterns, same exit codes (0 green, 1 mismatch/parse
# error/claim found, 2 the test run failed).
#
# Usage:
#   powershell -File scripts/check_test_count.ps1 [logfile]
#
# With no argument the full suite runs; with a logfile the already captured
# "cargo test" output is checked for greenness instead (CI reuses
# target/test-suite.log).

param([string]$Log = "")

$ErrorActionPreference = "Continue"
$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Definition
$RepoRoot = Resolve-Path (Join-Path $ScriptDir "..")
$Readme = Join-Path $RepoRoot "README.md"

if (-not (Test-Path $Readme)) {
    Write-Host "FAIL: README not found: $Readme"
    exit 1
}

# No numeric test-count badge or prose claim may come back: a shields.io
# "tests-N passed" pill, or "N passing tests" style sentences.
$ClaimPatterns = @('tests-[0-9]+%20passed', 'badgen.*tests-[0-9]+', '[0-9]+ (passing|passed) tests')
foreach ($Pattern in $ClaimPatterns) {
    $Claim = Select-String -Path $Readme -Pattern $Pattern
    if ($Claim) {
        Write-Host "FAIL: README publishes a test count again -- the number belongs in CI logs:"
        $Claim | ForEach-Object { Write-Host $_.Line.Trim() }
        exit 1
    }
}

$Cleanup = $false
if (-not $Log) {
    $Log = Join-Path ([System.IO.Path]::GetTempPath()) ("snubber-count-" + [guid]::NewGuid().ToString("N") + ".log")
    $Cleanup = $true
    Write-Host "Running cargo test (log: $Log) ..."
    $Jobs = if ($env:TEST_JOBS) { @("-j", $env:TEST_JOBS) } else { @() }
    & cargo test --locked --all-features --color never @Jobs *>&1 | Out-File -Encoding utf8 $Log
    if ($LASTEXITCODE -ne 0) {
        Get-Content $Log -Tail 40
        Write-Host "FAIL: cargo test exited $LASTEXITCODE; the suite is not green"
        exit 2
    }
} else {
    # A captured log: the run that produced it has to have been green.
    if (-not (Test-Path $Log)) {
        Write-Host "FAIL: test log not found: $Log"
        exit 1
    }
    $Captured = Get-Content $Log
    if ($Captured -match 'test result: FAILED') {
        Write-Host "FAIL: the captured run in $Log has a FAILED suite"
        exit 2
    }
    if (-not ($Captured -match 'test result:')) {
        Write-Host "FAIL: no 'test result:' lines in $Log"
        exit 1
    }
}

if ($Cleanup) { Remove-Item $Log -ErrorAction SilentlyContinue }

# THE COUNT: the registered tests, enumerated once. Every listed test ends
# with ": test" -- the doc-tests included, under their own "Doc-tests" header.
Write-Host "Listing the suite (cargo test -- --list) ..."
$Listed = & cargo test --locked --all-features -- --list 2>&1
if ($LASTEXITCODE -ne 0) {
    Write-Host "FAIL: cargo test -- --list exited $LASTEXITCODE"
    exit 1
}
$Total = 0
foreach ($Line in $Listed) {
    if ($Line -match ': test$') { $Total++ }
}

Write-Host "Listing the ignored lanes (cargo test -- --list --ignored) ..."
$IgnoredList = & cargo test --locked --all-features -- --list --ignored 2>&1
if ($LASTEXITCODE -ne 0) {
    Write-Host "FAIL: cargo test -- --list --ignored exited $LASTEXITCODE"
    exit 1
}
$Ignored = 0
foreach ($Line in $IgnoredList) {
    if ($Line -match ': test$') { $Ignored++ }
}

if ($Total -eq 0) {
    Write-Host "FAIL: cargo test -- --list listed no tests"
    exit 1
}

# The green run already proved it: nothing failed.
$Failed = 0
$Passed = $Total - $Ignored

# A positive floor turns parse regressions and empty runs into failures. The
# floor tracks the current suite: the crate carries 963 registered tests
# (93 unit + 819 integration in 106 files + 51 doc-tests), 956 of them green
# and 7 ignored, so a cfg slip that drops more than 56 tests fails here
# instead of clearing a bar set when the suite was smaller. The PowerShell
# twin carries the SAME floor: two floors are two truths, and the weaker one
# wins.
$Floor = 900
# The ignored lanes are native release/storm lanes plus one ignored doctest;
# seven are observed, and a rising count means a test quietly stopped running
# on the default path.
$IgnoredCeiling = 8

if ($Passed -lt $Floor) {
    Write-Host "FAIL: only $Passed of $Total listed tests are green (floor $Floor)"
    exit 1
}
if ($Ignored -gt $IgnoredCeiling) {
    Write-Host "FAIL: $Ignored ignored tests (ceiling $IgnoredCeiling) -- a test silently left the default suite"
    exit 1
}
if ($Failed -ne 0) {
    Write-Host "FAIL: $Failed test(s) failed"
    exit 1
}

Write-Host "passed=$Passed failed=0 ignored=$Ignored listed=$Total"
Write-Host "OK: suite green and the README publishes no test count"
exit 0
