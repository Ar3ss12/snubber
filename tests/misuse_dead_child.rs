//! A DEAD CHILD is a normal event, not a crash.
//!
//! The supervisor writes into the child's pipe. The child may be gone
//! before the write lands -- it crashed, it was killed, it exited on its
//! own. Then the write fails with `EPIPE` / `ERROR_BROKEN_PIPE`, and
//! the careless reaction is to `expect()` it: the parent PANICS over a
//! child that died on purpose.
//!
//! The crate's own rule is the honest one: the digest is 68 B, it fits
//! any kernel pipe buffer, and the write ERROR is ignored on purpose --
//! a replacement that never read its digest is a replacement that died,
//! and the supervisor reports that as a DEATH, not as a crash.
//!
//! These tests pin both halves: the crate does not panic, and the
//! application-level write really does fail (so the "ignore it" is a
//! measured decision, not a lucky one).

use snubber::{StateDigest, Supervisor, STATE_LEN};

/// The child role: leave at once, before anything can be written to it.
fn exit_immediately_if_child() {
    if std::env::var_os("SNUB_DEAD_CHILD").is_some() {
        std::process::exit(0);
    }
}

#[test]
fn the_digest_write_to_an_already_dead_child_does_not_panic() {
    exit_immediately_if_child();
    let exe = std::env::current_exe().expect("test exe path");
    let mut cmd = std::process::Command::new(&exe);
    cmd.env("SNUB_DEAD_CHILD", "1");
    let digest = StateDigest::new([0x5Au8; STATE_LEN]);

    // The spawn succeeds; the WRITE may land in the pipe buffer or fail
    // with a broken pipe. Both are fine -- a dead child must never take
    // the supervisor down with it.
    let mut child = Supervisor::spawn_with_digest(cmd, &digest).expect("the child spawns");
    let _ = child.wait();
}

#[test]
fn a_write_to_a_closed_pipe_is_an_error_not_a_panic() {
    exit_immediately_if_child();
    let exe = std::env::current_exe().expect("test exe path");
    let mut cmd = std::process::Command::new(&exe);
    cmd.env("SNUB_DEAD_CHILD", "1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null());
    let mut child = cmd.spawn().expect("the child spawns");
    // Take the write end BEFORE the wait: `Child::wait` closes stdin.
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let _ = child.wait().expect("the child exits");

    // Now the pipe is closed on the read side: the write MUST fail.
    // This is the failure the supervisor's digest write absorbs -- and
    // the reason it is absorbed on purpose.
    use std::io::Write;
    let outcome = stdin.write_all(&[0xA5u8; STATE_LEN]);
    assert!(
        outcome.is_err(),
        "a write to a closed pipe must be an ERROR, not a silent success"
    );
}
