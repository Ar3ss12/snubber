# scripts/check_test_count.ps1
# Suite health gate (Windows flavor): the test run that actually happened must
# be green, the parsed counts must clear a floor, and the README must not turn
# them into a public number.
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
# "cargo test" output is parsed instead (CI reuses target/test-suite.log).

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
}

if (-not (Test-Path $Log)) {
    Write-Host "FAIL: test log not found: $Log"
    exit 1
}

# Only "test result:" lines count. "ignored" and "filtered out" are excluded,
# so a suspiciously small sum means the parse broke, not that the suite shrank.
$Passed = 0; $Failed = 0; $Ignored = 0; $Runs = 0
foreach ($Line in Get-Content $Log) {
    if ($Line -match '^test result:\s+(?:ok|FAILED)\.\s+(\d+) passed;\s+(\d+) failed;\s+(\d+) ignored') {
        $Passed += [int]$Matches[1]
        $Failed += [int]$Matches[2]
        $Ignored += [int]$Matches[3]
        $Runs++
    }
}

if ($Cleanup) { Remove-Item $Log -ErrorAction SilentlyContinue }

if ($Runs -eq 0) {
    Write-Host "FAIL: no 'test result:' lines in $Log"
    exit 1
}

# A positive floor turns parse regressions and empty runs into failures. The
# floor tracks the current suite instead of the old 300: a "cfg" slip that
# silently drops a third of the tests must fail, not clear a bar set when the
# suite was smaller.
$Floor = 700
# "cargo test" counts ignored native lanes and ignored doctests. Seven are
# observed (six release/storm lanes plus one ignored doctest); a rising count
# means a test quietly stopped running on the default path.
$IgnoredCeiling = 8

if ($Passed -lt $Floor) {
    Write-Host "FAIL: only $Passed passed tests parsed from $Runs result lines (floor $Floor)"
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

Write-Host "passed=$Passed failed=0 ignored=$Ignored runs=$Runs"
Write-Host "OK: suite green and the README publishes no test count"
exit 0
