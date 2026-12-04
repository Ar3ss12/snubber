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
//! ([`SnubScanner::crc_failures`]). Without the seal, a plain log line
//! (or a 512 B snapshot frame) sharing the pipe could arm a garbage
//! emergency token; with it, only a real frame survives.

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
pub const TOKEN_DATA_LEN: usize = 24;

/// Offset of the frame seal inside the payload (== [`TOKEN_DATA_LEN`]).
pub const TOKEN_CRC_OFFSET: usize = TOKEN_DATA_LEN;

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
    /// (`payload[TOKEN_CRC_OFFSET..]`) is the frame seal: the encoder
    /// writes it, the scanner verifies it.
    pub payload: [u8; TOKEN_PAYLOAD_LEN],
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

/// Cold snapshot marker: worker flushed a 512 B `SnapshotV1` out of band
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
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            if crc & 1 == 1 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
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
        let mut body = [0u8; TOKEN_BODY_LEN];
        body[0..8].copy_from_slice(&self.task.to_le_bytes());
        body[8..12].copy_from_slice(&self.opcode.to_le_bytes());
        body[12..SEAL_SPAN].copy_from_slice(&self.payload[..TOKEN_DATA_LEN]);
        crc32_ieee(&body[..SEAL_SPAN])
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

    /// Parse 40 body wire bytes (excluding the 4-byte magic).
    ///
    /// Does NOT verify the seal: this is the raw parser. Use
    /// [`Self::from_body_bytes_verified`] when the bytes come off a wire.
    #[inline]
    #[must_use]
    pub fn from_body_bytes(raw: &[u8; 40]) -> Self {
        let mut task = [0u8; 8];
        let mut opcode = [0u8; 4];
        let mut payload = [0u8; 28];
        task.copy_from_slice(&raw[0..8]);
        opcode.copy_from_slice(&raw[8..12]);
        payload.copy_from_slice(&raw[12..40]);
        Self {
            task: u64::from_le_bytes(task),
            opcode: u32::from_le_bytes(opcode),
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

    /// Parse the 40 body bytes of a token (the `SNUB` magic and the seal
    /// live outside the body — see [`Self::to_bytes`] and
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
/// (UART/DMA buffer, socket, pipe); every complete 44 B frame whose SEAL
/// verifies is delivered through `on_token`, garbage between frames is
/// skipped, and a torn partial frame stays buffered until its continuation
/// arrives (or is dropped by [`SnubScanner::reset`]).
///
/// A frame whose seal does NOT verify is dropped and counted
/// ([`SnubScanner::crc_failures`]): text that happens to carry the magic
/// is not a token. A frame with a ZERO seal field is a legacy frame from an
/// older child: it is accepted and counted separately
/// ([`SnubScanner::legacy_frames`]).
#[derive(Debug)]
pub struct SnubScanner {
    window: [u8; 4],
    body: [u8; 40],
    body_len: usize,
    in_body: bool,
    crc_failures: u64,
    legacy_frames: u64,
    mode: WireMode,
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
            body: [0u8; 40],
            body_len: 0,
            in_body: false,
            crc_failures: 0,
            legacy_frames: 0,
            mode: WireMode::Unknown,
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
                let take = (40 - self.body_len).min(chunk.len());
                self.body[self.body_len..self.body_len + take].copy_from_slice(&chunk[..take]);
                self.body_len += take;
                chunk = &chunk[take..];
                if self.body_len == 40 {
                    let body = self.body;
                    // Reset BEFORE delivering: a panicking `on_token` caught
                    // upstream must not leave `body_len == 40`, or the next
                    // push re-enters this branch with `take == 0` and
                    // delivers the same frame twice.
                    self.reset();
                    let want = u32::from_le_bytes([body[36], body[37], body[38], body[39]]);
                    if want == 0 {
                        // A zero seal marks a LEGACY frame (an older child
                        // that predates the seal). It is accepted only
                        // while the stream speaks the legacy wire: once a
                        // sealed frame proved the producer is current, a
                        // zero-seal frame is garbage (a snapshot frame
                        // sharing the pipe, say) and is dropped.
                        match self.mode {
                            WireMode::Sealed => {
                                self.crc_failures = self.crc_failures.saturating_add(1);
                                continue;
                            }
                            WireMode::Unknown => self.mode = WireMode::Legacy,
                            WireMode::Legacy => {}
                        }
                        self.legacy_frames = self.legacy_frames.saturating_add(1);
                    } else if !ProcessToken::body_seal_ok(&body) {
                        // Not a token: a log line, a snapshot frame, or
                        // corruption. Dropped and counted — never armed.
                        self.crc_failures = self.crc_failures.saturating_add(1);
                        continue;
                    } else if self.mode == WireMode::Unknown {
                        self.mode = WireMode::Sealed;
                    }
                    let token = ProcessToken::from_body_bytes(&body);
                    frames += 1;
                    on_token(token);
                }
            } else {
                self.window[0] = self.window[1];
                self.window[1] = self.window[2];
                self.window[2] = self.window[3];
                self.window[3] = chunk[0];
                chunk = &chunk[1..];
                if self.window == TOKEN_MAGIC {
                    self.in_body = true;
                    self.body_len = 0;
                }
            }
        }
        frames
    }

    /// Frames dropped because the seal did not verify.
    ///
    /// A non-zero count on a healthy worker means something wrote
    /// non-token bytes into the token pipe (a log line carrying the magic,
    /// a snapshot frame, a partial write). It is telemetry, not a failure:
    /// the dropped frame never armed anything.
    #[inline]
    #[must_use]
    pub fn crc_failures(&self) -> u64 {
        self.crc_failures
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
        self.body = [0u8; 40];
        self.body_len = 0;
        self.in_body = false;
    }
}
