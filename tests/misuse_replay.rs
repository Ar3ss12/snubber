//! The REPLAY: a captured frame, re-sent.
//!
//! The keyed wire gives AUTHENTICITY, not FRESHNESS: the tag covers the
//! body and carries no nonce and no sequence, so a frame that was
//! captured verifies again when it is replayed. The drain re-arms the
//! transaction, and the supervisor would execute the rescue for a
//! transaction that had already settled.
//!
//! The crate does not hide that and does not guess:
//!
//! * the FACT is stated -- an arm that names a task id the drain ALREADY
//!   settled is counted (`replayed_arms`) and kept (`take_replayed_tokens`);
//! * the MARK rides on the rescued token (`RescuedToken::replayed`), so the
//!   app sees it AT the moment it decides;
//! * the REACTION is the app's (`ReplayPolicy`): the default keeps the
//!   rescue (a lost rescue is worse than a duplicate compensation -- the
//!   compensation is idempotent by contract), the strict policy refuses
//!   the re-arm.
//!
//! The crate cannot call it an ATTACK: an app that REUSES task ids (a
//! fixed id in a loop) sees a legitimate re-arm flagged the same way. The
//! fact is proven; the meaning is the app's.

use snubber::pool::{PoolConfig, WorkerPool};
use snubber::{AuthKey, PipeDrain, ProcessToken, ReplayPolicy, TOKEN_PAYLOAD_LEN};

/// An opcode that is neither commit, heartbeat nor state: it ARMS.
const OP_ARMED: u32 = 9;

/// One arm frame.
fn arm(task: u64) -> [u8; 44] {
    ProcessToken::new(task, OP_ARMED, [0u8; TOKEN_PAYLOAD_LEN]).to_bytes()
}

/// One commit frame: it settles the arm whose task it names.
fn commit(task: u64) -> [u8; 44] {
    ProcessToken::commit(task).to_bytes()
}

#[test]
fn a_re_arm_of_a_settled_id_is_counted_and_marked() {
    let drain = PipeDrain::manual();
    drain.feed(&arm(7));
    drain.feed(&commit(7));
    assert!(
        drain.take_armed().is_none(),
        "the commit settled the arm: nothing is left to rescue"
    );

    // The CAPTURED frame, re-sent.
    drain.feed(&arm(7));
    assert_eq!(
        drain.replayed_arms(),
        1,
        "an arm that names a settled id is a FACT the drain states"
    );
    assert_eq!(
        drain.take_replayed_tokens().len(),
        1,
        "the frame is kept for forensics: refused or armed, it is visible"
    );

    let rescued = drain
        .take_armed()
        .expect("the default policy keeps the rescue -- a lost rescue is worse");
    assert_eq!(rescued.task, 7, "the same transaction is named");
    assert!(
        rescued.replayed,
        "the MARK rides on the rescued token: the app decides"
    );
}

#[test]
fn the_strict_policy_refuses_a_replay_without_losing_the_fact() {
    let drain = PipeDrain::manual();
    drain.set_replay_policy(ReplayPolicy::Refuse);
    assert_eq!(drain.replay_policy(), ReplayPolicy::Refuse);

    drain.feed(&arm(7));
    drain.feed(&commit(7));
    drain.feed(&arm(7));

    assert_eq!(drain.replayed_arms(), 1, "refused, never silent");
    assert!(
        drain.take_armed().is_none(),
        "the transaction is already settled: no rescue is scheduled for it"
    );
    let kept = drain.take_replayed_tokens();
    assert_eq!(kept.len(), 1, "the refused frame is still visible");
    assert_eq!(kept[0].task, 7);
}

#[test]
fn a_reused_task_id_keeps_its_rescue_by_default() {
    // The app REUSES the id (a fixed id in a loop -- the documented
    // single-lineage shape). The drain states the FACT, but the default
    // reaction keeps the rescue: the crate cannot tell a replay from a
    // legitimate re-arm, so it never drops a live rescue on a guess.
    let drain = PipeDrain::manual();
    drain.feed(&arm(7));
    drain.feed(&commit(7));
    drain.feed(&arm(7));

    assert_eq!(drain.replayed_arms(), 1, "the fact is stated");
    let rescued = drain
        .take_armed()
        .expect("the default keeps the rescue: a lost rescue is the worse defect");
    assert!(rescued.replayed, "the app sees the fact and decides");
}

#[test]
fn a_commit_for_an_unknown_task_does_not_poison_the_ring() {
    let drain = PipeDrain::manual();
    // A commit naming nothing settled: it must not make the NEXT arm of
    // that id look like a replay.
    drain.feed(&commit(99));
    drain.feed(&arm(7));
    assert_eq!(
        drain.replayed_arms(),
        0,
        "only a commit that really settled an arm is remembered"
    );
}

#[test]
fn only_the_last_settlements_are_remembered() {
    // The window is bounded on purpose: the drain remembers the last
    // SETTLED_RING_MAX settlements, so an id that falls out of the window
    // is no longer detected. The limit is STATED, not hidden -- a capture
    // older than the window is not a fact the crate can prove.
    let drain = PipeDrain::manual();
    for task in 1..=snubber::SETTLED_RING_MAX as u64 {
        drain.feed(&arm(task));
        drain.feed(&commit(task));
    }
    assert_eq!(drain.replayed_arms(), 0);

    // The oldest id falls out when the ring wraps.
    drain.feed(&arm(snubber::SETTLED_RING_MAX as u64 + 1));
    drain.feed(&commit(snubber::SETTLED_RING_MAX as u64 + 1));
    drain.feed(&arm(1));
    assert_eq!(
        drain.replayed_arms(),
        0,
        "the oldest id fell out of the window: the limit is the window"
    );
    drain.feed(&arm(snubber::SETTLED_RING_MAX as u64 + 1));
    assert_eq!(
        drain.replayed_arms(),
        1,
        "an id INSIDE the window is still detected"
    );
}

/// The LIMIT of the detector, stated as a fact: the ring is a WINDOW over
/// the last `SETTLED_RING_MAX` settlements of THIS drain. A frame captured
/// before the window opened is armed NORMALLY -- no count, no mark, a
/// rescue scheduled -- and `ReplayPolicy::Refuse` does not refuse it
/// either: the crate cannot refuse what it cannot see.
///
/// This is the scenario the threat model (B) names: an attacker with a
/// captured frame waits for 65 normal transactions, and the replay lands
/// clean. The window is the whole scope of the detector, and the long tail
/// belongs to the app's own id discipline.
#[test]
fn a_replay_outside_the_window_is_not_detected_at_all() {
    let drain = PipeDrain::manual();
    drain.set_replay_policy(ReplayPolicy::Refuse);

    drain.feed(&arm(1));
    drain.feed(&commit(1));
    // 64 newer settlements push the id out of the window.
    for task in 2..=snubber::SETTLED_RING_MAX as u64 + 1 {
        drain.feed(&arm(task));
        drain.feed(&commit(task));
    }

    drain.feed(&arm(1)); // the CAPTURED frame, replayed late
    assert_eq!(
        drain.replayed_arms(),
        0,
        "the id fell out of the window: there is no fact to state"
    );
    let rescued = drain
        .take_armed()
        .expect("the late replay arms normally -- even the strict policy cannot see it");
    assert_eq!(rescued.task, 1);
    assert!(
        !rescued.replayed,
        "no mark either: the detector is a NEIGHBOURHOOD check over the \
         last 64 settlements, not a lineage-lifetime guarantee"
    );
}

#[test]
fn a_captured_authenticated_frame_re_arms_the_transaction() {
    // The real attack: the keyed wire verifies the captured frame AGAIN,
    // because the tag carries no nonce and no sequence. The crate states
    // the fact; the app decides.
    let key = AuthKey::new([7u8; 16]);
    let drain = PipeDrain::manual_with_key(key);
    let captured =
        ProcessToken::new(11, OP_ARMED, [0u8; TOKEN_PAYLOAD_LEN]).to_bytes_authenticated(&key);

    drain.feed(&captured);
    drain.feed(&ProcessToken::commit(11).to_bytes_authenticated(&key));
    drain.feed(&captured);

    assert_eq!(
        drain.replayed_arms(),
        1,
        "the keyed wire is AUTHENTICITY, not FRESHNESS"
    );
    let rescued = drain.take_armed().expect("the default keeps the rescue");
    assert!(rescued.replayed, "the mark rides on the rescued token");
}

#[test]
fn the_pool_lane_forwards_the_fact_and_the_policy() {
    let pool = WorkerPool::new(PoolConfig::new(1)).expect("pool");
    let lane = pool.lane(0).expect("lane 0").clone();

    let drain = PipeDrain::manual();
    drain.feed(&arm(3));
    drain.feed(&commit(3));
    drain.feed(&arm(3));
    assert_eq!(drain.replayed_arms(), 1);

    lane.attach(4_242, drain).expect("attach");
    assert_eq!(
        lane.replayed_tokens(),
        1,
        "the lane forwards the fact to the operator"
    );
    assert_eq!(lane.take_replayed_tokens().len(), 1);

    lane.set_replay_policy(ReplayPolicy::Refuse);
    assert_eq!(
        lane.replay_policy(),
        ReplayPolicy::Refuse,
        "the lane's policy reaches its drain"
    );
}
