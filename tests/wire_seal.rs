//! The frame SEAL: a 44 B frame is a token ONLY if its CRC32 matches.
//!
//! These are the tripwires for the pipe protocol. Before the seal, the
//! literal magic `SNUB` inside ordinary output could fake a frame: an
//! unknown opcode in that fake body armed a GARBAGE emergency token (a
//! spurious rollback), and the real frame was swallowed. With the seal,
//! text is not a frame — it is dropped, counted, and never armed.

use snubber::diagnostics::SnapshotV1;
use snubber::{AuthKey, PipeDrain, ProcessToken};

/// A plain log line carrying the magic must never arm the drain.
#[test]
fn a_log_line_carrying_the_magic_never_arms() {
    let drain = PipeDrain::manual();
    // The magic inside ordinary text, followed by far more than 40 bytes
    // of prose — the shape that used to forge a token.
    let mut line = b"[SNUBBER legacy log] ".to_vec();
    line.extend_from_slice(&[b'x'; 64]);
    line.extend_from_slice(b"\n");

    assert_eq!(drain.feed(&line), 0, "text is not a frame");
    assert_eq!(drain.counters().arms, 0, "nothing armed");
    assert!(!drain.armed(), "the drain holds no rescue token");
    assert_eq!(
        drain.seal_failures(),
        1,
        "the fake frame was dropped and counted"
    );
}

/// The crate's OWN 512 B snapshot frame carries its OWN magic — the token
/// scanner does not even see it as a frame candidate.
#[test]
fn a_snapshot_frame_in_the_token_pipe_never_arms() {
    let snap = SnapshotV1 {
        total_started: 1234,
        committed: 1200,
        ..SnapshotV1::default()
    };
    let bytes = snap.encode();

    let drain = PipeDrain::manual();
    assert_eq!(drain.feed(&bytes), 0, "a snapshot is not a token frame");
    assert_eq!(
        drain.seal_failures(),
        0,
        "the scanner never even formed a frame: the magics differ"
    );
    assert_eq!(drain.counters().arms, 0, "nothing armed");
    assert!(!drain.armed(), "the drain holds no rescue token");
}

/// The structural tripwire: the two wire formats must NEVER share a magic.
/// They did once, and a snapshot landing in the token pipe parsed as a
/// token (a forged commit, a fake arm).
#[test]
fn the_snapshot_magic_is_not_the_token_magic() {
    assert_ne!(
        snubber::SNAPSHOT_MAGIC,
        snubber::TOKEN_MAGIC,
        "the 512 B snapshot frame and the 44 B token frame must not share a magic"
    );
}

/// A snapshot that lands AFTER a sealed token frame changes nothing: the
/// real frame is the only frame.
#[test]
fn a_snapshot_frame_after_a_sealed_frame_changes_nothing() {
    let snap = SnapshotV1 {
        total_started: 1234,
        committed: 1200,
        ..SnapshotV1::default()
    };

    let drain = PipeDrain::manual();
    assert_eq!(
        drain.feed(&ProcessToken::simple(9, 5, 2).to_bytes()),
        1,
        "the child speaks the sealed wire"
    );
    assert_eq!(drain.feed(&snap.encode()), 0, "the snapshot is not a frame");
    assert_eq!(drain.seal_failures(), 0);
    assert_eq!(drain.counters().arms, 1, "only the real frame armed");
    assert_eq!(drain.take_armed().map(|t| t.task), Some(9));
}

/// A hand-built frame with a WRONG seal is dropped: the body changed, the
/// seal did not.
#[test]
fn a_frame_with_a_broken_seal_is_dropped() {
    let drain = PipeDrain::manual();
    let mut broken = ProcessToken::simple(7, 5, 1).to_bytes();
    broken[20] ^= 0xFF; // the app data changed, the seal did not

    assert_eq!(drain.feed(&broken), 0, "a broken seal is not a frame");
    assert_eq!(drain.seal_failures(), 1);
    assert_eq!(drain.counters().arms, 0, "nothing armed");
    assert!(!drain.armed());
}

/// The real frame that follows a broken one still arrives: the seal
/// filters FRAMES, it does not desynchronize the stream.
#[test]
fn a_sealed_frame_after_a_broken_one_still_arrives() {
    let drain = PipeDrain::manual();
    let mut broken = ProcessToken::simple(7, 5, 1).to_bytes();
    broken[20] ^= 0xFF;
    let good = ProcessToken::simple(9, 5, 2).to_bytes();

    let mut chunk = broken.to_vec();
    chunk.extend_from_slice(&good);
    assert_eq!(drain.feed(&chunk), 1, "only the sealed frame is delivered");
    assert_eq!(drain.seal_failures(), 1);
    assert_eq!(drain.take_armed().map(|t| t.task), Some(9));
}

/// A LEGACY frame (zero seal — an older child that predates the seal) is
/// accepted, and counted, so an old child's rescue is not silently lost.
#[test]
fn a_legacy_frame_is_accepted_and_counted() {
    let drain = PipeDrain::manual();
    let mut legacy = ProcessToken::simple(31, 5, 1).to_bytes();
    legacy[40..44].copy_from_slice(&[0u8; 4]); // no seal: the old wire

    assert_eq!(drain.feed(&legacy), 1, "the legacy frame is accepted");
    assert_eq!(drain.legacy_frames(), 1, "and counted");
    assert_eq!(drain.seal_failures(), 0);
    assert_eq!(drain.take_armed().map(|t| t.task), Some(31));
}

/// The wire version is learned from the FIRST frame: once a sealed frame
/// proved the producer is current, a later zero-seal frame is garbage
/// (a snapshot frame sharing the pipe) and is dropped.
#[test]
fn a_sealed_stream_drops_a_later_zero_seal_frame() {
    let drain = PipeDrain::manual();
    let good = ProcessToken::simple(9, 5, 2).to_bytes();
    let mut legacy = ProcessToken::simple(31, 5, 1).to_bytes();
    legacy[40..44].copy_from_slice(&[0u8; 4]);

    let mut chunk = good.to_vec();
    chunk.extend_from_slice(&legacy);
    assert_eq!(drain.feed(&chunk), 1, "only the sealed frame is delivered");
    assert_eq!(drain.seal_failures(), 1, "the zero-seal frame is dropped");
    assert_eq!(drain.legacy_frames(), 0);
    assert_eq!(drain.take_armed().map(|t| t.task), Some(9));
}

/// HONESTY: the seal is ERROR DETECTION, not authentication. A frame
/// whose seal was recomputed IS accepted — that is the documented limit of
/// a CRC. It closes accidental corruption, not a hostile producer.
#[test]
fn a_resealed_forgery_is_accepted_by_design() {
    let drain = PipeDrain::manual();
    // The attacker knows the seal algorithm: build the frame, then write
    // the matching seal into the tail.
    let mut forged = ProcessToken::simple(66, 5, 1).to_bytes();
    let token = ProcessToken::from_body_bytes(forged[4..44].try_into().expect("40 B body"));
    let seal = token.seal().to_le_bytes();
    forged[40..44].copy_from_slice(&seal);

    assert_eq!(
        drain.feed(&forged),
        1,
        "a correctly sealed frame is a frame"
    );
    assert_eq!(drain.take_armed().map(|t| t.task), Some(66));
    // The crate says so out loud: the seal is not a MAC.
    assert!(snubber::crc32_ieee(b"SNUB") != 0, "the checksum is public");
}

/// THE RESYNC LAW: a false magic must not swallow a REAL frame.
///
/// The scanner reads a fixed number of bytes after a magic, so a genuine
/// frame whose own magic sat INSIDE those bytes was consumed and thrown
/// away: one line of garbage cost the supervisor a real transaction —
/// a denial of service on the channel. The resync looks for the next
/// magic inside the consumed bytes, one byte after the false one.
#[test]
fn garbage_with_the_magic_does_not_swallow_the_next_real_frame() {
    let drain = PipeDrain::manual();
    let real = ProcessToken::simple(9, 5, 2).to_bytes();
    let mut chunk = b"[SNUB_ERR] ".to_vec();
    chunk.extend_from_slice(&real);

    assert_eq!(drain.feed(&chunk), 1, "the real frame still arrives");
    assert_eq!(drain.take_armed().map(|token| token.task), Some(9));
    assert_eq!(drain.seal_failures(), 1, "the garbage frame is counted");
}

/// The same law on the AUTHENTICATED wire, with the exact shape the
/// audit named: nine bytes of noise carrying the magic, then a real
/// 48-byte signed frame.
#[test]
fn garbage_with_the_authenticated_magic_does_not_swallow_the_next_real_frame() {
    let key = AuthKey::new([7u8; 16]);
    let drain = PipeDrain::manual_with_key(key);
    let real = ProcessToken::simple(9, 5, 2).to_bytes_authenticated(&key);
    let mut chunk = b"SNUK_ERR ".to_vec();
    chunk.extend_from_slice(&real);

    assert_eq!(drain.feed(&chunk), 1, "the real frame still arrives");
    assert_eq!(drain.take_armed().map(|token| token.task), Some(9));
    assert_eq!(drain.seal_failures(), 1, "the garbage frame is counted");
    assert_eq!(drain.auth_failures(), 0, "the wire was the right one");
}

/// Two magics inside the noise: the resync must find the SECOND one
/// (shifting by a byte, not by a frame) and the real frame must still
/// arrive.
#[test]
fn two_magics_in_the_noise_still_let_the_real_frame_through() {
    let drain = PipeDrain::manual();
    let real = ProcessToken::simple(9, 5, 2).to_bytes();
    let mut chunk = b"SNUB SNUB ".to_vec();
    chunk.extend_from_slice(&real);

    assert_eq!(drain.feed(&chunk), 1, "the real frame still arrives");
    assert_eq!(drain.take_armed().map(|token| token.task), Some(9));
}

/// A frame on the WRONG wire must not swallow the next real one either:
/// the refusal resynchronizes just like a failed seal does.
#[test]
fn a_plain_frame_on_a_keyed_drain_does_not_swallow_the_next_real_frame() {
    let key = AuthKey::new([9u8; 16]);
    let drain = PipeDrain::manual_with_key(key);
    let plain = ProcessToken::simple(3, 5, 1).to_bytes();
    let real = ProcessToken::simple(9, 5, 2).to_bytes_authenticated(&key);
    let mut chunk = plain.to_vec();
    chunk.extend_from_slice(&real);

    assert_eq!(drain.feed(&chunk), 1, "the signed frame still arrives");
    assert_eq!(drain.take_armed().map(|token| token.task), Some(9));
    assert_eq!(drain.auth_failures(), 1, "the wrong wire is counted");
}

/// The resync must TERMINATE: a stream that is nothing but magics must
/// not spin the scanner (the shift is by a byte, and every resync makes
/// progress on the stream).
#[test]
fn a_stream_of_nothing_but_magics_terminates() {
    let drain = PipeDrain::manual();
    let noise = b"SNUB".repeat(500);
    let frames = drain.feed(&noise);
    assert_eq!(frames, 0, "no frame in a stream of magics");
    assert!(drain.seal_failures() > 0, "and the failures are counted");
    assert_eq!(drain.auth_failures(), 0, "the wire was the right one");
    assert_eq!(drain.counters().arms, 0, "nothing armed");
}

/// The same law on the AUTHENTICATED wire: a stream of auth magics on a
/// keyed drain is a stream of FORGERIES, counted as seal failures.
#[test]
fn a_stream_of_auth_magics_on_a_keyed_drain_terminates() {
    let key = AuthKey::new([3u8; 16]);
    let drain = PipeDrain::manual_with_key(key);
    let noise = b"SNUK".repeat(500);
    let frames = drain.feed(&noise);
    assert_eq!(frames, 0, "no frame in a stream of magics");
    assert!(drain.seal_failures() > 0, "the forgeries are counted");
    assert_eq!(drain.counters().arms, 0, "nothing armed");
}

/// A stream of auth magics on a PLAIN drain is the WRONG WIRE: counted
/// apart from a failed seal, and the resync still terminates.
#[test]
fn a_stream_of_auth_magics_on_a_plain_drain_terminates() {
    let drain = PipeDrain::manual();
    let noise = b"SNUK".repeat(500);
    let frames = drain.feed(&noise);
    assert_eq!(frames, 0, "no frame in a stream of magics");
    assert!(drain.auth_failures() > 0, "the wrong wire is counted");
    assert_eq!(drain.counters().arms, 0, "nothing armed");
}

/// The payload TAIL is the frame seal on EVERY wire — the sealed one,
/// the authenticated one and the legacy (unsealed) one. The app owns
/// `payload[..24]` and nothing else; the tail is never a zero-filled
/// hole a reader could mistake for data.
#[test]
fn the_payload_tail_is_the_seal_on_every_wire() {
    let key = AuthKey::new([7u8; 16]);
    let token = ProcessToken::simple(4242, 9, 0xAB);

    // The SEALED wire: the transmitted bytes ARE the seal.
    let sealed = token.to_bytes();
    let body: [u8; 40] = sealed[4..44].try_into().expect("40 B body");
    let from_sealed = ProcessToken::from_body_bytes(&body);
    assert_eq!(
        from_sealed.payload[24..28],
        token.seal().to_le_bytes(),
        "the sealed wire carries the seal in the tail"
    );

    // The AUTHENTICATED wire: no seal field on the wire, so the decoder
    // computes the same CRC32 over the same body bytes.
    let auth = token.to_bytes_authenticated(&key);
    let from_auth = ProcessToken::from_authenticated_bytes(&auth, &key).expect("the tag verifies");
    assert_eq!(
        from_auth.payload[24..28],
        token.seal().to_le_bytes(),
        "the authenticated wire carries the SAME seal in the tail"
    );

    // The LEGACY wire: no seal field at all — the decoder still fills
    // the tail with the computed seal.
    let mut legacy_body = body;
    legacy_body[36..40].copy_from_slice(&[0u8; 4]);
    let from_legacy = ProcessToken::from_body_bytes(&legacy_body);
    assert_eq!(
        from_legacy.payload[24..28],
        token.seal().to_le_bytes(),
        "a legacy frame still carries the computed seal"
    );
}

/// The decode is WIRE-INDEPENDENT: the same transaction decodes to the
/// same 40 B body on both wires, so the app neither can tell nor has to
/// care which wire carried it.
#[test]
fn the_same_transaction_decodes_identically_on_both_wires() {
    let key = AuthKey::new([9u8; 16]);
    let token = ProcessToken::simple(77, 3, 0x5A);

    let sealed = token.to_bytes();
    let body: [u8; 40] = sealed[4..44].try_into().expect("40 B body");
    let from_sealed = ProcessToken::from_body_bytes(&body);

    let auth = token.to_bytes_authenticated(&key);
    let from_auth = ProcessToken::from_authenticated_bytes(&auth, &key).expect("the tag verifies");

    assert_eq!(from_sealed, from_auth, "one transaction, one decoding");
    assert_eq!(
        from_sealed.to_bytes(),
        sealed,
        "and it re-encodes to the very same sealed frame"
    );
}

/// The tail is NEVER app data: the encoder overwrites it, and the
/// decoder never hands app data back in it.
#[test]
fn the_payload_tail_is_never_app_data() {
    let mut payload = [0u8; 28];
    payload[..24].copy_from_slice(&[0xA5; 24]);
    // App data written into the tail must NOT survive the wire.
    payload[24..].copy_from_slice(&[0xFF; 4]);
    let token = ProcessToken::new(11, 5, payload);

    let wire = token.to_bytes();
    let body: [u8; 40] = wire[4..44].try_into().expect("40 B body");
    let back = ProcessToken::from_body_bytes(&body);

    assert_eq!(
        &back.payload[..24],
        &[0xA5u8; 24],
        "the app data round-trips"
    );
    assert_ne!(
        &back.payload[24..],
        &[0xFFu8; 4],
        "the app data written into the tail is gone"
    );
    assert_eq!(
        back.payload[24..28],
        token.seal().to_le_bytes(),
        "the tail is the seal"
    );
}

/// The drain hands the armed token to the rollback handler with the
/// same tail on every wire: the seal bytes, never app data and never a
/// zero hole. This is what the emergency handler actually receives.
#[test]
fn the_armed_token_carries_the_seal_on_every_wire() {
    let key = AuthKey::new([11u8; 16]);
    let token = ProcessToken::simple(555, 9, 0x77);

    let plain = PipeDrain::manual();
    assert_eq!(plain.feed(&token.to_bytes()), 1, "the plain frame armed");
    let armed_plain = plain.take_armed().expect("the plain frame armed");
    assert_eq!(
        armed_plain.payload[24..28],
        token.seal().to_le_bytes(),
        "the plain drain hands the seal over"
    );

    let keyed = PipeDrain::manual_with_key(key);
    assert_eq!(
        keyed.feed(&token.to_bytes_authenticated(&key)),
        1,
        "the signed frame armed"
    );
    let armed_keyed = keyed.take_armed().expect("the signed frame armed");
    assert_eq!(
        armed_keyed.payload[24..28],
        token.seal().to_le_bytes(),
        "the keyed drain hands the SAME seal over"
    );
}
