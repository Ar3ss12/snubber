# SNUBBER BENCH HARNESS -- run Criterion benchmarks and export a
# float-free telemetry snapshot (ns/op, mean point estimate) into
# target/bench/snapshot.md.
#
# Usage:
#   powershell -ExecutionPolicy Bypass -File scripts\bench.ps1            # build + run + export
#   powershell -ExecutionPolicy Bypass -File scripts\bench.ps1 -SkipRun   # export from existing run
#   powershell -ExecutionPolicy Bypass -File scripts\bench.ps1 -GitHub    # CI: fresh run, artifact output
param(
    [switch]$SkipRun,
    [switch]$GitHub
)

$ErrorActionPreference = "Stop"
$root = Split-Path $PSScriptRoot -Parent
$benchDir = Join-Path $root "target"
$criterionDir = Join-Path $benchDir "criterion"
$outDir = Join-Path $benchDir "bench"
$outFile = Join-Path $outDir "snapshot.md"

if (-not $SkipRun) {
    Write-Host "[bench] cargo bench --bench admission_bench (release) ..." -ForegroundColor Cyan
    Push-Location $root
    try {
        # PS 5.1 wraps native stderr lines in ErrorRecords; under Stop the
        # first cargo progress line would be a terminating error.
        $PrevEap = $ErrorActionPreference
        $ErrorActionPreference = "Continue"
        try {
            $CargoOut = @(& cargo bench --locked --bench admission_bench 2>&1)
            $CargoExit = $LASTEXITCODE
        } finally {
            $ErrorActionPreference = $PrevEap
        }
        if ($CargoExit -ne 0) {
            # Diagnostics belong on stderr, prefixed: folding them into
            # Write-Host made cargo failures look like ordinary output.
            $CargoOut | ForEach-Object { [Console]::Error.WriteLine($_) }
            throw "cargo bench failed with exit code $CargoExit"
        }
        $CargoOut | ForEach-Object { Write-Host $_ }
    } finally {
        Pop-Location
    }
}

if (-not (Test-Path $criterionDir)) {
    Write-Error "Criterion output not found at $criterionDir. Run without -SkipRun first."
    exit 1
}

# Pretty label map: criterion path fragments -> operation labels.
# Every bench in the suite is mapped: an unmapped key still exports, but
# under its snake_case function name, which reads as a different operation
# next to the mapped rows.
$labels = @{
    "guard_new_commit"                  = "SnubberGuard::new + commit"
    "epoch_gate_observe"                = "EpochGate::observe"
    "classify_stall_ceiling"            = "classify_stall_ceiling"
    "worker_pulse_kick_watch"           = "WorkerPulse::kick + PulseWatch::observe"
    "isr_bridge_push_pop"               = "IsrBridge::try_push + try_pop"
    "isr_trip_latch_swap"               = "IsrBridge::trip + take_trips"
    "node_enter_commit"                 = "node.enter + commit"
    "node_enter_auto_commit"            = "node.enter_auto + commit"
    "node_scoped_work_commit"           = "node.scoped (work + auto-commit)"
    "node_enter_critical_priority"      = "node.enter_with_priority(Critical)"
    "node_transition"                   = "node.transition"
    "node_passthrough_enter_commit"     = "node_passthrough.enter + commit"
    "node_passthrough_scoped_commit"    = "node_passthrough.scoped + commit"
    "conflate_publish_take"             = "ConflateSender::publish + take_latest"
    "conflate_publish_replace"          = "ConflateSender::publish (occupied slot)"
    "node_commit_enveloped_payload"     = "guard.commit_enveloped(64 B)"
    "async_enter_ready_poll"            = "enter_async_auto (ready poll)"
    "async_park_wake_admit_roundtrip"   = "enter_async_auto park/wake/admit"
    "slot_ticket_admit_commit"          = "slot ticket admit + commit"
    "slot_ticket_admit_benign_drop"     = "slot ticket admit + benign drop (client left)"
    "slot_ticket_fail_settle"          = "slot ticket admit + fail (backend failed)"
    "slot_ticket_park_wake_admit"       = "admit_slot_async park/wake/admit"
    "slot_ticket_admit_async_ready_poll" = "admit_slot_async (ready poll)"
    "gateway_roundtrip_send_recv"       = "gateway send -> recv roundtrip"
    "gateway_send_throttled_latch"      = "gateway send (HWM/LWM throttled)"
    "conduit_check_directive"           = "TaskConduit::check_directive"
    "node_next_sequence"                = "node.next_sequence (auto ticket)"
    "node_in_flight"                    = "SnubberNode::in_flight (live occupancy read)"
    "node_stats_snapshot"               = "node.stats() snapshot"
    "stats_telemetry_math"              = "SnubberStats::shed_total + success_rate_per_mille"
    "erased_enter_auto_commit"          = "arm_probe_auto + commit"
    "drain_feed_frame"                  = "PipeDrain::feed (one frame)"
    "drain_feed_256_frames"             = "PipeDrain::feed (256 frames)"
    "drain_sync_256_frames"             = "PipeDrain::drain_sync (256 frames)"
    "token_write_to"                    = "ProcessToken::write_to(&mut sink)"
    "state_digest_write_to"             = "StateDigest::write_to(&mut sink)"
    "friction_handler_arc_call"         = "friction_fn handler call (Arc<dyn Fn>)"
    "friction_wait_adaptive_arc"        = "friction_wait_ms (adaptive, Arc handler)"
    "friction_wait_adaptive_fn"         = "friction_wait_ms (adaptive, fn)"
    "node_name_as_str"                  = "NodeName::as_str"
    "node_label_new"                    = "NodeLabel::new (visible prefix + FNV-1a of the full name)"
    "node_name_clone_static"            = "NodeName::Static clone"
    "node_name_clone_owned"             = "NodeName::Owned clone"
    "process_token_parse"               = "ProcessToken::from_bytes"
    "process_token_to_bytes"            = "process_token.to_bytes()"
    "snapshot_v1_encode_crc"            = "snapshot_v1.encode()"
    "state_digest_new_crc"              = "state_digest.crc()"
    "static_node_enter_commit"          = "static_node.enter + commit"
    "expired_lanes_4_lanes"             = "pool.expired_lanes(lease) (4 lanes)"
    "lane_attach_reap_ambush"           = "lane.attach + note_death (ambush) -> PoolReap"
    "lane_attach_reap_escape"           = "lane.attach + note_death (escape) -> PoolReap"
    "namespace_task_pack"               = "namespace_task::pack"
    "namespace_task_unpack"             = "namespace_task::unpack (task_lane + task_local)"
    "note_memory_kb"                    = "lane.note_memory_kb"
    "report_snapshot_4_lanes"           = "pool.report() (4 lanes)"
    "contended_erased_holding_threads_6" = "enter_erased_auto + commit (6 threads)"
    "contended_node_enter_threads_6"    = "node.enter + commit (6 threads)"
    "contended_node_scoped_threads_6"   = "node.scoped (6 threads)"
    "contended_gateway_mpsc_threads_6"  = "gateway send (6 threads)"
    "cross_thread_isr_bridge_push_pop"  = "IsrBridge::try_push + try_pop (2 threads)"
    "fault_settle_abort"                 = "node.enter_auto + abort (uncontended)"
    "fault_settle_implicit_drop"         = "node.enter_auto + implicit drop (uncontended)"
    "fault_storm_abort_threads_6"        = "node.enter_auto + abort (6 threads)"
    "fault_storm_implicit_drop_threads_6" = "node.enter_auto + implicit drop (6 threads)"
    "memory_trend_sample"               = "MemoryTrend<10>::sample"
    "memory_trend_verdict"              = "MemoryTrend<10>::verdict"
    "handle_watch_sample"               = "HandleWatch<10>::sample (probe)"
    "jitter_ms_band_math"               = "jitter_ms (20 % spread)"
    "aimd_limit_cycle"                  = "AimdLimit::on_success + on_pressure"
    "flight_tape_record_newest"         = "FlightTape<6>::record_code + newest"
    "flight_tape_last_with_code"        = "FlightTape<6>::last_with_code"
    "snapshot_v1_decode"                = "snapshot_v1.decode()"
    "snapshot_v1_diff"                  = "snapshot_v1.diff (counter deltas)"
    "node_set_snapshots"                = "NodeSet::snapshots (4 registered nodes)"
    "diagnostic_line_hash"              = "diagnostic_line (FNV-1a verdict hash)"
    "write_triage_card"                 = "write_triage(card)"
    "ranked_set_insert"                 = "RankedSet::insert (teardown order)"
    "node_enter_rate_limited"           = "rate limiter ARMED (node.enter_auto + commit)"
    "drain_feed_replayed_arm"           = "PipeDrain::feed (replayed arm, fact stated)"
    "anomalies_for_node"                = "find_anomalies_for_node (the node-level gate)"
    "write_triage_node_card"            = "write_triage_node(card + live columns)"
    "lease_send_recv"                   = "LeaseChannel::send + try_recv (death notice)"
    "resource_handoff"                  = "AsyncResource drop -> mailbox hand-off"
}

function Format-Ns([double]$value) {
    if ($value -lt 1000.0) { return "{0:F1} ns" -f $value }
    return "{0:F2} us" -f ($value / 1000.0)
}

function Get-Percentile($sorted, [double]$fraction) {
    # The nearest-rank percentile of the sorted batches.
    if (-not $sorted -or $sorted.Count -eq 0) { return $null }
    $rank = [int][math]::Ceiling($fraction * $sorted.Count) - 1
    if ($rank -lt 0) { $rank = 0 }
    if ($rank -ge $sorted.Count) { $rank = $sorted.Count - 1 }
    return [double]$sorted[$rank]
}

$rows = [System.Collections.Generic.List[string]]::new()
$rows.Add("| Operation | Average Latency | Notes |")
$rows.Add("|---|---|---|")
$spreadRows = [System.Collections.Generic.List[string]]::new()

$estimates = Get-ChildItem -Path $criterionDir -Recurse -Filter "estimates.json" |
    Where-Object {
        $rel = $_.FullName.Substring($criterionDir.Length + 1).Replace("\", "/")
        # Criterion 0.5 layout: <group>/<function>/new/estimates.json holds
        # the latency in ns. change/ holds a relative delta, base/ the old
        # run; reading those published 0.1 "ns" tables. Accept ONLY new/.
        $rel -match "(^|/)new/estimates\.json$"
    } | Sort-Object FullName

foreach ($est in $estimates) {
    # $rel is relative to $criterionDir: <group>/<function>/new/estimates.json
    $rel = $est.FullName.Substring($criterionDir.Length + 1).Replace("\", "/")
    $parts = $rel.Split("/")
    if ($parts.Count -lt 4) { continue }
    $key = $parts[$parts.Count - 3]
    $group = $parts[$parts.Count - 4]
    $label = if ($labels.ContainsKey($key)) { $labels[$key] } else { $key }
    try {
        $json = Get-Content $est.FullName -Raw | ConvertFrom-Json
        $meanNs = [double]$json.mean.point_estimate
    } catch {
        # An unparsable estimate must fail the export, not drop a row: a
        # partial table would still publish as a green run.
        Write-Error "Cannot parse bench estimate $rel : $_"
        exit 1
    }
    if (-not ($meanNs -ge 0.0)) {
        Write-Error "Non-finite bench mean in $rel : $meanNs"
        exit 1
    }
    $rows.Add("| ``$label`` | **$(Format-Ns $meanNs)** | $group bench |")

    # The spread: the median, the p90, the p99 and the worst batch of the
    # SAME run. Criterion measures N BATCHES (each an average over many
    # iterations), so this is the distribution OF THE BATCHES -- not of raw
    # single iterations. The mean can hide a batch that ran on a loaded
    # core; the median and the worst batch cannot.
    $samplePath = Join-Path $est.DirectoryName "sample.json"
    $batches = @()
    if (Test-Path $samplePath) {
        try {
            $sample = Get-Content $samplePath -Raw | ConvertFrom-Json
            for ($i = 0; $i -lt $sample.times.Count; $i++) {
                $count = [double]$sample.iters[$i]
                if ($count -gt 0) {
                    $batches += ([double]$sample.times[$i] / $count)
                }
            }
        } catch {
            Write-Error "Cannot parse bench sample $samplePath : $_"
            exit 1
        }
    }
    if ($batches.Count -gt 0) {
        $sorted = $batches | Sort-Object
        $median = Get-Percentile $sorted 0.50
        $p90 = Get-Percentile $sorted 0.90
        $p99 = Get-Percentile $sorted 0.99
        $worst = [double]$sorted[$sorted.Count - 1]
        $spreadRows.Add("| ``$label`` | **$(Format-Ns $median)** | **$(Format-Ns $p90)** | **$(Format-Ns $p99)** | **$(Format-Ns $worst)** | $group bench |")
    }
}

if ($rows.Count -le 2) {
    # Header-only snapshot means the export saw no estimates: publishing it
    # would zero out the README table with a green CI. Fail instead.
    Write-Error "No bench estimates found under $criterionDir -- refusing to write an empty snapshot."
    exit 1
}

if (-not (Test-Path $outDir)) { New-Item -ItemType Directory -Path $outDir -Force | Out-Null }
# BOM-less UTF-8: PS 5.1 `Set-Content -Encoding utf8` writes a BOM that
# makes the snapshot differ byte-wise from the .sh flavor (and upsets
# naive markdown diffs).
$Utf8NoBom = New-Object System.Text.UTF8Encoding($false)
$allRows = [System.Collections.Generic.List[string]]::new()
$allRows.AddRange($rows)
$allRows.Add("")
$allRows.Add("| Operation | Median | p90 | p99 | Worst batch | Notes |")
$allRows.Add("|---|---|---|---|---|---|")
$allRows.AddRange($spreadRows)
$SnapshotText = ($allRows -join "`r`n") + "`r`n"
$OutFilePath = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($outFile)
[System.IO.File]::WriteAllText($OutFilePath, $SnapshotText, $Utf8NoBom)

Write-Host "" -ForegroundColor DarkGray
Write-Host "=== BENCH SNAPSHOT (ns/op mean point estimate + spread) ===" -ForegroundColor Green
$allRows | ForEach-Object { Write-Host $_ }
Write-Host "Snapshot written: $outFile" -ForegroundColor Cyan

if ($GitHub) {
    # GitHub Actions: emit a compact GHA step summary table.
    $summary = $env:GITHUB_STEP_SUMMARY
    if ($summary) {
        $allRows | Add-Content -Path $summary -Encoding utf8
    } else {
        # Strict parity with bench.sh's in_ci: only "true"/"1" count as CI.
        $CiFlag = if ($env:CI) { $env:CI.ToLowerInvariant() } else { "" }
        if ($CiFlag -eq "true" -or $CiFlag -eq "1") {
            # In CI the whole point of -GitHub is the published summary; a
            # silent no-op reported a green bench job that showed nothing.
            Write-Error "-GitHub in CI but GITHUB_STEP_SUMMARY is unset: the snapshot would never reach the step summary"
            exit 1
        }
        Write-Host "[bench] WARN: -GitHub without GITHUB_STEP_SUMMARY (not CI) -- snapshot left at $outFile" -ForegroundColor Yellow
    }
}
