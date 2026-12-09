//! Capture-capable CPU sampler on `TrackedGuard`.
//!
//! The plain `fn() -> u64` sampler cannot see per-thread state (a thread
//! handle, a worker's own counter). These tests pin the shared-closure
//! path: the guard reads the captured counter, classifies SPIN vs SLEEP
//! from it, and stays within its documented size ceiling. The last test
//! guards the layer boundary — `node` is `std`-gated, so a stray
//! unguarded `pub use node` in `src/lib.rs` would pull the alloc-typed
//! field into the `core` build.

use std::mem::size_of;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use snubber::{SnubberNode, StallKind, TimeoutCheck, TrackedGuard};

#[test]
fn sampler_shared_sees_the_closure_state() {
    let cpu_ms = Arc::new(AtomicU64::new(0));
    let node = SnubberNode::builder("sampler/shared-spin")
        .max_in_flight(1)
        .timeout_ms(1)
        .cpu_budget_ms(50)
        .build();
    let sampler = {
        let cpu_ms = Arc::clone(&cpu_ms);
        move || cpu_ms.fetch_add(100, Ordering::SeqCst)
    };
    let guard = node
        .enter(1, 1, || {})
        .expect("admit")
        .with_cpu_sampler_shared(Arc::new(sampler));
    std::thread::sleep(core::time::Duration::from_millis(10));
    assert_eq!(
        guard.stall_kind(),
        StallKind::CpuSpin,
        "captured counter advancing past the CPU budget must classify as SPIN"
    );
    match guard.check_timeout() {
        Err(TimeoutCheck::SpinDetected) => {}
        _ => panic!("shared hot spin must settle as SpinDetected"),
    }
    assert_eq!(node.stats().timeouts_fired, 1);
}

#[test]
fn sampler_shared_zero_delta_is_sleep_blocked() {
    let cpu_ms = Arc::new(AtomicU64::new(0));
    let node = SnubberNode::builder("sampler/shared-sleep")
        .max_in_flight(1)
        .timeout_ms(1)
        .cpu_budget_ms(50)
        .build();
    let sampler = {
        let cpu_ms = Arc::clone(&cpu_ms);
        move || cpu_ms.load(Ordering::SeqCst)
    };
    let guard = node
        .enter(1, 1, || {})
        .expect("admit")
        .with_cpu_sampler_shared(Arc::new(sampler));
    std::thread::sleep(core::time::Duration::from_millis(10));
    assert_eq!(
        guard.stall_kind(),
        StallKind::SleepBlocked,
        "captured counter standing still while wall blew is SLEEP, not SPIN"
    );
    match guard.check_timeout() {
        Err(TimeoutCheck::TimedOut) => {}
        _ => panic!("shared still counter must settle as TimedOut"),
    }
    assert_eq!(node.stats().timeouts_fired, 1);
}

/// The ceiling is a BUDGET, not a shrine: 0.9.0 spends 16 of the
/// 320 B on the business correlation key (`context: u64`) -- 8 in the
/// guard itself (the lease event carries it) and 8 in the fault record
/// (so a fault NAMES the transaction it is about, and the reaper knows
/// WHICH order to compensate without an external map). No closure, no
/// allocation, no pointer chase -- just the one number the caller would
/// have had to look up anyway.
#[test]
fn track_guard_stays_within_the_size_ceiling() {
    let size = size_of::<TrackedGuard<fn()>>();
    println!("TrackedGuard<fn()> = {size} bytes");
    assert!(
        size <= 336,
        "TrackedGuard grew past the 336 B ceiling: {size} bytes"
    );
}

/// The guide publishes the guard's size in TWO places (the sampler
/// section and the API quick-reference table). The number they publish
/// must be the MEASURED one -- the guide is the contract, and a doc
/// that says 320 B while the code says 336 B is a hole a reader
/// measures a stack frame against. The ceiling above is a BUDGET; this
/// is the TRUTH, and the two must agree.
#[test]
fn the_documented_guard_size_matches_the_measured_size() {
    let measured = size_of::<TrackedGuard<fn()>>();
    let guide =
        std::fs::read_to_string("docs/USER_GUIDE.md").expect("failed to read docs/USER_GUIDE.md");

    // The sampler section names the size next to the type.
    let stated = format!("`TrackedGuard<fn()>` stays {measured} B");
    assert!(
        guide.contains(&stated),
        "docs/USER_GUIDE.md must state the MEASURED guard size ({measured} B) \
         next to `TrackedGuard<fn()>` -- a doc that quotes a stale size is a \
         hole a reader sizes a stack frame against"
    );

    // The quick-reference table must not carry a STALE pair either: the
    // 0.7.0 baseline (304 -> 320 B) is history, not the current size.
    for stale in ["304 \u{2192} 320", "304 -> 320"] {
        assert!(
            !guide.contains(stale),
            "docs/USER_GUIDE.md still quotes the STALE guard size pair \
         `{stale}` -- the measured size is {measured} B"
        );
    }
}

/// A guard held across an `.await` RIDES the future: the task's state
/// machine carries the guard's bytes. The guide states that footprint,
/// so the claim is pinned here -- and it is pinned as a RELATION, not a
/// number: the byte count of a future is the COMPILER's business (it
/// changes between rustc versions), but "the future that holds the
/// guard is not smaller than the guard" is ours, and it is the law the
/// doc rests on.
#[test]
fn a_guard_held_across_an_await_rides_in_the_future() {
    use std::mem::size_of_val;

    let guard_size = size_of::<TrackedGuard<fn()>>();
    let node = SnubberNode::builder("sampler/await-footprint").build();

    // A future that holds the guard across an await point.
    let held = async {
        let guard = node.enter(1, 1, || {}).expect("admit");
        let value = async { 1u8 }.await;
        guard.commit();
        value
    };
    let held_size = size_of_val(&held);
    assert!(
        held_size >= guard_size,
        "a future holding the guard across an await is SMALLER than the guard \
         ({held_size} B < {guard_size} B) -- the guard does not ride the future, \
         so the published footprint is wrong"
    );
    println!("future holding the guard across an await = {held_size} bytes");

    // The plain future (no guard) is the control: the difference IS the
    // guard's footprint.
    let plain = async { 1u8 };
    let plain_size = size_of_val(&plain);
    assert!(
        held_size > plain_size,
        "holding the guard across an await cost NOTHING ({held_size} B == \
         {plain_size} B) -- the footprint claim has no teeth"
    );
}

/// `TrackedGuard` was `UnwindSafe + RefUnwindSafe` through 0.6.x. The
/// shared sampler stores a trait object, and a bare `dyn Fn` strips both
/// auto traits from the guard; the semver gate caught that, this test
/// keeps it caught at compile time.
#[test]
fn tracked_guard_keeps_its_auto_traits() {
    fn assert_both<T: std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}
    assert_both::<TrackedGuard<fn()>>();
}

/// The alloc-typed sampler lives in `node`, which is `#[cfg(feature = "std")]`.
/// An unguarded root re-export would compile the field into the `core`
/// build and break the bare-metal lane — pin the gate in text.
#[test]
fn lib_root_reexports_node_only_under_std() {
    let lib_rs = include_str!("../src/lib.rs");
    assert!(
        lib_rs.contains("pub mod node"),
        "tripwire target missing: `pub mod node` no longer in src/lib.rs"
    );
    let lines: Vec<&str> = lib_rs.lines().collect();
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if !(trimmed.starts_with("pub use node") || trimmed.starts_with("pub mod node")) {
            continue;
        }
        let guarded = lines[..idx]
            .iter()
            .rev()
            .take(4)
            .any(|above| above.trim() == "#[cfg(feature = \"std\")]");
        assert!(
            guarded,
            "src/lib.rs:{} exports `node` without #[cfg(feature = \"std\")]: {trimmed}",
            idx + 1
        );
    }
}
