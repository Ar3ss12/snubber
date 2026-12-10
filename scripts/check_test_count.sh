#!/usr/bin/env bash
# Suite health gate: the test run that actually happened must be green, the
# suite must still hold its registered tests, and the README must not turn the
# count into a public number.
#
# THE COUNT COMES FROM "cargo test -- --list", NEVER FROM THE "test result:"
# LINES. A captured run can repeat a suite's summary: tests/rotation.rs printed
# its 13 tests three times in one run, so the "test result:" sum overcounted
# the suite by 26. The --list output enumerates the registered tests once, so it
# is the number the suite really has.
#
# The "tests-N passed" badge was removed on 2026-10-27 (owner's call): a test
# count is a CI-log fact, not a landing-page fact — it duplicates the CI badge,
# goes stale the moment a test is added, and reads as self-praise next to
# anyhow / serde / rayon / tokio. This gate therefore guards the ABSENCE of a
# numeric test claim, which is what actually keeps the contract true.
#
# Usage:
#   bash scripts/check_test_count.sh [logfile]
#
# With no argument the full suite runs; with a logfile the already captured
# `cargo test` output is checked for greenness instead (CI reuses
# target/test-suite.log).
#
# Exit codes: 0 green + no vanity claim, 1 mismatch/parse error/claim found,
# 2 the test run failed.

set -uo pipefail

README="${README_PATH:-README.md}"
LOG="${1:-}"

if [ ! -f "$README" ]; then
    echo "FAIL: README not found: $README"
    exit 1
fi

# No numeric test-count badge or prose claim may come back: a shields.io
# "tests-N passed" pill, or "<N> passing tests" style sentences.
if grep -Eq 'tests-[0-9]+%20passed|badgen.*tests-[0-9]+|[0-9]+ (passing|passed) tests' "$README"; then
    echo "FAIL: $README publishes a test count again — the number belongs in CI logs:"
    grep -En 'tests-[0-9]+%20passed|badgen.*tests-[0-9]+|[0-9]+ (passing|passed) tests' "$README"
    exit 1
fi

cleanup=""
if [ -z "$LOG" ]; then
    LOG="$(mktemp)"
    cleanup="$LOG"
    trap 'rm -f "$cleanup"' EXIT
    jobs="${TEST_JOBS:-}"
    echo "Running cargo test (log: $LOG) ..."
    if [ -n "$jobs" ]; then
        cargo test --locked --all-features --color never -j "$jobs" >"$LOG" 2>&1
    else
        cargo test --locked --all-features --color never >"$LOG" 2>&1
    fi
    status=$?
    if [ "$status" -ne 0 ]; then
        tail -n 40 "$LOG"
        echo "FAIL: cargo test exited $status; the suite is not green"
        exit 2
    fi
else
    # A captured log: the run that produced it has to have been green.
    if [ ! -f "$LOG" ]; then
        echo "FAIL: test log not found: $LOG"
        exit 1
    fi
    if grep -q 'test result: FAILED' "$LOG"; then
        echo "FAIL: the captured run in $LOG has a FAILED suite"
        exit 2
    fi
    if ! grep -q 'test result:' "$LOG"; then
        echo "FAIL: no 'test result:' lines in $LOG"
        exit 1
    fi
fi

# THE COUNT: the registered tests, enumerated once. Every listed test ends
# with ": test" — the doc-tests included, under their own "Doc-tests" header.
echo "Listing the suite (cargo test -- --list) ..."
listed="$(cargo test --locked --all-features -- --list 2>/dev/null)"
status=$?
if [ "$status" -ne 0 ]; then
    echo "FAIL: cargo test -- --list exited $status"
    exit 1
fi
total="$(printf '%s\n' "$listed" | grep -c ': test$')"

echo "Listing the ignored lanes (cargo test -- --list --ignored) ..."
ignored_listed="$(cargo test --locked --all-features -- --list --ignored 2>/dev/null)"
status=$?
if [ "$status" -ne 0 ]; then
    echo "FAIL: cargo test -- --list --ignored exited $status"
    exit 1
fi
ignored="$(printf '%s\n' "$ignored_listed" | grep -c ': test$')"

if [ "$total" -eq 0 ]; then
    echo "FAIL: cargo test -- --list listed no tests"
    exit 1
fi

# The green run already proved it: nothing failed.
failed=0
passed=$((total - ignored))

# A positive floor turns parse regressions and empty runs into failures. The
# floor tracks the current suite: the crate carries 954 registered tests
# (90 unit + 813 integration in 105 files + 51 doc-tests), 947 of them green
# and 7 ignored, so a cfg slip that drops more than 47 tests fails here
# instead of clearing a bar set when the suite was smaller. The PowerShell
# twin carries the SAME floor: two floors are two truths, and the weaker one
# wins.
FLOOR=900
# The ignored lanes are native release/storm lanes plus one ignored doctest;
# seven are observed, and a rising count means a test quietly stopped running
# on the default path.
IGNORED_CEILING=8

if [ "$passed" -lt "$FLOOR" ]; then
    echo "FAIL: only $passed of $total listed tests are green (floor $FLOOR)"
    exit 1
fi

if [ "$ignored" -gt "$IGNORED_CEILING" ]; then
    echo "FAIL: $ignored ignored tests (ceiling $IGNORED_CEILING) — a test silently left the default suite"
    exit 1
fi

if [ "$failed" -ne 0 ]; then
    echo "FAIL: $failed test(s) failed"
    exit 1
fi

echo "passed=$passed failed=0 ignored=$ignored listed=$total"
echo "OK: suite green and the README publishes no test count"
