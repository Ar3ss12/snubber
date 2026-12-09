#!/usr/bin/env bash
# Bench threshold gate for the scheduled bench-full lane: fails on a ~10x
# regression of a key operation. Ceilings are deliberately coarse (~10x the
# local Criterion means; the watchdog and cold-evidence rows carry the
# 2026-10-30 means) so runner noise cannot flake the lane; precision stays
# with the BENCHMARKS.md table. A missing estimates.json is a FAIL, not a
# SKIP -- an unexecuted bench proves nothing.
#
# Usage: bash scripts/bench_gate.sh [criterion-root]
set -euo pipefail

ROOT="${1:-target/criterion}"

# group/bench:ceiling_ns (mean point estimate, nanoseconds)
KEYS=(
  layer1_core/guard_new_commit:100
  layer1_core/epoch_gate_observe:100
  layer2_std/node_enter_commit:1500
  layer2_std/node_enter_auto_commit:1500
  layer2_std/node_enter_critical_priority:1500
  layer2_std/node_passthrough_enter_commit:1000
  layer2_std/node_passthrough_scoped_commit:1000
  layer2_std/node_scoped_work_commit:1500
  layer2_std/node_transition:1500
  layer3_alloc/erased_enter_auto_commit:3000
  layer2_async_waiters/async_enter_ready_poll:2500
  layer2_async_waiters/async_park_wake_admit_roundtrip:8000
  layer2_async_waiters/slot_ticket_park_wake_admit:8000
  layer2_slot_ticket/slot_ticket_admit_commit:1500
  layer2_slot_ticket/slot_ticket_admit_benign_drop:1500
  layer1_5_hang_isr/isr_bridge_push_pop:150
  layer2_impedance/conflate_publish_take:500
  layer4_drain_feed/drain_feed_frame:1500
  layer4_layer5_diagnostics/process_token_to_bytes:150
  layer4_worker_pool/report_snapshot_4_lanes:1500
  layer4_worker_pool/expired_lanes_4_lanes:6000
  layer2_watchdogs/memory_trend_sample:100
  layer2_watchdogs/memory_trend_verdict:150
  layer2_watchdogs/handle_watch_sample:200
  layer2_watchdogs/jitter_ms_band_math:120
  layer2_watchdogs/aimd_limit_cycle:50
  layer5_cold_evidence/flight_tape_record_newest:70
  layer5_cold_evidence/flight_tape_last_with_code:50
  layer5_cold_evidence/snapshot_v1_decode:15000
  layer5_cold_evidence/snapshot_v1_diff:300
  layer5_cold_evidence/write_triage_card:8000
  layer5_cold_evidence/ranked_set_insert:300
  layer2_std/node_enter_rate_limited:1500
  layer4_drain_feed/drain_feed_replayed_arm:1500
  layer5_cold_evidence/anomalies_for_node:20000
  layer5_cold_evidence/write_triage_node_card:8000
  layer3_lease/lease_send_recv:2000
  layer3_lease/resource_handoff:2000
  fault_storm/fault_settle_abort:1500
  fault_storm/fault_settle_implicit_drop:2000
  fault_storm/fault_storm_abort_threads_6:3500
  fault_storm/fault_storm_implicit_drop_threads_6:6000
)

# group/bench:floor_ns (mean point estimate, nanoseconds)
# A row BELOW its floor means the WORK WAS NOT MEASURED: the optimizer
# hoisted a loop-invariant pure call out of the timed window. Measured
# 2026-12-09: the CRC32 frame row published 7.6 ns and the token sink row
# 2.0 ns for a 44-byte frame whose bitwise CRC32 seal costs ~52 ns. A
# CEILING cannot catch that: the broken reading is FASTER than the truth.
FLOORS=(
  layer4_layer5_diagnostics/process_token_to_bytes:30
  layer4_layer5_diagnostics/process_token_parse:30
  layer4_token_sink/token_write_to:30
)

if [ ! -d "$ROOT" ]; then
  echo "FAIL: criterion root '$ROOT' does not exist (run cargo bench first)"
  exit 1
fi

fail=0
for key in "${KEYS[@]}"; do
  path="${key%%:*}"
  ceiling="${key##*:}"
  est="$ROOT/$path/new/estimates.json"
  if [ ! -f "$est" ]; then
    echo "FAIL: missing $est (bench did not run)"
    fail=1
    continue
  fi
  mean=$(python3 - "$est" <<'PY'
import json, sys
print(json.load(open(sys.argv[1]))["mean"]["point_estimate"])
PY
)
  ok=$(awk -v m="$mean" -v c="$ceiling" 'BEGIN{print (m<=c)?1:0}')
  if [ "$ok" != 1 ]; then
    printf 'FAIL: %s mean %.0f ns exceeds ceiling %s ns\n' "$path" "$mean" "$ceiling"
    fail=1
  else
    printf 'OK: %s mean %.0f ns <= %s ns\n' "$path" "$mean" "$ceiling"
  fi
done

for key in "${FLOORS[@]}"; do
  path="${key%%:*}"
  floor="${key##*:}"
  est="$ROOT/$path/new/estimates.json"
  if [ ! -f "$est" ]; then
    echo "FAIL: missing $est (bench did not run)"
    fail=1
    continue
  fi
  mean=$(python3 - "$est" <<'PY'
import json, sys
print(json.load(open(sys.argv[1]))["mean"]["point_estimate"])
PY
)
  ok=$(awk -v m="$mean" -v f="$floor" 'BEGIN{print (m>=f)?1:0}')
  if [ "$ok" != 1 ]; then
    printf 'FAIL: %s mean %.0f ns is BELOW floor %s ns -- the work was hoisted out of the timed window\n' "$path" "$mean" "$floor"
    fail=1
  else
    printf 'OK: %s mean %.0f ns >= %s ns\n' "$path" "$mean" "$floor"
  fi
done

if [ "$fail" != 0 ]; then
  echo "bench_gate: FAIL"
else
  echo "bench_gate: all ${#KEYS[@]} ceilings and ${#FLOORS[@]} floors hold"
fi
exit "$fail"
