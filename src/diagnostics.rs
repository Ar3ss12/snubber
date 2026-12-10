//! Cold diagnostics: snapshot codec, anomaly policy, health render, registry.
//!
//! Layering (sterility first):
//! * `core`-only: [`Snapshot`] (`#[repr(C)]`, fixed 512 B, LE codec +
//!   CRC32), [`AnomalyPolicy`], [`AnomalyKind`], [`Anomaly`],
//!   [`diagnostic_hash`] (FNV-1a), [`write_health`] (`fmt::Write`, no
//!   alloc), CRC helpers. No `std`, no `alloc`, no threads, no files.
//! * `std`-only: [`find_anomalies`] (pure over a `stats()` snapshot),
//!   [`NodeSet`] (explicit `&Node` list, never a `static`),
//!   [`print_health`], [`diagnostic_line`], `assert_no_anomalies!`.
//!
//! The crate gives bytes and math; the APP gives threads, paths and
//! network. `Snapshot::encode` + your own 10-second flusher is the whole "cold layer".

use core::fmt;

#[cfg(feature = "alloc")]
use alloc::vec::Vec;

use crate::name::{NodeLabel, NODE_LABEL_PREFIX};
use crate::tape::{FlightTape, TapeEntry};

#[cfg(feature = "std")]
use super::{SnubberNode, SnubberStats};

/// Snapshot wire size: exactly 512 bytes, zero-padded, CRC32 in last 4.
///
/// FORMAT CONTRACT: every `Snapshot` frame is 512 B — file dumps,
/// sidecar pipes and the supervisor's `OP_SNAPSHOT` all assume it.
pub const SNAPSHOT_LEN: usize = 512;

const _: () = assert!(SNAPSHOT_LEN == 512, "snapshot frame is a 512 B contract");
/// Snapshot format version (bytes 4..8, LE).
/// v8: the node NAME rides in the frame (32 B at 476..508: length, a
/// 23-byte prefix and the FNV-1a hash of the FULL name) — a post-mortem
/// dump names the node it came from instead of exporting a `<owned>`
/// marker.
/// v7: carries the flight tape after the flag bytes (offset 330: `len`
/// u8, `next` u8, then six `TapeEntry` cells) — the frame now holds the
/// order events happened in, not only their totals.
/// v6: the per-kind `reported` tail grew 13 -> 14 for `RollbackStall`
/// (a rollback body overran its budget — own kind, own column).
/// v5 grew the tail 12 -> 13 for `RateLimited`; v4 added memory
/// bounds/sample/peak/rejections + waiter queue gauges (Phase 2 memory
/// control); v3 added `pulse_stalls` + `max_pulse_lag_ms`. Older
/// frames refuse as `BadVersion`, never half-parse.
pub const SNAPSHOT_VERSION: u32 = 8;
/// Snapshot magic: `b"SNAP"` (bytes 0..4).
///
/// DISTINCT from the token wire magic on purpose: the 512 B snapshot frame
/// and the 44 B token frame are two formats, and a frame that carries one
/// magic can never be mistaken for the other. Before this split they
/// shared `b"SNUB"`, so a snapshot landing in the token pipe parsed as a
/// token (see `tests/wire_seal.rs`).
pub const SNAPSHOT_MAGIC: [u8; 4] = *b"SNAP";

/// The magic snapshots carried before the split (`b"SNUB"`).
///
/// READ-side compatibility only: a snapshot written by an older crate
/// still decodes. It is never written, and it never reaches the token
/// pipe — the token scanner looks for `b"SNUB"`, and a snapshot frame
/// now starts with `b"SNAP"`.
const SNAPSHOT_MAGIC_LEGACY: [u8; 4] = *b"SNUB";
/// CRC covers bytes `0..508`; stored LE at `508..512`.
pub const SNAPSHOT_CRC_RANGE: usize = 508;

/// Flight-tape cells carried by one cold frame.
///
/// Six is the most that fits: `330 + 2 + 6 × 24 = 476 ≤ 508`. Eight cells
/// would end at 524 B and push the tape into the CRC — the frame size is
/// a published contract, so the tape is sized to it, not the other way.
pub const SNAPSHOT_TAPE_CAP: usize = 6;

/// Byte offset of the tape block: `len` u8, `next` u8, then
/// [`SNAPSHOT_TAPE_CAP`] cells of 24 B (epoch 8 + task_id 8 + code 4 +
/// 4 zero bytes).
pub const SNAPSHOT_TAPE_OFFSET: usize = 330;

/// Wire bytes per tape cell. Fixed on every target: the encoder writes the
/// three fields plus zero padding, never a `memcpy` of the Rust layout.
const SNAPSHOT_TAPE_CELL: usize = 24;

/// Byte offset of the node-label block: the node NAME, inline.
///
/// `len` u8, [`NODE_LABEL_PREFIX`] prefix bytes,
/// then the FNV-1a 64 of the FULL name. It starts exactly where the tape
/// ends and ends exactly where the CRC starts — the frame did not grow.
pub const SNAPSHOT_LABEL_OFFSET: usize = 476;

/// Wire bytes of the node-label block (1 + 23 + 8).
pub const SNAPSHOT_LABEL_LEN: usize = 32;

// COMPILE-TIME GATES (cold-frame wire math, always compiled):
// the 512 B frame = 508 B payload + 4 B CRC; the `reported` tail must
// track `FaultKind::COUNT` (v2 grew 11 -> 12 for Preempted; v5 grew
// 12 -> 13 for RateLimited; v6 grew 13 -> 14 for RollbackStall);
// v3 appended `pulse_stalls` + `max_pulse_lag_ms` (Front 4);
// v4 appends memory + queue gauges (Phase 2); v7 appends the tape,
// which still fits: 476/508 B.
const _: () = {
    assert!(
        SNAPSHOT_LEN == 512,
        "CRITICAL: SNAPSHOT_LEN must be exactly 512 bytes"
    );
    assert!(
        SNAPSHOT_CRC_RANGE + 4 == SNAPSHOT_LEN,
        "CRITICAL: snapshot CRC must sit in the last 4 bytes of the frame"
    );
    // The two flag bytes (`breaker_state`, `memory_pressure`) are written
    // at the running offset after all w64 fields: 8-byte header + 26
    // w64 fields outside the `reported` tail (17 before it, 9 after) +
    // `FaultKind::COUNT` tail entries. Growing the tail must not push the
    // flags into the CRC region — if a w64 field is added, update BOTH
    // `encode()` and the `26` here.
    assert!(
        8 + 8 * (26 + crate::FaultKind::COUNT) + 2 <= SNAPSHOT_CRC_RANGE,
        "CRITICAL: snapshot flag bytes would collide with the CRC region — extend SNAPSHOT_LEN contract first"
    );
    assert!(
        SNAPSHOT_TAPE_OFFSET == 8 + 8 * (26 + crate::FaultKind::COUNT) + 2,
        "CRITICAL: SNAPSHOT_TAPE_OFFSET must start where the flag bytes end"
    );
    assert!(
        SNAPSHOT_TAPE_OFFSET + 2 + SNAPSHOT_TAPE_CAP * SNAPSHOT_TAPE_CELL <= SNAPSHOT_CRC_RANGE,
        "CRITICAL: the flight tape would run into the CRC region — shrink SNAPSHOT_TAPE_CAP"
    );
    // The struct layout is NOT the wire contract (only `encode()`'s 512 B
    // output is), but a struct that outgrew the payload means a field was
    // added without touching the frame math above.
    // The WIRE math is the contract: the tape ends at 476 and the node
    // label fills 476..508 exactly — the 512 B frame did not grow. The
    // STRUCT is a Rust layout with alignment padding the wire does not
    // have, so it is bounded by the frame (512 B), not the payload (508 B).
    assert!(
        SNAPSHOT_TAPE_OFFSET + 2 + SNAPSHOT_TAPE_CAP * SNAPSHOT_TAPE_CELL == SNAPSHOT_LABEL_OFFSET,
        "CRITICAL: the node label must start where the flight tape ends"
    );
    assert!(
        SNAPSHOT_LABEL_OFFSET + SNAPSHOT_LABEL_LEN == SNAPSHOT_CRC_RANGE,
        "CRITICAL: the node label must fill the frame exactly up to the CRC"
    );
    // The STRUCT is fatter than the WIRE by design: the tape keeps
    // `next`/`len` as `usize` where the frame carries two `u8`s, and a
    // Rust layout carries alignment padding the frame does not. The
    // frame math above is the contract; this bound only catches a struct
    // that grew while the frame math stayed put.
    assert!(
        core::mem::size_of::<Snapshot>()
            <= SNAPSHOT_CRC_RANGE + core::mem::size_of::<usize>() * 2,
        "CRITICAL: Snapshot outgrew the frame plus the tape counters — bump SNAPSHOT_LEN and SNAPSHOT_VERSION"
    );
};

/// Fixed-shape cold snapshot of one node. `#[repr(C)]`, `Copy`, no
/// references — safe to `encode()` on a cold path and `write()` from the
/// app's own flusher thread. The node never touches the filesystem.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Snapshot {
    /// Total guards armed (`total_started`).
    pub total_started: u64,
    /// Clean commits.
    pub committed: u64,
    /// Planned aborts.
    pub explicit_aborts: u64,
    /// Implicit drops (catastrophic: bug/panic path).
    pub implicit_drops: u64,
    /// Input validation rejections (PoisonedPayload).
    pub poisoned_rejected: u64,
    /// Stale-epoch cuts.
    pub stale_epochs_rejected: u64,
    /// Bulkhead rejections.
    pub bulkhead_rejections: u64,
    /// Evicted-oldest events.
    pub evicted: u64,
    /// Phase 1 preemptions: `Critical` over pure-`Background` (own column).
    /// Zero in v1 frames (v1 decodes refuse as `BadVersion`, never guess).
    pub preempted: u64,
    /// Breaker fast rejections while OPEN.
    pub breaker_rejections: u64,
    /// Breaker trips (Closed -> Open transitions).
    pub breaker_trips: u64,
    /// Watchdog timeouts.
    pub timeouts_fired: u64,
    /// Token-bucket rate rejections (OWN column, never merged).
    pub rate_rejected: u64,
    /// Windowed-batch outcomes.
    pub window_outcomes: u64,
    /// Windowed-batch failures.
    pub window_failures: u64,
    /// Mutex poison recoveries (goal: 0).
    pub poison_recoveries: u64,
    /// Supervised generation (app-filled; 0 = unsupervised).
    pub generation: u64,
    /// Per-kind explicit-report counters (`FaultKind::index` order).
    pub reported: [u64; super::FaultKind::COUNT],
    /// Missed `WorkerPulse` verdicts (Front 4: watcher saw a frozen tick
    /// past the lease). Zero in v2 frames (refuse as `BadVersion`).
    pub pulse_stalls: u64,
    /// Worst pulse lag observed, ms (saturating max).
    pub max_pulse_lag_ms: u64,
    /// Latest external memory sample, KiB (0 = never sampled).
    pub memory_used_kb: u64,
    /// Worst external memory sample since boot, KiB.
    pub memory_peak_kb: u64,
    /// Soft (drain) limit, KiB (0 = disabled).
    pub memory_soft_kb: u64,
    /// Hard (terminate) limit, KiB (0 = disabled).
    pub memory_hard_kb: u64,
    /// Admissions refused by the memory pressure flag.
    pub memory_rejections: u64,
    /// Parked async waiters right now.
    pub queue_depth: u64,
    /// Configured waiter-queue ceiling.
    pub queue_capacity: u64,
    /// Breaker position: 0 = Closed, 1 = Open, 2 = HalfOpen.
    pub breaker_state: u8,
    /// Memory pressure: 0 = Ok, 1 = soft/hard sample in force.
    pub memory_pressure: u8,
    /// Last events before the crash, oldest first. The app fills this
    /// before `encode` ([`Self::from_stats`] leaves it empty — the node
    /// keeps its own recorder behind `std`); the frame carries it so a
    /// post-mortem file shows the sequence, not only the totals.
    pub tape: FlightTape<SNAPSHOT_TAPE_CAP>,
    /// The node NAME, inline: length, a 23-byte prefix and the FNV-1a
    /// hash of the full name.
    ///
    /// The frame used to carry no identity at all, so a post-mortem dump
    /// could not say WHICH node it came from. The name rides with the
    /// counters — no allocation, no extra bytes in the frame.
    pub node_label: NodeLabel,
}

impl Snapshot {
    /// Catastrophic fault count: panic + timeout +
    /// process-died reports + implicit drops.
    #[must_use]
    #[inline]
    pub fn catastrophic_faults(&self) -> u64 {
        self.reported[super::FaultKind::Panic.index()]
            .saturating_add(self.reported[super::FaultKind::Timeout.index()])
            .saturating_add(self.reported[super::FaultKind::ProcessDied.index()])
            .saturating_add(self.implicit_drops)
    }

    /// Capacity shedding: bulkhead rejections only (parity with
    /// [`crate::SnubberStats::shed_bulkhead`]). `evicted` is a side-event
    /// of an admission already counted in `total_started`; adding it here
    /// made the snapshot and the live stats disagree.
    #[must_use]
    pub fn shed_bulkhead(&self) -> u64 {
        self.bulkhead_rejections
    }

    /// Admission first-pass shed: every refusal kind exactly once.
    /// `admission_total() == total_started + shed_total()`.
    #[must_use]
    pub fn shed_total(&self) -> u64 {
        self.bulkhead_rejections
            .saturating_add(self.stale_epochs_rejected)
            .saturating_add(self.rate_rejected)
            .saturating_add(self.breaker_rejections)
            .saturating_add(self.poisoned_rejected)
            .saturating_add(self.memory_rejections)
    }

    /// Operational shedding: cooperative preemptions (own column, never merged).
    #[must_use]
    pub fn shed_preempted(&self) -> u64 {
        self.preempted
    }

    /// Operational shedding: token-bucket spam (own column forever).
    #[must_use]
    pub fn shed_rate(&self) -> u64 {
        self.rate_rejected
    }

    /// Operational shedding: stale / desync cuts.
    #[must_use]
    pub fn shed_stale(&self) -> u64 {
        self.stale_epochs_rejected
    }

    /// Total admission attempts observed. Parity with
    /// [`crate::SnubberStats::admission_total`]:
    /// `admission_total() == total_started + shed_total()`. `evicted` is
    /// excluded — an `EvictOldest` overbooking is already counted in
    /// `total_started` (adding it would double-count).
    #[must_use]
    pub fn admission_total(&self) -> u64 {
        self.total_started.saturating_add(self.shed_total())
    }

    /// Encode to exactly 512 bytes: magic + version + LE fields, zero
    /// padding, CRC32-IEEE over `0..508` stored at `508..512`.
    #[must_use]
    pub fn encode(self) -> [u8; SNAPSHOT_LEN] {
        let mut out = [0u8; SNAPSHOT_LEN];
        out[0..4].copy_from_slice(&SNAPSHOT_MAGIC);
        out[4..8].copy_from_slice(&SNAPSHOT_VERSION.to_le_bytes());
        let mut o = 8usize;
        macro_rules! w64 {
            ($v:expr) => {{
                out[o..o + 8].copy_from_slice(&$v.to_le_bytes());
                o += 8;
            }};
        }
        w64!(self.total_started);
        w64!(self.committed);
        w64!(self.explicit_aborts);
        w64!(self.implicit_drops);
        w64!(self.poisoned_rejected);
        w64!(self.stale_epochs_rejected);
        w64!(self.bulkhead_rejections);
        w64!(self.evicted);
        w64!(self.preempted);
        w64!(self.breaker_rejections);
        w64!(self.breaker_trips);
        w64!(self.timeouts_fired);
        w64!(self.rate_rejected);
        w64!(self.window_outcomes);
        w64!(self.window_failures);
        w64!(self.poison_recoveries);
        w64!(self.generation);
        for v in self.reported {
            w64!(v);
        }
        w64!(self.pulse_stalls);
        w64!(self.max_pulse_lag_ms);
        w64!(self.memory_used_kb);
        w64!(self.memory_peak_kb);
        w64!(self.memory_soft_kb);
        w64!(self.memory_hard_kb);
        w64!(self.memory_rejections);
        w64!(self.queue_depth);
        w64!(self.queue_capacity);
        out[o] = self.breaker_state;
        out[o + 1] = self.memory_pressure;
        let (cells, next, len) = self.tape.raw();
        out[SNAPSHOT_TAPE_OFFSET] = len as u8;
        out[SNAPSHOT_TAPE_OFFSET + 1] = next as u8;
        let mut t = SNAPSHOT_TAPE_OFFSET + 2;
        for cell in cells {
            out[t..t + 8].copy_from_slice(&cell.epoch.to_le_bytes());
            out[t + 8..t + 16].copy_from_slice(&cell.task_id.to_le_bytes());
            out[t + 16..t + 20].copy_from_slice(&cell.code.to_le_bytes());
            t += SNAPSHOT_TAPE_CELL;
        }
        // The node NAME fills the gap between the tape and the CRC.
        out[SNAPSHOT_LABEL_OFFSET] = self.node_label.prefix_len();
        out[SNAPSHOT_LABEL_OFFSET + 1..SNAPSHOT_LABEL_OFFSET + 1 + NODE_LABEL_PREFIX]
            .copy_from_slice(self.node_label.prefix());
        out[SNAPSHOT_LABEL_OFFSET + 1 + NODE_LABEL_PREFIX..SNAPSHOT_CRC_RANGE]
            .copy_from_slice(&self.node_label.hash().to_le_bytes());
        let crc = crc32_ieee(&out[..SNAPSHOT_CRC_RANGE]);
        out[SNAPSHOT_CRC_RANGE..SNAPSHOT_LEN].copy_from_slice(&crc.to_le_bytes());
        out
    }

    /// Decode + verify: magic, version, CRC. Any mismatch is a hard
    /// refusal — never a half-parsed snapshot.
    ///
    /// The magic may be the current one or the legacy one (`b"SNUB"`),
    /// so a snapshot written before the split still loads.
    pub fn decode(bytes: &[u8; SNAPSHOT_LEN]) -> Result<Self, SnapshotError> {
        if bytes[0..4] != SNAPSHOT_MAGIC && bytes[0..4] != SNAPSHOT_MAGIC_LEGACY {
            return Err(SnapshotError::BadMagic);
        }
        let version = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        if version != SNAPSHOT_VERSION {
            return Err(SnapshotError::BadVersion(version));
        }
        let want = u32::from_le_bytes([
            bytes[SNAPSHOT_CRC_RANGE],
            bytes[SNAPSHOT_CRC_RANGE + 1],
            bytes[SNAPSHOT_CRC_RANGE + 2],
            bytes[SNAPSHOT_CRC_RANGE + 3],
        ]);
        let got = crc32_ieee(&bytes[..SNAPSHOT_CRC_RANGE]);
        if want != got {
            return Err(SnapshotError::BadCrc { want, got });
        }
        let mut o = 8usize;
        macro_rules! r64 {
            () => {{
                let v = u64::from_le_bytes([
                    bytes[o],
                    bytes[o + 1],
                    bytes[o + 2],
                    bytes[o + 3],
                    bytes[o + 4],
                    bytes[o + 5],
                    bytes[o + 6],
                    bytes[o + 7],
                ]);
                o += 8;
                v
            }};
        }
        let mut snap = Self {
            total_started: r64!(),
            committed: r64!(),
            explicit_aborts: r64!(),
            implicit_drops: r64!(),
            poisoned_rejected: r64!(),
            stale_epochs_rejected: r64!(),
            bulkhead_rejections: r64!(),
            evicted: r64!(),
            preempted: r64!(),
            breaker_rejections: r64!(),
            breaker_trips: r64!(),
            timeouts_fired: r64!(),
            rate_rejected: r64!(),
            window_outcomes: r64!(),
            window_failures: r64!(),
            poison_recoveries: r64!(),
            generation: r64!(),
            reported: [0; super::FaultKind::COUNT],
            pulse_stalls: 0,
            max_pulse_lag_ms: 0,
            memory_used_kb: 0,
            memory_peak_kb: 0,
            memory_soft_kb: 0,
            memory_hard_kb: 0,
            memory_rejections: 0,
            queue_depth: 0,
            queue_capacity: 0,
            breaker_state: 0,
            memory_pressure: 0,
            tape: FlightTape::new(),
            node_label: NodeLabel::default(),
        };
        for v in snap.reported.iter_mut() {
            *v = r64!();
        }
        snap.pulse_stalls = r64!();
        snap.max_pulse_lag_ms = r64!();
        snap.memory_used_kb = r64!();
        snap.memory_peak_kb = r64!();
        snap.memory_soft_kb = r64!();
        snap.memory_hard_kb = r64!();
        snap.memory_rejections = r64!();
        snap.queue_depth = r64!();
        snap.queue_capacity = r64!();
        snap.breaker_state = bytes[o];
        snap.memory_pressure = bytes[o + 1];
        let mut cells = [TapeEntry::EMPTY; SNAPSHOT_TAPE_CAP];
        let mut t = SNAPSHOT_TAPE_OFFSET + 2;
        for cell in &mut cells {
            *cell = TapeEntry::new(
                read_u64(bytes, t),
                read_u64(bytes, t + 8),
                u32::from_le_bytes([bytes[t + 16], bytes[t + 17], bytes[t + 18], bytes[t + 19]]),
            );
            t += SNAPSHOT_TAPE_CELL;
        }
        snap.tape = FlightTape::from_raw(
            cells,
            usize::from(bytes[SNAPSHOT_TAPE_OFFSET + 1]),
            usize::from(bytes[SNAPSHOT_TAPE_OFFSET]),
        );
        let mut label_prefix = [0u8; NODE_LABEL_PREFIX];
        label_prefix.copy_from_slice(
            &bytes[SNAPSHOT_LABEL_OFFSET + 1..SNAPSHOT_LABEL_OFFSET + 1 + NODE_LABEL_PREFIX],
        );
        snap.node_label = NodeLabel::from_raw(
            bytes[SNAPSHOT_LABEL_OFFSET],
            label_prefix,
            read_u64(bytes, SNAPSHOT_LABEL_OFFSET + 1 + NODE_LABEL_PREFIX),
        );
        Ok(snap)
    }

    /// Build from a live stats snapshot (cold path: call on a cached
    /// `stats()`, never per-CPS). `generation`: supervisor lineage or 0.
    /// The tape comes back empty; the app records its own events into
    /// [`Snapshot::tape`] before `encode`.
    #[cfg(feature = "std")]
    #[must_use]
    pub fn from_stats(stats: &super::SnubberStats, generation: u64) -> Self {
        Self {
            total_started: stats.total_started,
            committed: stats.committed,
            explicit_aborts: stats.explicit_aborts,
            implicit_drops: stats.implicit_drops,
            poisoned_rejected: stats.poisoned_rejected,
            stale_epochs_rejected: stats.stale_epochs_rejected,
            bulkhead_rejections: stats.bulkhead_rejections,
            evicted: stats.evicted,
            preempted: stats.preempted,
            breaker_rejections: stats.breaker_rejections,
            breaker_trips: stats.breaker_trips,
            timeouts_fired: stats.timeouts_fired,
            rate_rejected: stats.rate_rejected,
            window_outcomes: stats.window_outcomes,
            window_failures: stats.window_failures,
            poison_recoveries: stats.poison_recoveries,
            generation,
            reported: stats.reported,
            pulse_stalls: stats.pulse_stalls,
            max_pulse_lag_ms: stats.max_pulse_lag_ms,
            memory_used_kb: stats.memory_used_kb,
            memory_peak_kb: stats.memory_peak_kb,
            memory_soft_kb: stats.memory_soft_kb,
            memory_hard_kb: stats.memory_hard_kb,
            memory_rejections: stats.memory_rejections,
            queue_depth: stats.queue_depth,
            queue_capacity: stats.queue_capacity,
            breaker_state: match stats.breaker_state {
                super::BreakerState::Closed => 0,
                super::BreakerState::Open => 1,
                super::BreakerState::HalfOpen => 2,
            },
            memory_pressure: u8::from(stats.memory_pressure),
            tape: FlightTape::new(),
            node_label: NodeLabel::default(),
        }
    }
}

/// Little-endian `u64` at a fixed frame offset. Every call site passes a
/// constant offset below `SNAPSHOT_CRC_RANGE`, checked by the const block
/// above.
#[inline]
fn read_u64(bytes: &[u8; SNAPSHOT_LEN], at: usize) -> u64 {
    u64::from_le_bytes([
        bytes[at],
        bytes[at + 1],
        bytes[at + 2],
        bytes[at + 3],
        bytes[at + 4],
        bytes[at + 5],
        bytes[at + 6],
        bytes[at + 7],
    ])
}

/// Snapshot decode refusal (hard, never half-parsed).
#[must_use = "a SnapshotError names why the cold frame refused (BadMagic/BadVersion/BadCrc) — match it, never drop it"]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SnapshotError {
    /// First 4 bytes are neither the current nor the legacy snapshot
    /// magic.
    BadMagic,
    /// Version mismatch (carries the found version).
    BadVersion(u32),
    /// CRC32 mismatch.
    BadCrc {
        /// CRC stored in the frame.
        want: u32,
        /// CRC computed over `0..508`.
        got: u32,
    },
}

impl fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::BadMagic => write!(f, "snapshot: bad magic (not SNAP)"),
            Self::BadVersion(v) => write!(f, "snapshot: bad version {v}"),
            Self::BadCrc { want, got } => {
                write!(f, "snapshot: bad crc want={want:08x} got={got:08x}")
            }
        }
    }
}

/// CRC32-IEEE (poly `0xEDB88320`), bitwise, no table, `core`-only.
///
/// The implementation lives with the wire it protects
/// (the `drain` module) — one owner for the token frame seal,
/// the state-digest frames and this codec. This stays the public entry
/// point.
#[must_use]
pub fn crc32_ieee(data: &[u8]) -> u32 {
    crate::drain::crc32_ieee(data)
}

/// CRC32-IEEE (poly `0xEDB88320`), bitwise, no table, `core`-only,
/// CONTINUING a running value.
///
/// The streaming twin of [`crc32_ieee`]: `crc32_ieee_update(0, data)`
/// is `crc32_ieee(data)`, and
/// `crc32_ieee_update(crc32_ieee_update(0, a), b)` is
/// `crc32_ieee(a ++ b)`.
///
/// The one-shot function RESETS the checksum on every call, so a loop
/// that seals a body chunk by chunk with it keeps only the LAST chunk's
/// CRC -- and a reader that compares the CRC of the whole body rejects
/// the file as torn. A stream that spans chunks needs THIS one.
///
/// # Examples
///
/// ```
/// let body = b"the state that crosses the disk";
/// let mut crc = 0u32;
/// for chunk in body.chunks(7) {
///     crc = snubber::crc32_ieee_update(crc, chunk);
/// }
/// assert_eq!(crc, snubber::crc32_ieee(body));
/// ```
#[must_use]
pub fn crc32_ieee_update(crc: u32, data: &[u8]) -> u32 {
    crate::drain::crc32_ieee_update(crc, data)
}

/// FNV-1a 32-bit over node name + snapshot counters: the one-line
/// diagnosis hash for bug reports (`[DIAG 0x8FA3 ...]`). `core`-only.
#[must_use]
pub fn diagnostic_hash(node: &NodeLabel, snap: &Snapshot) -> u32 {
    let mut h: u32 = 0x811C_9DC5;
    let mut mix = |b: u8| {
        h ^= b as u32;
        h = h.wrapping_mul(0x0100_0193);
    };
    for &b in node.as_bytes() {
        mix(b);
    }
    // The visible prefix is not the identity: two names that share it are
    // different nodes. The full-name hash goes into the mix too.
    for &b in &node.hash().to_le_bytes() {
        mix(b);
    }
    for &w in &[
        snap.catastrophic_faults(),
        snap.shed_bulkhead(),
        snap.shed_rate(),
        snap.shed_stale(),
        snap.breaker_trips,
        snap.generation,
    ] {
        for &b in &w.to_le_bytes() {
            mix(b);
        }
    }
    h
}

/// Anomaly verdict kind (cold math, no IO).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum AnomalyKind {
    /// `shed_bulkhead / total > bottleneck_pct`: slow worker, raise the
    /// limit or shorten the critical section.
    Bottleneck,
    /// `shed_rate / total > flood_pct`: external spam / key chatter.
    Flood,
    /// `shed_stale > 0`: stale packet from superseded generation.
    Desync,
    /// `catastrophic_faults > 0`: catastrophic failure — algorithmic defect.
    Catastrophic,
    /// `shed_preempted / total > flood_pct`: seniors constantly evict
    /// juniors — either the Background lane is starved by design or
    /// priorities are inverted upstream. Operational shedding, never catastrophic.
    PreemptStorm,
    /// `pulse_stalls > 0`: the worker's heartbeat froze past the lease
    /// (Front 4). The engine lagged but never died — `count` = missed
    /// verdicts, `pct` carries `max_pulse_lag_ms` capped at 100.
    PulseStall,
    /// External memory sample reached the soft limit (`memory_pressure`
    /// set, or `used >= soft`): the node is draining. `count` = used KiB,
    /// `pct` = used as a share of the hard limit (of soft when hard is off).
    MemoryGrowth,
    /// `queue_depth / queue_capacity > bottleneck_pct`: async waiters
    /// pile up faster than admission frees slots. `count` = depth.
    QueueSaturation,
    /// A lease delivery whose compensation was never PROVEN: the reaper
    /// took the delivery and gave up, or the mailbox was full. The
    /// transaction may still be live in the world. `count` = deliveries.
    ///
    /// Node-level only: the snapshot is a fixed wire frame and cannot
    /// carry this column.
    Uncompensated,
    /// A resource teardown whose end was never PROVEN: the reaper died
    /// mid-teardown, or the hand-off was lost. The resource may be HALF
    /// closed. `count` = teardowns.
    ///
    /// Node-level only: the snapshot is a fixed wire frame and cannot
    /// carry this column.
    UnfinishedTeardown,
    /// A CANCEL STORM: most of the perimeter's tickets ended as a
    /// client-side exit (the client left before the answer). The benign
    /// share of the SETTLED ticket exits crossed the flood threshold.
    /// `count` = benign exits, `pct` = their share.
    ///
    /// Node-level only: the ticket's ledger is not in the frozen wire
    /// frame (v8 is closed), so the cold scan stays blind to it -- the
    /// same gap as Invariant 39, one generation earlier.
    CancelStorm,
}

impl AnomalyKind {
    /// Short static code for diagnostic lines.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Bottleneck => "bulkhead_starvation",
            Self::Flood => "rate_flood",
            Self::Desync => "epoch_desync",
            Self::Catastrophic => "catastrophic_fault",
            Self::PreemptStorm => "preempt_storm",
            Self::PulseStall => "pulse_stall",
            Self::MemoryGrowth => "memory_growth",
            Self::QueueSaturation => "queue_saturation",
            Self::Uncompensated => "uncompensated_delivery",
            Self::UnfinishedTeardown => "unfinished_teardown",
            Self::CancelStorm => "cancel_storm",
        }
    }
}

/// One anomaly verdict: what, where, how bad (percent, 0..100).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Anomaly {
    /// Verdict class.
    pub kind: AnomalyKind,
    /// Node that fired (the node NAME, inline).
    pub node: NodeLabel,
    /// Guilty share in percent (catastrophic/desync carry 100/1 as markers).
    pub pct: u8,
    /// Raw guilty counter.
    pub count: u64,
}

/// Tunable anomaly thresholds. Every knob has a consumer
/// (`find_anomalies_for_snapshot`) and a test — no dead settings (R1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AnomalyPolicy {
    /// Bottleneck trip percent (default 15).
    pub bottleneck_pct: u8,
    /// Flood trip percent (default 30).
    pub flood_pct: u8,
    /// Minimum attempts before percent verdicts (default 100) — avoids
    /// false positives on tiny samples. Nuclear/desync ignore it.
    pub min_sample: u64,
}

impl Default for AnomalyPolicy {
    fn default() -> Self {
        Self {
            bottleneck_pct: 15,
            flood_pct: 30,
            min_sample: 100,
        }
    }
}

impl AnomalyPolicy {
    /// Custom thresholds (clamped to 100).
    #[must_use]
    pub const fn new(bottleneck_pct: u8, flood_pct: u8, min_sample: u64) -> Self {
        Self {
            bottleneck_pct: if bottleneck_pct > 100 {
                100
            } else {
                bottleneck_pct
            },
            flood_pct: if flood_pct > 100 { 100 } else { flood_pct },
            min_sample,
        }
    }

    /// Bare-metal config proof (`no_std` invariant): percentages are
    /// already clamped by `new`, so this validates the assembled value —
    /// including `Default`. `min_sample == 0` is LEGAL (verdicts start
    /// from the first sample; the math carries `.max(1)` guards) — only
    /// `> 100` percents are poison. Firmware calls this in its own
    /// `const` block; the default policy is proven below at build time.
    pub const fn validate(&self) {
        assert!(
            self.bottleneck_pct <= 100,
            "POLICY: bottleneck_pct cannot exceed 100 (div-by-zero guard)"
        );
        assert!(
            self.flood_pct <= 100,
            "POLICY: flood_pct cannot exceed 100 (div-by-zero guard)"
        );
    }
}

// COMPILE-TIME GATE: the shipped default policy is proven sane at build.
const _: () = {
    AnomalyPolicy {
        bottleneck_pct: 15,
        flood_pct: 30,
        min_sample: 100,
    }
    .validate();
};

/// `n / ceiling` in percent, clamped to 100 (`ceiling == 0` = no verdict).
#[must_use]
fn percent_of(n: u64, ceiling: u64) -> u8 {
    if ceiling == 0 {
        0
    } else {
        ((n as u128 * 100) / ceiling as u128).min(100) as u8
    }
}

/// Cold anomaly scan over a snapshot (works from a decoded `app.snub`
/// with no live node at hand). Pure math: `u128` percents,
/// `total == 0` guard (no verdicts on silence), saturating everywhere.
///
/// `core`-only: verdicts go to `sink` one by one, so firmware pays only
/// for the anomalies it actually sees. [`find_anomalies_for_snapshot`]
/// is the `alloc` convenience wrapper.
pub fn scan_anomalies_for_snapshot<F: FnMut(Anomaly)>(
    node: &NodeLabel,
    snap: &Snapshot,
    policy: &AnomalyPolicy,
    mut sink: F,
) {
    let catastrophic = snap.catastrophic_faults();
    if catastrophic > 0 {
        sink(Anomaly {
            kind: AnomalyKind::Catastrophic,
            node: *node,
            pct: 100,
            count: catastrophic,
        });
    }
    if snap.shed_stale() > 0 {
        sink(Anomaly {
            kind: AnomalyKind::Desync,
            node: *node,
            pct: 1,
            count: snap.shed_stale(),
        });
    }
    // Front 4: missed heartbeats ignore `min_sample` (like desync) — a
    // single frozen pulse on an idle node is still a lag verdict.
    if snap.pulse_stalls > 0 {
        sink(Anomaly {
            kind: AnomalyKind::PulseStall,
            node: *node,
            pct: snap.max_pulse_lag_ms.min(100) as u8,
            count: snap.pulse_stalls,
        });
    }
    // Memory pressure ignores `min_sample` (like desync): one sample over
    // the line is already a verdict. `memory_pressure` is authoritative;
    // the used/soft compare is the honest fallback for hand-built frames.
    if snap.memory_pressure != 0
        || (snap.memory_soft_kb > 0 && snap.memory_used_kb >= snap.memory_soft_kb)
    {
        let ceiling = if snap.memory_hard_kb > 0 {
            snap.memory_hard_kb
        } else {
            snap.memory_soft_kb
        };
        let pct = percent_of(snap.memory_used_kb, ceiling);
        sink(Anomaly {
            kind: AnomalyKind::MemoryGrowth,
            node: *node,
            pct,
            count: snap.memory_used_kb,
        });
    }
    // Waiter queue is a live gauge, not a counter: compare right now.
    if snap.queue_capacity > 0 {
        let pct = percent_of(snap.queue_depth, snap.queue_capacity);
        if pct > policy.bottleneck_pct {
            sink(Anomaly {
                kind: AnomalyKind::QueueSaturation,
                node: *node,
                pct,
                count: snap.queue_depth,
            });
        }
    }
    let total = snap.admission_total();
    if total >= policy.min_sample.max(1) {
        let pct_of = |n: u64| ((n as u128 * 100) / (total as u128).max(1)).min(100) as u8;
        let bulk = snap.shed_bulkhead();
        if bulk > 0 && pct_of(bulk) > policy.bottleneck_pct {
            sink(Anomaly {
                kind: AnomalyKind::Bottleneck,
                node: *node,
                pct: pct_of(bulk),
                count: bulk,
            });
        }
        let rate = snap.shed_rate();
        if rate > 0 && pct_of(rate) > policy.flood_pct {
            sink(Anomaly {
                kind: AnomalyKind::Flood,
                node: *node,
                pct: pct_of(rate),
                count: rate,
            });
        }
        let preempted = snap.shed_preempted();
        if preempted > 0 && pct_of(preempted) > policy.flood_pct {
            sink(Anomaly {
                kind: AnomalyKind::PreemptStorm,
                node: *node,
                pct: pct_of(preempted),
                count: preempted,
            });
        }
    }
}

/// Cold anomaly scan over ONE LIVE node: the snapshot verdict PLUS
/// the node's own columns the snapshot cannot carry.
///
/// The snapshot is a FIXED wire frame: the counters that live in the
/// node's mirror (an unacknowledged compensation, an unfinished teardown)
/// are invisible to the snapshot-based scan -- and a node whose
/// compensation broke would read `OK` there. This is the NODE-level gate:
/// `assert_no_anomalies!` uses it, and so does the node board.
///
/// The two mirror verdicts ignore `min_sample` (like a catastrophic
/// fault): ONE unproven compensation is a verdict -- the crate does not
/// wait for a sample before saying the protection did not hold.
#[cfg(feature = "std")]
pub fn scan_anomalies_for_node<F: FnMut(Anomaly)>(
    label: &NodeLabel,
    node: &SnubberNode,
    policy: &AnomalyPolicy,
    mut sink: F,
) {
    scan_anomalies_for_snapshot(label, &node.snapshot_v1(), policy, &mut sink);
    // A compensation the reaper never PROVED: the transaction may still
    // be live in the world.
    let uncompensated = node.uncompensated_deliveries();
    if uncompensated > 0 {
        sink(Anomaly {
            kind: AnomalyKind::Uncompensated,
            node: *label,
            pct: 100,
            count: uncompensated,
        });
    }
    // A teardown the reaper never PROVED: the resource may be HALF
    // closed, exactly like a half-compensated transaction.
    let unfinished = node.unfinished_teardowns();
    if unfinished > 0 {
        sink(Anomaly {
            kind: AnomalyKind::UnfinishedTeardown,
            node: *label,
            pct: 100,
            count: unfinished,
        });
    }
    // A CANCEL STORM: the clients left before the answer. The benign
    // share of the SETTLED ticket exits crossed the flood threshold --
    // the perimeter is shedding most of its traffic. It is NOT a fault
    // (a benign exit never feeds the streak), but it is an operational
    // verdict: the service answers nobody.
    let benign = node.slot_benign_releases();
    let settled = node.slot_started().saturating_sub(node.slot_live());
    if settled >= policy.min_sample.max(1) {
        let pct = ((benign as u128 * 100) / (settled as u128)).min(100) as u8;
        if pct > policy.flood_pct {
            sink(Anomaly {
                kind: AnomalyKind::CancelStorm,
                node: *label,
                pct,
                count: benign,
            });
        }
    }
}

/// Cold anomaly scan over ONE LIVE node, collected into a `Vec`.
#[cfg(feature = "std")]
#[must_use]
pub fn find_anomalies_for_node(node: &SnubberNode, policy: &AnomalyPolicy) -> Vec<Anomaly> {
    let mut out = Vec::new();
    scan_anomalies_for_node(&node.name().label(), node, policy, |anomaly| {
        out.push(anomaly)
    });
    out
}

/// Cold anomaly scan collected into a `Vec` (`alloc` convenience).
#[cfg(feature = "alloc")]
#[must_use]
pub fn find_anomalies_for_snapshot(
    node: &NodeLabel,
    snap: &Snapshot,
    policy: &AnomalyPolicy,
) -> Vec<Anomaly> {
    let mut out = Vec::new();
    scan_anomalies_for_snapshot(node, snap, policy, |anomaly| out.push(anomaly));
    out
}

/// Cold anomaly scan over ONE stats snapshot. Call on a cached
/// `stats()`, never in admission.
#[cfg(feature = "std")]
#[must_use]
pub fn find_anomalies(
    node: &NodeLabel,
    stats: &SnubberStats,
    policy: &AnomalyPolicy,
) -> Vec<Anomaly> {
    find_anomalies_for_snapshot(node, &Snapshot::from_stats(stats, 0), policy)
}

/// Render the 5-line pulse table into any `fmt::Write` (no alloc —
/// usable on firmware / in `no_std`). Percent math is `u128`, guarded.
pub fn write_health<W: fmt::Write>(
    w: &mut W,
    node: &NodeLabel,
    snap: &Snapshot,
    policy: &AnomalyPolicy,
) -> fmt::Result {
    let total = snap.admission_total();
    let pct_of = |n: u64| {
        if total == 0 {
            0u8
        } else {
            ((n as u128 * 100) / (total as u128)).min(100) as u8
        }
    };
    let verdict = |n: u64, trip: u8| {
        if total < policy.min_sample.max(1) {
            "OK"
        } else if pct_of(n) > trip {
            "WARN"
        } else {
            "OK"
        }
    };
    writeln!(w, "[PROTECTION PULSE] node=\"{node}\"")?;
    writeln!(w, "CRITICAL: {} breaches", snap.catastrophic_faults())?;
    writeln!(
        w,
        "  bulk_path  | calls: {} | shed_bulk: {} ({}%) | {}",
        total,
        snap.shed_bulkhead(),
        pct_of(snap.shed_bulkhead()),
        verdict(snap.shed_bulkhead(), policy.bottleneck_pct)
    )?;
    writeln!(
        w,
        "  spam_path  | calls: {} | shed_rate: {} ({}%) | {}",
        total,
        snap.shed_rate(),
        pct_of(snap.shed_rate()),
        verdict(snap.shed_rate(), policy.flood_pct)
    )?;
    writeln!(
        w,
        "  stale_path | calls: {} | shed_stale: {} | {}",
        total,
        snap.shed_stale(),
        if snap.shed_stale() > 0 { "WARN" } else { "OK" }
    )?;
    Ok(())
}

/// Counter deltas between two snapshots of the SAME node.
///
/// `before.diff(&after)` = `after - before`, every field saturating:
/// a restarted process (generation bump, counters reset) yields zeros,
/// never underflow. Pure `Copy` math — no wire change, no IO, no alloc.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct SnapshotDiff {
    /// New admissions.
    pub total_started: u64,
    /// New clean commits.
    pub committed: u64,
    /// New planned aborts.
    pub explicit_aborts: u64,
    /// New implicit drops.
    pub implicit_drops: u64,
    /// New payload rejections.
    pub poisoned_rejected: u64,
    /// New stale-epoch cuts.
    pub stale_epochs_rejected: u64,
    /// New bulkhead rejections.
    pub bulkhead_rejections: u64,
    /// New evictions.
    pub evicted: u64,
    /// New preemptions.
    pub preempted: u64,
    /// New breaker fast rejections.
    pub breaker_rejections: u64,
    /// New breaker trips.
    pub breaker_trips: u64,
    /// New watchdog timeouts.
    pub timeouts_fired: u64,
    /// New rate rejections.
    pub rate_rejected: u64,
    /// New windowed-batch outcomes.
    pub window_outcomes: u64,
    /// New windowed-batch failures.
    pub window_failures: u64,
    /// New poison recoveries.
    pub poison_recoveries: u64,
    /// Generation delta (0 unless the process restarted).
    pub generation: u64,
    /// Per-kind report deltas ([`super::FaultKind::index`] order).
    pub reported: [u64; super::FaultKind::COUNT],
    /// New missed pulses.
    pub pulse_stalls: u64,
    /// Growth of the worst pulse lag.
    pub max_pulse_lag_ms: u64,
    /// New admissions refused under memory pressure.
    pub memory_rejections: u64,
    /// Growth of the memory peak, KiB.
    pub memory_peak_kb: u64,
    /// Sampled memory before the window, KiB.
    pub memory_used_kb_from: u64,
    /// Sampled memory after the window, KiB.
    pub memory_used_kb_to: u64,
    /// Pressure flag before the window (0/1).
    pub memory_pressure_from: u8,
    /// Pressure flag after the window (0/1).
    pub memory_pressure_to: u8,
    /// Waiter queue depth before the window.
    pub queue_depth_from: u64,
    /// Waiter queue depth after the window.
    pub queue_depth_to: u64,
    /// Breaker position before the window (0 Closed, 1 Open, 2 HalfOpen).
    pub breaker_state_from: u8,
    /// Breaker position after the window.
    pub breaker_state_to: u8,
}

impl SnapshotDiff {
    /// No counter moved and the breaker position stayed put.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.total_started == 0
            && self.committed == 0
            && self.explicit_aborts == 0
            && self.implicit_drops == 0
            && self.poisoned_rejected == 0
            && self.stale_epochs_rejected == 0
            && self.bulkhead_rejections == 0
            && self.evicted == 0
            && self.preempted == 0
            && self.breaker_rejections == 0
            && self.breaker_trips == 0
            && self.timeouts_fired == 0
            && self.rate_rejected == 0
            && self.window_outcomes == 0
            && self.window_failures == 0
            && self.poison_recoveries == 0
            && self.generation == 0
            && self.reported.iter().all(|&v| v == 0)
            && self.pulse_stalls == 0
            && self.max_pulse_lag_ms == 0
            && self.memory_rejections == 0
            && self.memory_peak_kb == 0
            && self.memory_used_kb_from == self.memory_used_kb_to
            && self.memory_pressure_from == self.memory_pressure_to
            && self.queue_depth_from == self.queue_depth_to
            && self.breaker_state_from == self.breaker_state_to
    }

    /// Catastrophic deltas: panic + timeout + process-died + implicit drops.
    #[must_use]
    pub fn catastrophic_faults(&self) -> u64 {
        self.reported[super::FaultKind::Panic.index()]
            .saturating_add(self.reported[super::FaultKind::Timeout.index()])
            .saturating_add(self.reported[super::FaultKind::ProcessDied.index()])
            .saturating_add(self.implicit_drops)
    }

    /// Four ASCII lines into any `fmt::Write` (no allocation).
    pub fn write_summary(&self, w: &mut impl fmt::Write) -> fmt::Result {
        writeln!(
            w,
            "diff: admitted +{} committed +{} aborted +{} dropped +{}",
            self.total_started, self.committed, self.explicit_aborts, self.implicit_drops
        )?;
        writeln!(
            w,
            "      bulkhead +{} evicted +{} preempted +{} rate +{} stale +{}",
            self.bulkhead_rejections,
            self.evicted,
            self.preempted,
            self.rate_rejected,
            self.stale_epochs_rejected
        )?;
        writeln!(
            w,
            "      breaker {}->{} trips +{} timeouts +{} pulse +{} lag +{}ms",
            breaker_name(self.breaker_state_from),
            breaker_name(self.breaker_state_to),
            self.breaker_trips,
            self.timeouts_fired,
            self.pulse_stalls,
            self.max_pulse_lag_ms
        )?;
        writeln!(
            w,
            "      memory {}->{}kb peak +{}kb reject +{} pressure {}->{} queue {}->{}",
            self.memory_used_kb_from,
            self.memory_used_kb_to,
            self.memory_peak_kb,
            self.memory_rejections,
            pressure_name(self.memory_pressure_from),
            pressure_name(self.memory_pressure_to),
            self.queue_depth_from,
            self.queue_depth_to
        )
    }
}

impl Snapshot {
    /// Deltas from `self` (earlier) to `later` for the same node.
    ///
    /// All subtraction is saturating, so sampling across a process
    /// restart degrades to zeros instead of wrapping.
    #[must_use]
    pub fn diff(&self, later: &Self) -> SnapshotDiff {
        let d = |before: u64, after: u64| after.saturating_sub(before);
        let mut reported = [0u64; super::FaultKind::COUNT];
        for (slot, (&a, &b)) in reported
            .iter_mut()
            .zip(self.reported.iter().zip(later.reported.iter()))
        {
            *slot = b.saturating_sub(a);
        }
        SnapshotDiff {
            total_started: d(self.total_started, later.total_started),
            committed: d(self.committed, later.committed),
            explicit_aborts: d(self.explicit_aborts, later.explicit_aborts),
            implicit_drops: d(self.implicit_drops, later.implicit_drops),
            poisoned_rejected: d(self.poisoned_rejected, later.poisoned_rejected),
            stale_epochs_rejected: d(self.stale_epochs_rejected, later.stale_epochs_rejected),
            bulkhead_rejections: d(self.bulkhead_rejections, later.bulkhead_rejections),
            evicted: d(self.evicted, later.evicted),
            preempted: d(self.preempted, later.preempted),
            breaker_rejections: d(self.breaker_rejections, later.breaker_rejections),
            breaker_trips: d(self.breaker_trips, later.breaker_trips),
            timeouts_fired: d(self.timeouts_fired, later.timeouts_fired),
            rate_rejected: d(self.rate_rejected, later.rate_rejected),
            window_outcomes: d(self.window_outcomes, later.window_outcomes),
            window_failures: d(self.window_failures, later.window_failures),
            poison_recoveries: d(self.poison_recoveries, later.poison_recoveries),
            generation: d(self.generation, later.generation),
            reported,
            pulse_stalls: d(self.pulse_stalls, later.pulse_stalls),
            max_pulse_lag_ms: d(self.max_pulse_lag_ms, later.max_pulse_lag_ms),
            memory_rejections: d(self.memory_rejections, later.memory_rejections),
            memory_peak_kb: d(self.memory_peak_kb, later.memory_peak_kb),
            memory_used_kb_from: self.memory_used_kb,
            memory_used_kb_to: later.memory_used_kb,
            memory_pressure_from: self.memory_pressure,
            memory_pressure_to: later.memory_pressure,
            queue_depth_from: self.queue_depth,
            queue_depth_to: later.queue_depth,
            breaker_state_from: self.breaker_state,
            breaker_state_to: later.breaker_state,
        }
    }
}

/// Breaker position code as text (`0/1/2` → `CLOSED/OPEN/HALF`).
#[must_use]
fn breaker_name(code: u8) -> &'static str {
    match code {
        1 => "OPEN",
        2 => "HALF",
        _ => "CLOSED",
    }
}

/// Memory pressure code as text (`0/1` → `ok/PRESSURE`).
#[must_use]
fn pressure_name(code: u8) -> &'static str {
    if code == 0 {
        "ok"
    } else {
        "PRESSURE"
    }
}

/// ASCII triage card for one node's cold snapshot (no allocation).
///
/// One verdict line, then one line per counter group: breaker, admits,
/// faults, shed, pulse, memory, queue, tape. Safe to `fmt::Write` into a
/// stack buffer or a log sink on a cold path. Percentages use `u128`
/// and a `total == 0` guard.
pub fn write_triage(w: &mut impl fmt::Write, node: &NodeLabel, snap: &Snapshot) -> fmt::Result {
    write_triage_core(w, node, snap, None, None)
}

/// The node's LIVE columns: the counters the fixed wire frame cannot
/// carry.
///
/// They live in the node's own mirror (an unproven compensation, an
/// unfinished teardown, the pending teardowns, the lost hand-offs): the
/// snapshot is a FIXED frame, so a shipped artifact cannot show them --
/// only a node that is still alive can.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LiveColumns {
    /// Deliveries whose compensation was never proven.
    pub uncompensated_deliveries: u64,
    /// Teardowns whose end was never proven.
    pub unfinished_teardowns: u64,
    /// Resources handed over whose teardown is still pending.
    pub pending_teardowns: u64,
    /// Resource hand-offs that could not be delivered.
    pub resource_handovers_lost: u64,
}

/// Triage card for ONE LIVE node: the snapshot PLUS the live columns.
///
/// The verdict accounts for the live columns: an unproven compensation or
/// an unfinished teardown is `CRIT` (the protection did not hold), not a
/// `WARN`.
#[cfg(feature = "std")]
pub fn write_triage_node(w: &mut impl fmt::Write, node: &SnubberNode) -> fmt::Result {
    let live = LiveColumns {
        uncompensated_deliveries: node.uncompensated_deliveries(),
        unfinished_teardowns: node.unfinished_teardowns(),
        pending_teardowns: node.pending_teardowns(),
        resource_handovers_lost: node.resource_handovers_lost(),
    };
    // The ticket's own ledger: node-level, never in the frozen frame.
    let tickets = TicketColumns {
        started: node.slot_started(),
        committed: node.slot_committed(),
        failed: node.slot_failed(),
        benign: node.slot_benign_releases(),
    };
    write_triage_core(
        w,
        &node.name().label(),
        &node.snapshot_v1(),
        Some(&live),
        Some(&tickets),
    )
}

/// The TICKET's live columns (node-level, never in the wire frame).
///
/// The ticket keeps its own four-column ledger, so the card needs its
/// own block: the benign share is the number an operator asks for
/// ("70 % of the clients left before the answer").
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct TicketColumns {
    /// Tickets admitted.
    started: u64,
    /// Tickets that finished successfully.
    committed: u64,
    /// Tickets whose exit was booked as a fault.
    failed: u64,
    /// Tickets that exited as a client-side exit.
    benign: u64,
}

/// The card renderer: the snapshot verdict plus the optional live block.
fn write_triage_core(
    w: &mut impl fmt::Write,
    node: &NodeLabel,
    snap: &Snapshot,
    live: Option<&LiveColumns>,
    tickets: Option<&TicketColumns>,
) -> fmt::Result {
    let total = snap.admission_total();
    let commit_pct = if total == 0 {
        0
    } else {
        ((snap.committed as u128 * 100) / total as u128).min(100) as u8
    };
    let shed = snap
        .shed_bulkhead()
        .saturating_add(snap.shed_rate())
        .saturating_add(snap.shed_stale())
        .saturating_add(snap.shed_preempted());
    // The live columns decide the verdict too: a broken compensation or
    // an unfinished teardown is CRIT -- the protection did not hold.
    let broken = live.is_some_and(|l| l.uncompensated_deliveries > 0 || l.unfinished_teardowns > 0);
    let verdict = if snap.catastrophic_faults() > 0 || broken {
        "CRIT"
    } else if shed > 0
        || snap.pulse_stalls > 0
        || snap.breaker_state != 0
        || snap.memory_pressure != 0
        || (snap.queue_capacity > 0 && snap.queue_depth >= snap.queue_capacity)
    {
        "WARN"
    } else {
        "OK"
    };
    writeln!(w, "[PROTECTION TRIAGE] node=\"{node}\" verdict={verdict}")?;
    writeln!(w, "  breaker  {}", breaker_name(snap.breaker_state))?;
    writeln!(
        w,
        "  admits   {} (committed {} / {}%)",
        total, snap.committed, commit_pct
    )?;
    writeln!(
        w,
        "  faults   drops={} panics={} timeouts={} died={}",
        snap.implicit_drops,
        snap.reported[super::FaultKind::Panic.index()],
        snap.reported[super::FaultKind::Timeout.index()],
        snap.reported[super::FaultKind::ProcessDied.index()]
    )?;
    writeln!(
        w,
        "  shed     bulk={} evict={} rate={} stale={} preempt={}",
        snap.shed_bulkhead(),
        snap.evicted,
        snap.shed_rate(),
        snap.shed_stale(),
        snap.shed_preempted()
    )?;
    writeln!(
        w,
        "  pulse    stalls={} lag={}ms",
        snap.pulse_stalls, snap.max_pulse_lag_ms
    )?;
    writeln!(
        w,
        "  memory   used={}kb peak={}kb soft={}kb hard={}kb pressure={} rejects={}",
        snap.memory_used_kb,
        snap.memory_peak_kb,
        snap.memory_soft_kb,
        snap.memory_hard_kb,
        pressure_name(snap.memory_pressure),
        snap.memory_rejections
    )?;
    writeln!(
        w,
        "  queue    depth={} cap={} ({}%)",
        snap.queue_depth,
        snap.queue_capacity,
        percent_of(snap.queue_depth, snap.queue_capacity)
    )?;
    match live {
        Some(live) => {
            writeln!(
                w,
                "  live     uncompensated={} unfinished_teardowns={} pending_teardowns={} handovers_lost={}",
                live.uncompensated_deliveries,
                live.unfinished_teardowns,
                live.pending_teardowns,
                live.resource_handovers_lost
            )?;
        }
        None => {
            // The snapshot is a FIXED wire frame: the live columns cannot
            // ride in it. Say so ON the card -- a card that reads `OK`
            // while it never looked at an uncompensated delivery is a card
            // that lies by omission. The node-level card
            // (`write_triage_node`) is the one that carries them.
            writeln!(
                w,
                "  live     unavailable (snapshot-only card -- use write_triage_node)"
            )?;
        }
    }
    match tickets {
        Some(t) => {
            let pct = if t.started == 0 {
                0
            } else {
                ((t.benign as u128 * 100) / (t.started as u128)).min(100) as u8
            };
            writeln!(
                w,
                "  tickets  started={} committed={} failed={} benign={} ({}% left before the answer)",
                t.started, t.committed, t.failed, t.benign, pct
            )?;
        }
        None => {
            // The ticket ledger is node-level: a snapshot-only card never
            // looked at it, and it says so instead of omitting the line.
            writeln!(
                w,
                "  tickets  unavailable (snapshot-only card -- use write_triage_node)"
            )?;
        }
    }
    match snap.tape.newest() {
        Some(last) => writeln!(
            w,
            "  tape     events={} last={}/{}@{}",
            snap.tape.len(),
            last.epoch,
            last.task_id,
            last.code
        ),
        None => writeln!(w, "  tape     events=0 last=none"),
    }
}

/// Std convenience: print the pulse table to stderr (dev shortcut /
/// telemetry console trigger). Cold path — snapshot first, render outside the lock.
#[cfg(feature = "std")]
pub fn print_health(node: &NodeLabel, snap: &Snapshot, policy: &AnomalyPolicy) {
    let mut buf = StdBuf;
    let _ = write_health(&mut buf, node, snap, policy);
}

#[cfg(feature = "std")]
struct StdBuf;
#[cfg(feature = "std")]
impl fmt::Write for StdBuf {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        use std::io::Write as _;
        let _ = std::io::stderr().write_all(s.as_bytes());
        Ok(())
    }
}

/// One-line diagnosis for bug reports, e.g.
/// `[DIAG 0x8FA3 worker bulkhead_starvation 92%]`.
/// Pure + `String`-free core: renders into `fmt::Write`.
pub fn write_diagnostic_line<W: fmt::Write>(
    w: &mut W,
    node: &NodeLabel,
    anomaly: &Anomaly,
    snap: &Snapshot,
) -> fmt::Result {
    write!(
        w,
        "[DIAG 0x{:04X} {} {} {}%]",
        diagnostic_hash(node, snap) & 0xFFFF,
        node,
        anomaly.kind.code(),
        anomaly.pct
    )
}

/// Std convenience: the diagnostic line as a `String` (issue text).
#[cfg(feature = "std")]
#[must_use]
pub fn diagnostic_line(node: &NodeLabel, anomaly: &Anomaly, snap: &Snapshot) -> String {
    format!(
        "[DIAG 0x{:04X} {} {} {}%]",
        diagnostic_hash(node, snap) & 0xFFFF,
        node,
        anomaly.kind.code(),
        anomaly.pct
    )
}

/// Borrowed in-memory node aggregate (no I/O, no threads, no paths).
///
/// The app owns it (`let set = NodeSet::new(); set.register(..)`),
/// polls cold snapshots, scans anomalies, sums counters with `saturating_add`.
#[cfg(feature = "std")]
#[derive(Default)]
pub struct NodeSet<'a> {
    nodes: Vec<(NodeLabel, &'a SnubberNode)>,
}

#[cfg(feature = "std")]
impl<'a> NodeSet<'a> {
    /// Empty set.
    #[must_use]
    pub fn new() -> Self {
        Self { nodes: Vec::new() }
    }

    /// Register one node handle (explicit, reversible via `clear`).
    ///
    /// The label comes from the NODE ITSELF, so a runtime-named node
    /// (`NodeName::Owned`) is visible in the anomaly rows instead of a
    /// `<owned>` marker.
    pub fn register(&mut self, node: &'a SnubberNode) {
        let label = node.name().label();
        self.nodes.push((label, node));
    }

    /// Register one node handle under an explicit label.
    pub fn register_as(&mut self, label: NodeLabel, node: &'a SnubberNode) {
        self.nodes.push((label, node));
    }

    /// Forget all handles (nodes keep living; only the set clears).
    pub fn clear(&mut self) {
        self.nodes.clear();
    }

    /// Handles in the set.
    #[must_use]
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// `true` when no handles registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Cold snapshots of every member node (oldest registration first).
    #[must_use]
    pub fn snapshots(&self) -> Vec<(NodeLabel, Snapshot)> {
        self.nodes
            .iter()
            .map(|(label, node)| (*label, node.snapshot_v1()))
            .collect()
    }

    /// Anomaly scan across the whole set (cold, pure math).
    #[must_use]
    pub fn find_all_anomalies(&self, policy: &AnomalyPolicy) -> Vec<Anomaly> {
        let mut out = Vec::new();
        for (label, node) in &self.nodes {
            // The NODE-level scan: the snapshot verdict PLUS the node's
            // own columns (an unproven compensation, an unfinished
            // teardown) -- the fixed wire frame cannot carry them.
            scan_anomalies_for_node(label, node, policy, |anomaly| out.push(anomaly));
        }
        out
    }

    /// Sum of `catastrophic_faults()` over the set (saturating).
    #[must_use]
    pub fn total_faults(&self) -> u64 {
        self.nodes
            .iter()
            .map(|(_, n)| n.stats().catastrophic_faults())
            .fold(0u64, |a, b| a.saturating_add(b))
    }

    /// Catastrophic fault sum (same ledger as [`total_faults`](Self::total_faults);
    /// kept as the spec-name alias so monitors read intent, not arithmetic).
    #[must_use]
    pub fn total_catastrophic_faults(&self) -> u64 {
        self.total_faults()
    }

    /// Hydraulic shedding triple `(bulkhead, rate, stale)` summed over the set.
    #[must_use]
    pub fn total_hydraulic_shed(&self) -> (u64, u64, u64) {
        let mut bulk = 0u64;
        let mut rate = 0u64;
        let mut stale = 0u64;
        for (_, n) in &self.nodes {
            let s = n.stats();
            bulk = bulk.saturating_add(s.shed_bulkhead());
            rate = rate.saturating_add(s.shed_rate());
            stale = stale.saturating_add(s.shed_stale());
        }
        (bulk, rate, stale)
    }

    /// `true` when any member breaker is not `Closed`.
    #[must_use]
    pub fn is_any_breaker_tripped(&self) -> bool {
        self.nodes
            .iter()
            .any(|(_, n)| n.stats().breaker_state != super::BreakerState::Closed)
    }

    /// One summary line per node into `sink` (cold path only).
    pub fn dump_summary<F: FnMut(&str)>(&self, mut sink: F) {
        for (name, node) in &self.nodes {
            let s = node.stats();
            // Fixed-width rendering without `format!` on the hot path:
            // this runs on the cold diagnostic path only.
            let line = format!(
                "{} started={} committed={} aborts={} implicit={} catastrophic={} breaker={:?}",
                name,
                s.total_started,
                s.committed,
                s.explicit_aborts,
                s.implicit_drops,
                s.catastrophic_faults(),
                s.breaker_state,
            );
            sink(&line);
        }
    }
}

/// Test/CI gate: fail red when the node sheds or breaches past policy.
///
/// ```rust,no_run
/// use snubber::{AnomalyPolicy, SnubberNode, assert_no_anomalies};
/// let node = SnubberNode::builder("worker").build();
/// assert_no_anomalies!(&node);
/// ```
#[cfg(feature = "std")]
#[macro_export]
macro_rules! assert_no_anomalies {
    ($node:expr) => {
        $crate::assert_no_anomalies!($node, &$crate::AnomalyPolicy::default())
    };
    ($node:expr, $policy:expr) => {{
        let __node = $node;
        let __stats = __node.stats();
        let __name = __node.name();
        // The NODE-level scan: the snapshot verdict PLUS the node's own
        // columns (an unproven compensation, an unfinished teardown). The
        // fixed wire frame cannot carry them, and a node whose
        // compensation broke must NOT read OK here.
        let __hits = $crate::find_anomalies_for_node(__node, $policy);
        assert!(
            __hits.is_empty(),
            "protection anomalies on node {:?}: {:?} (stats: {:?})",
            __name,
            __hits,
            __stats
        );
    }};
}
