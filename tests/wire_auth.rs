//! The AUTHENTICATED wire: a token frame that carries a keyed tag.
//!
//! The CRC seal detects ACCIDENTS. It does not authenticate the producer:
//! CRC32 is public, so anyone who can write into a shared pipe recomputes
//! it and forges a frame that verifies. The authenticated wire (`SNUK`,
//! 48 B) replaces the public checksum with an 8-byte SipHash-2-4 tag under
//! a key only the two ends hold.
//!
//! These are the tripwires for that wire: a forged frame, a plain frame on
//! a keyed drain, a keyless drain fed an authenticated frame, a poisoned
//! state digest — none of them may arm anything.

use snubber::{
    AuthKey, PipeDrain, ProcessToken, StateDigest, TOKEN_FRAME_AUTH_LEN, TOKEN_MAGIC,
    TOKEN_MAGIC_AUTH,
};
use std::io::Cursor;

/// A key for the tests: any 16 bytes work, but a real app mints one with
/// the OS CSPRNG.
fn key(seed: u8) -> AuthKey {
    AuthKey::new([seed; 16])
}

/// The emergency opcode the drain treats as "arm this transaction".
const OP_ARMED: u32 = 9;

/// An armed frame on the authenticated wire.
fn signed(task: u64, key: &AuthKey) -> [u8; TOKEN_FRAME_AUTH_LEN] {
    ProcessToken::simple(task, OP_ARMED, 1).to_bytes_authenticated(key)
}

/// The whole point of the authenticated wire: a frame the producer signed
/// arms the drain.
#[test]
fn an_authenticated_frame_arms_the_drain() {
    let key = key(1);
    let drain = PipeDrain::manual_with_key(key);
    let frame = signed(42, &key);

    assert_eq!(drain.feed(&frame), 1, "the signed frame is a frame");
    assert_eq!(drain.counters().arms, 1, "and it armed the transaction");
    assert_eq!(drain.take_armed().map(|token| token.task), Some(42));
    assert_eq!(drain.seal_failures(), 0);
    assert_eq!(drain.auth_failures(), 0);
}

/// The structural tripwire: the two wires must NEVER share a magic, and
/// their frame lengths must differ — the magic alone says which body
/// follows.
#[test]
fn the_two_wires_never_collide() {
    assert_ne!(
        TOKEN_MAGIC, TOKEN_MAGIC_AUTH,
        "the sealed and the authenticated wire must not share a magic"
    );
    assert_eq!(
        TOKEN_FRAME_AUTH_LEN, 48,
        "the authenticated frame is magic + body + an 8 B tag"
    );
    assert_ne!(
        TOKEN_FRAME_AUTH_LEN,
        TOKEN_MAGIC.len() + 40,
        "the two frame shapes must differ"
    );
}

/// The attack the CRC cannot stop: a log line (or any third party) that
/// knows the CRC algorithm recomputes the seal and writes a frame that
/// verifies. On the authenticated wire the attacker has no key, so the
/// frame is refused.
#[test]
fn a_resealed_forgery_is_refused_by_the_authenticated_wire() {
    let key = key(2);
    let drain = PipeDrain::manual_with_key(key);

    // The attacker knows everything about the plain wire: the magic, the
    // body layout, the CRC polynomial.
    let mut forged = ProcessToken::simple(66, OP_ARMED, 1).to_bytes();
    let token = ProcessToken::from_body_bytes(forged[4..44].try_into().expect("40 B body"));
    forged[40..44].copy_from_slice(&token.seal().to_le_bytes());

    assert_eq!(
        drain.feed(&forged),
        0,
        "a correctly sealed frame is not an authenticated frame"
    );
    assert_eq!(drain.counters().arms, 0, "nothing armed");
    assert!(drain.take_armed().is_none());
    assert_eq!(
        drain.auth_failures(),
        1,
        "the wire mismatch is counted separately from a broken seal"
    );
    assert_eq!(drain.seal_failures(), 0, "its seal was perfectly valid");
}

/// The reverse mismatch: a drain without a key cannot verify an
/// authenticated frame, so it must not accept it.
#[test]
fn an_authenticated_frame_is_refused_by_a_keyless_drain() {
    let drain = PipeDrain::manual();
    let frame = signed(7, &key(3));

    assert_eq!(drain.feed(&frame), 0, "nobody can verify this frame");
    assert_eq!(drain.counters().arms, 0, "nothing armed");
    assert_eq!(drain.auth_failures(), 1);
    assert_eq!(drain.seal_failures(), 0);
}

/// A tampered body fails the keyed tag: the attacker changed the task id
/// after the producer signed it.
#[test]
fn a_tampered_body_is_dropped() {
    let key = key(4);
    let drain = PipeDrain::manual_with_key(key);
    let mut frame = signed(11, &key);
    frame[4] ^= 0x01; // the task id changed, the tag did not

    assert_eq!(drain.feed(&frame), 0);
    assert_eq!(drain.counters().arms, 0);
    assert_eq!(drain.seal_failures(), 1, "the tag did not verify");
    assert_eq!(
        drain.auth_failures(),
        0,
        "the wire was right, the bytes were not"
    );
}

/// A tampered TAG fails too — the tag is not a checksum of the checksum.
#[test]
fn a_tampered_tag_is_dropped() {
    let key = key(5);
    let drain = PipeDrain::manual_with_key(key);
    let mut frame = signed(12, &key);
    frame[TOKEN_FRAME_AUTH_LEN - 1] ^= 0x80;

    assert_eq!(drain.feed(&frame), 0);
    assert_eq!(drain.counters().arms, 0);
    assert_eq!(drain.seal_failures(), 1);
}

/// Two ends must hold the SAME key: a frame signed with another key is
/// refused, and the refusal is loud.
#[test]
fn a_frame_signed_with_another_key_is_dropped() {
    let drain = PipeDrain::manual_with_key(key(6));
    let frame = signed(13, &key(7));

    assert_eq!(drain.feed(&frame), 0);
    assert_eq!(drain.counters().arms, 0);
    assert!(drain.take_armed().is_none());
    assert_eq!(drain.seal_failures(), 1);
}

/// The log-injection case: a line of ordinary text that happens to carry
/// the magic must never arm anything, whatever follows it.
#[test]
fn a_log_line_carrying_the_authenticated_magic_never_arms() {
    let drain = PipeDrain::manual_with_key(key(8));
    let mut line = b"[worker log] SNUK ".to_vec();
    line.extend_from_slice(&[b'x'; 64]);
    line.extend_from_slice(b"\n");

    assert_eq!(drain.feed(&line), 0, "text is not a frame");
    assert_eq!(drain.counters().arms, 0, "nothing armed");
    assert!(!drain.armed());
    assert_eq!(
        drain.seal_failures(),
        1,
        "the text formed a body, and the keyed tag did not verify"
    );
    assert_eq!(drain.auth_failures(), 0, "the wire was the right one");
}

/// A forged frame must not desynchronize the stream: the real frame that
/// follows still arrives.
#[test]
fn an_authenticated_frame_after_a_forged_one_still_arrives() {
    let key = key(9);
    let drain = PipeDrain::manual_with_key(key);
    let mut forged = signed(20, &key);
    forged[6] ^= 0x01;

    let mut chunk = forged.to_vec();
    chunk.extend_from_slice(&signed(21, &key));

    assert_eq!(drain.feed(&chunk), 1, "only the genuine frame is delivered");
    assert_eq!(drain.seal_failures(), 1);
    assert_eq!(drain.take_armed().map(|token| token.task), Some(21));
}

/// A torn frame is not a frame: half a frame arms nothing.
#[test]
fn a_torn_authenticated_frame_never_arms() {
    let key = key(10);
    let drain = PipeDrain::manual_with_key(key);
    let frame = signed(30, &key);

    assert_eq!(drain.feed(&frame[..20]), 0);
    assert_eq!(drain.feed(&frame[20..]), 1, "the rest completes it");
    assert_eq!(drain.take_armed().map(|token| token.task), Some(30));
}

/// The scanner is chunking-agnostic: a byte-at-a-time feed is the same
/// stream.
#[test]
fn the_authenticated_wire_survives_a_byte_at_a_time_feed() {
    let key = key(11);
    let drain = PipeDrain::manual_with_key(key);
    let frame = signed(31, &key);

    for byte in &frame {
        drain.feed(std::slice::from_ref(byte));
    }
    assert_eq!(drain.take_armed().map(|token| token.task), Some(31));
}

/// The state handoff must survive the authenticated wire too — a poisoned
/// digest is exactly what the reviewer named.
#[test]
fn an_authenticated_state_digest_round_trips() {
    let key = key(12);
    let drain = PipeDrain::manual_with_key(key);
    let digest = StateDigest::new([0x5A; 64]);

    let mut bytes = Vec::new();
    digest
        .write_to_authenticated(&mut bytes, &key)
        .expect("digest writes");
    assert_eq!(bytes.len(), 3 * TOKEN_FRAME_AUTH_LEN, "three chunks");

    assert_eq!(drain.feed(&bytes), 3, "all three chunks are frames");
    assert_eq!(
        drain.take_state(),
        Some(digest),
        "the digest reassembles exactly"
    );
}

/// The poison case: one flipped byte in one chunk and the digest never
/// assembles — the supervisor hands the successor NOTHING rather than a
/// corrupted state.
#[test]
fn a_poisoned_authenticated_digest_never_assembles() {
    let key = key(13);
    let drain = PipeDrain::manual_with_key(key);
    let digest = StateDigest::new([0x5A; 64]);

    let mut bytes = Vec::new();
    digest
        .write_to_authenticated(&mut bytes, &key)
        .expect("digest writes");
    bytes[5] ^= 0x01; // one byte of the first chunk

    drain.feed(&bytes);
    assert_eq!(
        drain.take_state(),
        None,
        "a chunk that does not verify is not a chunk"
    );
    assert_eq!(drain.seal_failures(), 1);
}

/// A digest written on the PLAIN wire is refused by a keyed drain: the
/// two ends must agree on the wire, and the counter says so.
#[test]
fn a_plain_state_digest_is_refused_by_a_keyed_drain() {
    let key = key(14);
    let drain = PipeDrain::manual_with_key(key);
    let digest = StateDigest::new([0x5A; 64]);

    let mut bytes = Vec::new();
    digest.write_to(&mut bytes).expect("digest writes");
    drain.feed(&bytes);

    assert_eq!(drain.take_state(), None, "no chunk was verified");
    assert_eq!(drain.auth_failures(), 3, "all three chunks were refused");
}

/// The reader-thread path carries the same contract: the key travels with
/// the drain, not with the caller.
#[test]
fn the_reader_thread_path_verifies_the_keyed_tag() {
    let key = key(15);
    let mut bytes = Vec::new();
    ProcessToken::simple(40, OP_ARMED, 1)
        .write_to_authenticated(&mut bytes, &key)
        .expect("frame writes");

    let drain = PipeDrain::drain_sync_with_key(Cursor::new(bytes), key);
    assert_eq!(drain.counters().arms, 1);
    assert_eq!(drain.take_armed().map(|token| token.task), Some(40));
    assert_eq!(drain.auth_failures(), 0);
}

/// The key must never leak through a debug dump.
#[test]
fn the_key_never_appears_in_a_debug_dump() {
    let text = format!("{:?}", key(0xAB));
    assert!(text.contains("AuthKey("), "the key is labelled");
    // The WHOLE key in hex, not a fragment: the fingerprint is eight hex
    // digits of a hash, and a fragment of it can be anything -- the test
    // must not depend on the fingerprint's content.
    let mut hex = [0u8; 32];
    key(0xAB).write_hex(&mut hex);
    let hex = std::str::from_utf8(&hex).expect("hex is ASCII");
    assert!(!text.contains(hex), "the key bytes are not printed");
}

/// The public surface is what the app needs: the PRF and the
/// constant-time comparison are re-exported from the crate root.
#[test]
fn the_crate_root_re_exports_the_primitives() {
    let key = key(16);
    let tag = snubber::sip_hash_2_4(&key, b"payload");
    assert_eq!(key.tag(b"payload"), tag.to_le_bytes());
    assert!(snubber::ct_eq(&tag.to_le_bytes(), &tag.to_le_bytes()));
    assert!(!snubber::ct_eq(&tag.to_le_bytes(), &[0u8; 8]));
}
