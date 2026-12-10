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
    let source = isr_source();
    assert!(
        !source.contains("compare_exchange"),
        "the SPSC ring needs no CAS: the producer owns `head` and `shed` \
         alone, and a CAS loop would defend against two producers -- which \
         the SPSC contract forbids anyway"
    );
}

#[test]
fn pending_reads_the_tail_before_the_head() {
    let body = body_of(&isr_source(), "pending");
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
