//! auth.rs — keyed authentication for the wire: SipHash-2-4 under a
//! 128-bit key.
//!
//! A CRC32 seal detects ACCIDENTAL corruption, it does NOT authenticate
//! the producer: CRC32 is public, so anyone who can write into the pipe
//! recomputes it and forges a frame that verifies.
//!
//! THE KEY IS THE APP'S BUSINESS: the crate never mints one (no deps, and
//! std has no CSPRNG). A key does NOT help against a COMPROMISED producer
//! — it closes the log-injection and third-party-in-the-pipe vectors,
//! nothing more.

/// A 128-bit authentication key.
///
/// The key is a secret: the crate holds it in memory for the lifetime of
/// the drain and never writes it anywhere.
///
/// THE PROVISIONING SCHEME: the app mints the key with the OS CSPRNG,
/// writes it where the child can read it, and hands BOTH ends the same
/// 32 hex characters. In an ENVIRONMENT VARIABLE, never in ARGV — argv is
/// visible to every process on the machine, an environment variable is
/// not.
///
/// `PartialEq` is CONSTANT TIME, and `Hash` is NOT implemented: a secret
/// a `HashMap` would hash RAW is a secret one leak away from. A key in a
/// map belongs under its `fingerprint()`.
#[derive(Clone, Copy)]
pub struct AuthKey([u8; 16]);

impl PartialEq for AuthKey {
    /// CONSTANT TIME: a key comparison must not leak how many bytes
    /// matched — the same law the tag comparison obeys.
    fn eq(&self, other: &Self) -> bool {
        let mut diff = 0u8;
        for i in 0..16 {
            diff |= self.0[i] ^ other.0[i];
        }
        core::hint::black_box(diff) == 0
    }
}

impl Eq for AuthKey {}

impl AuthKey {
    /// Wrap 16 key bytes.
    ///
    /// The bytes must come from an OS CSPRNG — see the provisioning
    /// scheme above.
    #[inline]
    #[must_use]
    pub const fn new(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    /// The key bytes (for handing the same key to both ends).
    #[inline]
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    /// The 8-byte tag of `data` under this key.
    ///
    /// One shot over a whole buffer: the tag covers `data` as-is. Use
    /// `AuthKey::hasher` for a payload that does not fit in memory (a
    /// state file, a streamed body).
    #[inline]
    #[must_use]
    pub fn tag(&self, data: &[u8]) -> [u8; 8] {
        sip_hash_2_4(self, data).to_le_bytes()
    }

    /// A streaming tag under this key.
    ///
    /// The same PRF, fed in chunks: the tag of the CONCATENATION is the
    /// tag of the whole stream, so a file is authenticated without being
    /// read into memory.
    #[inline]
    #[must_use]
    pub fn hasher(&self) -> SipHasher {
        SipHasher::new(self)
    }

    /// True when `data` carries this key's `tag`.
    ///
    /// The comparison is CONSTANT TIME: a MAC must not leak how many
    /// leading bytes matched, or a forger learns the tag one byte at a
    /// time.
    #[must_use]
    pub fn verify(&self, data: &[u8], tag: &[u8; 8]) -> bool {
        ct_eq(&self.tag(data), tag)
    }

    /// Parse 32 hex digits (case-insensitive) into a key.
    ///
    /// `None` on anything that is not exactly 32 hex digits — a truncated
    /// or malformed key must never become a predictable key.
    #[must_use]
    pub fn from_hex(text: &str) -> Option<Self> {
        let bytes = text.as_bytes();
        if bytes.len() != 32 {
            return None;
        }
        let mut out = [0u8; 16];
        for (i, slot) in out.iter_mut().enumerate() {
            let hi = hex_nibble(bytes[2 * i])?;
            let lo = hex_nibble(bytes[2 * i + 1])?;
            *slot = (hi << 4) | lo;
        }
        Some(Self(out))
    }

    /// This key as 32 ASCII hex digits, lowercase, no separators.
    ///
    /// The inverse of [`AuthKey::from_hex`], ready for an environment
    /// variable or a file: `cmd.env("SNUBBER_KEY", std::str::from_utf8(&key.hex())?)`.
    #[inline]
    #[must_use]
    pub fn hex(&self) -> [u8; 32] {
        let mut out = [0u8; 32];
        self.write_hex(&mut out);
        out
    }

    /// Read a key from the named environment variable (32 hex digits).
    ///
    /// `None` when the variable is absent, empty or malformed: a
    /// truncated key must never become a predictable key.
    #[cfg(feature = "std")]
    #[must_use]
    pub fn from_env(name: &str) -> Option<Self> {
        let raw = std::env::var(name).ok()?;
        Self::from_hex(raw.trim())
    }

    /// Write this key as 32 hex digits into `out`.
    ///
    /// # Panics
    /// If `out` is shorter than 32 bytes.
    pub fn write_hex(&self, out: &mut [u8]) {
        assert!(out.len() >= 32, "a hex key needs 32 bytes of output");
        for (i, byte) in self.0.iter().enumerate() {
            out[2 * i] = HEX_DIGITS[usize::from(byte >> 4)];
            out[2 * i + 1] = HEX_DIGITS[usize::from(byte & 0x0F)];
        }
    }

    /// A non-secret id of this key, for logs and pairing.
    ///
    /// Two keys with the same fingerprint are the same key; the
    /// fingerprint does NOT reveal the key (it is a hash of it, and the
    /// hash is not invertible — but it is not a secret either, so it is
    /// for identification, never for authentication).
    #[inline]
    #[must_use]
    pub fn fingerprint(&self) -> u32 {
        sip_hash_2_4(self, b"snubber-auth-fingerprint") as u32
    }
}

impl core::fmt::Debug for AuthKey {
    /// Prints a fingerprint, never the key: a debug dump must not become a
    /// key leak.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "AuthKey(fingerprint={:08x})", self.fingerprint())
    }
}

/// Streaming SipHash-2-4 under one key.
///
/// The one-shot `sip_hash_2_4` and this hasher produce the SAME tag for
/// the same bytes: the one-shot is the hasher fed once. That is the law
/// the reference vectors pin — a stream split anywhere must tag like the
/// whole buffer.
#[derive(Clone)]
pub struct SipHasher {
    v0: u64,
    v1: u64,
    v2: u64,
    v3: u64,
    /// The partial block (bytes not yet forming a full 8-byte word).
    tail: u64,
    /// How many bytes of `tail` are real (0..=7).
    ntail: u8,
    /// The message length in BYTES, modulo 256 — the byte the
    /// finalization mixes into the last block.
    length: u8,
}

/// The hasher's footprint: four state words, the tail word, and TWO
/// bytes. The counters are bytes, not `usize`: the spec's length byte is
/// the length modulo 256, and a `usize` counter saturates on a 32-bit
/// target and freezes that byte at 0xff.
///
/// The total carries the trailing padding to the alignment of `u64`:
/// 8-byte alignment gives 48, 4-byte alignment (x86) gives 44.
const _: () = assert!(
    core::mem::size_of::<SipHasher>()
        == if core::mem::align_of::<u64>() == 8 {
            48
        } else {
            44
        }
);

impl core::fmt::Debug for SipHasher {
    /// Prints NO state: `v0` and `v1` are the key XORed with a CONSTANT,
    /// so a debug dump would hand the key to whoever reads it.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "SipHasher {{ .. }}")
    }
}

impl SipHasher {
    /// Start a stream under `key`.
    #[must_use]
    pub fn new(key: &AuthKey) -> Self {
        let k = key.as_bytes();
        let k0 = u64::from_le_bytes([k[0], k[1], k[2], k[3], k[4], k[5], k[6], k[7]]);
        let k1 = u64::from_le_bytes([k[8], k[9], k[10], k[11], k[12], k[13], k[14], k[15]]);
        Self {
            v0: 0x736f_6d65_7073_6575u64 ^ k0,
            v1: 0x646f_7261_6e64_6f6du64 ^ k1,
            v2: 0x6c79_6765_6e65_7261u64 ^ k0,
            v3: 0x7465_6462_7974_6573u64 ^ k1,
            tail: 0,
            ntail: 0,
            length: 0,
        }
    }

    /// Feed the next chunk of the message.
    ///
    /// Any split is legal: the tag of the stream is the tag of its
    /// concatenation.
    pub fn update(&mut self, data: &[u8]) {
        // The length the finalization mixes in is the message length in
        // BYTES, modulo 256 — the spec's last block.
        self.length = self.length.wrapping_add(data.len() as u8);
        let mut off = 0usize;

        // A partial block from the previous chunk: top it up first.
        if self.ntail > 0 {
            let need = 8 - self.ntail as usize;
            if data.len() < need {
                for (i, &byte) in data.iter().enumerate() {
                    self.tail |= (byte as u64) << (8 * (self.ntail as usize + i));
                }
                self.ntail += data.len() as u8;
                return;
            }
            for (i, &byte) in data[..need].iter().enumerate() {
                self.tail |= (byte as u64) << (8 * (self.ntail as usize + i));
            }
            let m = self.tail;
            self.tail = 0;
            self.ntail = 0;
            self.v3 ^= m;
            sip_round(&mut self.v0, &mut self.v1, &mut self.v2, &mut self.v3);
            sip_round(&mut self.v0, &mut self.v1, &mut self.v2, &mut self.v3);
            self.v0 ^= m;
            off = need;
        }

        // Whole blocks straight from the chunk.
        let mut chunks = data[off..].chunks_exact(8);
        for chunk in &mut chunks {
            let m = u64::from_le_bytes([
                chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
            ]);
            self.v3 ^= m;
            sip_round(&mut self.v0, &mut self.v1, &mut self.v2, &mut self.v3);
            sip_round(&mut self.v0, &mut self.v1, &mut self.v2, &mut self.v3);
            self.v0 ^= m;
        }

        // The new remainder.
        let rest = chunks.remainder();
        for (i, &byte) in rest.iter().enumerate() {
            self.tail |= (byte as u64) << (8 * i);
        }
        self.ntail = rest.len() as u8;
    }

    /// The tag of everything fed so far.
    ///
    /// Takes `&self`: finishing does not consume the stream, so the same
    /// hasher can be finished twice and must give the same answer.
    #[must_use]
    pub fn finish(&self) -> u64 {
        let (mut v0, mut v1, mut v2, mut v3) = (self.v0, self.v1, self.v2, self.v3);
        // The tail: the remaining bytes plus the length in the TOP byte.
        let b = ((self.length as u64) << 56) | self.tail;
        v3 ^= b;
        sip_round(&mut v0, &mut v1, &mut v2, &mut v3);
        sip_round(&mut v0, &mut v1, &mut v2, &mut v3);
        v0 ^= b;

        v2 ^= 0xff;
        sip_round(&mut v0, &mut v1, &mut v2, &mut v3);
        sip_round(&mut v0, &mut v1, &mut v2, &mut v3);
        sip_round(&mut v0, &mut v1, &mut v2, &mut v3);
        sip_round(&mut v0, &mut v1, &mut v2, &mut v3);

        v0 ^ v1 ^ v2 ^ v3
    }

    /// The 8-byte tag of everything fed so far.
    #[inline]
    #[must_use]
    pub fn tag(&self) -> [u8; 8] {
        self.finish().to_le_bytes()
    }
}

/// The hex alphabet, lowercase.
const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

/// One hex digit → its value (`None` for anything else).
fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Constant-time equality of two 8-byte tags.
///
/// A MAC comparison must not leak its prefix: `==` on arrays returns
/// early on the first differing byte, and a forger that can measure the
/// time learns the tag byte by byte. This walks every byte.
#[must_use]
pub fn ct_eq(a: &[u8; 8], b: &[u8; 8]) -> bool {
    let mut diff = 0u8;
    for i in 0..8 {
        diff |= a[i] ^ b[i];
    }
    // The barrier: without it the optimizer may rewrite the walk into an
    // early exit, and the comparison stops being constant time.
    core::hint::black_box(diff) == 0
}

/// SipHash-2-4 (Aumasson & Bernstein, 2012) under `key`.
///
/// The reference construction: two compression rounds per 8-byte block,
/// four finalization rounds, `v0 ^ v1 ^ v2 ^ v3` out. Used here as a PRF
/// (a keyed MAC over a short message), not as a general hash.
///
/// The streaming twin is `SipHasher`; the two agree byte for byte.
#[must_use]
pub fn sip_hash_2_4(key: &AuthKey, data: &[u8]) -> u64 {
    let mut hasher = SipHasher::new(key);
    hasher.update(data);
    hasher.finish()
}

/// One SipRound: the ARX mix of the four state words.
#[inline(always)]
fn sip_round(v0: &mut u64, v1: &mut u64, v2: &mut u64, v3: &mut u64) {
    *v0 = v0.wrapping_add(*v1);
    *v1 = v1.rotate_left(13);
    *v1 ^= *v0;
    *v0 = v0.rotate_left(32);
    *v2 = v2.wrapping_add(*v3);
    *v3 = v3.rotate_left(16);
    *v3 ^= *v2;
    *v0 = v0.wrapping_add(*v3);
    *v3 = v3.rotate_left(21);
    *v3 ^= *v0;
    *v2 = v2.wrapping_add(*v1);
    *v1 = v1.rotate_left(17);
    *v1 ^= *v2;
    *v2 = v2.rotate_left(32);
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod auth_tests {
    use super::*;

    /// The reference vectors of the SipHash C implementation
    /// (veorq/SipHash, `vectors.h`): key
    /// `k0 = 0x0706050403020100, k1 = 0x0f0e0d0c0b0a0908`, input
    /// `0x00, 0x01, …` of length `i`.
    const REFERENCE: [u64; 8] = [
        0x726f_db47_dd0e_0e31,
        0x74f8_39c5_93dc_67fd,
        0x0d6c_8009_d9a9_4f5a,
        0x8567_6696_d7fb_7e2d,
        0xcf27_94e0_2771_87b7,
        0x1876_5564_cd99_a68d,
        0xcbc9_466e_58fe_e3ce,
        0xab02_00f5_8b01_d137,
    ];

    fn reference_key() -> AuthKey {
        let mut bytes = [0u8; 16];
        for (i, byte) in bytes.iter_mut().enumerate() {
            *byte = i as u8;
        }
        AuthKey::new(bytes)
    }

    /// A fixed-size `core::fmt::Write` sink: no allocator, so this module's
    /// unit tests stay `core`-only. The test harness links std anyway, so
    /// only `tests/auth_hardening.rs` can keep a `std::` item out.
    struct FixedBuf {
        bytes: [u8; 64],
        len: usize,
    }

    impl FixedBuf {
        const fn new() -> Self {
            Self {
                bytes: [0u8; 64],
                len: 0,
            }
        }

        fn as_str(&self) -> &str {
            core::str::from_utf8(&self.bytes[..self.len]).expect("the sink holds ASCII")
        }
    }

    impl core::fmt::Write for FixedBuf {
        fn write_str(&mut self, text: &str) -> core::fmt::Result {
            let end = self.len + text.len();
            if end > self.bytes.len() {
                return Err(core::fmt::Error);
            }
            self.bytes[self.len..end].copy_from_slice(text.as_bytes());
            self.len = end;
            Ok(())
        }
    }

    #[test]
    fn sip_hash_2_4_matches_the_reference_vectors() {
        let key = reference_key();
        let input = [0u8, 1, 2, 3, 4, 5, 6, 7];
        for (len, expected) in REFERENCE.iter().enumerate() {
            assert_eq!(
                sip_hash_2_4(&key, &input[..len]),
                *expected,
                "vector {len} must match the reference implementation"
            );
        }
    }

    #[test]
    fn a_different_key_gives_a_different_tag() {
        let a = AuthKey::new([1u8; 16]);
        let b = AuthKey::new([2u8; 16]);
        assert_ne!(a.tag(b"payload"), b.tag(b"payload"));
        assert_eq!(a.tag(b"payload"), a.tag(b"payload"), "the tag is stable");
    }

    #[test]
    fn a_changed_byte_changes_the_tag() {
        let key = AuthKey::new([7u8; 16]);
        let tag = key.tag(b"payload");
        let mut forged = *b"payload";
        forged[0] ^= 0x01;
        assert_ne!(key.tag(&forged), tag);
    }

    #[test]
    fn the_debug_fingerprint_never_prints_the_key() {
        let key = AuthKey::new([0xABu8; 16]);
        let mut buf = FixedBuf::new();
        core::fmt::write(&mut buf, format_args!("{key:?}")).expect("writes");
        let text = buf.as_str();
        assert!(text.contains("AuthKey("), "the key is labelled");
        // The WHOLE key in hex, not a two-character fragment: the
        // fingerprint is eight hex digits of a hash, and a fragment of it
        // can be anything -- the test must not depend on its content.
        let mut hex = [0u8; 32];
        key.write_hex(&mut hex);
        let hex = core::str::from_utf8(&hex).expect("hex is ASCII");
        assert!(!text.contains(hex), "the key bytes are not printed");
    }

    /// The state words are the key XORed with a CONSTANT, so a debug dump
    /// of a hasher would hand the key to whoever reads it.
    #[test]
    fn the_hasher_debug_prints_no_key_material() {
        let key = reference_key();
        let mut hasher = key.hasher();
        hasher.update(b"payload");
        let mut buf = FixedBuf::new();
        core::fmt::write(&mut buf, format_args!("{hasher:?}")).expect("writes");
        let text = buf.as_str();
        assert!(!text.contains("v0"), "no state word is printed: {text}");
        let mut hex = [0u8; 32];
        key.write_hex(&mut hex);
        let hex = core::str::from_utf8(&hex).expect("hex is ASCII");
        assert!(!text.contains(hex), "the key is not printed");
    }

    /// The streaming twin must tag like the one-shot for EVERY split —
    /// a file authenticated in chunks is the file authenticated whole.
    #[test]
    fn the_streaming_hasher_tags_like_the_one_shot() {
        let key = reference_key();
        let mut data = [0u8; 255];
        for (i, byte) in data.iter_mut().enumerate() {
            *byte = i as u8;
        }
        let whole = key.tag(&data);
        for split in 0..=data.len() {
            let mut hasher = key.hasher();
            hasher.update(&data[..split]);
            hasher.update(&data[split..]);
            assert_eq!(
                hasher.tag(),
                whole,
                "a split at {split} must not change the tag"
            );
        }
    }

    /// The length the finalization mixes in is the message length in BYTES,
    /// modulo 256 -- the spec's last block. A counter that saturated would
    /// freeze that byte at 0xff.
    #[test]
    fn the_length_byte_is_the_length_modulo_256() {
        let key = reference_key();
        let mut hasher = key.hasher();
        hasher.update(&[0u8; 255]);
        assert_eq!(hasher.length, 255, "the length byte counts the bytes");
        hasher.update(&[0u8; 1]);
        assert_eq!(hasher.length, 0, "256 bytes is a full turn: zero");
        hasher.update(&[0u8; 1]);
        assert_eq!(hasher.length, 1, "257 bytes is one past the turn");
    }

    /// Byte-at-a-time is the worst case for a streaming hash: every chunk
    /// is a partial block.
    #[test]
    fn the_streaming_hasher_survives_a_byte_at_a_time_feed() {
        let key = reference_key();
        let mut data = [0u8; 64];
        for (i, byte) in data.iter_mut().enumerate() {
            *byte = i as u8;
        }
        let mut hasher = key.hasher();
        for byte in &data {
            hasher.update(core::slice::from_ref(byte));
        }
        assert_eq!(hasher.tag(), key.tag(&data));
    }

    /// Finishing does not consume: the same stream finishes twice to the
    /// same tag.
    #[test]
    fn finishing_twice_gives_the_same_tag() {
        let key = AuthKey::new([9u8; 16]);
        let mut hasher = key.hasher();
        hasher.update(b"state file bytes");
        assert_eq!(hasher.finish(), hasher.finish());
    }

    /// The hex round-trip must be exact, and a malformed key must never
    /// become a key at all.
    #[test]
    fn the_hex_round_trip_is_exact_and_strict() {
        let key = AuthKey::new([
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD,
            0xEE, 0xFF,
        ]);
        let mut hex = [0u8; 32];
        key.write_hex(&mut hex);
        let text = core::str::from_utf8(&hex).expect("hex is ASCII");
        assert_eq!(text, "00112233445566778899aabbccddeeff");
        assert_eq!(AuthKey::from_hex(text), Some(key));
        assert_eq!(
            AuthKey::from_hex("00112233445566778899AABBCCDDEEFF"),
            Some(key)
        );
        assert_eq!(AuthKey::from_hex("00"), None, "a short key is refused");
        assert_eq!(
            AuthKey::from_hex("zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"),
            None,
            "a non-hex key is refused"
        );
        assert_eq!(
            AuthKey::from_hex("0000000000000000000000000000000"),
            None,
            "an odd-length key is refused"
        );
    }

    /// The comparison must accept the true tag and reject every single-byte
    /// mutation of it.
    #[test]
    fn verify_accepts_the_true_tag_and_rejects_mutations() {
        let key = AuthKey::new([3u8; 16]);
        let tag = key.tag(b"state bytes");
        assert!(key.verify(b"state bytes", &tag));
        assert!(!key.verify(b"state byteS", &tag));
        for byte in 0..8 {
            let mut forged = tag;
            forged[byte] ^= 0x01;
            assert!(
                !key.verify(b"state bytes", &forged),
                "byte {byte} must fail"
            );
        }
    }

    /// The SipHash-2-4 reference, transcribed from the paper: the length
    /// byte is `len & 0xff`, the spec's last block. The crate's hasher and
    /// this one must agree for EVERY length -- including the ones past
    /// 255, where the length byte wraps and a counter that did NOT wrap
    /// would mix a different byte into the final block.
    fn reference_sip_hash_2_4(key: &[u8; 16], data: &[u8]) -> u64 {
        fn round(v0: &mut u64, v1: &mut u64, v2: &mut u64, v3: &mut u64) {
            *v0 = v0.wrapping_add(*v1);
            *v1 = v1.rotate_left(13);
            *v1 ^= *v0;
            *v0 = v0.rotate_left(32);
            *v2 = v2.wrapping_add(*v3);
            *v3 = v3.rotate_left(16);
            *v3 ^= *v2;
            *v0 = v0.wrapping_add(*v3);
            *v3 = v3.rotate_left(21);
            *v3 ^= *v0;
            *v2 = v2.wrapping_add(*v1);
            *v1 = v1.rotate_left(17);
            *v1 ^= *v2;
            *v2 = v2.rotate_left(32);
        }

        let k0 = u64::from_le_bytes([
            key[0], key[1], key[2], key[3], key[4], key[5], key[6], key[7],
        ]);
        let k1 = u64::from_le_bytes([
            key[8], key[9], key[10], key[11], key[12], key[13], key[14], key[15],
        ]);
        let mut v0 = 0x736f_6d65_7073_6575u64 ^ k0;
        let mut v1 = 0x646f_7261_6e64_6f6du64 ^ k1;
        let mut v2 = 0x6c79_6765_6e65_7261u64 ^ k0;
        let mut v3 = 0x7465_6462_7974_6573u64 ^ k1;

        let mut rest = data;
        while rest.len() >= 8 {
            let m = u64::from_le_bytes([
                rest[0], rest[1], rest[2], rest[3], rest[4], rest[5], rest[6], rest[7],
            ]);
            v3 ^= m;
            round(&mut v0, &mut v1, &mut v2, &mut v3);
            round(&mut v0, &mut v1, &mut v2, &mut v3);
            v0 ^= m;
            rest = &rest[8..];
        }

        let mut b = (data.len() as u64 & 0xff) << 56;
        for (i, byte) in rest.iter().enumerate() {
            b |= (*byte as u64) << (8 * i);
        }
        v3 ^= b;
        round(&mut v0, &mut v1, &mut v2, &mut v3);
        round(&mut v0, &mut v1, &mut v2, &mut v3);
        v0 ^= b;

        v2 ^= 0xff;
        round(&mut v0, &mut v1, &mut v2, &mut v3);
        round(&mut v0, &mut v1, &mut v2, &mut v3);
        round(&mut v0, &mut v1, &mut v2, &mut v3);
        round(&mut v0, &mut v1, &mut v2, &mut v3);

        v0 ^ v1 ^ v2 ^ v3
    }

    /// The spec's length byte is the length MODULO 256: a message of 256
    /// bytes has a length byte of ZERO. A counter that did not wrap mixed
    /// a DIFFERENT byte into the final block -- and the tag stopped being
    /// SipHash at 256 bytes, on every platform.
    #[test]
    fn the_tag_matches_the_spec_past_the_length_byte_wrap() {
        let key = reference_key();
        let data: [u8; 600] = core::array::from_fn(|i| (i % 251) as u8);
        for len in [0usize, 1, 7, 8, 255, 256, 257, 511, 512, 600] {
            assert_eq!(
                sip_hash_2_4(&key, &data[..len]),
                reference_sip_hash_2_4(key.as_bytes(), &data[..len]),
                "a {len}-byte message must tag like the reference"
            );
        }
    }
}
