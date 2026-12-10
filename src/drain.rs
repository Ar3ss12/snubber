//! Core wire parsing for the supervised-worker protocol (`SNUB` frames).
//!
//! Pure `core`: no allocator, no threads, no wall clock. This module is
//! always compiled, so embedded and async callers can drive the SAME
//! parser the std supervisor uses — push chunks through
//! [`SnubScanner::push`] and receive fully parsed [`ProcessToken`]s.
//! The std-flavored drivers (reader thread, blocking EOF pump, poison-
//! recovering locks) live in [`crate::supervisor::PipeDrain`] and sit on
//! top of [`SnubScanner`].
//!
//! Wire format: `SNUB` magic ([`TOKEN_MAGIC`]) + 40 B body
//! (8 B task + 4 B opcode + [`TOKEN_PAYLOAD_LEN`] B payload).
//!
//! INTEGRITY: the last four payload bytes carry the frame SEAL — a CRC32
//! over the body up to that field. The scanner verifies the seal and
//! DROPS a frame whose seal does not match, counting it
//! ([`SnubScanner::seal_failures`]). Without the seal, a plain log line
//! (or a 512 B snapshot frame) sharing the pipe could arm a garbage
//! emergency token; with it, only a real frame survives.
//!
//! AUTHENTICATION: a CRC detects ACCIDENTS, not a hostile producer — CRC32
//! is public, so anyone who can write into the pipe recomputes it. The
//! AUTHENTICATED wire (`SNUK`, [`TOKEN_MAGIC_AUTH`]) carries a keyed
//! 8-byte tag instead: a producer without the key cannot write a frame
//! that verifies. Two magics, two frame lengths — the magic alone says
//! which body follows.

use crate::auth::AuthKey;

/// Payload bytes carried by one [`ProcessToken`] frame.
///
/// FORMAT CONTRACT: 28 B on the wire (`u64 task + u32 opcode + 28 B
/// payload` = 40 B body after [`TOKEN_MAGIC`]). The state handoff carries
/// 24 digest bytes per frame (two 24 B chunks, then 16 B: 24/24/16) against
/// this ceiling.
pub const TOKEN_PAYLOAD_LEN: usize = 28;

/// App-data bytes inside the payload: `payload[0..TOKEN_DATA_LEN]`.
///
/// The payload TAIL is the frame seal (4 B), so the app owns 24 B, not
/// 28 B. The encoder overwrites the tail: a token built with app data
/// there loses it — the seal is not app data.
///
/// Every DECODER fills the tail with the seal as well, on every wire:
/// the sealed wire carries it, the authenticated wire has no seal field
/// (it has a keyed tag instead), so the decoder computes the same CRC32
/// over the same body bytes. The tail is therefore NEVER app data and
/// never a zero-filled hole a reader could mistake for data.
pub const TOKEN_DATA_LEN: usize = 24;

/// Offset of the frame seal inside the payload (== [`TOKEN_DATA_LEN`]).
///
/// The tail bytes are the CRC32 seal over task (8 B) + opcode (4 B) +
/// app data (24 B) — on every wire, in every decoded token.
pub const TOKEN_CRC_OFFSET: usize = TOKEN_DATA_LEN;

/// Magic of the AUTHENTICATED token frame (`SNUK`).
///
/// A second magic, not a flag: the authenticated frame is 48 B (the body
/// plus an 8-byte keyed tag) and the sealed frame is 44 B, so the magic
/// alone tells the scanner which body follows. Use this wire when the
/// channel is NOT isolated — a shared log pipe, an untrusted file, a third
/// party that can write into the stream.
pub const TOKEN_MAGIC_AUTH: [u8; 4] = *b"SNUK";

/// Wire size of the authenticated frame: magic (4) + task (8) + opcode (4)
/// + payload data (24) + keyed tag (8).
pub const TOKEN_FRAME_AUTH_LEN: usize = 48;

/// Body bytes that follow the magic on the AUTHENTICATED wire: task (8) +
/// opcode (4) + payload data (24) + keyed tag (8).
///
/// The sealed wire carries 40 body bytes after its magic; the
/// authenticated wire carries 44. The magic alone says which.
pub const TOKEN_BODY_AUTH_LEN: usize = TOKEN_FRAME_AUTH_LEN - 4;

/// One token body: payload plus `task`/`opcode` fields, bytes.
pub const TOKEN_BODY_LEN: usize = core::mem::size_of::<ProcessToken>();

/// Body bytes covered by the frame seal: task (8) + opcode (4) + payload
/// data (24) — everything except the seal field itself.
const SEAL_SPAN: usize = 12 + TOKEN_DATA_LEN;

const _: () = assert!(
    TOKEN_PAYLOAD_LEN == 28,
    "token payload is a 28 B format contract"
);
const _: () = assert!(TOKEN_BODY_LEN == 40, "token body is a 40 B format contract");
const _: () = assert!(
    TOKEN_DATA_LEN + 4 == TOKEN_PAYLOAD_LEN,
    "the payload is app data + a 4 B seal"
);
const _: () = assert!(
    TOKEN_FRAME_AUTH_LEN == 4 + 12 + TOKEN_DATA_LEN + 8,
    "CRITICAL: the authenticated frame is magic + body + an 8 B keyed tag"
);
const _: () = assert!(
    TOKEN_BODY_AUTH_LEN == 12 + TOKEN_DATA_LEN + 8,
    "CRITICAL: the authenticated BODY is task + opcode + data + an 8 B tag"
);

/// Last-armed 40-byte token: `[task u64 | opcode u32 | payload [u8;28]]`.
///
/// `OP_COMMIT` clears the armed token, but only when its `task` matches the
/// armed token's `task` (settled clean). Any other opcode arms it until
/// commit or `EOF`. Fixed bytes only — codes + ids, no paths. `Copy`, no
/// alloc.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ProcessToken {
    /// Correlation id (`task_id` of the `TransactionHeader`).
    pub task: u64,
    /// Action code (`OP_COMMIT` = settle-clean, else emergency opcode).
    pub opcode: u32,
    /// Fixed payload (file id, relay index — never a path). The tail
    /// (`payload[TOKEN_CRC_OFFSET..]`) is ALWAYS the frame seal: the
    /// encoder writes it, the scanner verifies it, and every decoder
    /// fills it (computed where the wire carries no seal field). The
    /// app owns `payload[..TOKEN_DATA_LEN]`.
    pub payload: [u8; TOKEN_PAYLOAD_LEN],
}

/// How many settled task ids one drain remembers.
///
/// The ring is the REPLAY detector's memory: an arm that names a task id
/// the drain already settled is a re-arm of a settled id. Bounded on
/// purpose -- and the bound IS the scope of the detector: it is a
/// NEIGHBOURHOOD check over the last [`SETTLED_RING_MAX`] settlements of
/// THIS drain, NOT a lineage-lifetime guarantee. An id that has fallen out
/// of the window is not detected at all: a captured frame replayed after
/// `SETTLED_RING_MAX` newer settlements arms normally, uncounted and
/// unmarked. A drain that remembered everything would grow without limit
/// -- the long tail belongs to the app's own id discipline.
pub const SETTLED_RING_MAX: usize = 64;

const _: () = assert!(
    SETTLED_RING_MAX > 0,
    "the settled ring must hold at least one id"
);

/// What a drain does with an arm that names an ALREADY SETTLED task id.
///
/// The crate states the FACT; the app owns the MEANING. Under the
/// unique-id discipline (one task id per transaction) a re-arm is a
/// REPLAY -- a captured frame, re-sent. An app that REUSES task ids (a
/// fixed id in a loop) sees a legitimate re-arm flagged instead, so the
/// strict reaction is opt-in.
///
/// The FACT is a NEIGHBOURHOOD fact: the drain remembers the last
/// [`SETTLED_RING_MAX`] settled ids, so an id that has fallen out of that
/// window is not a re-arm the drain can see.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ReplayPolicy {
    /// Arm it anyway, marked as a re-arm of a settled id.
    ///
    /// NO rescue is ever lost -- the default, because a lost rescue is
    /// worse than a duplicate compensation (the compensation is idempotent
    /// by contract). The app sees the mark on the rescued token and
    /// decides what to do with it.
    #[default]
    Arm,
    /// Do NOT arm it: the transaction is already settled, so scheduling a
    /// rescue for it would be a duplicate rollback.
    ///
    /// The app asserts that its task ids are not REUSED inside the last
    /// [`SETTLED_RING_MAX`] settlements of this drain -- that is the whole
    /// scope of the check. It is NOT a lineage-lifetime guarantee: an id
    /// that fell out of the window is not seen at all, so this policy
    /// cannot refuse it. The frame is still counted and kept
    /// (`replayed_arms`, `take_replayed_tokens`) -- refused, never
    /// silent.
    Refuse,
}

/// A rescued token plus what the drain KNOWS about it.
///
/// The token itself is 40 B and pinned by the wire contract, so the mark
/// cannot ride inside it: it rides in the wrapper the rescue paths hand
/// back. [`core::ops::Deref`] keeps the old field access working (`token.task`), so
/// the app reads the same fields it always did -- plus `replayed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RescuedToken {
    /// The token the child armed.
    pub token: ProcessToken,
    /// This arm names a task id the drain had ALREADY settled.
    ///
    /// Under the unique-id discipline that makes the frame a REPLAY: a
    /// captured frame, re-sent. The crate does NOT decide that for you --
    /// an app that reuses task ids sees a legitimate re-arm flagged here.
    /// What the crate can prove is the FACT; what it MEANS is the app's.
    pub replayed: bool,
}

impl RescuedToken {
    /// A plain arm: no re-arm of a settled id.
    #[must_use]
    pub const fn new(token: ProcessToken) -> Self {
        Self {
            token,
            replayed: false,
        }
    }

    /// The same token, marked as a re-arm of a settled id.
    #[must_use]
    pub const fn replayed(token: ProcessToken) -> Self {
        Self {
            token,
            replayed: true,
        }
    }
}

impl core::ops::Deref for RescuedToken {
    type Target = ProcessToken;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.token
    }
}

/// Framing sync-word prefix ("SNUB" = 0x53, 0x4E, 0x55, 0x42).
///
/// Prevents unaligned byte drift if arbitrary text (println!) is sent through
/// stdout. It is a SYNC WORD, not a seal: the seal is the CRC in the frame
/// tail, and only a sealed frame is a token.
pub const TOKEN_MAGIC: [u8; 4] = *b"SNUB";

/// Settle-clean marker: clears the drain's armed token when `task` names it.
/// A commit for a different task leaves that arm in place — the rule is
/// applied by `apply_token` in the std drain, the wire is the same here.
pub const OP_COMMIT: u32 = 0;

/// Idle heartbeat: worker sends `[task=0, OP_HEARTBEAT, zero]` every
/// `lease_ms / 2` while idle (no transactions flowing). Updates
/// `last_seen` like any traffic, arms nothing. Traffic-is-liveness:
/// any 40 B frame (token/commit/heartbeat) proves the worker pumps.
pub const OP_HEARTBEAT: u32 = 1;

/// Cold snapshot marker: worker flushed a 512 B `Snapshot` out of band
/// (file, sidecar pipe, crash dump). The supervisor treats it as
/// diagnostics, never as an armed token — arms nothing, clears nothing.
pub const OP_SNAPSHOT: u32 = 2;

/// Hot state handoff (Phase 3): the 64 B `StateDigest` travels as THREE
/// `OP_STATE` frames (seq in `task`: 0 = bytes `0..24`, 1 = `24..48`,
/// 2 = `48..64` + full-digest CRC), each sealed by the frame seal like
/// every other frame. The drain keeps the LAST valid digest in its own slot
/// — never armed as a token, never rolled back. The supervisor hands it to
/// the next generation on tick 0 (`take_state()`).
pub const OP_STATE: u32 = 3;

// COMPILE-TIME GATES (token wire math; core-safe, so no_std builds see
// them too):
// * token BODY = 8 (task) + 4 (opcode) + 28 (payload) = 40 B;
// * token WIRE = 40 B body + 4 B `SNUB` magic = 44 B (NOT 44 in-struct!);
// * the seal covers the body up to its own field and sits in the payload
//   tail — a frame is verifiable from the 40 B body alone.
const _: () = {
    assert!(
        core::mem::size_of::<ProcessToken>() == 40,
        "CRITICAL: ProcessToken body must be exactly 40 bytes (8+4+28)"
    );
    // PORTABILITY: the body is proven pointer-width-independent (8+4+28
    // of FIXED primitives), not merely pinned at 40. No `usize` may ever
    // enter a wire struct — `u32/u64/u8` only, on any target.
    assert!(
        core::mem::size_of::<ProcessToken>()
            == core::mem::size_of::<u64>() + core::mem::size_of::<u32>() + 28,
        "PORTABILITY: ProcessToken size must not depend on pointer width"
    );
    assert!(
        core::mem::size_of::<ProcessToken>() + TOKEN_MAGIC.len() == 44,
        "CRITICAL: wire frame must be exactly 44 bytes (40 body + 4 SNUB)"
    );
    assert!(
        SEAL_SPAN + 4 == TOKEN_BODY_LEN,
        "CRITICAL: the seal must cover the whole body except its own field"
    );
};

/// CRC32-IEEE (poly `0xEDB88320`), bitwise, no table, `core`-only.
///
/// The ONE owner of the checksum in this crate: the token frame seal
/// ([`ProcessToken::seal`]), the state-digest frames and the snapshot
/// codec all compute the same function.
#[must_use]
pub(crate) fn crc32_ieee(data: &[u8]) -> u32 {
    crc32_ieee_update(0, data)
}

/// CRC32-IEEE, CONTINUING a running value.
///
/// The streaming twin of [`crc32_ieee`]: `crc32_ieee_update(0, data)`
/// IS `crc32_ieee(data)`, and
/// `crc32_ieee_update(crc32_ieee_update(0, a), b)` IS
/// `crc32_ieee(a ++ b)` -- the running value is carried, not reset.
///
/// The one-shot function RESETS the checksum on every call. A file sealed
/// chunk by chunk with it stores the LAST chunk's CRC, while the reader
/// compares the CRC of the WHOLE body: every checkpoint over one chunk
/// is then rejected as torn. A stream that spans chunks needs THIS one.
#[must_use]
pub(crate) fn crc32_ieee_update(crc: u32, data: &[u8]) -> u32 {
    let mut c: u32 = !crc;
    for &b in data {
        c ^= b as u32;
        for _ in 0..8 {
            if c & 1 == 1 {
                c = (c >> 1) ^ 0xEDB8_8320;
            } else {
                c >>= 1;
            }
        }
    }
    !c
}

/// True when a body carries a frame MAGIC inside it.
///
/// A LEGACY frame (zero seal -- an older child that predates the seal) is
/// task + opcode + payload: a real legacy producer never puts a frame
/// magic inside its own body. A magic in the body means the magic we
/// matched was FALSE -- text that happened to align -- and the real frame
/// behind it must not be swallowed.
fn body_carries_magic(body: &[u8]) -> bool {
    if body.len() < 4 {
        return false;
    }
    body.windows(4)
        .any(|w| w == &TOKEN_MAGIC[..] || w == &TOKEN_MAGIC_AUTH[..])
}

/// The seal BYTES for a body: CRC32 over task (8 B) + opcode (4 B) +
/// payload data (24 B), little-endian.
///
/// The ONE place the seal is computed from parts, so the encoder, the
/// verifier and the decoder cannot drift apart. Every decoder stores
/// THESE bytes in the payload tail: the sealed wire carries them, the
/// authenticated wire derives them (it has a keyed tag instead of a
/// seal field).
#[inline]
#[must_use]
fn seal_bytes(task: u64, opcode: u32, payload: &[u8; TOKEN_PAYLOAD_LEN]) -> [u8; 4] {
    let mut body = [0u8; SEAL_SPAN];
    body[0..8].copy_from_slice(&task.to_le_bytes());
    body[8..12].copy_from_slice(&opcode.to_le_bytes());
    body[12..SEAL_SPAN].copy_from_slice(&payload[..TOKEN_DATA_LEN]);
    crc32_ieee(&body[..SEAL_SPAN]).to_le_bytes()
}

impl ProcessToken {
    /// Build from parts (worker side, no alloc).
    #[inline]
    #[must_use]
    pub const fn new(task: u64, opcode: u32, payload: [u8; TOKEN_PAYLOAD_LEN]) -> Self {
        Self {
            task,
            opcode,
            payload,
        }
    }

    /// Settle-clean marker for `task`: the drain clears its armed token only
    /// when this id matches the armed token's `task`.
    #[inline]
    #[must_use]
    pub const fn commit(task: u64) -> Self {
        Self {
            task,
            opcode: OP_COMMIT,
            payload: [0; 28],
        }
    }

    /// Ergonomic constructor for single-byte tag payload.
    #[inline]
    #[must_use]
    pub const fn simple(task: u64, opcode: u32, tag: u8) -> Self {
        let mut payload = [0u8; 28];
        payload[0] = tag;
        Self {
            task,
            opcode,
            payload,
        }
    }

    /// Ergonomic constructor for single-byte payload when task ID is stamped automatically by the node.
    #[inline]
    #[must_use]
    pub const fn tagged(opcode: u32, tag: u8) -> Self {
        Self::simple(0, opcode, tag)
    }

    /// The frame SEAL: CRC32 over the body up to (not including) the seal
    /// field — task (8 B) + opcode (4 B) + payload data (24 B).
    ///
    /// The encoder writes it into the payload tail; the scanner recomputes
    /// it and drops a frame that does not match. Compute it yourself when
    /// you hand-build a frame outside [`Self::to_bytes`].
    #[inline]
    #[must_use]
    pub fn seal(&self) -> u32 {
        u32::from_le_bytes(seal_bytes(self.task, self.opcode, &self.payload))
    }

    /// True when a 40 B body carries a matching seal.
    ///
    /// A ZERO seal field marks a LEGACY frame (an old child that predates
    /// the seal): it is accepted for compatibility and counted, because
    /// dropping it would silently lose the emergency rescue.
    #[inline]
    #[must_use]
    pub fn body_seal_ok(raw: &[u8; TOKEN_BODY_LEN]) -> bool {
        let want = u32::from_le_bytes([raw[36], raw[37], raw[38], raw[39]]);
        if want == 0 {
            return true; // legacy (unsealed) frame
        }
        crc32_ieee(&raw[..SEAL_SPAN]) == want
    }

    /// True when the 40 B body carries a matching seal AND is not a legacy
    /// (zero-seal) frame.
    #[inline]
    #[must_use]
    pub fn body_sealed(raw: &[u8; TOKEN_BODY_LEN]) -> bool {
        let want = u32::from_le_bytes([raw[36], raw[37], raw[38], raw[39]]);
        want != 0 && crc32_ieee(&raw[..SEAL_SPAN]) == want
    }

    /// Serialize to 44 wire bytes with "SNUB" sync magic + the frame seal
    /// (little-endian, no alloc).
    ///
    /// The seal overwrites `payload[TOKEN_CRC_OFFSET..]`: that tail is
    /// reserved, app data there does not reach the wire.
    #[inline]
    #[must_use]
    pub fn to_bytes(self) -> [u8; 44] {
        let mut out = [0u8; 44];
        out[0..4].copy_from_slice(&TOKEN_MAGIC);
        out[4..12].copy_from_slice(&self.task.to_le_bytes());
        out[12..16].copy_from_slice(&self.opcode.to_le_bytes());
        out[16..40].copy_from_slice(&self.payload[..TOKEN_DATA_LEN]);
        out[40..44].copy_from_slice(&self.seal().to_le_bytes());
        out
    }

    /// Serialize to the 48-byte AUTHENTICATED wire frame: the `SNUK`
    /// magic, the same body, and an 8-byte SipHash-2-4 tag over it.
    ///
    /// A frame whose tag does not verify is not a token: a producer that
    /// does not hold the key cannot write one. Use this wire when the
    /// channel is not isolated (a shared log pipe, an untrusted file, a
    /// third party that can write into the stream).
    ///
    /// The tag covers the body (task + opcode + payload data) — the magic
    /// is a constant and adds nothing.
    ///
    /// AUTHENTICITY, NOT FRESHNESS: the tag carries no nonce and no sequence,
    /// so a CAPTURED frame verifies again when it is replayed verbatim. The
    /// keyed wire stops a writer who does not hold the key; it cannot stop a
    /// reader of the pipe from re-sending a frame it captured. Freshness is
    /// the APP's channel discipline: keep the pipe private, and make the task
    /// id monotonic per lineage so a replayed frame names a settled
    /// transaction the app can recognise.
    #[inline]
    #[must_use]
    pub fn to_bytes_authenticated(self, key: &AuthKey) -> [u8; TOKEN_FRAME_AUTH_LEN] {
        let mut out = [0u8; TOKEN_FRAME_AUTH_LEN];
        out[0..4].copy_from_slice(&TOKEN_MAGIC_AUTH);
        out[4..12].copy_from_slice(&self.task.to_le_bytes());
        out[12..16].copy_from_slice(&self.opcode.to_le_bytes());
        out[16..40].copy_from_slice(&self.payload[..TOKEN_DATA_LEN]);
        let tag = key.tag(&out[4..40]);
        out[40..48].copy_from_slice(&tag);
        out
    }

    /// True when the 48-byte authenticated frame carries a matching tag.
    ///
    /// The comparison is CONSTANT TIME: a MAC must not leak how many
    /// leading bytes matched.
    #[inline]
    #[must_use]
    pub fn authenticated_tag_ok(raw: &[u8; TOKEN_FRAME_AUTH_LEN], key: &AuthKey) -> bool {
        let mut want = [0u8; 8];
        want.copy_from_slice(&raw[40..48]);
        crate::auth::ct_eq(&key.tag(&raw[4..40]), &want)
    }

    /// Parse an authenticated frame AND verify its tag.
    ///
    /// `None` when the tag does not match: the bytes are not a token.
    ///
    /// The payload TAIL carries the same frame seal as the sealed wire
    /// (see [`TOKEN_CRC_OFFSET`]): this wire has no seal field — it
    /// has a keyed tag — so the decoder computes the CRC32 over the same
    /// body bytes.
    #[inline]
    #[must_use]
    pub fn from_authenticated_bytes(
        raw: &[u8; TOKEN_FRAME_AUTH_LEN],
        key: &AuthKey,
    ) -> Option<Self> {
        if !Self::authenticated_tag_ok(raw, key) {
            return None;
        }
        let mut task = [0u8; 8];
        let mut opcode = [0u8; 4];
        let mut payload = [0u8; TOKEN_PAYLOAD_LEN];
        task.copy_from_slice(&raw[4..12]);
        opcode.copy_from_slice(&raw[12..16]);
        payload[..TOKEN_DATA_LEN].copy_from_slice(&raw[16..40]);
        let task = u64::from_le_bytes(task);
        let opcode = u32::from_le_bytes(opcode);
        // The tail is the seal on EVERY wire: this one carries no seal
        // field, so the decoder computes the same CRC32 over the same
        // body bytes.
        let seal = seal_bytes(task, opcode, &payload);
        payload[TOKEN_CRC_OFFSET..].copy_from_slice(&seal);
        Some(Self {
            task,
            opcode,
            payload,
        })
    }

    /// Parse 40 body wire bytes (excluding the 4-byte magic).
    ///
    /// Does NOT verify the seal: this is the raw parser. Use
    /// [`Self::from_body_bytes_verified`] when the bytes come off a wire.
    ///
    /// The payload TAIL is always the frame seal (see
    /// [`TOKEN_CRC_OFFSET`]): a sealed frame carries it on the wire, a LEGACY
    /// frame (no seal field) gets the computed one. The app owns
    /// `payload[..TOKEN_DATA_LEN]` on every path.
    #[inline]
    #[must_use]
    pub fn from_body_bytes(raw: &[u8; TOKEN_BODY_LEN]) -> Self {
        let mut task = [0u8; 8];
        let mut opcode = [0u8; 4];
        let mut payload = [0u8; TOKEN_PAYLOAD_LEN];
        task.copy_from_slice(&raw[0..8]);
        opcode.copy_from_slice(&raw[8..12]);
        payload.copy_from_slice(&raw[12..40]);
        let task = u64::from_le_bytes(task);
        let opcode = u32::from_le_bytes(opcode);
        let seal = seal_bytes(task, opcode, &payload);
        payload[TOKEN_CRC_OFFSET..].copy_from_slice(&seal);
        Self {
            task,
            opcode,
            payload,
        }
    }

    /// Parse the 40 body bytes of a token AND verify the frame seal.
    ///
    /// `None` when the seal does not match: the bytes are not a token.
    #[inline]
    #[must_use]
    pub fn from_body_bytes_verified(raw: &[u8; 40]) -> Option<Self> {
        if !Self::body_seal_ok(raw) {
            return None;
        }
        Some(Self::from_body_bytes(raw))
    }

    /// Parse the 40 body bytes of a token (the `SNUB` magic lives
    /// OUTSIDE the body; the seal sits at the body tail — see
    /// [`Self::to_bytes`] and
    /// [`Self::from_body_bytes`]).
    #[inline]
    #[must_use]
    pub fn from_bytes(raw: &[u8; 40]) -> Self {
        Self::from_body_bytes(raw)
    }
}

/// Incremental `SNUB` frame scanner: survives arbitrary chunk boundaries.
///
/// No alloc, no clock, no locks — the pure parse core behind
/// [`crate::supervisor::PipeDrain`]. Feed raw bytes from any source
/// (UART/DMA buffer, socket, pipe); every complete frame whose seal
/// verifies is delivered through `on_token`, garbage between frames is
/// skipped, and a torn partial frame stays buffered until its continuation
/// arrives (or is dropped by [`SnubScanner::reset`]).
///
/// Two wires, two magics: the SEALED wire ([`TOKEN_MAGIC`], a 40 B body
/// with a CRC32 seal) and the AUTHENTICATED wire ([`TOKEN_MAGIC_AUTH`], a
/// 44 B body with an 8-byte keyed tag). The magic alone says which body
/// follows.
///
/// A frame whose seal does NOT verify is dropped and counted
/// ([`SnubScanner::seal_failures`]): text that happens to carry the magic
/// is not a token. A frame with a ZERO seal field is a legacy frame from an
/// older child: it is accepted and counted separately
/// ([`SnubScanner::legacy_frames`]). A frame on the WRONG wire for this
/// scanner is dropped and counted apart ([`SnubScanner::auth_failures`]).
#[derive(Debug)]
pub struct SnubScanner {
    window: [u8; 4],
    body: [u8; TOKEN_BODY_AUTH_LEN],
    body_len: usize,
    /// Body length the current magic announced: 40 B (sealed wire) or
    /// 44 B (authenticated wire). The magic alone decides it.
    body_target: usize,
    in_body: bool,
    /// Frames dropped because their SEAL did not verify (a CRC mismatch
    /// on the CRC wire, a keyed-tag mismatch on the authenticated wire).
    seal_failures: u64,
    /// Frames dropped because they arrived on the WRONG WIRE for this
    /// scanner: an authenticated frame with no key configured, or a plain
    /// frame on a scanner that demands authentication.
    auth_failures: u64,
    legacy_frames: u64,
    mode: WireMode,
    /// The key for the AUTHENTICATED wire. Without it an authenticated
    /// frame is dropped: a frame nobody can verify is not a frame.
    key: Option<AuthKey>,
}

/// What one frame attempt concluded.
///
/// The scanner never GUESSES: a frame is a token, a frame failed its
/// seal, or a frame arrived on the wrong wire. The last verdict is the
/// one that matters for the stream — a failed frame must not swallow the
/// next real one.
enum FrameVerdict {
    /// A valid frame: the token to deliver.
    Token(ProcessToken),
    /// The seal or the keyed tag did not verify (a forgery or corruption).
    SealFailed,
    /// The frame arrived on the WRONG wire for this scanner.
    WireMismatch,
}

/// Which wire the producer speaks — learned from the FIRST frame.
///
/// One producer owns the pipe, so the first frame decides the wire
/// version for the whole stream: a sealed frame means the current wire
/// (a later zero-seal frame is garbage and is dropped), a zero-seal
/// frame means an OLDER child (its frames are accepted for
/// compatibility). The mode never flips back: a stray sealed frame in a
/// legacy stream must not start dropping the old child's rescue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WireMode {
    /// No frame yet.
    Unknown,
    /// The current sealed wire.
    Sealed,
    /// An older child: zero-seal frames are accepted.
    Legacy,
}

impl Default for SnubScanner {
    fn default() -> Self {
        Self {
            window: [0u8; 4],
            body: [0u8; TOKEN_BODY_AUTH_LEN],
            body_len: 0,
            body_target: TOKEN_BODY_LEN,
            in_body: false,
            seal_failures: 0,
            auth_failures: 0,
            legacy_frames: 0,
            mode: WireMode::Unknown,
            key: None,
        }
    }
}

impl SnubScanner {
    /// A scanner that DEMANDS the AUTHENTICATED wire.
    ///
    /// With a key, ONLY an authenticated frame (the `SNUK` magic) is a
    /// frame: its keyed tag must verify, or it is dropped and counted.
    /// A plain CRC-sealed frame is refused too — its CRC is public, so
    /// accepting it would hand the attacker back the exact hole the key
    /// closed. A keyed scanner and a keyed producer are ONE contract:
    /// the producer signs (`ProcessToken::to_bytes_authenticated`), the
    /// scanner verifies.
    ///
    /// Without a key the scanner speaks the plain wire, and an
    /// authenticated frame is dropped: a frame nobody can verify is not a
    /// frame.
    #[must_use]
    pub fn with_key(key: AuthKey) -> Self {
        Self {
            key: Some(key),
            ..Self::default()
        }
    }
}

impl SnubScanner {
    /// Consume a chunk, calling `on_token` for every complete, SEALED frame.
    /// Returns the number of frames delivered. A partial frame stays in
    /// the scanner until the next chunk (or is dropped at [`SnubScanner::reset`]).
    pub fn push<F: FnMut(ProcessToken)>(&mut self, mut chunk: &[u8], mut on_token: F) -> usize {
        let mut frames = 0;
        while !chunk.is_empty() {
            if self.in_body {
                let take = (self.body_target - self.body_len).min(chunk.len());
                self.body[self.body_len..self.body_len + take].copy_from_slice(&chunk[..take]);
                self.body_len += take;
                chunk = &chunk[take..];
                if self.body_len == self.body_target {
                    // The magic and the body are captured BEFORE the
                    // reset: a FAILED frame needs them to resynchronize
                    // (a false magic can swallow a real frame).
                    let magic = self.window;
                    let body = self.body;
                    let target = self.body_target;
                    // Reset BEFORE delivering: a panicking `on_token` caught
                    // upstream must not leave `body_len == target`, or the
                    // next push re-enters this branch with `take == 0` and
                    // delivers the same frame twice.
                    self.reset();
                    match self.classify(&magic, &body[..target], target) {
                        FrameVerdict::Token(token) => {
                            frames += 1;
                            on_token(token);
                        }
                        FrameVerdict::SealFailed => {
                            self.seal_failures = self.seal_failures.saturating_add(1);
                            frames += self.resync(&magic, &body, target, &mut on_token);
                        }
                        FrameVerdict::WireMismatch => {
                            self.auth_failures = self.auth_failures.saturating_add(1);
                            frames += self.resync(&magic, &body, target, &mut on_token);
                        }
                    }
                }
            } else {
                self.window[0] = self.window[1];
                self.window[1] = self.window[2];
                self.window[2] = self.window[3];
                self.window[3] = chunk[0];
                chunk = &chunk[1..];
                if self.window == TOKEN_MAGIC {
                    self.in_body = true;
                    self.body_target = TOKEN_BODY_LEN;
                    self.body_len = 0;
                } else if self.window == TOKEN_MAGIC_AUTH {
                    self.in_body = true;
                    self.body_target = TOKEN_BODY_AUTH_LEN;
                    self.body_len = 0;
                }
            }
        }
        frames
    }

    /// What one frame attempt concluded.
    ///
    /// The scanner never GUESSES: a frame is a token, a frame failed its
    /// seal, or a frame arrived on the wrong wire. The last verdict is
    /// the one that matters for the stream — a failed frame must not
    /// swallow the next real one.
    fn classify(&mut self, magic: &[u8; 4], body: &[u8], target: usize) -> FrameVerdict {
        if target == TOKEN_BODY_AUTH_LEN {
            // The AUTHENTICATED wire: the keyed tag decides. The body
            // arrives WITHOUT the magic, so the frame is reassembled here
            // before the tag is checked.
            let mut raw = [0u8; TOKEN_FRAME_AUTH_LEN];
            raw[0..4].copy_from_slice(magic);
            raw[4..].copy_from_slice(body);
            match self.key {
                Some(key) if ProcessToken::authenticated_tag_ok(&raw, &key) => {
                    // The stream speaks a CURRENT wire: a later zero-seal
                    // frame is garbage, not legacy.
                    self.mode = WireMode::Sealed;
                    match ProcessToken::from_authenticated_bytes(&raw, &key) {
                        Some(token) => FrameVerdict::Token(token),
                        None => FrameVerdict::SealFailed,
                    }
                }
                // The key is present and the tag does not match: a
                // FORGERY, not a corruption.
                Some(_) => FrameVerdict::SealFailed,
                // No key: nobody can verify this frame.
                None => FrameVerdict::WireMismatch,
            }
        } else if self.key.is_some() {
            // A PLAIN frame on a scanner that demands authentication: the
            // CRC is public, so this frame could have been written by
            // anyone. Refused, and counted separately — the app must know
            // that its producer speaks the wrong wire.
            FrameVerdict::WireMismatch
        } else {
            // The SEALED wire: the CRC seal decides.
            let mut raw40 = [0u8; TOKEN_BODY_LEN];
            raw40.copy_from_slice(&body[..TOKEN_BODY_LEN]);
            let want = u32::from_le_bytes([raw40[36], raw40[37], raw40[38], raw40[39]]);
            if want == 0 {
                // A zero seal marks a LEGACY frame CANDIDATE (an older
                // child that predates the seal). It is accepted only
                // while the stream speaks the legacy wire: once a sealed
                // frame proved the producer is current, a zero-seal frame
                // is garbage (a snapshot frame sharing the pipe, say) and
                // is dropped.
                //
                // AND only when the body carries NO frame magic: a real
                // legacy frame is task + opcode + payload, never a magic.
                // A magic in the body means the magic we matched was
                // FALSE (text that happened to align), and the real frame
                // behind it must not be swallowed -- the candidate is
                // refused and the scanner resynchronizes on the inner
                // magic instead of arming a garbage token.
                if body_carries_magic(&body[..TOKEN_BODY_LEN]) {
                    return FrameVerdict::SealFailed;
                }
                match self.mode {
                    WireMode::Sealed => return FrameVerdict::SealFailed,
                    WireMode::Unknown => self.mode = WireMode::Legacy,
                    WireMode::Legacy => {}
                }
                self.legacy_frames = self.legacy_frames.saturating_add(1);
                FrameVerdict::Token(ProcessToken::from_body_bytes(&raw40))
            } else if !ProcessToken::body_seal_ok(&raw40) {
                // Not a token: a log line, a snapshot frame, or corruption.
                FrameVerdict::SealFailed
            } else {
                if self.mode == WireMode::Unknown {
                    self.mode = WireMode::Sealed;
                }
                FrameVerdict::Token(ProcessToken::from_body_bytes(&raw40))
            }
        }
    }

    /// RESYNC after a FAILED frame.
    ///
    /// A false magic can swallow a REAL frame: the scanner reads a fixed
    /// number of bytes after the magic, so a genuine frame whose own
    /// magic sat inside those bytes is consumed and thrown away. That is
    /// a denial of service on the channel — one line of garbage costs
    /// the supervisor a real transaction.
    ///
    /// The fix is to look for the NEXT magic INSIDE the bytes we
    /// consumed, starting ONE BYTE after the false one, and resume from
    /// there:
    ///
    /// * a candidate frame whose body is not complete yet keeps the body
    ///   bytes we already hold and reads the rest from the stream;
    /// * a candidate frame of the OTHER wire that fits WHOLE inside the
    ///   consumed bytes is verified right here.
    ///
    /// Shifting by ONE byte (not by a whole frame) is what makes this
    /// safe: the scanner can never loop on the same magic, and a second
    /// magic inside the same body is found too.
    fn resync<F: FnMut(ProcessToken)>(
        &mut self,
        magic: &[u8; 4],
        body: &[u8; TOKEN_BODY_AUTH_LEN],
        target: usize,
        on_token: &mut F,
    ) -> usize {
        let limit = 4 + target;
        let mut consumed = [0u8; 4 + TOKEN_BODY_AUTH_LEN];
        consumed[..4].copy_from_slice(magic);
        consumed[4..limit].copy_from_slice(&body[..target]);

        let mut frames = 0usize;
        let mut offset = 1usize;
        while offset + 4 <= limit {
            let mut candidate = [0u8; 4];
            candidate.copy_from_slice(&consumed[offset..offset + 4]);
            let next_target = if candidate == TOKEN_MAGIC {
                TOKEN_BODY_LEN
            } else if candidate == TOKEN_MAGIC_AUTH {
                TOKEN_BODY_AUTH_LEN
            } else {
                offset += 1;
                continue;
            };
            // The body bytes of that candidate we already hold.
            let have = limit - (offset + 4);
            if have >= next_target {
                // The WHOLE candidate frame is inside the bytes we
                // consumed (only a frame of the OTHER wire can fit
                // whole): verify it right here.
                let verdict = self.classify(
                    &candidate,
                    &consumed[offset + 4..offset + 4 + next_target],
                    next_target,
                );
                match verdict {
                    FrameVerdict::Token(token) => {
                        frames += 1;
                        on_token(token);
                        // The bytes AFTER that frame live in the window
                        // too: seed the magic window with them, so the
                        // stream's next byte completes the next frame.
                        self.seed_window(&consumed[..limit]);
                        return frames;
                    }
                    FrameVerdict::SealFailed => {
                        self.seal_failures = self.seal_failures.saturating_add(1);
                        offset += 1;
                    }
                    FrameVerdict::WireMismatch => {
                        self.auth_failures = self.auth_failures.saturating_add(1);
                        offset += 1;
                    }
                }
                continue;
            }
            // INCOMPLETE: keep the body bytes we already have and read
            // the rest from the stream.
            self.body[..have].copy_from_slice(&consumed[offset + 4..limit]);
            self.body_len = have;
            self.body_target = next_target;
            self.in_body = true;
            // The window must NAME the candidate: when the body
            // completes, the frame is classified BY ITS MAGIC (the
            // authenticated wire rebuilds the whole frame from it).
            self.window = candidate;
            return frames;
        }
        // NO candidate inside the consumed bytes: keep the shift
        // register, so a magic that STRADDLES the boundary (three bytes
        // at the end of the failed frame, one from the next chunk) is
        // still seen. A cleared window would lose that frame.
        self.seed_window(&consumed[..limit]);
        frames
    }

    /// Re-arm the magic scan from the LAST bytes we consumed.
    ///
    /// The window is a shift register: it holds the last four bytes
    /// seen, so the stream's next byte slides them into place and a
    /// magic that STRADDLES the boundary (three bytes at the end of the
    /// failed frame, one from the next chunk) is still found. A cleared
    /// window would lose that frame.
    ///
    /// A magic that ENDS exactly at the boundary was consumed as part
    /// of the failed frame and never reached the shift register: it is
    /// detected here, or it is lost.
    fn seed_window(&mut self, consumed: &[u8]) {
        let n = consumed.len().min(4);
        self.window = [0u8; 4];
        self.window[4 - n..].copy_from_slice(&consumed[consumed.len() - n..]);
        if self.window == TOKEN_MAGIC {
            self.in_body = true;
            self.body_target = TOKEN_BODY_LEN;
            self.body_len = 0;
        } else if self.window == TOKEN_MAGIC_AUTH {
            self.in_body = true;
            self.body_target = TOKEN_BODY_AUTH_LEN;
            self.body_len = 0;
        }
    }

    /// Frames dropped because their seal did not verify.
    ///
    /// A non-zero count on a healthy worker means something wrote
    /// non-token bytes into the token pipe (a log line carrying the magic,
    /// a snapshot frame, a partial write) or a frame arrived whose keyed
    /// tag did not match. It is telemetry, not a failure: the dropped
    /// frame never armed anything.
    #[inline]
    #[must_use]
    pub fn seal_failures(&self) -> u64 {
        self.seal_failures
    }

    /// Frames dropped because they arrived on the WRONG WIRE.
    ///
    /// A keyed scanner counts every plain CRC frame here: its producer
    /// speaks the unauthenticated wire, so the key is not doing its job.
    /// A keyless scanner counts every authenticated frame here: nobody
    /// could verify it. Either way the frame never armed anything — the
    /// counter says the WIRES disagree, which is a configuration fault
    /// the app can see and fix.
    #[inline]
    #[must_use]
    pub fn auth_failures(&self) -> u64 {
        self.auth_failures
    }

    /// Legacy (zero-seal) frames accepted for backward compatibility.
    ///
    /// Non-zero means an OLD child is on the pipe: its frames carry no
    /// seal, so they are trusted without integrity.
    #[inline]
    #[must_use]
    pub fn legacy_frames(&self) -> u64 {
        self.legacy_frames
    }

    /// Drop any partial frame and re-arm the magic scan.
    pub fn reset(&mut self) {
        self.window = [0u8; 4];
        self.body = [0u8; TOKEN_BODY_AUTH_LEN];
        self.body_len = 0;
        self.in_body = false;
    }
}
