//! The PRIVATE PROTOCOL CHANNEL: one sink, one wire, and a channel that
//! carries frames and nothing else.
//!
//! The wire audit asked for a channel a log line cannot contaminate. The
//! crate cannot create OS pipes for the app (no unsafe, zero-dep), so it
//! gives the app the INSTRUMENTS — a protocol sink that speaks exactly
//! one wire, a spawn helper that wires stdout to the protocol pipe, and
//! a key that travels in the environment — and the app owns the wiring.
//!
//! These are the tripwires: the two ends agree, the two ends CANNOT
//! disagree silently, the child's log line never reaches the channel,
//! and the crate's own output never touches stdout at all.

use snubber::{spawn_protocol_child, AuthKey, PipeDrain, ProcessToken, ProtocolWriter};
use std::time::{Duration, Instant};

/// The emergency opcode the demo worker arms (any non-commit opcode arms).
const OP_ARMED: u32 = 9;

/// The task id the demo worker uses.
const DEMO_TASK: u64 = 7;

/// The env flag that turns this test binary into the child role.
const CHILD_ENV: &str = "SNUB_PROTOCOL_CHILD";

/// The key the parent hands the child, as 32 hex digits.
const CHILD_KEY_ENV: &str = "SNUB_PROTOCOL_KEY";

fn key(seed: u8) -> AuthKey {
    AuthKey::new([seed; 16])
}

/// The two ends of the SAME wire agree: a keyed writer and a keyed drain.
#[test]
fn a_keyed_writer_and_a_keyed_drain_agree() {
    let key = key(1);
    let mut bytes = Vec::new();
    let mut protocol = ProtocolWriter::with_key(&mut bytes, key);
    protocol
        .write_token(ProcessToken::simple(DEMO_TASK, OP_ARMED, 1))
        .expect("write the frame");
    protocol.flush().expect("flush");

    let drain = PipeDrain::manual_with_key(key);
    assert_eq!(drain.feed(&bytes), 1, "the signed frame is a frame");
    assert_eq!(drain.counters().arms, 1);
    assert_eq!(drain.take_armed().map(|token| token.task), Some(DEMO_TASK));
    assert_eq!(drain.seal_failures(), 0);
    assert_eq!(drain.auth_failures(), 0);
}

/// A PLAIN writer cannot reach a keyed drain: the plain wire's CRC is
/// public, so accepting it would hand the attacker back the hole the key
/// closed. The mismatch is counted, not swallowed.
#[test]
fn a_plain_writer_cannot_reach_a_keyed_drain() {
    let mut bytes = Vec::new();
    let mut protocol = ProtocolWriter::new(&mut bytes);
    protocol
        .write_token(ProcessToken::simple(DEMO_TASK, OP_ARMED, 1))
        .expect("write the frame");

    let drain = PipeDrain::manual_with_key(key(2));
    assert_eq!(drain.feed(&bytes), 0, "a plain frame is not a token here");
    assert_eq!(drain.counters().arms, 0);
    assert!(drain.take_armed().is_none());
    assert_eq!(drain.auth_failures(), 1, "the wire mismatch is visible");
    assert_eq!(drain.seal_failures(), 0, "its seal was perfectly valid");
}

/// And the other way round: nobody can verify an authenticated frame
/// without the key.
#[test]
fn a_keyed_writer_cannot_reach_a_plain_drain() {
    let key = key(3);
    let mut bytes = Vec::new();
    let mut protocol = ProtocolWriter::with_key(&mut bytes, key);
    protocol
        .write_token(ProcessToken::simple(DEMO_TASK, OP_ARMED, 1))
        .expect("write the frame");

    let drain = PipeDrain::manual();
    assert_eq!(drain.feed(&bytes), 0);
    assert_eq!(drain.counters().arms, 0);
    assert_eq!(drain.auth_failures(), 1);
}

/// ONE SINK, ONE WIRE: a keyed writer can only ever emit the
/// authenticated frame — there is no call on it that writes a plain one.
#[test]
fn one_sink_speaks_exactly_one_wire() {
    let key = key(4);
    let mut bytes = Vec::new();
    let mut protocol = ProtocolWriter::with_key(&mut bytes, key);
    protocol
        .write_token(ProcessToken::simple(DEMO_TASK, OP_ARMED, 1))
        .expect("write the frame");
    protocol
        .write_digest(snubber::StateDigest::new([0x33; 64]))
        .expect("write the digest");

    assert_eq!(&bytes[0..4], &snubber::TOKEN_MAGIC_AUTH, "the auth magic");
    assert_ne!(&bytes[0..4], &snubber::TOKEN_MAGIC, "never the plain one");
    assert_eq!(bytes.len(), 48 + 3 * 48, "one frame + three digest chunks");
    assert!(
        ProcessToken::authenticated_tag_ok(bytes[0..48].try_into().expect("48 B frame"), &key),
        "the tag verifies under the key"
    );
}

/// The key travels in the ENVIRONMENT. A value that is not 32 hex
/// digits is refused, never repaired into a predictable key.
///
/// The VALID path is proven end to end by the private-channel test: the
/// parent hands the key to the child in the environment (the child's own
/// environment, never the parent's) and the child signs its frame with
/// it. This test covers the refusal half — and it does not mutate the
/// environment, because a test binary runs its tests in parallel threads
/// and a `set_var` under a live `getenv` is a data race.
#[test]
fn the_key_comes_from_the_environment() {
    assert_eq!(
        AuthKey::from_env(CHILD_KEY_ENV),
        None,
        "an absent key is refused"
    );
    assert_eq!(
        AuthKey::from_env("PATH"),
        None,
        "a value that is not 32 hex digits is refused"
    );
}

/// THE RECIPE, end to end: the child writes a LOG LINE to stderr and a
/// FRAME to stdout; the parent's private channel sees the frame and
/// nothing else. The child's own harness chatter is ordinary text on the
/// channel — exactly what the scanner must skip.
#[test]
fn a_private_channel_carries_frames_and_nothing_else() {
    if std::env::var_os(CHILD_ENV).is_some() {
        return; // child re-entry: only the child role acts
    }
    let exe = std::env::current_exe().expect("test exe path");
    let key = key(6);
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("--exact")
        .arg("the_child_role")
        .arg("--nocapture")
        .env(CHILD_ENV, "1")
        .env(
            CHILD_KEY_ENV,
            std::str::from_utf8(&key.hex()).expect("hex is ASCII"),
        );

    let (mut child, drain) = spawn_protocol_child(&mut cmd, Some(key)).expect("spawn the child");

    // The frame is the only thing that may arrive: wait for it.
    let deadline = Instant::now() + Duration::from_secs(30);
    while drain.counters().arms == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        drain.counters().arms,
        1,
        "exactly one frame armed — the log line never became a frame"
    );
    assert_eq!(
        drain.take_armed().map(|token| token.task),
        Some(DEMO_TASK),
        "and it is the frame the child wrote"
    );
    assert_eq!(drain.seal_failures(), 0, "no forgery on the channel");
    assert_eq!(drain.auth_failures(), 0, "no wire mismatch either");

    let _ = child.kill();
    let _ = child.wait();
}

/// The child role: a LOG LINE on stderr, a FRAME on stdout — one sink,
/// one wire. The frame is written through the crate's protocol writer,
/// so it cannot be anything but a signed frame.
#[test]
fn the_child_role() {
    if std::env::var_os(CHILD_ENV).is_none() {
        return; // parent run: nothing to do here
    }
    let key = AuthKey::from_env(CHILD_KEY_ENV).expect("the parent hands the key over");
    eprintln!("[CHILD] this line is a log — it belongs on stderr");
    let mut protocol = ProtocolWriter::stdout_with_key(key);
    protocol
        .write_token(ProcessToken::simple(DEMO_TASK, OP_ARMED, 1))
        .expect("write the frame");
    protocol.flush().expect("flush");
    std::thread::sleep(Duration::from_millis(50));
}

/// True when this line prints to STDOUT (a bare `println!` or
/// `print!`; the `e`-prefixed forms write to stderr).
fn writes_to_stdout(code: &str) -> bool {
    for macro_name in ["println!(", "print!("] {
        let mut rest = code;
        while let Some(at) = rest.find(macro_name) {
            let bare = at == 0 || rest.as_bytes()[at - 1] != b'e';
            if bare {
                return true;
            }
            rest = &rest[at + macro_name.len()..];
        }
    }
    false
}

/// The crate's own output must never touch stdout: stdout is the
/// PROTOCOL CHANNEL, and a supervisor line in the middle of a frame
/// stream is a frame attempt.
#[test]
fn the_crate_never_writes_to_stdout() {
    let mut offenders: Vec<String> = Vec::new();
    let mut files: Vec<std::path::PathBuf> = std::fs::read_dir("src")
        .expect("read src dir")
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "rs"))
        .collect();
    files.sort();
    assert!(
        !files.is_empty(),
        "the sweep reads nothing if the layout moved"
    );

    for path in &files {
        let source = std::fs::read_to_string(path).expect("read source");
        for (index, line) in source.lines().enumerate() {
            // Doc comments talk ABOUT println!; only CODE counts. And
            // eprintln! is the stderr form: only a BARE println! or
            // print! reaches stdout.
            let code = line.split("//").next().unwrap_or("");
            if writes_to_stdout(code) {
                offenders.push(format!("{}:{}", path.display(), index + 1));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "the crate writes to stdout at {offenders:?} — stdout is the protocol \
         channel: every diagnostic belongs on stderr"
    );
}
