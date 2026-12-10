#!/usr/bin/env bash
# scripts/check_api_diff.sh
# Public API semver gate. Compares the working tree against the latest
# reachable git tag with `cargo-semver-checks` when the tool is installed.
#
# Exit codes: 0 = clean or SKIP (tool/tag unavailable), 1 = breaking change,
# 2 = gate misconfiguration (no usable baseline, missing tool under CI, lock
# mutation), 3 = the verifier could not run (tool/toolchain error, not a
# verdict). check_compile_gates.{sh,ps1} name the class in Gate 6 instead of
# reporting every non-zero as "breaking API change".

set -euo pipefail

# CI mode: GitHub Actions sets CI=true (or 1). A SKIP in a controlled
# environment means the workflow is misconfigured (missing tags or
# tooling) — that must fail the run, not silently skip the gate.
in_ci() {
    case "$(printf '%s' "${CI:-}" | tr '[:upper:]' '[:lower:]')" in
        true | 1) return 0 ;;
        *) return 1 ;;
    esac
}

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

# Strictly greater, numerically (the versions are dotted numbers).
version_gt() {
    [ "$1" != "$2" ] || return 1
    [ "$(printf '%s\n%s\n' "$2" "$1" | sort -V | head -n 1)" = "$2" ]
}

# The api-breaks declaration describes the diff between the BASELINE (the
# release tag) and the working tree. That diff belongs to the CHANGELOG
# section NEWER than the baseline: the section under development
# ("## Unreleased", or a version section newer than the tag).
#
# Reading the section NAMED BY THE MANIFEST was wrong. The manifest still
# says 0.10.0, so the gate read the RELEASED 0.10.0 block — a declaration of
# the 0.9.0 -> 0.10.0 diff — and compared it against the 0.10.0 -> working
# tree diff. Two different diffs: every PENDING break read as undeclared and
# every PUBLISHED break read as stale, and the gate was red on a tree that
# broke nothing since the last release.
# Parity with check_api_diff.ps1 `Get-DeclaredBreaks`.
declared_breaks_since() {
    local baseline_version="$1" changelog="${REPO_ROOT}/CHANGELOG.md"
    [ -f "${changelog}" ] || return 0
    # The opener is anchored at the start of the line: prose may mention the
    # marker inline, and an unanchored match would read the rest of the
    # section as tokens looking for a terminator.
    awk -v base="${baseline_version}" '
        function ver_gt(a, b,   x, y, i, xi, yi) {
            if (a == b) return 0
            split(a, x, "[.]"); split(b, y, "[.]")
            for (i = 1; i <= 3; i++) {
                xi = (x[i] == "" ? 0 : x[i] + 0)
                yi = (y[i] == "" ? 0 : y[i] + 0)
                if (xi > yi) return 1
                if (xi < yi) return 0
            }
            return 0
        }
        /^## / {
            inside = 0; block = 0
            token = substr($0, 4)
            sub(/[ \t].*$/, "", token)
            if (token == "Unreleased" || ver_gt(token, base)) inside = 1
            next
        }
        !inside { next }
        !block {
            if ($0 ~ /^[[:space:]]*<!--[[:space:]]*api-breaks/) { block = 1 }
            next
        }
        /^[[:space:]]*-->/ { block = 0; next }
        {
            sub(/\r$/, "")
            sub(/[[:space:]]+$/, "")
            if ($0 ~ /^[[:space:]]*(#|$)/) next
            print
        }
    ' "${changelog}"
}

# The local audit copy: the manifest of the version under development — the
# SMALLEST version newer than the baseline (the owner prepares it ahead of
# the release, so its version is not in Cargo.toml yet).
local_manifest_version() {
    local baseline_version="$1" dir="${REPO_ROOT}/api-breaks"
    [ -d "${dir}" ] || return 0
    local best="" f v
    for f in "${dir}"/*.txt; do
        [ -f "${f}" ] || continue
        v="$(basename "${f}" .txt)"
        case "${v}" in
            [0-9]*.[0-9]*) ;;
            *) continue ;;
        esac
        if version_gt "${v}" "${baseline_version}"; then
            if [ -z "${best}" ] || version_gt "${best}" "${v}"; then
                best="${v}"
            fi
        fi
    done
    printf '%s' "${best}"
}

BASELINE="${1:-}"
if [ -z "${BASELINE}" ]; then
    BASELINE="$(git -C "${REPO_ROOT}" describe --tags --abbrev=0 2>/dev/null || true)"
fi

echo -n "[API] semver diff"
if [ -z "${BASELINE}" ]; then
    if in_ci; then
        echo " FAIL (CI: no git tag baseline — checkout must fetch tags and the repo must be tagged per release)"
        exit 2
    fi
    if [ -f "${REPO_ROOT}/.git/shallow" ]; then
        echo " SKIP (no git tag baseline; shallow clone — run: git fetch --tags --unshallow)"
    else
        echo " SKIP (no git tag baseline)"
    fi
    exit 0
fi

if ! command -v cargo-semver-checks > /dev/null 2>&1 \
    && ! cargo semver-checks --version > /dev/null 2>&1; then
    if in_ci; then
        echo " FAIL (CI: cargo-semver-checks missing — workflow must install it)"
        exit 2
    fi
    echo " SKIP (cargo-semver-checks not installed; cargo install cargo-semver-checks)"
    exit 0
fi

# A baseline pointing at HEAD diffs an empty range: the gate would PASS
# trivially unless the worktree is dirty. The one legitimate case is the
# RELEASE COMMIT itself — the tag was just moved onto HEAD (that is what
# tagging a release means). There the meaningful diff is against the
# PREVIOUS tag; fall back to it instead of failing an honest release.
if [ "$(git -C "${REPO_ROOT}" rev-parse "${BASELINE}^{commit}" 2>/dev/null || true)" = "$(git -C "${REPO_ROOT}" rev-parse HEAD 2>/dev/null || true)" ]; then
    PREV="$(git -C "${REPO_ROOT}" describe --tags --abbrev=0 "${BASELINE}^" 2>/dev/null || true)"
    if [ -n "${PREV}" ] && [ "${PREV}" != "${BASELINE}" ]; then
        echo " note: ${BASELINE} is HEAD (release commit) — diffing against previous tag ${PREV}"
        BASELINE="${PREV}"
    else
        echo " FAIL (baseline ${BASELINE} is HEAD and no previous tag exists: committed-but-untagged API changes are invisible to this gate -- tag the release or pass an older baseline)"
        exit 2
    fi
fi

CRATE="$(sed -n 's/^name *= *\"\([^\"]*\)\".*/\1/p' "${REPO_ROOT}/Cargo.toml" | head -1)"
# `--release-type auto` derives the classification from the version bump,
# and for a pre-1.0 crate a 0.x -> 0.y bump counts as MAJOR: the verifier
# then skips every check (0 of 202) and the gate passes vacuously — which
# is exactly how the 0.7.0 `TrackedGuard` auto-trait break slipped past a
# green local run. Inside 0.x the compatible unit is the minor bump, so
# name it explicitly; 1.0+ keeps the version-derived classification.
CURRENT_VERSION="$(sed -n 's/^version *= *\"\([^\"]*\)\".*/\1/p' "${REPO_ROOT}/Cargo.toml" | head -1)"
RELEASE_TYPE="auto"
# The declaration channel is the CHANGELOG section NEWER than the baseline
# tag: the diff this gate measures is baseline -> working tree.
BASELINE_VERSION="${BASELINE#v}"
DECL_CHANNEL="the CHANGELOG.md section under development (newer than ${BASELINE_VERSION})"
case "${CURRENT_VERSION}" in
    0.*) RELEASE_TYPE="minor" ;;
esac
echo " baseline=${BASELINE} package=${CRATE} release-type=${RELEASE_TYPE}"
cd "${REPO_ROOT}"
# `--package` limits both sides to this crate (one build, not the
# whole workspace). `--release-type` is explicit for 0.x (see above).
# `cargo-semver-checks` exposes no `--locked` flag, so a resolve can
# rewrite Cargo.lock behind the gate's back. Snapshot it and fail if the
# tool mutated the lockfile (reproducibility hole the CI gate cannot see).
LOCK_BEFORE="$(git -C "${REPO_ROOT}" hash-object Cargo.lock 2>/dev/null || true)"
# The exit code alone cannot separate "breaking change" from "the verifier
# could not run": 0.48.x exits 1 for both, and only 0.50+ split 100 (lint
# failure) from 101 (tool error). The `--- failure <lint>` report heading is
# printed by both generations, so it decides the legacy mixed case.
SEMVER_LOG="$(mktemp)"
# The crate's sources, for the STALE rule below (a declared name that is
# still in the source is a live declaration).
SRC_TMP="$(mktemp)"
trap 'rm -f "${SEMVER_LOG}" "${SRC_TMP}"' EXIT
set +e
cargo semver-checks check-release --baseline-rev "${BASELINE}" --package "${CRATE}" --release-type "${RELEASE_TYPE}" 2>&1 | tee "${SEMVER_LOG}"
SEMVER_RC=${PIPESTATUS[0]}
set -e
LOCK_AFTER="$(git -C "${REPO_ROOT}" hash-object Cargo.lock 2>/dev/null || true)"
# An empty hash means git could not read the lockfile: the before/after
# comparison would then be `"" == ""` and every mutation would pass unseen.
if [ -z "${LOCK_BEFORE}" ] || [ -z "${LOCK_AFTER}" ]; then
    echo " FAIL (could not hash Cargo.lock: it is missing or git cannot read it — lock mutation would be invisible)"
    exit 2
fi
if [ "${LOCK_BEFORE}" != "${LOCK_AFTER}" ]; then
    echo " FAIL (cargo-semver-checks rewrote Cargo.lock; restore it and pin the toolchain)"
    exit 2
fi
if [ "${SEMVER_RC}" -eq 0 ]; then
    exit 0
fi
if [ "${SEMVER_RC}" -eq 100 ] || grep -q '^--- failure ' "${SEMVER_LOG}"; then
    # A 0.x minor bump MAY break, but only by declaration: every reported
    # item must be named by a substring in the declaration channel, and
    # tests/doc_sync.rs requires each of those names to appear in the
    # CHANGELOG PROSE (not only in the block that carries it). An undeclared
    # break stays red, and a declared entry that no longer breaks is red too,
    # so the list cannot rot into a blanket waiver.
    #
    # Two channels, one truth: the `<!-- api-breaks ... -->` block in the
    # CHANGELOG section for this version is the PUBLISHED declaration (CI
    # checks out the repository and sees it), and api-breaks/<version>.txt is
    # the local audit copy (gitignored). The block wins whenever both exist —
    # a local file must never declare a break the published changelog does
    # not, and doc_sync fails when the two disagree.
    LOCAL_VERSION="$(local_manifest_version "${BASELINE_VERSION}")"
    [ -n "${LOCAL_VERSION}" ] || LOCAL_VERSION="${CURRENT_VERSION}"
    BREAKS_FILE="${REPO_ROOT}/api-breaks/${LOCAL_VERSION}.txt"
    DECLARED="$(declared_breaks_since "${BASELINE_VERSION}")"
    if [ -z "${DECLARED}" ] && [ -f "${BREAKS_FILE}" ]; then
        DECLARED="$(grep -vE '^[[:space:]]*(#|$)' "${BREAKS_FILE}" | sed 's/[[:space:]]*$//')"
    fi
    # Every "Failed in:" entry counts, not only those whose item kind is a
    # bare lowercase word: a removed inherent method is printed as
    # `HandleWatch::leaks, previously in file ...` with no kind prefix, and
    # the narrower parse let exactly that class through undeclared. A new
    # field of an exhaustively constructible struct is printed in a third
    # shape — `field Snapshot.tape in <path>:<line>` — with no
    # "previously" clause at all.
    # A changed ARITY arrives in a fourth shape -- `Type::method takes N
    # parameters in <path>:<line>, but now takes M parameters in ...`.
    REPORTED="$(
        {
            sed -nE 's/^  (\S.*), previously in file .*$/\1/p' "${SEMVER_LOG}"
            sed -nE 's/^  (field \S+) in .*\.rs:[0-9]+$/\1/p' "${SEMVER_LOG}"
            sed -nE 's/^  (\S+) takes [0-9]+ parameters in .*$/\1/p' "${SEMVER_LOG}"
        } | sed -E 's/^[a-z_]+ //' | sort -u
    )"
    if [ -z "${REPORTED}" ]; then
        echo " verdict: cargo-semver-checks reported a semver violation (exit ${SEMVER_RC}) and no affected item could be parsed"
        exit 1
    fi
    if [ -z "${DECLARED}" ]; then
        echo " verdict: breaking change vs ${BASELINE} with no declared breaks — add the names below to the"
        echo "         \`<!-- api-breaks ... -->\` block in ${DECL_CHANNEL}"
        if [ -f "${BREAKS_FILE}" ]; then
            echo "         (api-breaks/${LOCAL_VERSION}.txt exists but declares nothing)"
        fi
        printf '%s
' "${REPORTED}" | sed 's/^/   undeclared: /'
        exit 1
    fi
    DECLARED="$(printf '%s
' "${DECLARED}" | sort -u)"
    UNDECLARED=""
    while IFS= read -r item; do
        hit=0
        while IFS= read -r token; do
            case "${item}" in *"${token}"*) hit=1 ;; esac
        done <<< "${DECLARED}"
        if [ "${hit}" -eq 0 ]; then
            echo " FAIL (undeclared API break: ${item} — add it to the <!-- api-breaks --> block in ${DECL_CHANNEL})"
            UNDECLARED=1
        fi
    done <<< "${REPORTED}"
    # A declared name is STALE only when the diff does not break it AND the
    # crate no longer HAS it. cargo-semver-checks has NO lint for a changed
    # return type and none for a changed public field type (the class
    # api_surface owns), and a RENAME is declared on BOTH sides — the new
    # name is not a removal. Flagging those made the gate red on a CORRECT
    # declaration, so a name that is still IN THE SOURCE counts as live. A
    # name that is neither reported nor in the source is the stale one: the
    # item is gone and nothing broke.
    find "${REPO_ROOT}/src" -name '*.rs' -type f -exec cat {} + > "${SRC_TMP}" 2>/dev/null || true
    while IFS= read -r token; do
        hit=0
        case "${REPORTED}" in
            *"${token}"*) hit=1 ;;
        esac
        if [ "${hit}" -eq 0 ]; then
            last="${token##*::}"
            if [ -n "${last}" ] && grep -qF -- "${last}" "${SRC_TMP}"; then
                hit=1
            fi
        fi
        if [ "${hit}" -eq 0 ]; then
            echo " FAIL (the api-breaks declaration names '${token}' but the diff no longer breaks it — prune it from ${DECL_CHANNEL})"
            UNDECLARED=1
        fi
    done <<< "${DECLARED}"
    if [ -n "${UNDECLARED}" ]; then
        exit 1
    fi
    count="$(printf '%s
' "${REPORTED}" | grep -c .)"
    echo " verdict: ${count} affected item(s) vs ${BASELINE}, all declared in ${DECL_CHANNEL}"
    exit 0
fi
echo " FAIL (verifier could not run: cargo-semver-checks exit ${SEMVER_RC} — tool/toolchain error, not an API verdict)"
exit 3
