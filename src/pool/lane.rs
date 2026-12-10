//! lane.rs — One pool lane: the state that belongs to exactly ONE supervised child.
//!
//! A lane owns its drain, so the armed table, the single `OP_STATE`
//! scratch slot and `take_armed`'s exactly-once contract stay meaningful —
//! they now describe one worker instead of a merged crowd.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crate::memory::MemoryVerdict;
use crate::supervisor::{
    DrainCounters, GenerationClock, MemoryPolicy, PipeDrain, ProcessToken, ReplayPolicy,
    RescuedToken, RestartDecision, RestartTracker, StateDigest,
};

use super::report::LaneSnapshot;
use super::task::task_lane;
use super::{PoolConfig, PoolError};

/// How many REFUSED tokens one lane keeps (see
/// [`PoolLane::take_refused_tokens`]).
///
/// The refused list is a FORENSIC buffer, not a queue: a broken child
/// that floods the pipe with foreign tokens must not be able to eat the
/// supervisor's memory. The lane keeps the NEWEST [`REFUSED_SLOTS_MAX`]
/// refused tokens and COUNTS every one it dropped
/// ([`PoolLane::refused_overflow`]).
pub const REFUSED_SLOTS_MAX: usize = 64;

/// How a reaped child is classified from ITS OWN drain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ReapClass {
    /// An un-settled arm frame was still in the pipe at death.
    Ambush,
    /// At least one `OP_COMMIT` was seen and no arm is left un-settled.
    Escape,
    /// Neither an arm nor a commit: the worker died before settling anything.
    Stillborn,
    /// The drain did not reach EOF inside the grace window. No token is
    /// claimed and no class is guessed; the app must treat the lane as
    /// unverifiable (a healthy storm reports zero of these). The last
    /// verified `StateDigest`, if any, is still returned — it passed the
    /// full-frame CRC but may be stale.
    Deadlocked,
}

/// One reap: classification, rescued token and the per-lane restart order.
#[must_use = "a PoolReap carries the rescued token and the restart decision — match or forward it, never drop it"]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolReap {
    /// Lane index this child belonged to.
    pub lane: usize,
    /// Generation for the SUCCESSOR child (the lane clock was bumped once).
    pub generation: u64,
    /// Exit code as observed by the app (`None` = killed/hung from outside).
    pub exit_code: Option<i32>,
    /// Rescue classification.
    pub class: ReapClass,
    /// The OLDEST un-settled token (`Some` for [`ReapClass::Ambush`]); the
    /// APP runs the rollback, the crate only hands the bytes back. Further
    /// open transactions come from [`PoolLane::take_rescued_tokens`].
    ///
    /// `None` for an Ambush whose tokens were all REFUSED as foreign
    /// (another lane's namespace): the hardware is still held, but this
    /// supervisor must not release it — the bytes are in
    /// [`PoolLane::take_refused_tokens`].
    ///
    /// The token carries the MARK: `replayed` says the frame named a task
    /// id this lane had ALREADY settled (a captured frame, re-sent — or a
    /// legitimate re-arm in an app that reuses task ids). The app decides
    /// what that means: skip the compensation or run it (it is idempotent
    /// by contract).
    pub token: Option<RescuedToken>,
    /// Last verified `StateDigest` offered by this child (handoff payload).
    pub state: Option<StateDigest>,
    /// Frame counters observed by this child's drain.
    pub counters: DrainCounters,
    /// `true` when EOF was not observed inside the grace window.
    pub deadlock: bool,
    /// Per-lane restart order (the app owns sleep + spawn).
    pub decision: RestartDecision,
}

impl PoolReap {
    /// Cooling pause when the lane is allowed to respawn, ms.
    #[must_use]
    pub const fn respawn_delay_ms(&self) -> Option<u64> {
        match self.decision {
            RestartDecision::Restart { delay_ms, .. } => Some(delay_ms),
            RestartDecision::Stop | RestartDecision::GiveUp { .. } => None,
        }
    }
}

#[derive(Debug)]
/// One lane's mutable state, always read under `PoolLane::state`'s mutex.
///
/// `pid` and `drain` are written back-to-back in `attach` with no panic
/// point between them (`Some(pid)` and `Some(drain)` are moves, and no
/// allocation or user code runs between the two stores). A poison recovery
/// therefore cannot observe `pid: Some` with `drain: None`; if either store
/// is ever moved behind user code or an allocation, make this one
/// `Option<(u32, PipeDrain)>` atomically.
struct LaneState {
    clock: GenerationClock,
    tracker: RestartTracker,
    memory: MemoryPolicy,
    pid: Option<u32>,
    drain: Option<PipeDrain>,
    reaps: u64,
    rescued: u64,
    /// Armed tokens that did NOT fit in [`PoolReap::token`] — the rest of
    /// the table, oldest first. Each carries its mark (a re-arm of a
    /// settled id) — the app decides what a replayed rescue means.
    rescued_tokens: Vec<RescuedToken>,
    /// Armed tokens this lane REFUSED: they name another lane's resource
    /// namespace. Kept, never executed — the app can read them
    /// (`take_refused_tokens`) instead of losing them silently.
    refused_tokens: Vec<ProcessToken>,
    /// Refused tokens DROPPED because the list was full (see
    /// [`REFUSED_SLOTS_MAX`]). Counted, never silent: the bytes are gone,
    /// but the app must be able to see that the child flooded the pipe.
    refused_overflow: u64,
    /// How many armed tokens this lane refused because they name
    /// ANOTHER lane's namespace (see `refused_tokens`).
    foreign_tokens: u64,
    /// The opcodes this lane is ALLOWED to roll back at death.
    ///
    /// `None` = every opcode (the default: the crate does not guess the
    /// app's vocabulary). `Some(list)` = the lane's OWN vocabulary: an
    /// armed token whose opcode is not in the list is REFUSED, not
    /// executed — the parent never runs a command the lane was not
    /// authorized to run.
    ///
    /// An `Arc` so the list can be READ outside the lane lock (the reap
    /// must not hold the lane lock across the EOF grace) without
    /// cloning a `Vec` under it.
    rollback_opcodes: Option<Arc<[u32]>>,
    /// How many armed tokens this lane refused because their opcode was
    /// not in `rollback_opcodes`.
    unauthorized_opcodes: u64,
    ambush: u64,
    escape: u64,
    stillborn: u64,
    deadlocks: u64,
    last_exit: Option<i32>,
    last_class: Option<ReapClass>,
}

/// One independently supervised lineage.
///
/// Share a lane with exactly one app thread: that thread spawns, waits,
/// kills and reports the child. Every accessor locks only this lane.
#[derive(Debug)]
pub struct PoolLane {
    index: usize,
    eof_grace_ms: u64,
    base_memory: MemoryPolicy,
    state: Mutex<LaneState>,
}

impl PoolLane {
    pub(crate) fn new(index: usize, config: &PoolConfig) -> Self {
        Self {
            index,
            eof_grace_ms: config.eof_grace_ms,
            base_memory: config.memory,
            state: Mutex::new(LaneState {
                clock: GenerationClock::new(),
                tracker: RestartTracker::new(config.policy, config.backoff, config.window),
                memory: config.memory,
                pid: None,
                drain: None,
                reaps: 0,
                rescued: 0,
                rescued_tokens: Vec::new(),
                refused_tokens: Vec::new(),
                refused_overflow: 0,
                foreign_tokens: 0,
                rollback_opcodes: None,
                unauthorized_opcodes: 0,
                ambush: 0,
                escape: 0,
                stillborn: 0,
                deadlocks: 0,
                last_exit: None,
                last_class: None,
            }),
        }
    }

    /// Poison-tolerant lock: lane state is plain data, a panic elsewhere
    /// must not park the remaining lanes.
    fn state(&self) -> MutexGuard<'_, LaneState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Take the RESCUED tokens that did not fit in [`PoolReap::token`].
    ///
    /// The drain keeps a TABLE of armed tokens, so a worker that died with
    /// several transactions open hands back one token in the reap and the
    /// rest here — oldest first. The app rolls each of them back.
    #[must_use]
    pub fn take_rescued_tokens(&self) -> Vec<RescuedToken> {
        let mut state = self.state();
        core::mem::take(&mut state.rescued_tokens)
    }

    /// How many arms this lane's drain saw that named an ALREADY SETTLED
    /// task id.
    ///
    /// Non-zero means the channel tried to re-arm a settled transaction: a
    /// captured frame, re-sent (under the unique-id discipline), or a
    /// legitimate re-arm (an app that reuses task ids). The app decides
    /// what it means; the crate only states the fact.
    #[must_use]
    pub fn replayed_tokens(&self) -> u64 {
        let state = self.state();
        state
            .drain
            .as_ref()
            .map_or(0, |drain| drain.replayed_arms())
    }

    /// The tokens the channel tried to RE-ARM, oldest first.
    ///
    /// A forensic buffer: whether the arm was armed or refused, the frame
    /// is here. Bounded by [`crate::supervisor::SETTLED_RING_MAX`].
    #[must_use]
    pub fn take_replayed_tokens(&self) -> Vec<ProcessToken> {
        let state = self.state();
        state
            .drain
            .as_ref()
            .map_or_else(Vec::new, PipeDrain::take_replayed_tokens)
    }

    /// The replay policy in force on this lane's drain.
    ///
    /// The default is [`ReplayPolicy::Arm`]: a re-arm of a settled id is
    /// armed anyway (marked), so NO rescue is ever lost.
    #[must_use]
    pub fn replay_policy(&self) -> ReplayPolicy {
        let state = self.state();
        state
            .drain
            .as_ref()
            .map_or(ReplayPolicy::Arm, |drain| drain.replay_policy())
    }

    /// Set the replay policy for this lane's drain.
    ///
    /// [`ReplayPolicy::Refuse`] is the strict reaction (no rescue is
    /// scheduled for a re-arm of a settled id it SEES) and it ASSERTS that
    /// the app's task ids are not reused inside the last
    /// [`SETTLED_RING_MAX`](crate::SETTLED_RING_MAX) settlements of this
    /// lane's drain -- the window, not the lineage, is the scope.
    /// [`ReplayPolicy::Arm`] keeps the rescue and marks it.
    pub fn set_replay_policy(&self, policy: ReplayPolicy) {
        let state = self.state();
        if let Some(drain) = state.drain.as_ref() {
            drain.set_replay_policy(policy);
        }
    }

    /// Take the armed tokens this lane REFUSED (foreign namespace).
    ///
    /// A token whose task id names ANOTHER lane's resource namespace is
    /// not this lane's to execute: the hardware it releases belongs to a
    /// different lineage. The lane refuses it, counts it, and keeps the
    /// bytes here — so the refusal is visible, not a silent loss.
    ///
    /// The rule is strict: the claim must equal the lane index, so a
    /// legacy un-namespaced task id (which claims lane 0) belongs to
    /// lane 0 alone. A multi-lane app namespaces its ids with
    /// [`namespace_task`](crate::pool::namespace_task).
    ///
    /// The list is BOUNDED: the lane keeps the newest
    /// [`REFUSED_SLOTS_MAX`] refused tokens and counts every one it
    /// dropped ([`PoolLane::refused_overflow`]). A child that floods the
    /// pipe with foreign tokens must not be able to eat the supervisor's
    /// memory.
    #[must_use]
    pub fn take_refused_tokens(&self) -> Vec<ProcessToken> {
        let mut state = self.state();
        core::mem::take(&mut state.refused_tokens)
    }

    /// How many refused tokens this lane DROPPED because the list was
    /// full (see [`REFUSED_SLOTS_MAX`]).
    ///
    /// Non-zero means the child armed more foreign or unauthorized tokens
    /// than the lane keeps: the BYTES are gone, but the count is not — a
    /// flooded pipe must be visible, not silent.
    #[must_use]
    pub fn refused_overflow(&self) -> u64 {
        self.state().refused_overflow
    }

    /// Declare the opcodes this lane is ALLOWED to roll back at death.
    ///
    /// The parent must never execute a command the lane was not
    /// authorized to run: a child that dies holding an emergency token
    /// names an OPCODE and a PAYLOAD, and the opcode is the app's
    /// vocabulary — `OP_HARDWARE_RELEASE` in one app is
    /// `OP_VALVE_CLOSE` in another. Give the lane its own list and a
    /// token outside it is REFUSED: counted
    /// ([`PoolLane::unauthorized_opcodes`]), kept
    /// ([`PoolLane::take_refused_tokens`]) and never executed.
    ///
    /// `None` (the default) allows every opcode: the crate does not
    /// guess the app's vocabulary. `Some(&[])` allows NONE — a lane
    /// that may not roll back anything.
    ///
    /// Call it before the child is attached.
    pub fn allow_rollback_opcodes(&self, allowed: Option<&[u32]>) {
        // Allocate OUTSIDE the lock: the lane lock is short and the hot
        // contract forbids allocation under it.
        let arc = allowed.map(<Arc<[u32]>>::from);
        let mut state = self.state();
        state.rollback_opcodes = arc;
    }

    /// How many armed tokens this lane refused because their opcode was
    /// not in the lane's allowed vocabulary.
    ///
    /// Non-zero means the child armed a transaction this lane may not
    /// roll back — a broken child, a wrong vocabulary, or a child that
    /// was told to arm something else. It is telemetry, not a failure:
    /// the refused token never armed anything this lane owns.
    #[must_use]
    pub fn unauthorized_opcodes(&self) -> u64 {
        self.state().unauthorized_opcodes
    }

    /// How many armed tokens this lane refused as foreign.
    ///
    /// Non-zero means a child emitted a token naming another lane's
    /// namespace — a broken or hostile child, or a misconfigured app
    /// that namespaces its task ids wrongly (a legacy un-namespaced id
    /// claims lane 0, so a lane above 0 refuses it). It is telemetry,
    /// not a failure: the refused token never armed anything this lane
    /// owns.
    #[must_use]
    pub fn foreign_tokens(&self) -> u64 {
        self.state().foreign_tokens
    }

    /// Lane index, stamped on every [`PoolReap`] and report row.
    #[must_use]
    pub fn index(&self) -> usize {
        self.index
    }

    /// Generation the NEXT child of this lane must carry.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.state().clock.generation()
    }

    /// Next monotonic epoch inside the current generation (handshake value).
    pub fn next_epoch(&self) -> u64 {
        self.state().clock.alloc_epoch()
    }

    /// Attach a freshly spawned child and its stdout drain.
    ///
    /// Returns the generation to stamp on the child (`SNUBBER_GEN` or the
    /// app's own envelope). The per-lane memory watch resets here, so a
    /// previous child's peak can never euthanize its successor.
    ///
    /// # Errors
    /// [`PoolError::LaneBusy`] if a child is still attached.
    pub fn attach(&self, pid: u32, drain: PipeDrain) -> Result<u64, PoolError> {
        let mut state = self.state();
        if state.pid.is_some() {
            return Err(PoolError::LaneBusy { lane: self.index });
        }
        state.pid = Some(pid);
        state.drain = Some(drain);
        state.memory = self.base_memory;
        state.last_class = None;
        state.last_exit = None;
        Ok(state.clock.generation())
    }

    /// Attached child pid (`None` = idle, awaiting respawn).
    #[must_use]
    pub fn pid(&self) -> Option<u32> {
        self.state().pid
    }

    /// Parsed-frame counters of the attached drain (zeroed when idle).
    #[must_use]
    pub fn counters(&self) -> DrainCounters {
        let state = self.state();
        state
            .drain
            .as_ref()
            .map_or_else(DrainCounters::default, PipeDrain::counters)
    }

    /// Milliseconds since the attached child's last valid frame (`0` when idle).
    #[must_use]
    pub fn idle_ms(&self) -> u64 {
        let state = self.state();
        state.drain.as_ref().map_or(0, PipeDrain::idle_ms)
    }

    /// `true` when this lane's pipe is alive but silent past `lease_ms`.
    #[must_use]
    pub fn expired(&self, lease_ms: u64) -> bool {
        let state = self.state();
        state
            .drain
            .as_ref()
            .is_some_and(|drain| drain.expired(lease_ms))
    }

    /// Record one external RSS sample for the attached child.
    ///
    /// # Errors
    /// [`PoolError::NoWorkerAttached`] when the lane is idle.
    pub fn note_memory_kb(&self, used_kb: u64) -> Result<MemoryVerdict, PoolError> {
        let mut state = self.state();
        if state.pid.is_none() {
            return Err(PoolError::NoWorkerAttached { lane: self.index });
        }
        Ok(state.memory.note(used_kb))
    }

    /// Verdict for this lane's last memory sample.
    #[must_use]
    pub fn memory_verdict(&self) -> MemoryVerdict {
        self.state().memory.verdict()
    }

    /// Reap the attached child and classify the rescue from ITS pipe.
    ///
    /// 1. waits up to `eof_grace_ms` for drain EOF (outside the lane lock);
    /// 2. EOF + un-settled arm → [`ReapClass::Ambush`] + token handed back;
    /// 3. EOF + commits only → [`ReapClass::Escape`];
    /// 4. EOF + silence → [`ReapClass::Stillborn`];
    /// 5. no EOF inside the grace → [`ReapClass::Deadlocked`], token `None`
    ///    (`eof_grace_ms == 0` polls once with no wait; `u64::MAX` waits
    ///    unboundedly).
    ///
    /// The lane generation is bumped exactly once per reported death and
    /// BEFORE the EOF grace wait, so a successor attaching while the dead
    /// child's pipe is still draining can never inherit its generation.
    /// The restart decision is per lane: another lane's crash storm cannot
    /// stop this lineage. `now_ms` is the caller's monotonic clock and
    /// feeds only the tracker (tests inject a fake clock).
    ///
    /// # Errors
    /// [`PoolError::NoWorkerAttached`] if the lane has no child to reap
    /// (a double report is a caller bug, not a death).
    pub fn note_death(&self, exit_code: Option<i32>, now_ms: u64) -> Result<PoolReap, PoolError> {
        let (drain, generation) = {
            let mut state = self.state();
            let drain = state
                .drain
                .take()
                .ok_or(PoolError::NoWorkerAttached { lane: self.index })?;
            state.pid = None;
            // Bump BEFORE the grace window: `attach()` during the wait must
            // hand the successor a fresh generation, not the dead child's.
            let generation = state.clock.restart();
            (drain, generation)
        };

        let mut deadlock = false;
        if self.eof_grace_ms > 0 {
            // Grace runs on the drain's own clock: the default is the
            // process monotonic ms, tests inject a counter, firmware pushes
            // chunks and calls `finish()` from its own task.
            // Strictly greater: millisecond clocks truncate, so `>=` can
            // declare the grace over up to 1 ms early. `>` costs one poll
            // and guarantees the caller actually got the full window.
            let started = drain.now_ms();
            // Poll-count backstop: a non-advancing injected clock
            // (`manual_with_clock(|| 42)`) can never satisfy the grace
            // comparison and would park this reaper forever. On a healthy
            // clock each poll costs ~1 ms, so the grace comparison fires
            // first; the backstop only ends a clock that never advances
            // (the drain state is then taken as-is, no deadlock verdict —
            // a verdict needs a clock that can measure).
            let mut polls = 0u64;
            while !drain.eof() {
                if drain.now_ms().saturating_sub(started) > self.eof_grace_ms {
                    deadlock = true;
                    break;
                }
                if polls >= self.eof_grace_ms.saturating_mul(2).max(2) {
                    break;
                }
                polls += 1;
                std::thread::sleep(Duration::from_millis(1));
            }
        } else {
            deadlock = !drain.eof();
        }

        let counters = drain.counters();
        // EVERY un-settled transaction comes back: the drain keeps a table,
        // so a second concurrent arm can no longer hide the first one's
        // rescue. The oldest rides in the PoolReap, the rest stay in the
        // lane for `take_rescued_tokens`.
        let mut tokens = if deadlock {
            Vec::new()
        } else {
            drain.take_armed_all()
        };
        // AUTHORIZATION: a token is executed by the lane it NAMES, and
        // by no other. The hardware a rollback releases belongs to one
        // lineage; a broken (or hijacked) child must not make this
        // supervisor release another lane's. A refused token is COUNTED
        // (`foreign_tokens`) and KEPT (`take_refused_tokens`), never
        // dropped silently.
        //
        // The rule is strict: the claim must EQUAL the lane index. An
        // un-namespaced legacy id claims lane 0 (the packing gives
        // `task_lane` 0 for every id below 2^48), so it belongs to
        // lane 0 — a multi-lane app must namespace its task ids
        // (`namespace_task`), and a lane that refuses a token says so
        // instead of executing it.
        // The lane's OWN vocabulary: read the allowlist OUTSIDE the
        // lane lock (the reap must not hold it across the EOF grace).
        // An `Arc` clone is a refcount bump — no allocation under the
        // lock, and the check itself runs with no lock at all.
        let allowed_opcodes = {
            let state = self.state();
            state.rollback_opcodes.clone()
        };
        let own = u16::try_from(self.index).unwrap_or(u16::MAX);
        let mut refused = Vec::new();
        let mut foreign = 0u64;
        let mut unauthorized = 0u64;
        tokens.retain(|token| {
            let claimed = task_lane(token.task);
            if claimed != own {
                refused.push(token.token);
                foreign += 1;
                return false;
            }
            // The opcode says WHAT the parent would do with the token.
            // A lane that was not authorized for this opcode does not
            // execute it: the vocabulary is the app's, and the crate
            // refuses to guess it.
            if let Some(list) = allowed_opcodes.as_ref() {
                if !list.contains(&token.opcode) {
                    refused.push(token.token);
                    unauthorized += 1;
                    return false;
                }
            }
            true
        });
        let token = if tokens.is_empty() {
            None
        } else {
            Some(tokens.remove(0))
        };
        let state_digest = drain.take_state();
        let class = if deadlock {
            ReapClass::Deadlocked
        } else if token.is_some() || foreign > 0 || unauthorized > 0 {
            // An armed frame was left at death even when every token was
            // REFUSED as foreign: the lane still holds hardware it could
            // not release, so this is NOT a clean escape. The refused
            // bytes travel in `take_refused_tokens`.
            ReapClass::Ambush
        } else if counters.commits > 0 {
            ReapClass::Escape
        } else {
            ReapClass::Stillborn
        };

        let mut state = self.state();
        state.rescued_tokens = tokens;
        state.foreign_tokens = state.foreign_tokens.saturating_add(foreign);
        state.unauthorized_opcodes = state.unauthorized_opcodes.saturating_add(unauthorized);
        state.refused_tokens.extend(refused);
        // The refused list is BOUNDED (see `REFUSED_SLOTS_MAX`): a broken
        // child that floods the pipe with foreign tokens must not be able
        // to eat the supervisor's memory. The NEWEST tokens are kept (the
        // last thing the child wrote is the interesting part) and the rest
        // are dropped AND counted.
        if state.refused_tokens.len() > REFUSED_SLOTS_MAX {
            let excess = state.refused_tokens.len() - REFUSED_SLOTS_MAX;
            drop(state.refused_tokens.drain(..excess));
            state.refused_overflow = state
                .refused_overflow
                .saturating_add(u64::try_from(excess).unwrap_or(u64::MAX));
        }
        let decision = state.tracker.note_death(exit_code, now_ms);
        state.reaps = state.reaps.saturating_add(1);
        match class {
            ReapClass::Ambush => {
                state.ambush = state.ambush.saturating_add(1);
                state.rescued = state.rescued.saturating_add(1);
            }
            ReapClass::Escape => state.escape = state.escape.saturating_add(1),
            ReapClass::Stillborn => state.stillborn = state.stillborn.saturating_add(1),
            ReapClass::Deadlocked => state.deadlocks = state.deadlocks.saturating_add(1),
        }
        // `last_exit`/`last_class` belong to the generation that died. A
        // successor attaching while this reaper sat in the EOF grace leaves
        // `pid` Some again; that successor's own life and reap advance the
        // generation. Stamping anyway would attribute the predecessor's
        // death telemetry to the successor. The death itself stays counted
        // in the lane counters and is returned in the PoolReap above —
        // only the "latest" fields stay honest.
        if state.clock.generation() == generation && state.pid.is_none() {
            state.last_exit = exit_code;
            state.last_class = Some(class);
        }
        drop(state);

        Ok(PoolReap {
            lane: self.index,
            generation,
            exit_code,
            class,
            token,
            state: state_digest,
            counters,
            deadlock,
            decision,
        })
    }

    /// One report row (short lock, plain integers).
    #[must_use]
    pub fn snapshot(&self) -> LaneSnapshot {
        let state = self.state();
        LaneSnapshot {
            index: self.index,
            generation: state.clock.generation(),
            pid: state.pid,
            reaps: state.reaps,
            rescued: state.rescued,
            ambush: state.ambush,
            escape: state.escape,
            stillborn: state.stillborn,
            deadlocks: state.deadlocks,
            attempts: state.tracker.attempts(),
            restarts: state.tracker.restarts(),
            giveups: state.tracker.giveups(),
            last_exit: state.last_exit,
            last_class: state.last_class,
            memory: state.memory.watch(),
        }
    }
}
