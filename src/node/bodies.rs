//! bodies.rs — The rollback bodies: the live mirrors of the bodies in flight.

use super::*;

/// How many live rollback bodies the node can name at once.
///
/// The bulkhead bounds live holders at `max_in_flight + 1` (the
/// `EvictOldest` overbooking) and a probe may run without holding a
/// slot, so the registry is sized for `max_in_flight + 4` bodies: EVERY
/// body the bulkhead can hold is named, not only the oldest one.
///
/// The ceiling (`ROLLBACK_BODY_SLOTS_MAX`) bounds the per-node
/// footprint and the saturated claim scan. A node above it sees the
/// overflow counted in `RollbackPhase::untracked`.
pub(super) fn rollback_body_slots(max_in_flight: usize) -> usize {
    max_in_flight
        .saturating_add(4)
        .clamp(ROLLBACK_BODY_SLOTS_MIN, ROLLBACK_BODY_SLOTS_MAX)
}

impl RollbackBodies {
    /// Build a registry for `capacity` concurrent bodies.
    pub(super) fn new(capacity: usize) -> Self {
        let mut slots = Vec::with_capacity(capacity);
        for _ in 0..capacity {
            slots.push(RollbackBodySlot {
                state: AtomicU64::new(0),
                epoch: AtomicU64::new(0),
                task_id: AtomicU64::new(0),
                start_ms: AtomicU64::new(IDLE_MS),
            });
        }
        Self {
            slots: slots.into_boxed_slice(),
            next_order: AtomicU64::new(1),
            cursor: AtomicUsize::new(0),
            untracked: AtomicU64::new(0),
        }
    }

    /// Register a body and return its slot.
    ///
    /// `None` means the registry was full: the body runs, but the phase
    /// view cannot name it. The overflow is counted, never hidden.
    pub(super) fn claim(&self, epoch: u64, task_id: u64, start_ms: u64) -> Option<usize> {
        let capacity = self.slots.len();
        let order = self.next_order.fetch_add(1, Ordering::Relaxed) & SLOT_ORDER_MASK;
        let cursor = self.cursor.load(Ordering::Relaxed) % capacity;
        for offset in 0..capacity {
            let index = (cursor + offset) % capacity;
            let slot = &self.slots[index];
            let current = slot.state.load(Ordering::Acquire);
            if current & SLOT_PHASE_MASK != SLOT_FREE {
                continue; // live, or being published by another body
            }
            let claimed = (order << 2) | SLOT_CLAIMED;
            // STRONG CAS on purpose. A weak compare-exchange may fail
            // SPURIOUSLY — Miri does exactly that (measured: five of nine
            // claims failed on FREE slots) — and a spurious failure here
            // would skip a free slot and shrink the registry for good:
            // the body would count as untracked and the view would
            // under-report. A strong CAS fails only when another body
            // really took the slot.
            if slot
                .state
                .compare_exchange(current, claimed, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                continue; // another body took the slot first
            }
            // The slot is OURS: publish the body, then the LIVE phase.
            // The Release store is the edge a reader's Acquire pairs with.
            slot.epoch.store(epoch, Ordering::Relaxed);
            slot.task_id.store(task_id, Ordering::Relaxed);
            slot.start_ms.store(start_ms, Ordering::Relaxed);
            slot.state
                .store((order << 2) | SLOT_LIVE, Ordering::Release);
            self.cursor.store((index + 1) % capacity, Ordering::Relaxed);
            return Some(index);
        }
        self.untracked.fetch_add(1, Ordering::Relaxed);
        None
    }

    /// Release a slot: the body is gone, the slot is free again.
    ///
    /// Only the owner of a slot releases it, so this store cannot race a
    /// claim: the slot stays `LIVE` until this exact instruction.
    pub(super) fn release(&self, index: usize) {
        if let Some(slot) = self.slots.get(index) {
            slot.state.store(0, Ordering::Release);
        }
    }

    /// The OLDEST live body, or `None` when no body is registered.
    ///
    /// "Oldest" = the largest age (the smallest clock stamp); ties are
    /// broken by the begin order, so the answer is deterministic.
    ///
    /// Allocation-free by construction: the phase view answers from the
    /// scan itself, it never materializes the list.
    pub(super) fn oldest(&self) -> Option<LiveBody> {
        let mut oldest: Option<LiveBody> = None;
        self.scan(|body| {
            let older = match oldest {
                None => true,
                Some(current) => {
                    body.start_ms < current.start_ms
                        || (body.start_ms == current.start_ms && body.order < current.order)
                }
            };
            if older {
                oldest = Some(body);
            }
        });
        oldest
    }

    /// Every live body, OLDEST first.
    ///
    /// The vector is allocated only when a body is actually running.
    pub(super) fn live_bodies(&self) -> Vec<LiveBody> {
        let mut bodies: Vec<LiveBody> = Vec::new();
        self.scan(|body| bodies.push(body));
        // Oldest first: the smallest clock stamp wins, the begin order
        // breaks a tie (two bodies inside the same millisecond).
        bodies.sort_by(|a, b| a.start_ms.cmp(&b.start_ms).then(a.order.cmp(&b.order)));
        bodies
    }

    /// One pass over the slots.
    pub(super) fn scan(&self, mut visit: impl FnMut(LiveBody)) {
        for slot in self.slots.iter() {
            if let Some(body) = read_body(slot) {
                visit(body);
            }
        }
    }
}

/// Read one slot's body.
///
/// `None` when the slot is free, or when it moved under the reader (the
/// seqlock check): a slot recycled between the two reads would
/// otherwise hand back a MIX of two bodies — the very defect this
/// registry exists to remove.
pub(super) fn read_body(slot: &RollbackBodySlot) -> Option<LiveBody> {
    for _ in 0..SLOT_READ_ATTEMPTS {
        let first = slot.state.load(Ordering::Acquire);
        let phase = first & SLOT_PHASE_MASK;
        if phase == SLOT_FREE {
            return None;
        }
        if phase == SLOT_CLAIMED {
            // A body is publishing itself right now: its data is not
            // readable yet. It is also the NEWEST body, so skipping it
            // cannot hide the oldest one — spin a little and look again.
            core::hint::spin_loop();
            continue;
        }
        let order = first >> 2;
        let epoch = slot.epoch.load(Ordering::Relaxed);
        let task_id = slot.task_id.load(Ordering::Relaxed);
        let start_ms = slot.start_ms.load(Ordering::Relaxed);
        // The seqlock READ BARRIER. An `Acquire` load is a ONE-WAY
        // barrier: it stops later operations from moving UP, but it does
        // NOT stop the relaxed data loads above from moving DOWN past
        // it. A compiler (or a weak core) may therefore run them AFTER
        // `second` — and a slot recycled in that window would hand back
        // a MIX of two bodies (the old task_id with the new started_ms),
        // which is the very defect this registry exists to remove.
        // `fence(Acquire)` is the read barrier (`dmb ishld` on ARM64);
        // with it in place the second load may stay Relaxed.
        core::sync::atomic::fence(Ordering::Acquire);
        let second = slot.state.load(Ordering::Relaxed);
        if first != second {
            continue; // recycled under the reader
        }
        return Some(LiveBody {
            order,
            epoch,
            task_id,
            start_ms,
        });
    }
    None
}

impl LeaseMirror {
    pub(super) fn new() -> Self {
        Self {
            compensated: AtomicU64::new(0),
            uncompensated: AtomicU64::new(0),
        }
    }

    /// Book one delivery's outcome (lock-free, exact).
    pub(super) fn book(&self, compensated: bool) {
        if compensated {
            self.compensated.fetch_add(1, Ordering::Relaxed);
        } else {
            self.uncompensated.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl ResourceMirror {
    pub(super) fn new() -> Self {
        Self {
            pending_teardowns: AtomicU64::new(0),
            lost: AtomicU64::new(0),
            unfinished: AtomicU64::new(0),
        }
    }
}

impl RollbackMirror {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            active: AtomicU64::new(0),
            bodies: RollbackBodies::new(capacity),
            max_ms: AtomicU64::new(0),
            stalls: AtomicU64::new(0),
            reentries: AtomicU64::new(0),
            interrupted: AtomicU64::new(0),
        }
    }
}
