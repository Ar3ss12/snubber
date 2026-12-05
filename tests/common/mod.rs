//! Shared helpers for the stress-gate test binaries. Each `tests/*.rs`
//! compiles as its own crate — include with `mod common;`.
use std::io::Read;

/// A socket-free PIPE stand-in for the drain tests.
///
/// The reader half blocks in `recv()` until a chunk arrives; when the
/// writer half is DROPPED the reader returns EOF (`Ok(0)`) -- the same
/// contract a closed OS pipe hands the drain, and it is DETERMINISTIC:
/// the close is the writer's own drop, not a platform's socket
/// semantics.
///
/// The channel is BOUNDED, so the writer waits for the reader: a writer
/// that finishes proves the drain kept up. An OS socket buffer cannot
/// prove that (it swallows the whole storm without the reader running
/// at all), and its EOF depends on the platform -- Miri accepted the
/// socket but never handed the reader the peer's close, so a drain
/// that waits for EOF waits forever.
///
/// No socket, no `SO_RCVTIMEO`, no platform quirks: the same drain path
/// runs natively and under Miri.
#[allow(dead_code)]
pub struct ChannelPipe {
    rx: std::sync::mpsc::Receiver<Vec<u8>>,
    pending: std::io::Cursor<Vec<u8>>,
}

/// The writer half of a `ChannelPipe`. DROPPING it is the EOF.
#[allow(dead_code)]
pub struct ChannelWriter {
    tx: std::sync::mpsc::SyncSender<Vec<u8>>,
}

#[allow(dead_code)]
impl ChannelPipe {
    /// A pipe pair; `capacity` is the channel's buffer depth.
    pub fn pair(capacity: usize) -> (ChannelWriter, ChannelPipe) {
        let (tx, rx) = std::sync::mpsc::sync_channel(capacity);
        (
            ChannelWriter { tx },
            ChannelPipe {
                rx,
                pending: std::io::Cursor::new(Vec::new()),
            },
        )
    }
}

#[allow(dead_code)]
impl ChannelWriter {
    /// Write bytes into the pipe. Blocks while the pipe is full.
    pub fn send(&self, bytes: &[u8]) {
        self.tx
            .send(bytes.to_vec())
            .expect("pipe write: the reader is alive");
    }
}

#[allow(dead_code)]
impl Read for ChannelPipe {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        // Drain the leftovers of the previous chunk first.
        if self.pending.position() < self.pending.get_ref().len() as u64 {
            return self.pending.read(buf);
        }
        match self.rx.recv() {
            Ok(chunk) => {
                self.pending = std::io::Cursor::new(chunk);
                self.pending.read(buf)
            }
            // The writer is gone: EOF, so the drain's read loop ends.
            Err(_) => Ok(0),
        }
    }
}

/// Wait until the drain's reader thread observed EOF.
///
/// A WALL-CLOCK deadline, not a retry count: `yield_now` is a scheduler
/// hint, so a count-bounded spin can retire before the reader thread
/// ever gets a timeslice (F21). The budget is scaled under Miri, whose
/// interpreter runs orders of magnitude slower than native code and
/// whose 1 ms sleep really costs about 5 ms.
#[allow(dead_code)]
pub fn wait_for_eof(drain: &snubber::PipeDrain) {
    #[cfg(miri)]
    let budget = std::time::Duration::from_secs(60);
    #[cfg(not(miri))]
    let budget = std::time::Duration::from_secs(5);
    let deadline = std::time::Instant::now() + budget;
    while !drain.eof() {
        assert!(
            std::time::Instant::now() < deadline,
            "drain must observe EOF after death"
        );
        std::thread::yield_now();
    }
}

/// Parse a numeric JSON field robustly: `"key":123` and `"key": 123`
/// both work. Substring matching (`contains("\"reaped\":32")`) can
/// false-pass on a value-prefix collision (`"reaped":32` is contained in
/// `"reaped":320`) — an overcount is exactly the anomaly class these
/// gates hunt, so they must read the actual number.
#[allow(dead_code)]
pub fn json_num(content: &str, key: &str) -> u64 {
    let needle = format!("\"{key}\":");
    let start = content
        .find(&needle)
        .unwrap_or_else(|| panic!("missing {key}: {content}"))
        + needle.len();
    let rest = content[start..].trim_start();
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits
        .parse()
        .unwrap_or_else(|_| panic!("{key} is not a number: {content}"))
}

/// Build (if needed) and return the path to a compiled example binary in the
/// active profile (`debug` vs `release`).
///
/// Cargo's intermediate test directory layout varies across Cargo versions and
/// configurations (`target/<profile>/deps` vs `target/<profile>/build/<pkg>/<hash>/out`
/// or a separate `build-dir`), so assuming `current_exe().parent().parent()` is
/// the profile root breaks when intermediate artifacts move. Querying
/// `cargo build --message-format=json-render-diagnostics` reads Cargo's own
/// `"executable"` path directly and caches it per test process.
#[allow(dead_code)]
pub fn example_bin(name: &str) -> std::path::PathBuf {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::sync::{Mutex, OnceLock};

    static CACHE: OnceLock<Mutex<HashMap<String, PathBuf>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(path) = guard.get(name) {
        if path.exists() {
            return path.clone();
        }
    }

    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| std::ffi::OsString::from("cargo"));
    let mut build = Command::new(cargo);
    build.args([
        "build",
        "--example",
        name,
        "--message-format=json-render-diagnostics",
    ]);
    if !cfg!(debug_assertions) {
        build.arg("--release");
    }
    build.stdout(Stdio::piped()).stderr(Stdio::inherit());
    let output = build.output().expect("run cargo build --example");
    assert!(output.status.success(), "build example {name}");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let bin = parse_example_executable(&stdout, name)
        .or_else(|| find_example_in_ancestors(name))
        .unwrap_or_else(|| {
            panic!("cargo build did not report an executable path for example {name}")
        });
    assert!(bin.exists(), "example built: {bin:?}");
    guard.insert(name.to_string(), bin.clone());
    bin
}

#[allow(dead_code)]
fn parse_example_executable(stdout: &str, name: &str) -> Option<std::path::PathBuf> {
    let name_tag = format!("\"name\":\"{name}\"");
    for line in stdout.lines() {
        if !line.contains("\"reason\":\"compiler-artifact\"")
            || !line.contains("\"kind\":[\"example\"]")
            || !line.contains(&name_tag)
        {
            continue;
        }
        if let Some(exe) = parse_json_string_field(line, "executable") {
            return Some(std::path::PathBuf::from(exe));
        }
    }
    None
}

#[allow(dead_code)]
fn parse_json_string_field(line: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":\"");
    let start = line.rfind(&needle)? + needle.len();
    let mut out = String::new();
    let mut chars = line[start..].chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                '/' => out.push('/'),
                'b' => out.push('\x08'),
                'f' => out.push('\x0c'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                'u' => {
                    let hex: String = chars.by_ref().take(4).collect();
                    if hex.len() != 4 {
                        return None;
                    }
                    let code = u32::from_str_radix(&hex, 16).ok()?;
                    out.push(char::from_u32(code)?);
                }
                other => out.push(other),
            },
            other => out.push(other),
        }
    }
    None
}

#[allow(dead_code)]
fn find_example_in_ancestors(name: &str) -> Option<std::path::PathBuf> {
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let file_name = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    let exe = std::env::current_exe().ok()?;
    exe.ancestors()
        .find(|dir| dir.file_name().and_then(|s| s.to_str()) == Some(profile))
        .map(|dir| dir.join("examples").join(&file_name))
        .filter(|p| p.exists())
}
