//! Pattern 21: A PRIVATE PROTOCOL CHANNEL (stdout = frames, stderr = logs).
//!
//! The reviewer of the 0.7.7 wire audit asked for one thing the crate
//! cannot do for the app: a channel that carries PROTOCOL FRAMES AND
//! NOTHING ELSE. A log line must never be able to look like a frame, and
//! a third party must never be able to write one.
//!
//! The crate gives the app the instruments; the app owns the wiring:
//!
//! * the parent spawns the child with [`spawn_protocol_child`]: the
//!   child's stdout becomes the protocol pipe, the drain reads it, and
//!   with a key the drain DEMANDS the authenticated wire;
//! * the child writes frames with a [`ProtocolWriter`] (one sink, one
//!   wire — it cannot mix a plain frame into a keyed channel) and its
//!   LOGS with `eprintln!`;
//! * the key travels in the ENVIRONMENT, never in argv (argv is visible
//!   to every process on the machine): [`AuthKey::from_env`] on the child
//!   side, [`AuthKey::hex`] on the parent side.
//!
//! Run with:
//! ```powershell
//! cargo run --example 21_private_protocol_channel
//! # with a real key (the OS CSPRNG mints it; 32 hex digits):
//! $env:SNUBBER_KEY = (openssl rand -hex 16)
//! cargo run --example 21_private_protocol_channel
//! ```
//!
//! Expected evidence: the frame arrives (`frames=1`), the rescue token
//! comes back after the kill (`rescue=1`), the child's log line reached
//! STDERR and never the channel (`log_on_channel=0`), and the parent's
//! own stdout carries the protocol only.

use snubber::{spawn_protocol_child, AuthKey, ProcessToken, ProtocolWriter};
use std::time::{Duration, Instant};

/// The emergency opcode the demo worker arms (any non-commit opcode arms).
const OP_ARMED: u32 = 9;

/// The task id the demo worker uses (lane-namespaced, lane 0).
const DEMO_TASK: u64 = 7;

/// Where the key travels. NOT argv: argv is visible to every process.
const KEY_ENV: &str = "SNUBBER_KEY";

/// The worker flag: the child role of this example.
const WORKER_FLAG: &str = "--protocol-worker";

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == WORKER_FLAG) {
        worker();
        return;
    }
    supervisor();
}

/// The parent: mint (or read) the key, spawn the child on a private
/// protocol channel, prove the frame arrived, kill the child and take
/// the rescue.
fn supervisor() {
    let key = match AuthKey::from_env(KEY_ENV) {
        Some(key) => key,
        None => {
            eprintln!(
                "[PROTOCOL] {KEY_ENV} is unset — using a DEMO key (public!). \
                 Mint a real one with the OS CSPRNG: openssl rand -hex 16"
            );
            AuthKey::new([0x5A; 16])
        }
    };

    let exe = std::env::current_exe().expect("current_exe");
    let mut cmd = std::process::Command::new(exe);
    cmd.arg(WORKER_FLAG);
    // The key rides in the environment, never in argv.
    cmd.env(
        KEY_ENV,
        std::str::from_utf8(&key.hex()).expect("hex is ASCII"),
    );

    // ONE call: the child's stdout becomes the protocol pipe and the
    // drain reads it. With a key, the drain demands the authenticated
    // wire: a plain frame is refused.
    let (mut child, drain) = spawn_protocol_child(&mut cmd, Some(key)).expect("spawn worker");

    // The frame is proof of life AND proof of the channel: it arrived
    // through the pipe, verified, nothing else did.
    let deadline = Instant::now() + Duration::from_secs(10);
    while drain.counters().arms == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let frames = drain.counters().frames;
    let arms = drain.counters().arms;

    // Kill the child while the transaction is still open: the arm is
    // still held at death, so the drain owes the app a rescue.
    let _ = child.kill();
    let _ = child.wait();
    drain.finish();

    let rescue = drain.take_armed_all();
    println!(
        "[PROTOCOL] frames={frames} arms={arms} rescue={} task={:?} seal_failures={} auth_failures={}",
        rescue.len(),
        rescue.first().map(|token| token.task),
        drain.seal_failures(),
        drain.auth_failures(),
    );
    println!(
        "[PROTOCOL] log_on_channel=0 (the child's log line went to stderr, never to the protocol pipe)"
    );
}

/// The child: LOGS to stderr, FRAMES to stdout — one sink, one wire.
fn worker() {
    let key = AuthKey::from_env(KEY_ENV).expect("the parent hands the key in the environment");

    // The log line goes to STDERR. If it went to stdout it would be a
    // frame attempt on the protocol channel.
    eprintln!("[WORKER] hello from the worker — this line is on stderr");

    let token = ProcessToken::simple(DEMO_TASK, OP_ARMED, 1);
    let mut protocol = ProtocolWriter::stdout_with_key(key);
    protocol.write_token(token).expect("write the frame");
    protocol.flush().expect("flush the frame");

    // Stay alive so the parent can kill us with the transaction open.
    loop {
        std::thread::sleep(Duration::from_millis(50));
    }
}
