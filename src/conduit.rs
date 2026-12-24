//! conduit.rs — the task-steering conduit: the worker publishes state and
//! probes directives, the caller inspects the state and issues them.
//!
//! Sync (`Condvar` sleep) and async (`core::task::Waker` parking) ride the
//! same queue; no external dependency and no `unsafe`.

use core::future::Future;
use core::num::NonZeroU64;
use core::pin::Pin;
use core::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use core::task::{Context, Poll, Waker};
use std::sync::{Arc, Condvar, Mutex, RwLock};

/// Directives sent by the caller/observer to the executing worker.
#[must_use = "ignoring a directive invites deadlock: match it, never drop the verdict sight unseen"]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Directive {
    /// Continue execution.
    Proceed,
    /// Pause execution until resumed.
    Pause,
    /// Cancel execution immediately with a static reason code.
    Cancel(&'static str),
    /// Skip current iteration or stage and jump ahead.
    SkipStage,
    /// Phase 1 preemption: a `Priority::Critical` admission requested this
    /// `Background` task to yield its slot. Cooperative (R5 — no
    /// external thread termination): the worker observes this on its next
    /// `check_directive()` / `wait_for_resume_async()` and settles
    /// itself (`abort("preempted")` / `commit` the partial + drop).
    /// Workers must poll cooperative checkpoints periodically; the node does not forcibly preempt.
    Preempted(&'static str),
}

const DIR_PROCEED: u8 = 0;
const DIR_PAUSE: u8 = 1;
const DIR_CANCEL: u8 = 2;
const DIR_SKIP_STAGE: u8 = 3;
const DIR_PREEMPTED: u8 = 4;

// COMPILE-TIME GATES:
// Directives must map to pairwise distinct atomic discriminants (0..=4).
const _: () = {
    assert!(DIR_PROCEED != DIR_PAUSE);
    assert!(DIR_PROCEED != DIR_CANCEL);
    assert!(DIR_PROCEED != DIR_SKIP_STAGE);
    assert!(DIR_PROCEED != DIR_PREEMPTED);
    assert!(DIR_PAUSE != DIR_CANCEL);
    assert!(DIR_PAUSE != DIR_SKIP_STAGE);
    assert!(DIR_PAUSE != DIR_PREEMPTED);
    assert!(DIR_CANCEL != DIR_SKIP_STAGE);
    assert!(DIR_CANCEL != DIR_PREEMPTED);
    assert!(DIR_SKIP_STAGE != DIR_PREEMPTED);
};

struct IntercomInner<S, D> {
    directive: AtomicU8,
    cancel_reason: Mutex<Option<&'static str>>,
    state: RwLock<S>,
    draft: Mutex<Option<D>>,
    conflated: AtomicU64,
    /// The next waiter identity: one per parked future, never reused.
    next_waker_id: AtomicU64,
    condvar: Condvar,
    wakers: Mutex<Vec<ParkedResumeWaker>>,
}

/// A parked `ResumeFuture` waiter: the waker plus the identity minted
/// per future. Identity (a unique id) — not `will_wake` — drives dedup
/// and `Drop` removal: two futures polled by one task share a waker, so a
/// `will_wake` scan would cross-match and a sibling's cancellation would
/// erase this entry (same class as the node's waiter queue, node.rs).
struct ParkedResumeWaker {
    waker: Waker,
    id: NonZeroU64,
}

/// The worker's task conduit gateway inside the executing task.
///
/// `S`/`D` carry NO `Clone` bound here on purpose: sharing the intercom
/// (cloning the inner `Arc`) must work for any payload, including
/// non-`Clone` drafts. Methods that actually duplicate the payload
/// (`TaskHandle::inspect`) declare `S: Clone` locally on themselves.
pub struct TaskConduit<S, D = ()> {
    inner: Arc<IntercomInner<S, D>>,
}

/// The caller/observer's control handle for inspecting and steering the task.
///
/// Same zero-bound contract as the conduit above.
pub struct TaskHandle<S, D = ()> {
    inner: Arc<IntercomInner<S, D>>,
}

impl<S, D> TaskConduit<S, D> {
    /// Create a connected pair: conduit for the worker and handle for the caller.
    pub fn pair(initial_state: S) -> (Self, TaskHandle<S, D>) {
        let inner = Arc::new(IntercomInner {
            directive: AtomicU8::new(DIR_PROCEED),
            cancel_reason: Mutex::new(None),
            state: RwLock::new(initial_state),
            draft: Mutex::new(None),
            conflated: AtomicU64::new(0),
            next_waker_id: AtomicU64::new(1),
            condvar: Condvar::new(),
            wakers: Mutex::new(Vec::new()),
        });
        (
            TaskConduit {
                inner: inner.clone(),
            },
            TaskHandle { inner },
        )
    }

    /// Update the live telemetry state via a mutating closure.
    ///
    /// Poison-recovering (same discipline as `TaskHandle::inspect`): a panicked
    /// state closure must not freeze all future state publishing — the
    /// poison is absorbed and the closure still runs on the recovered guard.
    pub fn update_state<F: FnOnce(&mut S)>(&self, f: F) {
        let mut lock = match self.inner.state.write() {
            Ok(l) => l,
            Err(poisoned) => poisoned.into_inner(),
        };
        f(&mut lock);
    }

    /// Fast, non-blocking check for pending directives from the caller.
    pub fn check_directive(&self) -> Directive {
        self.directive_from_word(self.inner.directive.load(Ordering::Acquire))
    }

    /// Map one loaded directive word to its `Directive`.
    fn directive_from_word(&self, word: u8) -> Directive {
        match word {
            DIR_PAUSE => Directive::Pause,
            DIR_CANCEL => Directive::Cancel(self.cancel_reason_or("cancelled")),
            DIR_SKIP_STAGE => {
                // Auto-acknowledge skip back to proceed. CAS, not a blind
                // store: a Cancel/Pause/Preempted that landed between the
                // load and this acknowledge must win, not be overwritten.
                let _ = self.inner.directive.compare_exchange(
                    DIR_SKIP_STAGE,
                    DIR_PROCEED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
                Directive::SkipStage
            }
            DIR_PREEMPTED => Directive::Preempted(self.cancel_reason_or("preempted")),
            _ => Directive::Proceed,
        }
    }

    /// The stop reason stored with the directive, through a poisoned lock.
    fn cancel_reason_or(&self, fallback: &'static str) -> &'static str {
        self.inner
            .cancel_reason
            .lock()
            .map(|r| *r)
            .unwrap_or_else(|poisoned| *poisoned.into_inner())
            .unwrap_or(fallback)
    }

    /// Synchronously wait until caller resumes or cancels. Blocks current OS thread using `Condvar`.
    /// Zero polling: the worker sleeps in the OS kernel at 0% CPU until
    /// `TaskHandle::resume` / `send_directive(Proceed|Cancel|Preempted)`
    /// issues `condvar.notify_all()`. Spurious wakeups re-check the
    /// directive word, so exit latency is one context switch, not a quantum.
    pub fn wait_for_resume(&self) -> Result<(), &'static str> {
        match self.wait_for_wake() {
            Directive::Cancel(reason) | Directive::Preempted(reason) => Err(reason),
            _ => Ok(()),
        }
    }

    /// Sleep on the condvar while `Pause` is armed, then return the one
    /// directive that released the worker.
    ///
    /// The directive word and the reason are read together under
    /// `cancel_reason`: `send_directive(Cancel|Preempted)` writes both
    /// under that lock. A second `check_directive()` after the wake would
    /// consume a `SkipStage` that raced in, or pair the old reason with a
    /// newer word.
    fn wait_for_wake(&self) -> Directive {
        let mut reason_guard = self
            .inner
            .cancel_reason
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut word = self.inner.directive.load(Ordering::Acquire);
        while word == DIR_PAUSE {
            reason_guard = self
                .inner
                .condvar
                .wait(reason_guard)
                .unwrap_or_else(|p| p.into_inner());
            word = self.inner.directive.load(Ordering::Acquire);
        }
        match word {
            DIR_CANCEL => Directive::Cancel(reason_guard.unwrap_or("cancelled")),
            DIR_PREEMPTED => Directive::Preempted(reason_guard.unwrap_or("preempted")),
            DIR_SKIP_STAGE => {
                // Same atomic acknowledge as `check_directive`: a newer
                // Cancel/Pause/Preempted that raced in must survive.
                let _ = self.inner.directive.compare_exchange(
                    DIR_SKIP_STAGE,
                    DIR_PROCEED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
                Directive::SkipStage
            }
            _ => Directive::Proceed,
        }
    }

    /// Asynchronously wait until caller resumes or cancels. Parks `Waker` at 0% CPU.
    pub fn wait_for_resume_async(&self) -> ResumeFuture<S, D> {
        ResumeFuture {
            inner: self.inner.clone(),
            identity: None,
        }
    }

    /// Blocking pause gate: sleep on the `Condvar` while a `Pause`
    /// directive is armed, return the directive that released the worker.
    ///
    /// Canonical worker-loop shape (no `thread::sleep` polling):
    /// ```rust,no_run
    /// use snubber::{TaskConduit, Directive};
    /// let (conduit, handle): (TaskConduit<u8>, _) = TaskConduit::pair(0);
    /// loop {
    ///     match conduit.wait_while_paused() {
    ///         Directive::Proceed | Directive::SkipStage => { /* one unit */ }
    ///         Directive::Pause => continue, // re-armed before wake; re-park
    ///         Directive::Cancel(r) | Directive::Preempted(r) => break, // r: &'static str
    ///         // `Directive` is #[non_exhaustive]: unknown steering stops the unit.
    ///         _ => break,
    ///     }
    ///     let _ = &handle;
    ///     break;
    /// }
    /// ```
    pub fn wait_while_paused(&self) -> Directive {
        // Fast path: no pause armed — classify the word once.
        let word = self.inner.directive.load(Ordering::Acquire);
        if word != DIR_PAUSE {
            return self.directive_from_word(word);
        }
        // Slow path: kernel sleep; the wake returns the exact directive.
        self.wait_for_wake()
    }

    /// Publish an intermediate draft artifact onto the shared table.
    ///
    /// The table is a **single slot**: a newer draft overwrites an
    /// unsampled older one. Returns `true` when that happened, so a
    /// producer can report coalescing without a second counter read.
    pub fn publish_draft(&self, draft: D) -> bool {
        let mut lock = match self.inner.draft.lock() {
            Ok(l) => l,
            // A poisoned draft table still holds a valid slot: recover it
            // instead of silently dropping the publish.
            Err(poisoned) => poisoned.into_inner(),
        };
        let replaced = lock.is_some();
        if replaced {
            self.inner.conflated.fetch_add(1, Ordering::Relaxed);
        }
        *lock = Some(draft);
        replaced
    }

    /// Take the draft artifact from the shared table (if any).
    pub fn take_draft(&self) -> Option<D> {
        match self.inner.draft.lock() {
            Ok(mut d) => d.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        }
    }

    /// Drafts overwritten before the caller sampled them.
    ///
    /// `published - taken == conflated` holds for single-slot traffic:
    /// every publish that did not land in an empty slot coalesced an
    /// unsampled draft. Monotonic, relaxed, never blocks.
    #[must_use]
    pub fn conflated_drafts(&self) -> u64 {
        self.inner.conflated.load(Ordering::Relaxed)
    }
}

impl<S, D> Clone for TaskConduit<S, D> {
    /// Shared-ownership clone: bumps the `Arc` refcount only. No `Clone`
    /// bound on `S`/`D` — deliberately NOT `#[derive(Clone)]`, which would
    /// demand `S: Clone, D: Clone` even though cloning the `Arc` never
    /// touches the payload. A non-`Clone` directive type must never block
    /// handing control to another thread.
    #[inline]
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<S, D> Clone for TaskHandle<S, D> {
    /// Same as above: the handle is a second view of the same intercom.
    #[inline]
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<S, D> TaskHandle<S, D> {
    /// Read an instant snapshot of the worker's live state.
    pub fn inspect(&self) -> S
    where
        S: Clone,
    {
        self.inner
            .state
            .read()
            .map(|s| s.clone())
            .unwrap_or_else(|p| p.into_inner().clone())
    }

    /// Send a directive to the worker.
    pub fn send_directive(&self, directive: Directive) {
        match directive {
            Directive::Proceed => self.resume(),
            Directive::Pause => {
                self.inner.directive.store(DIR_PAUSE, Ordering::Release);
            }
            Directive::Cancel(reason) => self.send_stop(DIR_CANCEL, reason),
            Directive::SkipStage => {
                self.inner
                    .directive
                    .store(DIR_SKIP_STAGE, Ordering::Release);
                Self::notify_sync(&self.inner);
                self.wake_async();
            }
            Directive::Preempted(reason) => self.send_stop(DIR_PREEMPTED, reason),
        }
    }

    /// Publish a stop directive (`Cancel` or `Preempted`) with its reason.
    fn send_stop(&self, code: u8, reason: &'static str) {
        // A poisoned reason cell still holds a valid slot. `.ok()`
        // silently dropped the caller's reason and `wait_for_resume`
        // fell back to the generic "cancelled" — recover, never
        // discard the directive payload.
        let mut reason_lock = match self.inner.cancel_reason.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        *reason_lock = Some(reason);
        self.inner.directive.store(code, Ordering::Release);
        // Notify while already holding `cancel_reason` (see
        // `notify_sync`): same lost-wakeup discipline, no re-lock.
        self.inner.condvar.notify_all();
        drop(reason_lock);
        self.wake_async();
    }

    /// Resume a paused worker (wakes sync condvar and async wakers).
    pub fn resume(&self) {
        self.inner.directive.store(DIR_PROCEED, Ordering::Release);
        Self::notify_sync(&self.inner);
        self.wake_async();
    }

    /// Wake the sync condvar while HOLDING the `cancel_reason` mutex.
    ///
    /// The sync waiter (`wait_for_resume`) holds that mutex across its
    /// directive-check → `condvar.wait` window. Notifying under the same
    /// lock makes "store directive → notify" and "check directive → park"
    /// mutually exclusive; notifying without it lets the notification land
    /// in the gap before the waiter actually parks — the classic lost
    /// wakeup, leaving the worker asleep forever on a resumed conduit.
    fn notify_sync(inner: &IntercomInner<S, D>) {
        // Recover a poisoned mutex: `.ok()` would drop the guard and issue
        // the notify UNLOCKED, re-opening the exact lost-wakeup window this
        // function exists to close.
        let _guard = match inner.cancel_reason.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        inner.condvar.notify_all();
    }

    /// Take the draft artifact from the shared table.
    pub fn take_draft(&self) -> Option<D> {
        // Parity with `TaskConduit::take_draft`: a poisoned table still
        // holds a valid slot — `.ok()` would make the draft vanish.
        match self.inner.draft.lock() {
            Ok(mut d) => d.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        }
    }

    /// Drafts overwritten before the caller sampled them (mirror of
    /// [`TaskConduit::conflated_drafts`]).
    #[must_use]
    pub fn conflated_drafts(&self) -> u64 {
        self.inner.conflated.load(Ordering::Relaxed)
    }

    fn wake_async(&self) {
        // Wake OUTSIDE the lock: `wake()` runs executor code, and a panic
        // under the wakers mutex would poison it and strand every later
        // waiter. `mem::take` hands over the existing Vec without
        // allocating under the lock.
        let parked = match self.inner.wakers.lock() {
            Ok(mut wakers) => core::mem::take(&mut *wakers),
            Err(poisoned) => core::mem::take(&mut *poisoned.into_inner()),
        };
        for p in parked {
            p.waker.wake();
        }
    }
}

/// Future for asynchronous pause/resume waiting.
///
/// Zero-bound like the intercom itself: polling never duplicates `S`.
///
/// Cancellation-safe: the waker pushed while parked is remembered in the
/// future itself and removed from the queue on `Drop`, so a future dropped
/// mid-pause (e.g. a timeout branch in `select!`) cannot leave a dead waker
/// behind — each later `resume` wakes only live waiters. Removal happens
/// under the queue mutex; the retired entry is dropped after the guard is
/// released, because dropping a `Waker` runs foreign executor code.
pub struct ResumeFuture<S, D> {
    inner: Arc<IntercomInner<S, D>>,
    identity: Option<NonZeroU64>,
}

impl<S, D> Drop for ResumeFuture<S, D> {
    fn drop(&mut self) {
        if let Some(id) = self.identity.take() {
            // Identity-matched removal: only THIS future's entry is
            // retired, never a sibling's (a shared waker would make a
            // `will_wake`-based retain erase both).
            //
            // A future that resolved in `poll` clears its identity there,
            // so this Drop takes no lock at all.
            //
            // Find under the lock, drop after it: the retired entry owns a
            // `Waker`, whose Drop runs executor code and may take executor
            // locks. `retain` dropped it in place while the wakers mutex was
            // still held.
            let removed = match self.inner.wakers.lock() {
                Ok(mut wakers) => wakers
                    .iter()
                    .position(|q| q.id == id)
                    .map(|pos| wakers.swap_remove(pos)),
                Err(poisoned) => {
                    let mut wakers = poisoned.into_inner();
                    wakers
                        .iter()
                        .position(|q| q.id == id)
                        .map(|pos| wakers.swap_remove(pos))
                }
            };
            drop(removed);
        }
    }
}

impl<S, D> Future for ResumeFuture<S, D> {
    type Output = Result<(), &'static str>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // Unpin: the only fields are an Arc and an Option<NonZeroU64>.
        let this = self.get_mut();
        // Fast path: nothing parked and no pause armed. No waker clone and
        // no queue lock. A `Pause` can only be armed after this load, and
        // this poll has already returned `Ready`, so the future never
        // comes back; the linearization is clean.
        if this.identity.is_none() {
            match this.inner.directive.load(Ordering::Acquire) {
                DIR_PROCEED | DIR_SKIP_STAGE => return Poll::Ready(Ok(())),
                _ => {}
            }
        }
        // Read the directive WHILE holding the wakers lock: `wake_async`
        // also takes it before draining, so "write directive → drain" and
        // "read directive → push waker" are mutually exclusive — either the
        // drain sees the pushed waker, or the poll sees the new directive.
        // Clone before the lock: `Waker::clone` runs foreign vtable code
        // and may allocate; no executor code under the wakers mutex.
        let waker = cx.waker().clone();
        let mut wakers = match this.inner.wakers.lock() {
            Ok(w) => w,
            Err(poisoned) => poisoned.into_inner(),
        };
        let dir = this.inner.directive.load(Ordering::Acquire);
        match dir {
            DIR_PAUSE => {
                // Identity dedup: repeated polls of THIS future update its
                // own entry (matched by its id), never a sibling's.
                if let Some(id) = this.identity {
                    if let Some(slot) = wakers.iter_mut().find(|q| q.id == id) {
                        // Drop the replaced waker after the lock: its Drop
                        // runs executor code and may take executor locks.
                        let old = core::mem::replace(&mut slot.waker, waker);
                        drop(wakers);
                        drop(old);
                        return Poll::Pending;
                    }
                }
                // One id per parked future, never reused. `fetch_add` can
                // wrap to zero after 2^64 parks; `MIN` keeps it non-zero.
                let id = NonZeroU64::new(this.inner.next_waker_id.fetch_add(1, Ordering::Relaxed))
                    .unwrap_or(NonZeroU64::MIN);
                this.identity = Some(id);
                wakers.push(ParkedResumeWaker { waker, id });
                // Remember the pushed entry so Drop can retire it.
                Poll::Pending
            }
            _ => {
                // Resolving: no entry stays parked. Retire it under the
                // lock we already hold (if `wake_async` has not drained it
                // yet), clear the identity so Drop is lock-free, and drop
                // the wakers lock BEFORE touching `cancel_reason` — the
                // two mutexes are never nested in this order.
                let removed = match this.identity.take() {
                    Some(id) => wakers
                        .iter()
                        .position(|q| q.id == id)
                        .map(|pos| wakers.swap_remove(pos)),
                    None => None,
                };
                drop(wakers);
                drop(removed);
                match dir {
                    DIR_CANCEL | DIR_PREEMPTED => {
                        let fallback = if dir == DIR_PREEMPTED {
                            "preempted"
                        } else {
                            "cancelled"
                        };
                        let reason = match this.inner.cancel_reason.lock() {
                            Ok(g) => *g,
                            Err(poisoned) => *poisoned.into_inner(),
                        };
                        Poll::Ready(Err(reason.unwrap_or(fallback)))
                    }
                    _ => Poll::Ready(Ok(())),
                }
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod waker_drop_tests {
    use super::*;
    use std::pin::Pin;
    use std::task::Wake;

    const DROPPED_LOCK_FREE: u8 = 1;
    const DROPPED_UNDER_LOCK: u8 = 2;

    /// Waker payload whose Drop probes the queue mutex: a parked entry owns
    /// the last `Waker`, so its Drop is exactly where the retired waker is
    /// released.
    struct Probe {
        inner: Arc<IntercomInner<u8, ()>>,
        seen: Arc<AtomicU8>,
    }

    impl Wake for Probe {
        fn wake(self: Arc<Self>) {}
    }

    impl Drop for Probe {
        fn drop(&mut self) {
            let code = match self.inner.wakers.try_lock() {
                Ok(_) => DROPPED_LOCK_FREE,
                Err(_) => DROPPED_UNDER_LOCK,
            };
            self.seen.store(code, Ordering::SeqCst);
        }
    }

    #[test]
    fn resume_future_drop_retires_the_waker_outside_the_queue_lock() {
        let (conduit, handle): (TaskConduit<u8>, TaskHandle<u8>) = TaskConduit::pair(0);
        handle.send_directive(Directive::Pause);
        let mut future = conduit.wait_for_resume_async();

        let seen = Arc::new(AtomicU8::new(0));
        let probe = Arc::new(Probe {
            inner: Arc::clone(&handle.inner),
            seen: Arc::clone(&seen),
        });
        let waker = Waker::from(Arc::clone(&probe));
        {
            let mut cx = Context::from_waker(&waker);
            assert!(Pin::new(&mut future).poll(&mut cx).is_pending());
        }
        {
            let wakers = handle.inner.wakers.lock().expect("fresh queue");
            assert_eq!(wakers.len(), 1, "the paused future parks one entry");
        }

        // The parked entry must hold the last reference to the Probe, so its
        // Drop is the moment the future retires the waker.
        drop(waker);
        drop(probe);
        assert_eq!(seen.load(Ordering::SeqCst), 0, "waker still parked");

        drop(future);
        assert_eq!(
            seen.load(Ordering::SeqCst),
            DROPPED_LOCK_FREE,
            "the retired waker's Drop ran while the queue mutex was held"
        );
        assert!(
            handle.inner.wakers.lock().expect("fresh queue").is_empty(),
            "Drop must remove this future's entry"
        );
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
// tests exercise the panic paths on purpose; the unwinds ARE the contract
mod poison_tests {
    use super::*;
    use std::panic::{catch_unwind, AssertUnwindSafe};

    fn poison<T>(lock: &Mutex<T>) {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            let _guard = lock.lock().expect("fresh lock");
            panic!("deliberate poison");
        }));
        assert!(lock.is_poisoned(), "the panic must poison the mutex");
    }

    #[test]
    fn poisoned_cancel_reason_keeps_the_directive_payload() {
        let (conduit, handle): (TaskConduit<u8>, TaskHandle<u8>) = TaskConduit::pair(0);
        poison(&handle.inner.cancel_reason);
        handle.send_directive(Directive::Cancel("stage 3 aborted"));
        match conduit.check_directive() {
            Directive::Cancel(reason) => assert_eq!(reason, "stage 3 aborted"),
            other => panic!("expected Cancel, got {other:?}"),
        }
        let _ = conduit.check_directive();
        poison(&handle.inner.cancel_reason);
        handle.send_directive(Directive::Preempted("critical lane"));
        match conduit.check_directive() {
            Directive::Preempted(reason) => assert_eq!(reason, "critical lane"),
            other => panic!("expected Preempted, got {other:?}"),
        }
    }

    #[test]
    fn poisoned_draft_table_still_yields_the_draft() {
        let (conduit, handle): (TaskConduit<u8, u32>, TaskHandle<u8, u32>) = TaskConduit::pair(0);
        assert!(!conduit.publish_draft(41));
        poison(&handle.inner.draft);
        assert_eq!(
            handle.take_draft(),
            Some(41),
            "poison must not eat the draft"
        );
        assert_eq!(handle.take_draft(), None);
    }
}
