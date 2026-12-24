//! Integration tests for Task Steering Protocol (TaskConduit & TaskHandle).

use core::future::Future;
use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
use core::time::Duration;
use snubber::{Directive, TaskConduit};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct WorkerState {
    stage: &'static str,
    progress: u32,
    items: usize,
}

#[test]
fn sync_intercom_live_inspection_and_directives() {
    let (conduit, handle) = TaskConduit::<WorkerState>::pair(WorkerState::default());

    let finished = Arc::new(AtomicBool::new(false));
    let finished_clone = finished.clone();

    let worker = std::thread::spawn(move || {
        conduit.update_state(|s| {
            s.stage = "Started";
            s.progress = 10;
        });

        // Loop simulating work
        for i in 1..=100 {
            conduit.update_state(|s| {
                s.progress = i;
            });

            match conduit.check_directive() {
                Directive::Proceed => {}
                Directive::Pause => {
                    let _ = conduit.wait_for_resume();
                }
                Directive::Cancel(_) | Directive::Preempted(_) => return Err("cancelled"),
                Directive::SkipStage => break,
                // `Directive` is #[non_exhaustive]: treat unknown steering
                // modes as a stop rather than running through them.
                _ => return Err("unknown_directive"),
            }
            // MIRI-SLEEP: the worker polls a directive; the order comes from the directive handshake, not from the poll interval.
            std::thread::sleep(Duration::from_millis(1));
        }

        conduit.update_state(|s| s.stage = "Completed");
        finished_clone.store(true, Ordering::SeqCst);
        Ok(())
    });

    // Wait until worker updates progress (up to 2 seconds timeout)
    let start = std::time::Instant::now();
    while handle.inspect().progress == 0 {
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "timeout waiting for progress"
        );
        std::thread::yield_now();
    }
    let snap = handle.inspect();
    assert!(snap.progress > 0);
    assert_eq!(snap.stage, "Started");

    // Pause worker
    handle.send_directive(Directive::Pause);

    // Give worker time to reach Pause checkpoint
    let pause_start = std::time::Instant::now();
    let mut last_progress = handle.inspect().progress;
    let mut stable_cycles = 0;
    while pause_start.elapsed() < Duration::from_secs(2) {
        std::thread::sleep(Duration::from_millis(2));
        let curr = handle.inspect().progress;
        if curr == last_progress {
            stable_cycles += 1;
            if stable_cycles >= 5 {
                break;
            }
        } else {
            stable_cycles = 0;
            last_progress = curr;
        }
    }
    let paused_progress = handle.inspect().progress;

    // Verify worker didn't move while paused
    // MIRI-SLEEP: belt-and-braces check that the paused worker did not move; the pause GATE holds it, not the duration.
    std::thread::sleep(Duration::from_millis(10));
    assert_eq!(handle.inspect().progress, paused_progress);

    // Resume worker
    handle.resume();

    // Send skip stage to fast-forward
    let resume_start = std::time::Instant::now();
    while handle.inspect().progress == paused_progress {
        if resume_start.elapsed() > Duration::from_secs(2) {
            break;
        }
        std::thread::yield_now();
    }
    handle.send_directive(Directive::SkipStage);

    let _ = worker.join().unwrap();
    assert!(finished.load(Ordering::SeqCst));
    assert_eq!(handle.inspect().stage, "Completed");
}

#[test]
fn sync_intercom_cancel_directive_aborts_immediately() {
    let (conduit, handle) = TaskConduit::<WorkerState>::pair(WorkerState::default());

    let worker = std::thread::spawn(move || -> Result<(), &'static str> {
        conduit.update_state(|s| s.stage = "Running");
        loop {
            match conduit.check_directive() {
                Directive::Cancel(reason) => return Err(reason),
                // MIRI-SLEEP: the worker polls for the cancel directive; the order comes from the directive, not from the poll interval.
                _ => std::thread::sleep(Duration::from_millis(1)),
            }
        }
    });

    let start = std::time::Instant::now();
    while handle.inspect().stage != "Running" {
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "timeout waiting for worker running"
        );
        std::thread::yield_now();
    }
    assert_eq!(handle.inspect().stage, "Running");

    handle.send_directive(Directive::Cancel("mission_aborted"));
    let res = worker.join().unwrap();
    assert_eq!(res, Err("mission_aborted"));
}

#[test]
fn shared_table_draft_handover_between_stages() {
    #[derive(Debug, PartialEq, Eq, Clone)]
    struct MatrixDraft {
        rows: usize,
        cols: usize,
        signature: u64,
    }

    let (conduit, handle) = TaskConduit::<WorkerState, MatrixDraft>::pair(WorkerState::default());

    // Stage 1 (Generator): builds draft and places on shared table
    conduit.update_state(|s| s.stage = "GeneratingMatrix");
    let draft = MatrixDraft {
        rows: 4,
        cols: 4,
        signature: 0xDEADBEEF,
    };
    conduit.publish_draft(draft.clone());

    // Observer / Auditor inspects from outside:
    assert_eq!(handle.inspect().stage, "GeneratingMatrix");

    // Stage 2 (Consumer/Auditor): takes draft from shared table
    let taken = conduit.take_draft();
    assert_eq!(taken, Some(draft));
    assert_eq!(conduit.take_draft(), None); // Table cleared
}

#[test]
fn async_intercom_pause_and_resume_waking() {
    let (conduit, handle) = TaskConduit::<WorkerState>::pair(WorkerState::default());

    let mut fut = std::pin::pin!(conduit.wait_for_resume_async());
    let waker = fake_waker();
    let mut cx = Context::from_waker(&waker);

    // Initially proceed -> returns Ready(Ok(()))
    assert_eq!(fut.as_mut().poll(&mut cx), Poll::Ready(Ok(())));

    // Set Pause
    handle.send_directive(Directive::Pause);
    let mut fut_paused = std::pin::pin!(conduit.wait_for_resume_async());
    assert_eq!(fut_paused.as_mut().poll(&mut cx), Poll::Pending);

    // Resume -> should return Ready(Ok(()))
    handle.resume();
    assert_eq!(fut_paused.as_mut().poll(&mut cx), Poll::Ready(Ok(())));

    // Cancel while paused -> should return Ready(Err(reason))
    handle.send_directive(Directive::Pause);
    let mut fut_cancel = std::pin::pin!(conduit.wait_for_resume_async());
    assert_eq!(fut_cancel.as_mut().poll(&mut cx), Poll::Pending);

    handle.send_directive(Directive::Cancel("remote_kill"));
    assert_eq!(
        fut_cancel.as_mut().poll(&mut cx),
        Poll::Ready(Err("remote_kill"))
    );
}

fn fake_waker() -> Waker {
    unsafe fn clone(_: *const ()) -> RawWaker {
        RawWaker::new(core::ptr::null(), &VTABLE)
    }
    unsafe fn wake(_: *const ()) {}
    unsafe fn wake_by_ref(_: *const ()) {}
    unsafe fn drop(_: *const ()) {}
    static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, wake, wake_by_ref, drop);
    unsafe { Waker::from_raw(RawWaker::new(core::ptr::null(), &VTABLE)) }
}

static WOKEN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn counting_waker() -> Waker {
    unsafe fn clone(_: *const ()) -> RawWaker {
        RawWaker::new(core::ptr::null(), &COUNTING_VTABLE)
    }
    unsafe fn wake(_: *const ()) {
        WOKEN.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    unsafe fn wake_by_ref(_: *const ()) {
        WOKEN.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    unsafe fn drop(_: *const ()) {}
    static COUNTING_VTABLE: RawWakerVTable = RawWakerVTable::new(clone, wake, wake_by_ref, drop);
    unsafe { Waker::from_raw(RawWaker::new(core::ptr::null(), &COUNTING_VTABLE)) }
}

fn counting_waker_woken() -> usize {
    WOKEN.load(std::sync::atomic::Ordering::SeqCst)
}

// Regression (0.6.6): a ResumeFuture dropped mid-`.await` (e.g. by
// `tokio::select!`) must remove its parked waker from the conduit queue.
// Before the `Drop` impl, `resume()` woken the stale waker of a dead
// future — a leak that grew with every cancellation.
#[test]
fn dropped_resume_future_removes_its_parked_waker() {
    let (conduit, handle) = TaskConduit::<WorkerState>::pair(WorkerState::default());

    handle.send_directive(Directive::Pause);
    let mut fut = Box::pin(conduit.wait_for_resume_async());
    let waker = counting_waker();
    let mut cx = Context::from_waker(&waker);
    assert_eq!(fut.as_mut().poll(&mut cx), Poll::Pending);

    // Cancellation: drop the future before any directive releases it.
    drop(fut);
    handle.resume();
    assert_eq!(
        counting_waker_woken(),
        0,
        "a dropped ResumeFuture must never be woken"
    );
}

/// A re-poll of a paused `ResumeFuture` with a different context must update
/// the parked entry in place: exactly one waker stays queued, and `resume`
/// fires the newest one only.
#[test]
fn re_poll_replaces_parked_waker_and_wakes_only_the_new_one() {
    fn flag_waker(flag: &'static AtomicBool) -> Waker {
        unsafe fn clone(data: *const ()) -> RawWaker {
            RawWaker::new(data, &VT)
        }
        unsafe fn wake(data: *const ()) {
            (*(data as *const AtomicBool)).store(true, Ordering::SeqCst);
        }
        unsafe fn wake_by_ref(data: *const ()) {
            (*(data as *const AtomicBool)).store(true, Ordering::SeqCst);
        }
        unsafe fn drop(_: *const ()) {}
        static VT: RawWakerVTable = RawWakerVTable::new(clone, wake, wake_by_ref, drop);
        unsafe { Waker::from_raw(RawWaker::new(flag as *const AtomicBool as *const (), &VT)) }
    }

    static OLD: AtomicBool = AtomicBool::new(false);
    static NEW: AtomicBool = AtomicBool::new(false);
    OLD.store(false, Ordering::SeqCst);
    NEW.store(false, Ordering::SeqCst);

    let (conduit, handle) = TaskConduit::<WorkerState>::pair(WorkerState::default());
    handle.send_directive(Directive::Pause);
    let mut fut = std::pin::pin!(conduit.wait_for_resume_async());

    let old = flag_waker(&OLD);
    let mut old_cx = Context::from_waker(&old);
    assert_eq!(fut.as_mut().poll(&mut old_cx), Poll::Pending);

    let new = flag_waker(&NEW);
    let mut new_cx = Context::from_waker(&new);
    assert_eq!(fut.as_mut().poll(&mut new_cx), Poll::Pending);

    handle.resume();
    assert!(NEW.load(Ordering::SeqCst), "the newest waker must fire");
    assert!(
        !OLD.load(Ordering::SeqCst),
        "the replaced waker must not linger in the queue"
    );
    assert_eq!(fut.as_mut().poll(&mut new_cx), Poll::Ready(Ok(())));
}

/// Zero-Bound Clone Invariant: hand-written `Clone` on the intercom pair must
/// carry NO bounds. `#[derive(Clone)]` would demand `S: Clone, D: Clone`
/// even though cloning the inner `Arc` never touches the payload — a
/// non-`Clone` draft/directive type would then forbid handing control to
/// another thread. This test pins the zero-bound contract at compile time:
///
/// ```text
/// struct NoClone; // deliberately NOT Clone
/// let (c, h) = TaskConduit::<WorkerState, NoClone>::pair(...);
/// let _ = c.clone(); // must compile
/// ```

#[test]
fn intercom_clone_needs_no_payload_bounds() {
    struct NoCloneDraft {
        _opaque: core::cell::Cell<u64>,
    }
    // NOTE: `NoCloneDraft` deliberately does NOT implement `Clone`. If the
    // `Clone` impl on the intercom ever gains `D: Clone` (e.g. via derive),
    // the two `.clone()` lines below stop compiling and this test goes red.
    let (conduit, handle) = TaskConduit::<WorkerState, NoCloneDraft>::pair(WorkerState::default());
    // Clone BEFORE any draft exists — exercises the Arc bump only.
    let _conduit2 = conduit.clone();
    let handle2 = handle.clone();
    // Both views still observe the same shared table.
    conduit.update_state(|s| s.progress = 7);
    assert_eq!(handle.inspect().progress, 7);
    assert_eq!(handle2.inspect().progress, 7);
    // Publish a non-Clone draft through one view, take it through the clone.
    conduit.publish_draft(NoCloneDraft {
        _opaque: core::cell::Cell::new(0xC10C),
    });
    assert!(handle2.take_draft().is_some());
    assert!(handle.take_draft().is_none());
}

#[test]
fn resume_never_loses_the_wakeup_under_pause_churn() {
    // Regression: `resume()`/`send_directive` used to `notify_all` WITHOUT
    // holding the `cancel_reason` mutex the sync waiter holds across its
    // check->park window. A resume landing in that gap was lost and the
    // worker slept forever. Notify now happens under the same lock.
    let (conduit, handle): (TaskConduit<u8>, _) = TaskConduit::pair(0u8);
    for round in 0..500u32 {
        handle.send_directive(Directive::Pause);
        let (tx, rx) = std::sync::mpsc::channel();
        let worker_view = conduit.clone();
        let worker = std::thread::spawn(move || {
            let _ = tx.send(worker_view.wait_for_resume());
        });
        // No settle sleep on purpose: `resume` may land before the worker
        // locks, between its lock and its park, or after — every ordering
        // must wake it (or resolve without parking).
        handle.send_directive(Directive::Proceed);
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => {}
            other => panic!("worker wedged on round {round}: {other:?}"),
        }
        worker.join().expect("worker thread");
    }
    assert_eq!(handle.inspect(), 0, "conduit state untouched by churn");
}
