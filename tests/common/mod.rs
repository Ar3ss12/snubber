//! Shared helpers for the stress-gate test binaries. Each `tests/*.rs`
//! compiles as its own crate — include with `mod common;`.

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
