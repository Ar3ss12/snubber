//! profile.rs — The profile: the stage spans, the saturating clock, the state behind them.

use super::*;

impl StageKind {
    /// `Copy` code for profiles crossing an FFI or log boundary.
    #[inline]
    #[must_use]
    pub const fn code(self) -> u8 {
        match self {
            Self::Work => 0,
            Self::Wait => 1,
        }
    }

    /// Decodes a code, saturating unknown values to [`StageKind::Work`].
    #[inline]
    #[must_use]
    pub const fn from_code(code: u8) -> Self {
        if code == 1 {
            Self::Wait
        } else {
            Self::Work
        }
    }
}

impl ExecutionProfile {
    /// A CPU clock was attached at arming time.
    #[inline]
    #[must_use]
    pub const fn has_cpu(&self) -> bool {
        self.flags & PROFILE_HAS_CPU != 0
    }

    /// A duration was clamped at `u32::MAX` microseconds.
    #[inline]
    #[must_use]
    pub const fn saturated(&self) -> bool {
        self.flags & PROFILE_SATURATED != 0
    }

    /// More than [`PROFILE_STAGES`] named stages were recorded.
    #[inline]
    #[must_use]
    pub const fn stage_overflow(&self) -> bool {
        self.flags & PROFILE_STAGE_OVERFLOW != 0
    }

    /// CPU time as a percentage of guard wall time (0–100, saturating).
    #[inline]
    #[must_use]
    pub fn cpu_utilization_pct(&self) -> u8 {
        if self.work_wall_us == 0 {
            return 0;
        }
        let pct = self.work_cpu_us as u64 * 100 / self.work_wall_us as u64;
        pct.min(100) as u8
    }

    /// Guard spent under 20% CPU while holding a slot: IO-starved, not
    /// compute-bound. Always `false` without a CPU clock.
    #[inline]
    #[must_use]
    pub fn is_io_starved(&self) -> bool {
        self.has_cpu() && self.cpu_utilization_pct() < 20
    }

    /// Longest recorded stage (`None` when no timed checkpoint ran).
    #[must_use]
    pub fn slowest_stage(&self) -> Option<StageSpan> {
        self.stage_slice().iter().copied().max_by_key(|s| s.wall_us)
    }

    /// Recorded stages; `stage_count` is caller-settable, so it is
    /// clamped to the fixed array to keep slicing panic-free.
    pub(super) fn stage_slice(&self) -> &[StageSpan] {
        let n = (self.stage_count as usize).min(self.stages.len());
        &self.stages[..n]
    }

    /// ASCII profile line + one line per stage (`fmt::Write`, no allocation).
    pub fn write_summary(&self, out: &mut impl core::fmt::Write) -> core::fmt::Result {
        writeln!(
            out,
            "profile admit={}us dwell={}us work={}us cpu={}us({}%) settle={}us stages={}{}{}",
            self.admit_us,
            self.dwell_us,
            self.work_wall_us,
            self.work_cpu_us,
            self.cpu_utilization_pct(),
            self.settle_us,
            self.stage_count,
            if self.saturated() { " sat" } else { "" },
            if self.stage_overflow() {
                " overflow"
            } else {
                ""
            },
        )?;
        for span in self.stage_slice() {
            writeln!(
                out,
                "  {} {} {}us",
                span.label,
                match span.kind {
                    StageKind::Work => "work",
                    StageKind::Wait => "wait",
                },
                span.wall_us
            )?;
        }
        Ok(())
    }
}

impl ProfileState {
    pub(super) fn new(
        wall: NanoClock,
        cpu: Option<NanoClock>,
        t_enter: u64,
        t_admit: u64,
        cpu_admit: u64,
        queue_wait_ms: u64,
    ) -> Self {
        Self {
            wall,
            cpu,
            last_ns: t_admit,
            cpu_armed_ns: cpu_admit,
            admit_ns: t_admit.saturating_sub(t_enter),
            dwell_ns: queue_wait_ms.saturating_mul(1_000_000),
            work_ns: 0,
            spans: [StageSpan::default(); PROFILE_STAGES],
            count: 0,
            overflow: false,
            saturated: false,
            open_label: "",
            open_kind: StageKind::Work,
        }
    }

    pub(super) fn push_span(&mut self, label: &'static str, kind: StageKind, ns: u64) {
        if label.is_empty() {
            return;
        }
        if ns / 1_000 > u32::MAX as u64 {
            self.saturated = true;
        }
        let idx = self.count as usize;
        if idx < PROFILE_STAGES {
            self.spans[idx] = StageSpan {
                label,
                wall_us: to_us(ns),
                kind,
            };
            self.count += 1;
        } else {
            self.overflow = true;
        }
    }

    pub(super) fn checkpoint(&mut self, now: u64, label: &'static str, kind: StageKind) {
        let delta = now.saturating_sub(self.last_ns);
        self.work_ns = self.work_ns.saturating_add(delta);
        let (prev_label, prev_kind) = (self.open_label, self.open_kind);
        self.push_span(prev_label, prev_kind, delta);
        self.last_ns = now;
        self.open_label = label;
        self.open_kind = kind;
    }

    pub(super) fn snapshot_at(&self, now: u64, cpu_now: u64) -> ExecutionProfile {
        let trailing = now.saturating_sub(self.last_ns);
        let work_ns = self.work_ns.saturating_add(trailing);
        let mut stages = self.spans;
        let mut count = self.count;
        let mut overflow = self.overflow;
        if !self.open_label.is_empty() {
            if (count as usize) < PROFILE_STAGES {
                stages[count as usize] = StageSpan {
                    label: self.open_label,
                    wall_us: to_us(trailing),
                    kind: self.open_kind,
                };
                count += 1;
            } else {
                overflow = true;
            }
        }
        let mut flags = 0u16;
        if self.cpu.is_some() {
            flags |= PROFILE_HAS_CPU;
        }
        if overflow {
            flags |= PROFILE_STAGE_OVERFLOW;
        }
        let ceiling = u32::MAX as u64 * 1_000;
        if self.saturated || work_ns > ceiling || self.admit_ns > ceiling || self.dwell_ns > ceiling
        {
            flags |= PROFILE_SATURATED;
        }
        ExecutionProfile {
            admit_us: to_us(self.admit_ns),
            dwell_us: to_us(self.dwell_ns),
            work_wall_us: to_us(work_ns),
            work_cpu_us: if self.cpu.is_some() {
                to_us(cpu_now.saturating_sub(self.cpu_armed_ns))
            } else {
                0
            },
            settle_us: 0,
            stage_count: count,
            flags,
            stages,
        }
    }
}

/// Nanoseconds to saturated microseconds.
#[inline]
pub(super) fn to_us(ns: u64) -> u32 {
    (ns / 1_000).min(u32::MAX as u64) as u32
}

/// Streak trip shared by the settle paths (`TrackedGuard::settle_implicit`,
/// `TrackedGuard::check_timeout`) and by `SnubberNode::report`: when the
/// consecutive-failure streak reaches `trip_after_failures`, trip from
/// Closed (fresh trip — HalfOpen with the probe scheduled on the next
/// `enter`, trip counter +1) or schedule the probe from Open. A HalfOpen
/// breaker already has its probe — re-arming here would open a SECOND
/// probe and inflate `breaker_trips`. Caller holds the node lock.
pub(super) fn streak_trip_locked(inner: &mut NodeInner) {
    let trips = inner.trip_after_failures;
    if trips == 0 || inner.admission.streak() < trips {
        return;
    }
    match inner.admission.breaker() {
        BreakerState::Closed => {
            if inner.admission.set_breaker(BreakerState::HalfOpen) {
                inner.half_open_probe = false;
                inner.stats.breaker_trips = inner.stats.breaker_trips.saturating_add(1);
            }
        }
        BreakerState::Open => {
            inner.admission.set_breaker(BreakerState::HalfOpen);
            inner.half_open_probe = false;
        }
        BreakerState::HalfOpen => {}
    }
}
