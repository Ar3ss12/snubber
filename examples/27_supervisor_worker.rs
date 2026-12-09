//! Production template: a supervised worker process.
//!
//! One file, two roles. The parent starts the worker as a child process and
//! supervises it; the worker reads its startup state from stdin and runs.
//! When the worker dies, the drain reports EOF and the parent rescues
//! whatever the dead worker left armed.
//!
//! Run:
//! ```powershell
//! cargo run --example 27_supervisor_worker
//! ```

use snubber::{PipeDrain, ProcessToken, StateDigest, Supervisor};
use std::io::Write;
use std::process::{Command, Stdio};
use std::time::Duration;

/// The worker re-executes this binary with this variable set.
const WORKER: &str = "SNUBBER_TEMPLATE_WORKER";

fn main() -> std::io::Result<()> {
    if std::env::var(WORKER).is_ok() {
        worker_main()
    } else {
        parent_main()
    }
}

/// The parent: start the worker, supervise it, rescue its leftovers.
fn parent_main() -> std::io::Result<()> {
    // The state the worker inherits: 64 B -- one cache line -- of the
    // application's own layout.
    let digest = StateDigest::new([7u8; 64]);

    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.env(WORKER, "1");
    // The worker's stdout is the framed channel. The supervisor pipes the
    // startup state into its stdin and hands the live child back.
    cmd.stdout(Stdio::piped());
    let mut child = Supervisor::spawn_with_digest(cmd, &digest)?;

    // The drain reads the framed channel on its own thread: the parent
    // never blocks on the pipe.
    let stdout = child.stdout.take().expect("piped stdout");
    let drain = PipeDrain::spawn(stdout);

    // The worker exits on its own; the parent's wait is the join.
    let status = child.wait()?;
    println!("[parent] worker exited with {status}");

    // EOF on the drain is the death notice: the pipe closed with the child.
    let mut spins = 0u32;
    while !drain.eof() && spins < 1_000 {
        std::thread::sleep(Duration::from_millis(1));
        spins += 1;
    }
    assert!(drain.eof(), "the drain must see EOF when the worker dies");

    // The rescue: the dead worker left a task armed on the wire.
    match drain.take_armed() {
        Some(token) => println!("[parent] rescuing armed task {}", token.task),
        None => println!("[parent] the worker left nothing armed"),
    }
    Ok(())
}

/// The worker: read the startup state, arm a task on the wire, work.
fn worker_main() -> std::io::Result<()> {
    // The supervisor writes 68 B on stdin (the digest plus its CRC32 seal)
    // and then closes it. `None` means the state never arrived intact.
    let digest = snubber::take_stdin_digest().expect("the supervisor writes the digest");
    let mut out = std::io::stdout();

    // The task this worker owns: it is armed on the wire, so the parent can
    // rescue it if the worker dies before it finishes.
    let mut payload = [0u8; 28];
    payload[0] = 0xAA;
    let armed = ProcessToken::new(4242, 7, payload);
    armed.write_to(&mut out)?;
    out.flush()?;

    // ... the worker's real work would run here ...

    println!(
        "[worker] digest received ({} bytes), task armed",
        digest.bytes.len()
    );
    Ok(())
}
