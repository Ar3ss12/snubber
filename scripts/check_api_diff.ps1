# scripts/check_api_diff.ps1
# Public API semver gate. Compares the working tree against the latest
# reachable git tag with `cargo-semver-checks` when the tool is installed.
#
# Exit codes: 0 = clean or SKIP (tool/tag unavailable), 1 = breaking change,
# 2 = gate misconfiguration (no usable baseline, missing tool under CI, lock
# mutation), 3 = the verifier could not run (tool/toolchain error, not a
# verdict). Parity with check_api_diff.sh; Gate 6 names the class.

param([string]$Baseline = "")

$ErrorActionPreference = "Stop"
$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Definition
$RepoRoot = Resolve-Path "$ScriptDir\.."
# CI mode: GitHub Actions sets CI=true. A SKIP in a controlled
# environment means the workflow is misconfigured (missing tags or
# tooling) -- that must fail the run, not silently skip the gate.
# Strict parity with the .sh `in_ci`: only "true"/"1" count as CI.
$CiFlag = if ($env:CI) { $env:CI.ToLowerInvariant() } else { "" }
$InCi = ($CiFlag -eq "true" -or $CiFlag -eq "1")

# The api-breaks declaration describes the diff between the BASELINE (the
# release tag) and the working tree. That diff belongs to the CHANGELOG
# section NEWER than the baseline: the section under development
# ("## Unreleased", or a version section newer than the tag).
#
# Reading the section NAMED BY THE MANIFEST was wrong. The manifest still
# says 0.10.0, so the gate read the RELEASED 0.10.0 block -- a declaration of
# the 0.9.0 -> 0.10.0 diff -- and compared it against the 0.10.0 -> working
# tree diff. Two different diffs: every PENDING break read as undeclared and
# every PUBLISHED break read as stale, and the gate was red on a tree that
# broke nothing since the last release.
# Parity with check_api_diff.sh `declared_breaks_since`.
function Get-SectionVersion([string]$Header) {
    $Token = ($Header -split '\s+')[0]
    return $Token
}

# `Unreleased` is newer than every tag; a version section counts only when
# it is STRICTLY newer than the baseline (the baseline's own section
# describes the diff that is already IN the baseline).
function Test-VersionNewerThan([string]$Version, [string]$Baseline) {
    if ($Version -eq "Unreleased") { return $true }
    if ($Baseline -eq "Unreleased") { return $false }
    try {
        return ([version]$Version -gt [version]$Baseline)
    } catch {
        return $false
    }
}

function Get-DeclaredBreaks([string]$BaselineVersion) {
    $Changelog = Join-Path $RepoRoot "CHANGELOG.md"
    if (Test-Path $Changelog) {
        $Inside = $false
        $Block = $false
        $Tokens = @()
        # The opener is anchored at the start of the line: prose may mention
        # the marker inline, and an unanchored match would read the rest of
        # the section as tokens looking for a terminator.
        foreach ($Line in (Get-Content $Changelog)) {
            if ($Line -match '^##\s+(.+)$') {
                $Inside = Test-VersionNewerThan (Get-SectionVersion $Matches[1]) $BaselineVersion
                $Block = $false
                continue
            }
            if (-not $Inside) { continue }
            if (-not $Block) {
                if ($Line -match '^\s*<!--\s*api-breaks') { $Block = $true }
                continue
            }
            if ($Line -match '^\s*-->') { $Block = $false; continue }
            $Token = $Line.Trim()
            if ($Token -and -not $Token.StartsWith('#')) { $Tokens += $Token }
        }
        if ($Tokens.Count -gt 0) { return $Tokens }
    }
    # The local audit copy: the manifest of the version under development --
    # the SMALLEST version newer than the baseline (the owner prepares it
    # ahead of the release, so its version is not in Cargo.toml yet).
    $BreaksDir = Join-Path $RepoRoot "api-breaks"
    if (Test-Path $BreaksDir) {
        $Candidates = @(Get-ChildItem $BreaksDir -Filter "*.txt" | ForEach-Object {
            $V = $_.BaseName
            if ($V -match '^\d+\.\d+' -and (Test-VersionNewerThan $V $BaselineVersion)) { $V }
        } | Sort-Object { [version]$_ })
        if ($Candidates.Count -gt 0) {
            $BreaksFile = Join-Path $BreaksDir "$($Candidates[0]).txt"
            return @(Get-Content $BreaksFile |
                Where-Object { $_ -match '\S' -and $_ -notmatch '^\s*#' } |
                ForEach-Object { $_.Trim() })
        }
    }
    return @()
}

if (-not $Baseline) {
    # PS 5.1 wraps native stderr in ErrorRecords: under Stop, a
    # tag-less `git describe` writing to stderr would kill the script.
    $PrevEap = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    $Baseline = & git -C "$RepoRoot" describe --tags --abbrev=0 2>$null
    $GitExit = $LASTEXITCODE
    $ErrorActionPreference = $PrevEap
    if ($GitExit -ne 0) { $Baseline = "" }
}

Write-Host "[API] semver diff" -NoNewline
if (-not $Baseline) {
    if ($InCi) {
        Write-Host " FAIL (CI: no git tag baseline -- checkout must fetch tags and the repo must be tagged per release)" -ForegroundColor Red
        exit 2
    }
    if (Test-Path "$RepoRoot\.git\shallow") {
        Write-Host " SKIP (no git tag baseline; shallow clone -- run: git fetch --tags --unshallow)"
    } else {
        Write-Host " SKIP (no git tag baseline)"
    }
    exit 0
}

if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    if ($InCi) {
        Write-Host " FAIL (CI: cargo not installed -- workflow must install the toolchain)" -ForegroundColor Red
        exit 2
    }
    Write-Host " SKIP (cargo not installed)"
    exit 0
}
$PrevEap = $ErrorActionPreference
$ErrorActionPreference = "Continue"
& cargo semver-checks --version *> $null
$SemverExit = $LASTEXITCODE
$ErrorActionPreference = $PrevEap
if ($SemverExit -ne 0) {
    if ($InCi) {
        Write-Host " FAIL (CI: cargo-semver-checks missing -- workflow must install it)" -ForegroundColor Red
        exit 2
    }
    Write-Host " SKIP (cargo-semver-checks not installed; cargo install cargo-semver-checks)"
    exit 0
}

# A baseline pointing at HEAD diffs an empty range: the gate would PASS
# trivially unless the worktree is dirty. The one legitimate case is the
# RELEASE COMMIT itself -- the tag was just moved onto HEAD (that is what
# tagging a release means). There the meaningful diff is against the
# PREVIOUS tag; fall back to it instead of failing an honest release.
# Parity with check_api_diff.sh.
$PrevEap = $ErrorActionPreference
$ErrorActionPreference = "Continue"
$BaselineCommit = & git -C "$RepoRoot" rev-parse "${Baseline}^{commit}" 2>$null
$HeadCommit = & git -C "$RepoRoot" rev-parse HEAD 2>$null
$PreviousTag = ""
if ($BaselineCommit -and $BaselineCommit -eq $HeadCommit) {
    $PreviousTag = & git -C "$RepoRoot" describe --tags --abbrev=0 "${Baseline}^" 2>$null
}
$ErrorActionPreference = $PrevEap
if ($BaselineCommit -and $BaselineCommit -eq $HeadCommit) {
    if ($PreviousTag -and $PreviousTag -ne $Baseline) {
        Write-Host " note: $Baseline is HEAD (release commit) -- diffing against previous tag $PreviousTag"
        $Baseline = $PreviousTag
    } else {
        Write-Host " FAIL (baseline $Baseline is HEAD and no previous tag exists: committed-but-untagged API changes are invisible to this gate -- tag the release or pass an older baseline)" -ForegroundColor Red
        exit 2
    }
}

# The declaration channel is the CHANGELOG section NEWER than the baseline
# tag: the diff this gate measures is baseline -> working tree.
$BaselineVersion = $Baseline -replace '^v', ''
$DeclChannel = "the CHANGELOG.md section under development (newer than $BaselineVersion)"

$Crate = (Select-String -Path "$RepoRoot\Cargo.toml" -Pattern '^name\s*=\s*"(.+)"' |
    Select-Object -First 1).Matches[0].Groups[1].Value
# `--release-type auto` classifies a 0.x -> 0.y bump as MAJOR and then
# runs zero checks -- a vacuous green. Inside 0.x the compatible unit is
# the minor bump, so name it explicitly. Parity with check_api_diff.sh.
$CurrentVersion = (Select-String -Path "$RepoRoot\Cargo.toml" -Pattern '^version\s*=\s*"(.+)"' |
    Select-Object -First 1).Matches[0].Groups[1].Value
$ReleaseType = if ($CurrentVersion -like "0.*") { "minor" } else { "auto" }
Write-Host " baseline=$Baseline package=$Crate release-type=$ReleaseType"
Push-Location $RepoRoot
$SemverLog = [System.IO.Path]::GetTempFileName()
try {
    # cargo-semver-checks has no --locked flag: snapshot the lockfile and
    # fail if the tool rewrote it (the CI gate cannot see this otherwise).
    $LockPath = Join-Path $RepoRoot "Cargo.lock"
    $LockBefore = if (Test-Path $LockPath) { (Get-FileHash $LockPath -Algorithm SHA256).Hash } else { "" }
    $PrevEap = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    & cargo semver-checks check-release --baseline-rev $Baseline --package $Crate --release-type $ReleaseType 2>&1 |
        Tee-Object -FilePath $SemverLog
    $SemverExit = $LASTEXITCODE
    $ErrorActionPreference = $PrevEap
    $LockAfter = if (Test-Path $LockPath) { (Get-FileHash $LockPath -Algorithm SHA256).Hash } else { "" }
    # An empty hash means the lockfile vanished: `"" -eq ""` would hide any
    # rewrite. Parity with check_api_diff.sh.
    if (-not $LockBefore -or -not $LockAfter) {
        Write-Host " FAIL (could not hash Cargo.lock: it is missing -- lock mutation would be invisible)" -ForegroundColor Red
        exit 2
    }
    if ($LockBefore -ne $LockAfter) {
        Write-Host " FAIL (cargo-semver-checks rewrote Cargo.lock; restore it and pin the toolchain)" -ForegroundColor Red
        exit 2
    }
    if ($SemverExit -eq 0) { exit 0 }
    # 0.48.x exits 1 for both a violation and a tool error; 0.50+ split 100
    # (lint failure) from 101 (tool error). The `--- failure <lint>` heading
    # is printed by both generations, so it decides the legacy mixed case.
    $LogText = if (Test-Path $SemverLog) { [string](Get-Content $SemverLog -Raw) } else { "" }
    if ($SemverExit -eq 100 -or $LogText -match '(?m)^--- failure ') {
        # A 0.x minor bump MAY break, but only by declaration. Parity with
        # check_api_diff.sh: the CHANGELOG `<!-- api-breaks -->` block is the
        # published channel (CI can see it), api-breaks\<version>.txt a local
        # audit copy; an undeclared break is red, a stale entry is red, and
        # tests/doc_sync.rs ties each name to the CHANGELOG PROSE.
        # The local audit copy: the manifest of the version under development
        # -- the SMALLEST version newer than the baseline (the owner prepares
        # it ahead of the release, so its version is not in Cargo.toml yet).
        $LocalVersion = $CurrentVersion
        $BreaksDir = Join-Path $RepoRoot "api-breaks"
        if (Test-Path $BreaksDir) {
            $Candidates = @(Get-ChildItem $BreaksDir -Filter "*.txt" | ForEach-Object {
                $V = $_.BaseName
                if ($V -match '^\d+\.\d+' -and (Test-VersionNewerThan $V $BaselineVersion)) { $V }
            } | Sort-Object { [version]$_ })
            if ($Candidates.Count -gt 0) { $LocalVersion = $Candidates[0] }
        }
        $BreaksFile = Join-Path $RepoRoot "api-breaks\$LocalVersion.txt"
        # Every "Failed in:" entry counts, not only those whose item kind is a
        # bare lowercase word: a removed inherent method is printed as
        # `HandleWatch::leaks, previously in file ...` with no kind prefix, and
        # a new field of an exhaustively constructible struct arrives as
        # `field Snapshot.tape in <path>:<line>` with no "previously" clause.
        # A changed ARITY arrives in a fourth shape: `Type::method takes N
        # parameters in <path>:<line>, but now takes M parameters in ...`.
        $Reported = @($LogText -split "`r?`n" |
            ForEach-Object {
                if ($_ -match '^  (\S.*), previously in file .*$') {
                    ($Matches[1] -replace '^[a-z_]+ ', '')
                }
                elseif ($_ -match '^  (field \S+) in .*\.rs:[0-9]+$') {
                    ($Matches[1] -replace '^[a-z_]+ ', '')
                }
                elseif ($_ -match '^  (\S+) takes \d+ parameters in .*$') {
                    ($Matches[1] -replace '^[a-z_]+ ', '')
                }
            } |
            Where-Object { $_ } |
            Sort-Object -Unique)
        if ($Reported.Count -eq 0) {
            Write-Host " verdict: cargo-semver-checks reported a semver violation (exit $SemverExit) and no affected item could be parsed"
            exit 1
        }
        $Declared = @(Get-DeclaredBreaks $BaselineVersion)
        if ($Declared.Count -eq 0) {
            Write-Host " verdict: breaking change vs $Baseline with no declared breaks -- add the names below to the"
            Write-Host "         ``<!-- api-breaks ... -->`` block in $DeclChannel"
            if (Test-Path $BreaksFile) {
                Write-Host "         (api-breaks\$LocalVersion.txt exists but declares nothing)"
            }
            $Reported | ForEach-Object { Write-Host "   undeclared: $_" }
            exit 1
        }
        $Undeclared = $false
        foreach ($item in $Reported) {
            $hit = $false
            foreach ($token in $Declared) { if ($item.Contains($token)) { $hit = $true } }
            if (-not $hit) {
                Write-Host " FAIL (undeclared API break: $item -- add it to the <!-- api-breaks --> block in $DeclChannel)"
                $Undeclared = $true
            }
        }
        # A declared name is STALE only when the diff does not break it AND
        # the crate no longer HAS it. cargo-semver-checks has NO lint for a
        # changed return type and none for a changed public field type (the
        # class api_surface owns), and a RENAME is declared on BOTH sides --
        # the new name is not a removal. Flagging those made the gate red on a
        # CORRECT declaration, so a name that is still IN THE SOURCE counts as
        # live. A name that is neither reported nor in the source is the stale
        # one: the item is gone and nothing broke.
        $SrcText = ""
        $SrcDir = Join-Path $RepoRoot "src"
        if (Test-Path $SrcDir) {
            $SrcText = ((Get-ChildItem $SrcDir -Recurse -Filter "*.rs" |
                ForEach-Object { Get-Content $_.FullName -Raw }) -join "`n")
        }
        foreach ($token in $Declared) {
            $hit = $false
            foreach ($item in $Reported) { if ($item.Contains($token)) { $hit = $true } }
            if (-not $hit) {
                $Last = ($token -split '::')[-1]
                if ($Last -and $SrcText.Contains($Last)) { $hit = $true }
            }
            if (-not $hit) {
                Write-Host " FAIL (the api-breaks declaration names '$token' but the diff no longer breaks it -- prune it from $DeclChannel)"
                $Undeclared = $true
            }
        }
        if ($Undeclared) { exit 1 }
        Write-Host " verdict: $($Reported.Count) affected item(s) vs $Baseline, all declared in $DeclChannel"
        exit 0
    }
    Write-Host " FAIL (verifier could not run: cargo-semver-checks exit $SemverExit -- tool/toolchain error, not an API verdict)" -ForegroundColor Red
    exit 3
} finally {
    Remove-Item $SemverLog -ErrorAction SilentlyContinue
    Pop-Location
}
