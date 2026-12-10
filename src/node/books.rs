//! books.rs — The atomic books: the packed admission word, the counters, the waiters.

use super::*;

/// The low half of the admission word: the live slot count.
pub(super) const SLOT_MASK: u64 = u32::MAX as u64;

/// The breaker code: bits 32..33 of the admission word.
pub(super) const BREAKER_SHIFT: u32 = 32;
pub(super) const BREAKER_MASK: u64 = 0b11 << BREAKER_SHIFT;

/// The WAITER COUNT: bits 34..63 of the admission word.
///
/// F44: the count lives in the SAME word as the slot count, so "is
/// somebody waiting?" is answered ATOMICALLY with the release of a
/// slot. Two atomics would leave a window: the settle could read "no
/// waiters", release the slot, and a fresh arrival could take it before
/// the queue was handed over -- a barge in front of a task that had
/// already waited.
pub(super) const WAITER_SHIFT: u32 = 34;
pub(super) const WAITER_MASK: u64 = !0u64 << WAITER_SHIFT;
/// The waiter count saturates here: a billion parked waiters is not a
/// real number, and the field must never carry into the slot bits.
pub(super) const WAITER_MAX: u64 = WAITER_MASK >> WAITER_SHIFT;

impl WaiterState {
    /// A fresh, undecided handshake.
    pub(crate) fn new() -> Self {
        Self {
            granted: AtomicBool::new(false),
            evicted: AtomicBool::new(false),
        }
    }

    /// `true` when the node reserved a slot for this future.
    pub(crate) fn is_granted(&self) -> bool {
        self.granted.load(Ordering::Acquire)
    }

    /// `true` when the node retired this future (queue overflow).
    pub(crate) fn is_evicted(&self) -> bool {
        self.evicted.load(Ordering::Acquire)
    }

    /// The node reserved a slot for this future.
    pub(super) fn grant(&self) {
        self.granted.store(true, Ordering::Release);
    }

    /// The reservation was consumed (admitted) or returned (dropped).
    pub(super) fn revoke(&self) {
        self.granted.store(false, Ordering::Release);
    }

    /// The node retired this future.
    pub(super) fn evict(&self) {
        self.evicted.store(true, Ordering::Release);
    }
}

impl SlotBook {
    /// One ticket admitted.
    pub(super) fn admitted(&self) {
        self.started.fetch_add(1, Ordering::Relaxed);
    }

    /// One ticket settled as a success.
    pub(super) fn committed(&self) {
        self.committed.fetch_add(1, Ordering::Relaxed);
    }

    /// One ticket settled as a failure.
    pub(super) fn failed(&self) {
        self.failed.fetch_add(1, Ordering::Relaxed);
    }

    /// One ticket settled as a client-side exit.
    pub(super) fn benign(&self) {
        self.benign.fetch_add(1, Ordering::Relaxed);
    }
}

impl AdmissionBook {
    /// A fresh book: no slots, no guards, breaker Closed.
    pub(super) fn new(failure_window: u32, breaker_policy: BreakerPolicy) -> Self {
        Self {
            word: AtomicU64::new(breaker_code(BreakerState::Closed) as u64),
            tickets: SlotBook::default(),
            lanes: [AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0)],
            total_started: AtomicU64::new(0),
            committed: AtomicU64::new(0),
            streak: AtomicU32::new(0),
            preempt_requested: AtomicBool::new(false),
            failure_window,
            breaker_policy,
        }
    }

    /// Book a SUCCESS settle: the streak reset + the committed column.
    ///
    /// Lock-free by construction (F39): two atomic RMWs, no mutex, no
    /// allocation, no `format!`. The streak reset is a `store`, not an
    /// RMW -- a success wipes the streak, whatever it was.
    ///
    /// F42: the streak reset goes FIRST, before the slot comes back. The
    /// success that freed the slot happened BEFORE any failure that lands
    /// after it, so a late `store(0)` would erase that failure and the
    /// breaker would never trip. The reset is a `Release` store and the
    /// failure is an `AcqRel` RMW, so the two are ordered: a failure
    /// that lands after the reset survives it.
    pub(super) fn book_commit(&self) {
        self.streak.store(0, Ordering::Release);
        self.committed.fetch_add(1, Ordering::Relaxed);
    }

    /// The committed column (success settles).
    pub(super) fn committed(&self) -> u64 {
        self.committed.load(Ordering::Relaxed)
    }

    /// The failure streak.
    pub(super) fn streak(&self) -> u32 {
        self.streak.load(Ordering::Acquire)
    }

    /// Add ONE failure to the streak (saturating -- a streak that wraps
    /// would RESET it, and a reset streak forgets the failures).
    pub(super) fn streak_add(&self) -> u32 {
        let mut cur = self.streak.load(Ordering::Acquire);
        loop {
            let next = cur.saturating_add(1);
            match self
                .streak
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return next,
                Err(actual) => cur = actual,
            }
        }
    }

    /// Wipe the streak (a success).
    pub(super) fn streak_reset(&self) {
        self.streak.store(0, Ordering::Release);
    }

    /// Parked async waiters (the depth gauge).
    ///
    /// The count rides in the packed word (F44), so this read is a
    /// snapshot of the same word the slot count lives in.
    pub(super) fn waiters_pending(&self) -> usize {
        ((self.word.load(Ordering::Acquire) & WAITER_MASK) >> WAITER_SHIFT) as usize
    }

    /// Announce a park intent.
    ///
    /// F39 HANDSHAKE: the settle RELEASES the slot and only THEN reads
    /// the depth, so the announce and the settle's read must be mutually
    /// visible. Otherwise a waiter can read "full", the settle can read
    /// "no waiters", and the waiter parks with a free slot -- a LOST
    /// WAKEUP. The SeqCst RMW plus the fence give the pair the store-load
    /// ordering the argument needs: either the waiter sees the release,
    /// or the settle sees the announce.
    pub(super) fn park_announce(&self) {
        // ONE compare-exchange on the packed word: the announce and the
        // slot count share a word, so the settle release and this
        // announce are TOTALLY ORDERED (F44). The settle either sees
        // this waiter and transfers the slot, or this waiter sees the
        // released slot and admits ITSELF. One of the two always
        // happens -- no lost wakeup.
        self.update_word(|w| {
            let waiters = (w & WAITER_MASK) >> WAITER_SHIFT;
            if waiters >= WAITER_MAX {
                // Saturated: the depth stops here (a billion parked
                // waiters is not a real number) and the announce stays
                // visible.
                return None;
            }
            Some((w & !WAITER_MASK) | ((waiters + 1) << WAITER_SHIFT))
        });
        core::sync::atomic::fence(Ordering::SeqCst);
    }

    /// Withdraw an announced intent (the waiter admitted itself).
    pub(super) fn park_withdraw(&self) {
        self.waiter_left();
    }

    /// A waiter left the queue (granted, evicted or cancelled).
    pub(super) fn waiter_left(&self) {
        // A CAS loop on the packed word, not `fetch_sub`: a wrapped
        // counter would read as "billions of waiters" and every settle
        // would take the mutex. The exchange touches the waiter bits
        // ONLY -- the slot count is never disturbed (F44).
        self.update_word(|w| {
            let waiters = (w & WAITER_MASK) >> WAITER_SHIFT;
            if waiters == 0 {
                return None;
            }
            Some((w & !WAITER_MASK) | ((waiters - 1) << WAITER_SHIFT))
        });
    }

    /// The cooperative preempt request (Phase 1).
    pub(super) fn preempt_requested(&self) -> bool {
        self.preempt_requested.load(Ordering::Acquire)
    }

    /// Arm / clear the cooperative preempt request.
    pub(super) fn set_preempt_requested(&self, value: bool) {
        self.preempt_requested.store(value, Ordering::Release);
    }

    /// The windowed-batch breaker's window size (`0` = disarmed).
    pub(super) fn failure_window(&self) -> u32 {
        self.failure_window
    }

    /// The breaker position, read lock-free.
    pub(super) fn breaker(&self) -> BreakerState {
        breaker_from_code(
            ((self.word.load(Ordering::Acquire) & BREAKER_MASK) >> BREAKER_SHIFT) as u32,
        )
    }

    /// Publish a breaker transition, preserving the live slot count.
    ///
    /// The compare-exchange retries while the fast path claims slots: the
    /// count bits are re-read on every attempt, so a transition never
    /// erases an admission and never resurrects a released one.
    ///
    /// `BreakerPolicy::Off` REFUSES every opening transition: the word
    /// stays Closed and the caller learns the refusal (`false`), so a
    /// trigger cannot book a trip it did not make. Closing is always
    /// allowed -- a breaker that cannot open has nothing to close.
    pub(super) fn set_breaker(&self, state: BreakerState) -> bool {
        if self.breaker_policy == BreakerPolicy::Off && state != BreakerState::Closed {
            return false;
        }
        let code = breaker_code(state) as u64;
        self.update_word(|w| {
            // REPLACE the breaker bits, KEEP the slot count. An OR would
            // blend the old position with the new one (`Open | HalfOpen`
            // reads back as `Closed`) and a cleared count would erase
            // live admissions.
            let next = (w & !BREAKER_MASK) | (code << BREAKER_SHIFT);
            if next == w {
                None
            } else {
                Some(next)
            }
        });
        true
    }

    /// Compare-exchange loop over the packed word.
    ///
    /// The closure sees the CURRENT word and returns the next one, or
    /// `None` to leave it alone. A failed exchange (the fast path claimed
    /// a slot meanwhile) re-reads and retries: the count bits are never
    /// lost, because every attempt recomputes them from the fresh value.
    pub(super) fn update_word(&self, f: impl Fn(u64) -> Option<u64>) {
        let mut cur = self.word.load(Ordering::Acquire);
        loop {
            match f(cur) {
                None => return,
                Some(next) => match self.word.compare_exchange_weak(
                    cur,
                    next,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => return,
                    Err(actual) => cur = actual,
                },
            }
        }
    }

    /// Live slots: armed guards PLUS outstanding reservations.
    pub(super) fn in_flight(&self) -> usize {
        (self.word.load(Ordering::Acquire) & SLOT_MASK) as usize
    }

    /// The live priority histogram.
    pub(super) fn lanes(&self) -> [usize; Priority::COUNT] {
        [
            self.lanes[0].load(Ordering::Relaxed) as usize,
            self.lanes[1].load(Ordering::Relaxed) as usize,
            self.lanes[2].load(Ordering::Relaxed) as usize,
        ]
    }

    /// Guards armed: the conservation column.
    pub(super) fn total_started(&self) -> u64 {
        self.total_started.load(Ordering::Relaxed)
    }

    /// Claim ONE slot, atomically, without the node mutex.
    ///
    /// The exchange refuses an open or half-open breaker IN THE SAME STEP
    /// that claims the slot: an admission can never slip in behind a
    /// breaker that opened a moment ago.
    ///
    /// `ceiling` is the largest live count allowed. Returns `false` when
    /// the breaker is not Closed or the bulkhead is full — the caller then
    /// owns the verdict (the locked path books the refusal).
    pub(super) fn try_claim(&self, ceiling: usize, lane: usize) -> bool {
        let ceiling = ceiling.min(u32::MAX as usize);
        let mut cur = self.word.load(Ordering::Acquire);
        loop {
            if breaker_from_code(((cur & BREAKER_MASK) >> BREAKER_SHIFT) as u32)
                != BreakerState::Closed
            {
                return false;
            }
            let slots = (cur & SLOT_MASK) as usize;
            if slots >= ceiling {
                return false;
            }
            // `slots < ceiling <= u32::MAX`, so the increment cannot carry
            // into the breaker bits -- and the waiter count is NOT touched
            // (F44): the fast path never reads the queue, the bulkhead
            // ceiling alone decides.
            let next = (cur & !SLOT_MASK) | (slots as u64 + 1);
            match self
                .word
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => {
                    self.commit(lane);
                    return true;
                }
                Err(actual) => cur = actual,
            }
        }
    }

    /// Reserve ONE slot without touching the breaker.
    ///
    /// The locked path uses it: the breaker was checked under the lock
    /// already, and a reservation that is later abandoned (a stale wire
    /// epoch) is handed back with [`Self::undo_reserve`].
    pub(super) fn reserve(&self, ceiling: usize) -> bool {
        let ceiling = ceiling.min(u32::MAX as usize);
        let mut cur = self.word.load(Ordering::Acquire);
        loop {
            let slots = (cur & SLOT_MASK) as usize;
            if slots >= ceiling {
                return false;
            }
            let next = (cur & !SLOT_MASK) | (slots as u64 + 1);
            match self
                .word
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return true,
                Err(actual) => cur = actual,
            }
        }
    }

    /// Book a reserved slot as a live admission.
    ///
    /// Called AFTER the slot is reserved: the aggregate already moved, so
    /// the histogram can never exceed it.
    pub(super) fn commit(&self, lane: usize) {
        let lane = lane.min(Priority::MAX_INDEX);
        self.lanes[lane].fetch_add(1, Ordering::Relaxed);
        self.total_started.fetch_add(1, Ordering::Relaxed);
    }

    /// Book a reserved slot as a live TICKET admission.
    ///
    /// The twin of [`Self::commit`]: the lane histogram moves the same way
    /// (the ticket occupies a slot in that lane), but the STARTED column is
    /// the ticket's own -- the guard's `total_started` describes guard
    /// transactions and must not grow by a ticket.
    pub(super) fn commit_ticket(&self, lane: usize) {
        let lane = lane.min(Priority::MAX_INDEX);
        self.lanes[lane].fetch_add(1, Ordering::Relaxed);
        self.tickets.admitted();
    }

    /// Claim ONE slot for a TICKET, atomically, without the node mutex.
    ///
    /// The twin of [`Self::try_claim`]: the SAME compare-exchange refuses an
    /// open breaker and claims the slot in one step, so an admission can
    /// never slip in behind a breaker that opened a moment ago.
    pub(super) fn try_claim_slot(&self, ceiling: usize, lane: usize) -> bool {
        let ceiling = ceiling.min(u32::MAX as usize);
        let mut cur = self.word.load(Ordering::Acquire);
        loop {
            if breaker_from_code(((cur & BREAKER_MASK) >> BREAKER_SHIFT) as u32)
                != BreakerState::Closed
            {
                return false;
            }
            let slots = (cur & SLOT_MASK) as usize;
            if slots >= ceiling {
                return false;
            }
            let next = (cur & !SLOT_MASK) | (slots as u64 + 1);
            match self
                .word
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => {
                    self.commit_ticket(lane);
                    return true;
                }
                Err(actual) => cur = actual,
            }
        }
    }

    /// Reset the failure streak (a success wipes it, whatever it was).
    ///
    /// The same store the guard's success settle uses; the ticket's success
    /// resets the streak WITHOUT moving the guard's committed column (the
    /// ticket keeps its own ledger).
    pub(super) fn reset_streak(&self) {
        self.streak.store(0, Ordering::Release);
    }

    /// Give a reservation back: the slot never became an admission.
    pub(super) fn undo_reserve(&self) {
        self.release_count();
    }

    /// Release ONE live slot, or TRANSFER it to the queue (F44).
    ///
    /// ONE compare-exchange decides both, because the waiter count rides
    /// in the SAME word as the slot count: "is somebody waiting?" is
    /// answered ATOMICALLY with the release.
    ///
    /// * a waiter is queued -> the slot is TRANSFERRED: the count does NOT
    ///   drop, the waiter inherits it, and the bulkhead stays FULL for
    ///   the whole hand-off. A fresh arrival therefore cannot take the
    ///   freed slot in the window between the release and the hand-off --
    ///   the FIFO law holds;
    /// * nobody is queued -> the slot is RELEASED as usual.
    ///
    /// ORDER: the histogram moves FIRST, then the aggregate — so the
    /// histogram can never exceed the aggregate at any instant (the
    /// `hard_clamp_slots` law, kept BY CONSTRUCTION instead of by repair).
    /// The release fence between the two keeps that order visible to a
    /// reader that samples both counters.
    ///
    /// THE HANDSHAKE: the announce of a waiter and this exchange are
    /// RMWs on the same word, so they are totally ordered. If the
    /// announce came first, this sees the waiter and transfers the slot;
    /// if this came first, the announce read the word AFTER this
    /// exchange, so the waiter sees the released slot and admits ITSELF.
    /// One of the two always happens -- no lost wakeup, and no barge.
    ///
    /// Returns `true` when the slot was TRANSFERRED: the caller MUST hand
    /// it over to the queue. `false` when it was released.
    pub(super) fn release_or_transfer(&self, lane: usize) -> bool {
        let lane = lane.min(Priority::MAX_INDEX);
        self.lanes[lane].fetch_sub(1, Ordering::Relaxed);
        core::sync::atomic::fence(Ordering::Release);
        let mut cur = self.word.load(Ordering::Acquire);
        loop {
            let slots = (cur & SLOT_MASK) as usize;
            if slots == 0 {
                // Nothing to release: the aggregate cannot go below zero.
                return false;
            }
            let waiters = (cur & WAITER_MASK) >> WAITER_SHIFT;
            if waiters > 0 {
                // TRANSFER: the slot stays counted. The waiter inherits
                // it, and the count never dips -- nobody can barge.
                return true;
            }
            let next = (cur & !SLOT_MASK) | (slots as u64 - 1);
            match self
                .word
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return false,
                Err(actual) => cur = actual,
            }
        }
    }

    /// Drop the aggregate by one (no histogram, no gauge).
    pub(super) fn release_count(&self) {
        self.update_word(|w| {
            let slots = w & SLOT_MASK;
            if slots == 0 {
                None
            } else {
                Some((w & !SLOT_MASK) | (slots - 1))
            }
        });
    }

    /// Hard slot invariant: the live count never exceeds the ceiling and
    /// the histogram never exceeds the aggregate.
    ///
    /// REPAIR, NOT GATE: the claim path enforces the ceiling BY
    /// construction (the compare-exchange refuses a full book), so this
    /// only runs on the poison-recovery path, where a torn state is
    /// repaired instead of being trusted.
    pub(super) fn clamp(&self, slot_ceiling: usize) {
        let slot_ceiling = slot_ceiling.min(u32::MAX as usize);
        self.update_word(|w| {
            let slots = (w & SLOT_MASK) as usize;
            if slots > slot_ceiling {
                Some((w & !SLOT_MASK) | slot_ceiling as u64)
            } else {
                None
            }
        });
        // The histogram: cap each lane at the remaining budget, in lane
        // order — the same order the old clamp used.
        let aggregate = (self.word.load(Ordering::Acquire) & SLOT_MASK) as usize;
        let mut budget = aggregate;
        for cell in self.lanes.iter() {
            let keep = (cell.load(Ordering::Relaxed) as usize).min(budget);
            budget -= keep;
            update_cell(cell, |v| {
                if v as usize > keep {
                    Some(keep as u32)
                } else {
                    None
                }
            });
        }
    }
}

impl ParkAnnounce {
    /// Announce the intent to park: the depth gauge moves BEFORE the
    /// occupancy re-read, with the fence the handshake needs.
    pub(super) fn arm(book: Arc<AdmissionBook>) -> Self {
        book.park_announce();
        Self { book, armed: true }
    }

    /// The waiter parked: the announce is now the queued depth.
    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ParkAnnounce {
    fn drop(&mut self) {
        if self.armed {
            self.book.park_withdraw();
        }
    }
}

/// Compare-exchange loop over one counter cell.
pub(super) fn update_cell(cell: &AtomicU32, f: impl Fn(u32) -> Option<u32>) {
    let mut cur = cell.load(Ordering::Acquire);
    loop {
        match f(cur) {
            None => return,
            Some(next) => {
                match cell.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
                    Ok(_) => return,
                    Err(actual) => cur = actual,
                }
            }
        }
    }
}

/// Breaker position as a wire code (the high half of the admission word).
#[inline]
pub(super) fn breaker_code(state: BreakerState) -> u32 {
    match state {
        BreakerState::Closed => 0,
        BreakerState::Open => 1,
        BreakerState::HalfOpen => 2,
    }
}

/// Inverse of [`breaker_code`: an unknown code reads as `Closed` (the
/// permissive default — a corrupt word must not weld the node shut).
#[inline]
pub(super) fn breaker_from_code(code: u32) -> BreakerState {
    match code {
        1 => BreakerState::Open,
        2 => BreakerState::HalfOpen,
        _ => BreakerState::Closed,
    }
}
