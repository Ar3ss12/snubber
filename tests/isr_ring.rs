//! The SPSC ring's disciplines the compiler cannot see.
//!
//! Both are ORDER laws, so they are pinned by SOURCE gates (the type
//! system checks neither): the ring needs no CAS because the producer
//! owns its counters alone, and `pending()` must read the tail BEFORE
//! the head, so the modular difference cannot underflow into a false
//! "full".
//!
//! Not in the Miri lane: a source gate reads the crate's own sources,
//! and Miri interprets every byte it reads.

use std::fs;

/// The ISR module's source.
fn isr_source() -> String {
    fs::read_to_string("src/isr.rs").unwrap_or_else(|_| panic!("missing source: src/isr.rs"))
}

/// The source with comments and string literals gone.
///
/// The gate must see CODE: a comment that names `compare_exchange` is
/// prose, not a call.
fn code_only(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        if b == b'"' {
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                let closes = bytes[i] == b'"';
                i += 1;
                if closes {
                    break;
                }
            }
            out.push(b'"');
            continue;
        }
        out.push(b);
        i += 1;
    }
    String::from_utf8(out).expect("stripping comments keeps valid UTF-8")
}

/// The CAS-loop spellings in the atomics API.
const CAS_SPELLINGS: [&str; 2] = ["compare_exchange", "fetch_update"];

/// The CAS loops in `source` (comments and strings already gone).
fn cas_calls(source: &str) -> Vec<&'static str> {
    let code = code_only(source);
    CAS_SPELLINGS
        .iter()
        .copied()
        .filter(|spelling| code.contains(*spelling))
        .collect()
}

/// The body of `fn <name>` in the source (braces matched).
fn body_of(source: &str, name: &str) -> String {
    let marker = format!("fn {name}(");
    let start = source
        .find(&marker)
        .unwrap_or_else(|| panic!("missing {marker}"));
    let open = source[start..]
        .find('{')
        .map(|i| start + i)
        .unwrap_or_else(|| panic!("no body for {name}"));
    let mut depth = 0usize;
    for (i, ch) in source[open..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return source[open..open + i + 1].to_string();
                }
            }
            _ => {}
        }
    }
    panic!("unbalanced braces in {name}");
}

#[test]
fn the_spsc_ring_needs_no_cas() {
    let calls = cas_calls(&isr_source());
    assert!(
        calls.is_empty(),
        "the SPSC ring needs no CAS: the producer owns `head` and `shed` \
         alone, and a CAS loop would defend against two producers -- which \
         the SPSC contract forbids anyway. Found: {calls:?}"
    );
}

#[test]
fn the_gate_sees_a_call_and_ignores_prose() {
    let prose = concat!(
        "// A CAS loop defended against two producers.\n",
        "// compare_exchange is only a word here.\n",
        "let x = 1;\n",
    );
    assert!(
        cas_calls(prose).is_empty(),
        "prose that names a call is not a call"
    );
    let call = "let r = self.shed.compare_exchange_weak(cur, cur + 1, Ordering::Relaxed, Ordering::Relaxed);";
    assert_eq!(
        cas_calls(call),
        vec!["compare_exchange"],
        "a real call is a call"
    );
    let update =
        "let r = self.shed.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |c| Some(c + 1));";
    assert_eq!(
        cas_calls(update),
        vec!["fetch_update"],
        "the other CAS spelling is a call too"
    );
}

#[test]
fn pending_reads_the_tail_before_the_head() {
    let body = body_of(&code_only(&isr_source()), "pending");
    let tail = body.find("self.tail.load").expect("pending reads the tail");
    let head = body.find("self.head.load").expect("pending reads the head");
    assert!(
        tail < head,
        "pending must read the tail FIRST: `head` only moves forward, so a \
         fresh head over an older tail cannot underflow the difference"
    );
    assert!(
        body.contains("self.head.load(Ordering::Acquire)"),
        "the foreign index is read with Acquire"
    );
}
