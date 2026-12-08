# scripts/check_release_tag.ps1
# Release identity gate (Windows flavor): the crate version in Cargo.toml must
# be consistent with the latest git tag and documented in CHANGELOG.md.
#
# Rules (parity with scripts/check_release_tag.sh):
#   version == tag                       -> OK
#   version  > tag, documented + marked
#     Unreleased in CHANGELOG            -> OK
#   version  > tag, documented + dated   -> WARN (released but not tagged;
#                                           tag only on explicit release order)
#   version  > tag, NOT documented       -> FAIL
#   version  < tag                       -> FAIL (manifest behind the tag)
#   no tag reachable                     -> FAIL in CI, SKIP locally
#
# Exit codes: 0 = consistent or documented-ahead (WARN), 1 = drift,
#             2 = gate misconfiguration (no usable baseline).
#
# Tags are never created here: reporting the drift is the gate's job.

param([string]$Baseline = "")

$ErrorActionPreference = "Stop"
$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Definition
$RepoRoot = Resolve-Path (Join-Path $ScriptDir "..")
$CiFlag = if ($env:CI) { $env:CI.ToLowerInvariant() } else { "" }
$InCi = ($CiFlag -eq "true" -or $CiFlag -eq "1")

$CargoToml = Join-Path $RepoRoot "Cargo.toml"
$Changelog = Join-Path $RepoRoot "CHANGELOG.md"

$Version = ""
if (Test-Path $CargoToml) {
    $Hit = Select-String -Path $CargoToml -Pattern '^version\s*=\s*"(.+)"' | Select-Object -First 1
    if ($Hit) { $Version = $Hit.Matches[0].Groups[1].Value }
}
if (-not $Version) {
    Write-Host "[RELEASE] FAIL: cannot read version from Cargo.toml"
    exit 1
}

$Tag = $Baseline
if (-not $Tag) {
    # PS 5.1 wraps native stderr in ErrorRecords: under Stop, a tag-less
    # "git describe" writing to stderr would kill the script.
    $PrevEap = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    $Tag = (& git -C "$RepoRoot" describe --tags --abbrev=0 2>$null)
    $ErrorActionPreference = $PrevEap
    if (-not $Tag) { $Tag = "" }
}

if (-not $Tag) {
    if ($InCi) {
        Write-Host "[RELEASE] FAIL: no git tag reachable (CI checkout must use fetch-depth: 0)"
        exit 2
    }
    Write-Host "[RELEASE] SKIP: no git tag in this clone (version $Version unchecked locally)"
    exit 0
}

if ("v$Version" -eq $Tag) {
    Write-Host "[RELEASE] OK: Cargo.toml $Version matches tag $Tag"
    exit 0
}

$TagVersion = $Tag.TrimStart('v')
if ($Version -eq $TagVersion) {
    Write-Host "[RELEASE] FAIL: tag $Tag has a non-canonical form (expected v$Version)"
    exit 1
}

# A manifest behind the tag means users install a version older than the
# release the repository advertises.
$Behind = $false
try {
    $Behind = ([version]$Version -lt [version]$TagVersion)
} catch {
    $Behind = ($Version -lt $TagVersion)
}
if ($Behind) {
    Write-Host "[RELEASE] FAIL: Cargo.toml $Version is older than tag $Tag"
    exit 1
}

if (-not (Test-Path $Changelog)) {
    Write-Host "[RELEASE] FAIL: Cargo.toml $Version is ahead of $Tag and CHANGELOG.md is missing"
    exit 1
}

$Lines = Get-Content $Changelog
$SectionIndex = -1
for ($i = 0; $i -lt $Lines.Count; $i++) {
    if ($Lines[$i] -match ("^##\s*\[?" + [regex]::Escape($Version) + "\]?(\s|$)")) { $SectionIndex = $i; break }
}
if ($SectionIndex -lt 0) {
    Write-Host "[RELEASE] FAIL: Cargo.toml $Version is ahead of $Tag but CHANGELOG.md has no $Version section"
    exit 1
}
$SectionLine = $Lines[$SectionIndex]

# "Marked Unreleased" means the section line itself says so, or an
# "## Unreleased" heading sits ABOVE this version's section with no other
# section heading between the two.
$Marked = $false
if ($SectionLine -match '(?i)unreleased') {
    $Marked = $true
} else {
    $UnreleasedIndex = -1
    for ($i = 0; $i -lt $SectionIndex; $i++) {
        if ($Lines[$i] -match '(?i)^##\s*(\[unreleased\]|unreleased)') { $UnreleasedIndex = $i; break }
    }
    if ($UnreleasedIndex -ge 0) {
        $Between = $Lines[($UnreleasedIndex + 1)..($SectionIndex - 1)]
        $Blocked = $false
        if ($Between) { foreach ($b in $Between) { if ($b -match '^## ') { $Blocked = $true } } }
        if (-not $Blocked) { $Marked = $true }
    }
}

if ($Marked) {
    Write-Host "[RELEASE] OK: Cargo.toml $Version is ahead of $Tag and marked Unreleased in CHANGELOG"
    exit 0
}

Write-Host "[RELEASE] WARN: Cargo.toml $Version is ahead of the latest tag $Tag (documented in CHANGELOG, not tagged)"
Write-Host "          Tag on explicit release order; semver gates diff against $Tag meanwhile."
exit 0
