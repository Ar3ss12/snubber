//! The tripwires for the auth module's SECRECY laws.
//!
//! Three of those laws cannot be pinned by a runtime test: a comparison
//! that must be CONSTANT TIME, a type that must NOT be hashable, and a
//! unit-test module that must stay core-only. A runtime test sees only
//! the RESULT; these laws live in the SOURCE, so the gate that can see
//! them reads the source.

use std::path::PathBuf;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn auth_source() -> String {
    let path = repo_root().join("src").join("auth.rs");
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
}

/// The derive list of the struct declared at NAME.
fn derives_of(source: &str, name: &str) -> Option<Vec<String>> {
    let lines: Vec<&str> = source.lines().collect();
    let at = lines
        .iter()
        .position(|line| line.contains(&format!("pub struct {name}")))?;
    for back in (0..at).rev() {
        let line = lines[back].trim();
        if let Some(rest) = line.strip_prefix("#[derive(") {
            let rest = rest.strip_suffix(")]")?;
            return Some(
                rest.split(',')
                    .map(|item| item.trim().to_string())
                    .filter(|item| !item.is_empty())
                    .collect(),
            );
        }
        if !line.is_empty() && !line.starts_with("#[") && !line.starts_with("///") {
            return None;
        }
    }
    None
}

/// The source of the crate's own unit-test module in src/auth.rs, without
/// the comments: a comment may NAME a forbidden item without using it.
fn auth_unit_test_module() -> String {
    let source = auth_source();
    let at = source
        .rfind("#[cfg(test)]")
        .unwrap_or_else(|| panic!("src/auth.rs has no unit-test module"));
    strip_comments(&source[at..])
}

/// Remove the line comments: everything from // to the end of the line.
fn strip_comments(text: &str) -> String {
    text.lines()
        .map(|line| match line.find("//") {
            Some(at) => &line[..at],
            None => line,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The key must not be HASHABLE: a HashMap would hand the raw secret
/// bytes to whatever Hasher the map carries.
#[test]
fn the_key_is_not_hashable() {
    let derives = derives_of(&auth_source(), "AuthKey")
        .unwrap_or_else(|| panic!("the AuthKey declaration has no derive list"));
    assert!(
        !derives.iter().any(|item| item == "Hash"),
        "TRIPWIRE FIRED: AuthKey derives Hash -- a secret that a HashMap hashes RAW is \\
        one leak away from the log. Use the key's fingerprint() as the map key."
    );
}

/// The comparison must not be DERIVED: a derived PartialEq compares the
/// array byte by byte and returns on the first difference, so it leaks
/// how many leading bytes matched.
#[test]
fn the_key_comparison_is_not_derived() {
    let derives = derives_of(&auth_source(), "AuthKey")
        .unwrap_or_else(|| panic!("the AuthKey declaration has no derive list"));
    for forbidden in ["PartialEq", "Eq"] {
        assert!(
            !derives.iter().any(|item| item == forbidden),
            "TRIPWIRE FIRED: AuthKey derives {forbidden} -- the comparison must walk \\
            every byte (constant time), not stop at the first difference."
        );
    }
}

/// The hasher's state words are the key XORed with a CONSTANT, so the
/// derived Debug would have printed the key back.
#[test]
fn the_hasher_does_not_derive_debug() {
    let derives = derives_of(&auth_source(), "SipHasher")
        .unwrap_or_else(|| panic!("the SipHasher declaration has no derive list"));
    assert!(
        !derives.iter().any(|item| item == "Debug"),
        "TRIPWIRE FIRED: SipHasher derives Debug -- v0 and v1 are the key XORed with a \\
        constant, so a debug dump hands the key to whoever reads it."
    );
}

/// The unit tests of src/auth.rs must stay core-only: the crate's own
/// test harness links std under cfg(test), so a std:: or an alloc:: item
/// there compiles on the host AND is invisible to the bare-metal lane --
/// a break nobody can see.
#[test]
fn the_auth_unit_tests_stay_core_only() {
    let module = auth_unit_test_module();
    for forbidden in [
        "std::",
        "alloc::",
        "format!(",
        "vec![",
        ".repeat(",
        "to_string()",
        "to_owned()",
        "String",
        "Vec<",
        "Box<",
    ] {
        assert!(
            !module.contains(forbidden),
            "TRIPWIRE FIRED: the auth unit tests use {forbidden} -- they must build \\
            without std and without alloc (the core-only lane is the only proof)."
        );
    }
}

/// The body of the manual PartialEq impl must WALK every byte behind the
/// optimizer barrier. A derived comparison -- or a direct array
/// comparison -- stops at the first difference and leaks the prefix.
#[test]
fn the_key_comparison_walks_every_byte() {
    let source = auth_source();
    let start = source
        .find("impl PartialEq for AuthKey")
        .unwrap_or_else(|| panic!("AuthKey has no manual PartialEq impl"));
    let end = source[start..]
        .find("impl Eq for AuthKey")
        .map(|at| start + at)
        .unwrap_or(source.len());
    let body = &source[start..end];
    assert!(
        body.contains("black_box"),
        "TRIPWIRE FIRED: the key comparison has no optimizer barrier -- the optimizer \\
        may rewrite the walk into an early exit."
    );
    assert!(
        !body.contains("self.0 == other.0"),
        "TRIPWIRE FIRED: the key comparison compares the arrays directly -- it must \\
        walk every byte."
    );
}

/// The public tag comparison is the same law: a MAC comparison must not
/// leak its prefix.
#[test]
fn the_tag_comparison_walks_every_byte() {
    let source = auth_source();
    let start = source
        .find("pub fn ct_eq")
        .unwrap_or_else(|| panic!("the crate has no ct_eq"));
    let body = &source[start..(start + 600).min(source.len())];
    assert!(
        body.contains("black_box"),
        "TRIPWIRE FIRED: ct_eq has no optimizer barrier -- the comparison is free to \\
        return early on the first differing byte."
    );
}
