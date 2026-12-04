//! Incremental `PipeDrain::feed` parser, transport-agnostic token sink and
//! injectable drain clock.
//!
//! These paths serve embedded/UART bridges and async runtimes that cannot
//! hand the drain an `io::Read`; the OS reader thread keeps using the same
//! scanner underneath.

use std::io::Cursor;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use snubber::{
    PipeDrain, ProcessToken, SnubScanner, StateDigest, OP_COMMIT, OP_HEARTBEAT, OP_SNAPSHOT,
    OP_STATE,
};

#[test]
fn byte_by_byte_arm_frame_is_one_arm() {
    let drain = PipeDrain::manual();
    let frame = ProcessToken::simple(11, 5, 9).to_bytes();

    let mut delivered = 0usize;
    for byte in frame {
        delivered += drain.feed(&[byte]);
    }

    assert_eq!(delivered, 1, "only the final byte completes the frame");
    let counters = drain.counters();
    assert_eq!(counters.frames, 1);
    assert_eq!(counters.arms, 1);
    assert_eq!(counters.commits, 0);
    assert!(!drain.eof(), "feeding is not EOF");
    assert_eq!(drain.take_armed().map(|token| token.task), Some(11));
}

#[test]
fn two_frames_in_one_chunk_are_both_delivered() {
    let drain = PipeDrain::manual();
    let mut chunk = ProcessToken::simple(7, 9, 1).to_bytes().to_vec();
    chunk.extend_from_slice(&ProcessToken::commit(7).to_bytes());

    assert_eq!(drain.feed(&chunk), 2);
    let counters = drain.counters();
    assert_eq!(counters.frames, 2);
    assert_eq!(counters.arms, 1);
    assert_eq!(counters.commits, 1);
    assert!(
        drain.take_armed().is_none(),
        "the commit settled the armed token"
    );
}

#[test]
fn a_commit_settles_only_the_arm_it_names() {
    let drain = PipeDrain::manual();

    assert_eq!(drain.feed(&ProcessToken::simple(11, 5, 9).to_bytes()), 1);
    // A commit belonging to a different transaction settles nothing: the
    // arm it does not name is still un-settled.
    assert_eq!(drain.feed(&ProcessToken::commit(12).to_bytes()), 1);
    assert_eq!(
        drain.counters().commits,
        1,
        "the frame still counts as a commit"
    );
    assert_eq!(
        drain.take_armed().map(|token| token.task),
        Some(11),
        "an un-settled arm survives a commit that does not name it"
    );

    // The commit that DOES name it settles, exactly once.
    assert_eq!(drain.feed(&ProcessToken::commit(11).to_bytes()), 1);
    assert!(drain.take_armed().is_none(), "the named commit settled it");
}

/// The shape the crate's own guard emits — `commit(token.task)` after each
/// arm — keeps settling cleanly, cycle after cycle.
#[test]
fn sequential_arms_settle_on_their_own_commit() {
    let drain = PipeDrain::manual();
    for task in 1..=4u64 {
        assert_eq!(
            drain.feed(&ProcessToken::simple(task, 5, 1).to_bytes()),
            1,
            "arm task {task}"
        );
        assert_eq!(drain.feed(&ProcessToken::commit(task).to_bytes()), 1);
        assert!(drain.take_armed().is_none(), "task {task} settled clean");
    }
    let counters = drain.counters();
    assert_eq!(
        (counters.arms, counters.commits, counters.frames),
        (4, 4, 8)
    );
}

/// A commit naming a transaction the drain never armed settles nothing and
/// arms nothing.
#[test]
fn a_lone_commit_neither_arms_nor_settles() {
    let drain = PipeDrain::manual();
    assert_eq!(drain.feed(&ProcessToken::commit(7).to_bytes()), 1);
    let counters = drain.counters();
    assert_eq!((counters.arms, counters.commits), (0, 1));
    assert!(drain.take_armed().is_none());
}

/// The armed TABLE: two concurrent transactions on one pipe are BOTH
/// rescuable. The old single slot let the second arm erase the first
/// one's rescue — a lost rollback, silently. Pinned so the table stays a
/// tested contract.
#[test]
fn two_arms_on_one_pipe_are_both_rescuable() {
    let drain = PipeDrain::manual();
    assert_eq!(drain.feed(&ProcessToken::simple(11, 5, 1).to_bytes()), 1);
    assert_eq!(drain.feed(&ProcessToken::simple(12, 6, 2).to_bytes()), 1);
    assert_eq!(drain.counters().arms, 2, "both arm frames counted");
    assert_eq!(drain.armed_count(), 2, "both transactions stay armed");

    let all = drain.take_armed_all();
    assert_eq!(all.len(), 2, "the table hands back every open transaction");
    assert_eq!(all[0].task, 11, "oldest first");
    assert_eq!(all[1].task, 12);
    assert!(drain.take_armed().is_none(), "the table is empty again");
}

#[test]
fn garbage_around_frames_keeps_alignment() {
    let drain = PipeDrain::manual();
    let first = ProcessToken::simple(1, 5, 1).to_bytes();
    let second = ProcessToken::simple(2, 5, 2).to_bytes();

    let mut chunk = b"worker: boot ok\n".to_vec();
    chunk.extend_from_slice(&first);
    chunk.extend_from_slice(b"tick\n");
    chunk.extend_from_slice(&second);

    assert_eq!(drain.feed(&chunk), 2);
    assert_eq!(drain.counters().frames, 2);
    let armed = drain.take_armed_all();
    assert_eq!(armed.len(), 2, "both frames armed");
    assert_eq!(armed[0].task, 1, "oldest first");
    assert_eq!(armed[1].task, 2);
}

#[test]
fn a_torn_chunk_boundary_inside_a_body_is_reassembled() {
    let drain = PipeDrain::manual();
    let first = ProcessToken::simple(1, 5, 1).to_bytes();
    let second = ProcessToken::simple(2, 5, 2).to_bytes();

    let mut chunk = b"noise".to_vec();
    chunk.extend_from_slice(&first);
    chunk.extend_from_slice(&second[..10]);
    assert_eq!(drain.feed(&chunk), 1, "first frame fits, second is torn");

    assert_eq!(drain.feed(&second[10..]), 1);
    assert_eq!(drain.counters().frames, 2);
    let armed = drain.take_armed_all();
    assert_eq!(armed.len(), 2);
    assert_eq!(armed[0].task, 1, "oldest first");
    assert_eq!(armed[1].task, 2);
}

#[test]
fn bytes_inserted_inside_a_body_break_the_seal_and_drop_the_frame() {
    // The body is SEALED: inserted bytes change the payload, the seal no
    // longer matches, and the frame is dropped — it never arms anything.
    let drain = PipeDrain::manual();
    let frame = ProcessToken::simple(42, 5, 1).to_bytes();

    assert_eq!(drain.feed(&frame[..10]), 0);
    assert_eq!(drain.feed(b"x"), 0);
    assert_eq!(
        drain.feed(&frame[10..]),
        0,
        "the mutated frame fails the seal"
    );
    assert_eq!(drain.seal_failures(), 1, "the drop is counted");
    assert!(drain.take_armed().is_none(), "a broken frame never arms");

    let next = ProcessToken::simple(43, 5, 1).to_bytes();
    assert_eq!(drain.feed(&next), 1, "the next magic re-synchronizes");
    assert_eq!(drain.take_armed().map(|token| token.task), Some(43));
}

#[test]
fn finish_drops_the_torn_tail_and_seals_the_drain() {
    let drain = PipeDrain::manual();
    let frame = ProcessToken::simple(3, 5, 1).to_bytes();

    assert_eq!(drain.feed(&frame[..43]), 0);
    assert!(!drain.eof());
    drain.finish();

    assert!(drain.eof());
    assert_eq!(drain.counters().frames, 0, "a torn tail is never a frame");
    assert_eq!(
        drain.feed(&frame[43..]),
        0,
        "a finished drain rejects the tail"
    );
    assert_eq!(drain.feed(&frame), 0, "and every later frame");
    assert_eq!(
        drain.feeds_after_eof(),
        2,
        "every post-EOF chunk is counted, not silently dropped"
    );
    assert!(drain.take_armed().is_none());
    drain.finish(); // idempotent
    assert_eq!(drain.feeds_after_eof(), 2, "finish() itself is not a feed");
}

#[test]
fn empty_chunks_never_move_the_scanner() {
    let drain = PipeDrain::manual();
    assert_eq!(drain.feed(&[]), 0);
    assert_eq!(drain.counters().frames, 0);
    assert!(!drain.eof());
}

#[test]
fn state_digest_reassembles_across_single_byte_feeds() {
    let digest = StateDigest::new([0xA5; 64]);
    let drain = PipeDrain::manual();
    for frame in digest.to_frames() {
        for byte in frame.to_bytes() {
            drain.feed(&[byte]);
        }
    }

    assert_eq!(drain.counters().frames, 3);
    assert_eq!(drain.take_state(), Some(digest));
    assert!(drain.take_armed().is_none(), "state is never an arm frame");
}

#[test]
fn token_sink_round_trips_through_feed() {
    let mut bytes = Vec::new();
    ProcessToken::simple(5, 6, 7)
        .write_to(&mut bytes)
        .expect("write arm");
    ProcessToken::commit(5)
        .write_to(&mut bytes)
        .expect("write commit");
    assert_eq!(bytes.len(), 88);

    let drain = PipeDrain::manual();
    assert_eq!(drain.feed(&bytes), 2);
    let counters = drain.counters();
    assert_eq!(
        (counters.frames, counters.arms, counters.commits),
        (2, 1, 1)
    );
    assert!(drain.take_armed().is_none(), "commit settled the arm");
}

#[test]
fn state_digest_sink_round_trips_three_frames() {
    let digest = StateDigest::new([3u8; 64]);
    let mut bytes = Vec::new();
    digest.write_to(&mut bytes).expect("write digest");
    assert_eq!(bytes.len(), 3 * 44);

    let drain = PipeDrain::manual();
    assert_eq!(drain.feed(&bytes), 3);
    assert_eq!(drain.take_state(), Some(digest));
}

static LEASE_MS: AtomicU64 = AtomicU64::new(100);

fn lease_clock() -> u64 {
    LEASE_MS.load(Ordering::SeqCst)
}

#[test]
fn injected_clock_drives_the_lease_without_wall_time() {
    let drain = PipeDrain::manual_with_clock(lease_clock);
    let frame = ProcessToken::simple(1, OP_HEARTBEAT, 0).to_bytes();

    LEASE_MS.store(100, Ordering::SeqCst);
    drain.feed(&frame);
    assert_eq!(drain.now_ms(), 100);
    assert_eq!(drain.idle_ms(), 0);

    LEASE_MS.store(105, Ordering::SeqCst);
    assert_eq!(drain.idle_ms(), 5);
    assert!(!drain.expired(5), "idle == lease is still inside");
    assert!(drain.expired(4));

    LEASE_MS.store(106, Ordering::SeqCst);
    assert_eq!(drain.idle_ms(), 6);
    assert!(drain.expired(5));

    drain.finish();
    assert!(!drain.expired(5), "EOF is not a lease breach");
}

#[test]
fn silent_drain_is_never_expired_before_its_first_frame() {
    static QUIET_MS: AtomicU64 = AtomicU64::new(0);

    fn quiet_clock() -> u64 {
        QUIET_MS.load(Ordering::SeqCst)
    }

    let drain = PipeDrain::manual_with_clock(quiet_clock);
    QUIET_MS.store(10_000, Ordering::SeqCst);
    assert_eq!(drain.idle_ms(), 0, "no frame seen yet");
    assert!(!drain.expired(1));
}

#[test]
fn spawn_with_clock_stamps_frames_from_the_reader_thread() {
    static SPAWN_MS: AtomicU64 = AtomicU64::new(42);

    fn spawn_clock() -> u64 {
        SPAWN_MS.load(Ordering::SeqCst)
    }

    let frame = ProcessToken::simple(1, 9, 1).to_bytes().to_vec();
    let drain = PipeDrain::spawn_with_clock(Cursor::new(frame), spawn_clock);

    let deadline = Instant::now() + Duration::from_secs(2);
    while !drain.eof() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }

    assert!(drain.eof(), "the reader must reach EOF");
    assert_eq!(drain.counters().frames, 1);
    assert_eq!(drain.idle_ms(), 0, "stamped with the injected clock");
    assert_eq!(drain.take_armed().map(|token| token.task), Some(1));
}

#[test]
fn commit_and_heartbeat_never_arm() {
    let drain = PipeDrain::manual();
    let mut chunk = ProcessToken::commit(1).to_bytes().to_vec();
    chunk.extend_from_slice(&ProcessToken::simple(0, OP_HEARTBEAT, 0).to_bytes());

    assert_eq!(drain.feed(&chunk), 2);
    let counters = drain.counters();
    assert_eq!(counters.arms, 0);
    assert_eq!(counters.commits, 1);
    assert!(drain.take_armed().is_none());
}

#[test]
fn state_chunks_do_not_arm_and_corrupt_chunks_are_dropped() {
    let digest = StateDigest::new([9u8; 64]);
    let frames = digest.to_frames();

    let drain = PipeDrain::manual();
    let mut torn = frames[0].to_bytes();
    torn[44 - 1] ^= 0xFF; // break the frame seal
    assert_eq!(
        drain.feed(&torn),
        0,
        "a frame whose seal fails is not a frame"
    );
    assert_eq!(drain.seal_failures(), 1, "the drop is counted");
    assert_eq!(drain.feed(&frames[1].to_bytes()), 1);
    assert_eq!(drain.feed(&frames[2].to_bytes()), 1);

    assert_eq!(drain.counters().arms, 0);
    assert!(
        drain.take_state().is_none(),
        "a torn chunk must not complete a digest"
    );
    assert!(drain.take_armed().is_none());
}

#[test]
fn opcodes_stay_distinct_for_feed_dispatch() {
    assert_ne!(OP_COMMIT, OP_HEARTBEAT);
    assert_ne!(OP_COMMIT, OP_STATE);
    assert_ne!(OP_HEARTBEAT, OP_STATE);
}

#[test]
fn snapshot_marker_neither_arms_nor_clears() {
    let drain = PipeDrain::manual();

    assert!(
        drain.take_armed().is_none(),
        "a lone snapshot marker is diagnostics, not an armed token"
    );
    assert_eq!(
        drain.feed(&ProcessToken::simple(7, OP_SNAPSHOT, 0).to_bytes()),
        1
    );
    assert_eq!(drain.counters().arms, 0, "OP_SNAPSHOT arms nothing");
    assert!(drain.take_armed().is_none());

    // It must not clear an existing armed transaction either.
    assert_eq!(drain.feed(&ProcessToken::simple(11, 5, 9).to_bytes()), 1);
    assert_eq!(
        drain.feed(&ProcessToken::simple(3, OP_SNAPSHOT, 0).to_bytes()),
        1
    );
    let armed = drain
        .take_armed()
        .expect("emergency token survives a snapshot marker");
    assert_eq!(
        armed.task, 11,
        "the snapshot frame must not replace the armed token"
    );
    assert_eq!(drain.counters().arms, 1);
}

/// A caught `on_token` panic used to leave `body_len == 40, in_body == true`;
/// the next push re-entered the completion branch with `take == 0` and
/// delivered the same frame twice. Reset must happen before delivery.
#[test]
fn panicking_on_token_does_not_redeliver_frame() {
    let mut scanner = SnubScanner::default();
    let frame = ProcessToken::simple(21, 7, 3).to_bytes();
    let mut calls = 0usize;

    let first = catch_unwind(AssertUnwindSafe(|| {
        scanner.push(&frame, |_token| {
            calls += 1;
            panic!("consumer exploded");
        });
    }));
    assert!(first.is_err(), "the consumer panic must propagate");
    assert_eq!(calls, 1);

    // A non-empty chunk that completes no frame must not re-deliver the
    // frame whose callback panicked.
    let mut ghost = 0usize;
    let delivered = scanner.push(&[0u8], |_token| ghost += 1);
    assert_eq!(delivered, 0);
    assert_eq!(
        ghost, 0,
        "a caught consumer panic must not duplicate the frame"
    );
}
