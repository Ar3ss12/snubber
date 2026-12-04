//! State handoff and digest verification: CRC integrity and chunk reassembly.
use snubber::STATE_LEN;
#[test]
fn len_is_cache_line() {
    assert_eq!(STATE_LEN, 64);
}
/// The digest is OPAQUE: the crate never interprets its fields. These
/// readers are the safe path — a field that does not fit yields None
/// instead of a wrapped value, so an app that reads a length, an offset
/// or a path out of the digest can bound-check every one of them.
#[test]
fn the_digest_readers_bound_check_every_field() {
    use snubber::StateDigest;

    let mut bytes = [0u8; 64];
    bytes[0..4].copy_from_slice(&7u32.to_le_bytes());
    bytes[8..16].copy_from_slice(&9u64.to_le_bytes());
    let digest = StateDigest::new(bytes);

    assert_eq!(digest.get_u32(0), Some(7));
    assert_eq!(digest.get_u64(8), Some(9));
    assert_eq!(digest.get_bytes(0, 4), Some(&bytes[0..4]));

    // Out of range: None, never a wrapped value and never a panic.
    assert_eq!(digest.get_u32(61), None, "a u32 must fit in 64 B");
    assert_eq!(digest.get_u32(64), None);
    assert_eq!(digest.get_u64(57), None, "a u64 must fit in 64 B");
    assert_eq!(digest.get_u64(usize::MAX), None, "no overflow panic");
    assert_eq!(digest.get_bytes(60, 5), None);
    assert_eq!(digest.get_bytes(usize::MAX, 1), None, "no overflow panic");
}

#[test]
fn digest_42_survives() {
    use snubber::{StateDigest, OP_STATE};
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};
    let mut bytes = [0u8; 64];
    bytes[0] = 42;
    let digest = StateDigest::new(bytes);
    let listener = TcpListener::bind("127.0.0.1:0").expect("loopback");
    let addr = listener.local_addr().expect("addr");
    let wh = std::thread::spawn(move || {
        let mut w = TcpStream::connect(addr).expect("c");
        w.write_all(b"noise\n").unwrap();
        for f in digest.to_frames() {
            assert_eq!(f.opcode, OP_STATE);
            w.write_all(&f.to_bytes()).unwrap();
        }
        w.flush().unwrap();
    });
    let (reader, _) = listener.accept().expect("a");
    let drain = snubber::PipeDrain::spawn(reader);
    wh.join().expect("w");
    let start = std::time::Instant::now();
    while !drain.eof() {
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "timeout waiting for EOF"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let recovered = drain.take_state().expect("kept");
    assert_eq!(recovered.bytes[0], 42);
    assert_eq!(recovered, digest);
    assert!(drain.take_armed().is_none());
    println!("\n[HANDOFF]: published=64 kept=64 mark=42 recovered=42 torn=0 poison=0");
}
#[test]
fn torn_half_dropped_last_whole_kept() {
    use snubber::StateDigest;
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};
    let mut g = [0u8; 64];
    g[0] = 7;
    let initial = StateDigest::new(g);
    let mut t = [0u8; 64];
    t[0] = 9;
    let torn = StateDigest::new(t);
    let listener = TcpListener::bind("127.0.0.1:0").expect("l");
    let addr = listener.local_addr().expect("a");
    let wh = std::thread::spawn(move || {
        let mut w = TcpStream::connect(addr).expect("c");
        for f in initial.to_frames() {
            w.write_all(&f.to_bytes()).unwrap();
        }
        let fr = torn.to_frames();
        w.write_all(&fr[0].to_bytes()).unwrap();
        w.write_all(&fr[1].to_bytes()).unwrap();
        w.flush().unwrap();
    });
    let (reader, _) = listener.accept().expect("a");
    let drain = snubber::PipeDrain::spawn(reader);
    wh.join().expect("w");
    let start = std::time::Instant::now();
    while !drain.eof() {
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "timeout waiting for EOF"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let recovered = drain.last_state().expect("initial");
    assert_eq!(recovered.bytes[0], 7);
}
#[test]
fn corrupted_frame_crc_rejected() {
    use snubber::StateDigest;
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};
    let mut b = [0u8; 64];
    b[0] = 11;
    let digest = StateDigest::new(b);
    let listener = TcpListener::bind("127.0.0.1:0").expect("l");
    let addr = listener.local_addr().expect("a");
    let wh = std::thread::spawn(move || {
        let mut w = TcpStream::connect(addr).expect("c");
        let mut fr = digest.to_frames();
        fr[1].payload[5] ^= 0xFF;
        for f in fr {
            w.write_all(&f.to_bytes()).unwrap();
        }
        w.flush().unwrap();
    });
    let (reader, _) = listener.accept().expect("a");
    let drain = snubber::PipeDrain::spawn(reader);
    wh.join().expect("w");
    let start = std::time::Instant::now();
    while !drain.eof() {
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "timeout waiting for EOF"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(drain.last_state().is_none());
}

#[test]
fn out_of_range_state_chunk_is_not_chunk_two() {
    use snubber::{PipeDrain, ProcessToken, StateDigest};

    let mut bytes = [0x5Au8; STATE_LEN];
    bytes[0] = 21;
    let digest = StateDigest::new(bytes);
    let frames = digest.to_frames();

    let drain = PipeDrain::manual();
    assert_eq!(drain.feed(&frames[0].to_bytes()), 1);
    assert_eq!(drain.feed(&frames[1].to_bytes()), 1);

    let mut stray: ProcessToken = frames[2];
    stray.task = 7;
    assert_eq!(drain.feed(&stray.to_bytes()), 1, "the frame still parses");
    assert!(
        drain.last_state().is_none(),
        "task > 2 must not be clamped to chunk 2"
    );

    assert_eq!(drain.feed(&frames[2].to_bytes()), 1);
    assert_eq!(
        drain.last_state().map(|d| d.bytes[0]),
        Some(21),
        "chunks 0/1 were untouched; the real chunk 2 completes the digest"
    );
}

#[test]
fn mismatched_generation_chunks_rejected_by_full_crc() {
    use snubber::StateDigest;
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};

    let mut a_bytes = [0xAAu8; 64];
    a_bytes[0] = 1;
    let digest_a = StateDigest::new(a_bytes);

    let mut b_bytes = [0xBBu8; 64];
    b_bytes[0] = 2;
    let digest_b = StateDigest::new(b_bytes);

    let listener = TcpListener::bind("127.0.0.1:0").expect("l");
    let addr = listener.local_addr().expect("a");

    let wh = std::thread::spawn(move || {
        let mut w = TcpStream::connect(addr).expect("c");
        let frames_a = digest_a.to_frames();
        let frames_b = digest_b.to_frames();

        // Send frames 0 & 1 from revision A
        w.write_all(&frames_a[0].to_bytes()).unwrap();
        w.write_all(&frames_a[1].to_bytes()).unwrap();

        // Send frame 2 from revision B (simulating fragmented/interleaved buffer state)
        w.write_all(&frames_b[2].to_bytes()).unwrap();
        w.flush().unwrap();
    });

    let (reader, _) = listener.accept().expect("a");
    let drain = snubber::PipeDrain::spawn(reader);
    wh.join().expect("w");

    let start = std::time::Instant::now();
    while !drain.eof() {
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "timeout waiting for EOF"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }

    // Full CRC mismatch MUST reject the hybrid interleaved revision state
    assert!(
        drain.last_state().is_none(),
        "Mismatched chunks from different revisions must NOT be promoted to valid state"
    );
}
