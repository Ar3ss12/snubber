//! The rollback contract's FIRST must: be IDEMPOTENT.
//!
//! The crate ships the contract in `src/contract.rs` and the helper
//! `check_idempotent` to assert it -- and nothing used the helper, so
//! the must was prose. This file makes it executable. The helper runs the
//! body twice and COMPARES the state around both runs: a body that moves
//! the state is the double spend, and the helper says so.
//!
//! A rollback is a compensating state RESET, not a forward operation:
//! release / zeroize / mute / `laser_off` twice is safe; send-money or
//! send-packet twice is NOT. The crate cannot enforce it (it runs the
//! caller's code), but the crate CAN say what the difference looks like
//! -- and the two owners of a failure make it expensive:
//!
//! * the SYNC body is the EMERGENCY cleanup (idempotent, no `.await`);
//! * the BUSINESS compensation is the reaper's job (also idempotent:
//!   a scope cancelled DURING the compensation leaves the reaper to
//!   compensate too).
//!
//! A body that is not idempotent is not a "second refund" in the bad
//! case -- it is the double spend the whole lease law exists to prevent.

use snubber::contract::check_idempotent;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

#[test]
fn the_contract_helper_runs_the_body_twice() {
    // The helper's own contract: it applies the body TWICE and hands the
    // witness back to the caller. A helper that ran it once would prove
    // nothing.
    let runs = Arc::new(AtomicU64::new(0));
    let body = Arc::clone(&runs);
    let witness = Arc::clone(&runs);
    let _ = check_idempotent(
        move || {
            body.fetch_add(1, Ordering::SeqCst);
        },
        move || witness.load(Ordering::SeqCst),
    );
    assert_eq!(
        runs.load(Ordering::SeqCst),
        2,
        "the helper must apply the body twice -- once is not a proof"
    );
}

#[test]
fn an_idempotent_rollback_leaves_the_same_state() {
    // The GOOD case: release the hardware. Twice is the same as once.
    let held = Arc::new(AtomicBool::new(true));
    let body = Arc::clone(&held);
    let witness = Arc::clone(&held);
    assert!(check_idempotent(
        move || {
            body.store(false, Ordering::SeqCst);
        },
        move || witness.load(Ordering::SeqCst),
    ));
    assert!(
        !held.load(Ordering::SeqCst),
        "releasing twice is the same as releasing once: the state is RELEASED"
    );
}

#[test]
fn a_non_idempotent_rollback_is_the_double_spend() {
    // The BAD case: a refund. Twice is NOT once -- and this is exactly
    // why a refund does NOT belong in the sync rollback body: the
    // in-place compensation and the reaper would both run it.
    let refunded = Arc::new(AtomicU64::new(0));
    let body = Arc::clone(&refunded);
    let witness = Arc::clone(&refunded);
    assert!(
        !check_idempotent(
            move || {
                body.fetch_add(1, Ordering::SeqCst);
            },
            move || witness.load(Ordering::SeqCst),
        ),
        "a body that MOVES the state is not idempotent -- the helper must \
         detect the double spend instead of returning a constant true"
    );
    let applied = refunded.load(Ordering::SeqCst);
    assert_eq!(
        applied, 2,
        "the double application IS the shape of the double spend: a body that \
         applies twice must be idempotent, or it must not be a rollback at all"
    );
    assert!(
        applied > 1,
        "a body that applies twice is NOT idempotent -- the contract is violated \
         and the crate says so instead of pretending the second run was free"
    );
}
