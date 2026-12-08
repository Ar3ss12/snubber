# scripts/release_gate_verdict.ps1
# Decide whether a compile-gate log allows the release to continue
# (Windows flavor; parity with scripts/release_gate_verdict.sh).
#
# Usage: powershell -File scripts/release_gate_verdict.ps1 <gate-log> <gate-exit-code>
#
# Exit 0 = continue (at most one tolerated WARN), 1 = stop the release.
#
# A real failure is any gate line carrying the "FAIL:" or "FAIL (" token
# (the progress prefix shares the line), or the final "N invariant check(s)
# FAILED." verdict. Both per-gate forms must be matched: when a gate is
# SKIPPED the script exits before printing the failure tally, so
# "FAIL (missing ...)" plus a tolerated SKIP used to sail through as WARN.
# The only tolerated SKIP is a local missing "cargo-semver-checks" (Gate 6);
# any other SKIP stops the release.
#
# The FAIL scan is CASE-SENSITIVE on purpose: the semver summary line
# ("2 major and 0 minor checks failed") is not a gate failure.

param(
    [Parameter(Mandatory = $true)][string]$Log,
    [Parameter(Mandatory = $true)][int]$GatesExit
)

$ErrorActionPreference = "Continue"

if (-not (Test-Path $Log)) {
    Write-Host "FAIL: gate log not found: $Log" -ForegroundColor Red
    exit 1
}

$Text = Get-Content $Log -Raw

# Per-gate failures share their line with the "[n/7] ..." progress prefix
# ("[1/7] Auditing unsafe code veto... FAIL (missing ...)"), so anchor on the
# FAIL token, not on column 0.
$Fails = @(
    Select-String -Path $Log -CaseSensitive -Pattern '(^|[^_A-Za-z0-9])FAIL([:( ]|$)|FAILED\.?$'
)
if ($Fails.Count -gt 0) {
    $Fails | ForEach-Object { Write-Host $_.Line }
    Write-Host "FAIL: compile gates reported a real failure (log: $Log)" -ForegroundColor Red
    exit 1
}

$Skips = @(
    Select-String -Path $Log -CaseSensitive -Pattern 'SKIP \('
)
if ($Skips.Count -gt 0) {
    $Bad = @($Skips | Where-Object { $_.Line -notmatch 'SKIP \(cargo-semver-checks not installed\)' })
    if ($Bad.Count -gt 0) {
        $Bad | ForEach-Object { Write-Host $_.Line }
        Write-Host "FAIL: unexpected SKIP in compile gates; only 'SKIP (cargo-semver-checks not installed)' is tolerated (log: $Log)" -ForegroundColor Red
        exit 1
    }
    if ($GatesExit -eq 0) {
        $Skips | ForEach-Object { Write-Host $_.Line }
        Write-Host "FAIL: compile gates exited 0 while reporting a SKIP -- reduced coverage is not a pass (log: $Log)" -ForegroundColor Red
        exit 1
    }
    if ($Text -notmatch 'audit NOT complete') {
        Get-Content $Log -Tail 20 | ForEach-Object { Write-Host $_ }
        Write-Host "FAIL: compile gates exited $GatesExit after a SKIP without reaching a final verdict (aborted mid-run? log: $Log)" -ForegroundColor Red
        exit 1
    }
    $Count = @($Skips | Where-Object { $_.Line -match 'SKIP \(cargo-semver-checks not installed\)' }).Count
    Write-Host "WARN: $Count tolerated gate SKIP line(s): cargo-semver-checks missing locally; CI runs it with teeth."
    exit 0
}

if ($GatesExit -ne 0) {
    Get-Content $Log -Tail 20 | ForEach-Object { Write-Host $_ }
    Write-Host "FAIL: compile gates exited $GatesExit without a tolerated SKIP (log: $Log)" -ForegroundColor Red
    exit 1
}

exit 0
