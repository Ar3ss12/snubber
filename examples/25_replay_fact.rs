//! Pattern 25: THE REPLAY FACT (the wire cannot prevent it; the crate states it).
//!
//! The keyed wire gives AUTHENTICITY, not FRESHNESS: the tag covers the
//! body and carries no nonce and no sequence, so a CAPTURED frame verifies
//! again when it is re-sent. The crate cannot add a field the 44/48 B frame
//! does not carry -- but it CAN make the re-arm visible, and leave the
//! MEANING to the app.
//!
//! * the drain remembers the last `SETTLED_RING_MAX` task ids it settled;
//! * an arm naming one of them is COUNTED (`replayed_arms()`) and KEPT
//!   (`take_replayed_tokens()`) -- refused or armed, it is visible;
//! * the rescued token carries the MARK (`RescuedToken::replayed`);
//! * the REACTION is the app's (`ReplayPolicy`): `Arm` keeps the rescue
//!   (the default -- a lost rescue is worse than a duplicate compensation,
//!   and the compensation is idempotent by contract), `Refuse` schedules
//!   none (opt-in: it asserts your task ids are not reused inside that
//!   64-settlement window -- a NEIGHBOURHOOD check, not a lineage-lifetime
//!   guarantee).
//!
//! The crate never calls a re-arm an ATTACK: an app that REUSES task ids
//! (a fixed id in a loop) sees a legitimate re-arm flagged instead. The
//! fact is proven; the meaning is the app's.
//!
//! Run with:
//! ```powershell
//! cargo run --example 25_replay_fact
//! ```
//!
//! Expected evidence: `replayed_arms=1`, the mark on the rescued token,
//! and the strict policy refusing the re-arm while the FACT stays visible.

use snubber::{PipeDrain, ProcessToken, ReplayPolicy, TOKEN_PAYLOAD_LEN};

/// An opcode that is neither commit, heartbeat nor state: it ARMS.
const OP_ARMED: u32 = 9;

/// The task id the demo transaction uses.
const DEMO_TASK: u64 = 7;

fn main() {
    // The captured frame: ONE frame, sent twice.
    let frame = ProcessToken::new(DEMO_TASK, OP_ARMED, [0u8; TOKEN_PAYLOAD_LEN]).to_bytes();
    let settle = ProcessToken::commit(DEMO_TASK).to_bytes();

    // 1. The default: the rescue is KEPT, and the mark rides on it.
    let drain = PipeDrain::manual();
    drain.feed(&frame); // the arm
    drain.feed(&settle); // the settle: the id is now SETTLED
    drain.feed(&frame); // THE CAPTURED FRAME, re-sent

    println!(
        "[REPLAY] replayed_arms={} (a re-arm of a settled id is a FACT the drain states)",
        drain.replayed_arms()
    );
    let forensics = drain.take_replayed_tokens();
    println!(
        "[REPLAY] forensics={} task={:?} (the frame is kept, armed or refused)",
        forensics.len(),
        forensics.first().map(|token| token.task)
    );

    let rescued = drain
        .take_armed()
        .expect("the default policy keeps the rescue -- a lost rescue is the worse defect");
    println!(
        "[REPLAY] rescued task={} replayed={} (the MARK rides on the token)",
        rescued.task, rescued.replayed
    );
    // The app decides what a replayed rescue means. The compensation is
    // idempotent by contract, so running it twice is SAFE -- but the
    // transaction already settled, so once is enough.
    if rescued.replayed {
        println!("[REPLAY] the app skips the compensation: the transaction already settled");
    }

    // 2. The strict policy: NO rescue for a re-arm, and the fact stays.
    let strict = PipeDrain::manual();
    strict.set_replay_policy(ReplayPolicy::Refuse);
    strict.feed(&frame);
    strict.feed(&settle);
    strict.feed(&frame);

    println!(
        "[REPLAY] strict: replayed_arms={} rescue={:?} (no rescue for a settled transaction)",
        strict.replayed_arms(),
        strict.take_armed().map(|token| token.task)
    );
    println!(
        "[REPLAY] strict: kept={} (refused, never silent)",
        strict.take_replayed_tokens().len()
    );
}
