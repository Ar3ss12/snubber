//! Node identity: a compile-time label or an `alloc`-shared dynamic one.
//!
//! [`NodeName::Static`] is the zero-allocation default that every existing
//! call site produces from a `&'static str`. [`NodeName::Owned`] carries an
//! `Arc<str>` for nodes named at runtime (per-tenant shards, PID-suffixed
//! workers, test fixtures). Cloning is one atomic increment on the owned
//! arm and a plain fat-pointer copy on the static arm.
//!
//! Hot telemetry frames (`SnapshotV1`, `FlightSlot`, `Anomaly`, wire
//! headers) stay `Copy` and `&'static str`; only the cold identity carried
//! by [`FaultRecord`](crate::FaultRecord) and
//! [`SnubberNode::name`](crate::SnubberNode::name) is dynamic.

use core::fmt;
use core::hash::{Hash, Hasher};

#[cfg(all(feature = "alloc", target_has_atomic = "ptr"))]
use alloc::sync::Arc;

/// Stable node identity: static literal or shared owned string.
#[derive(Clone)]
pub enum NodeName {
    /// Compile-time literal — no allocation, `Copy`-like clone.
    Static(&'static str),
    /// Runtime name shared through `Arc<str>`; available where the target
    /// has pointer-width atomics.
    #[cfg(all(feature = "alloc", target_has_atomic = "ptr"))]
    Owned(Arc<str>),
}

impl NodeName {
    /// Borrows the label.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Static(s) => s,
            #[cfg(all(feature = "alloc", target_has_atomic = "ptr"))]
            Self::Owned(s) => s,
        }
    }

    /// `true` if the label is a `&'static str` (no allocation).
    #[must_use]
    pub fn is_static(&self) -> bool {
        matches!(self, Self::Static(_))
    }

    /// Static label when this name was built from a literal.
    ///
    /// `Copy` telemetry frames (metrics, anomaly verdicts) are `core`-only
    /// and keep `&'static str`; use this accessor to export into them and
    /// pick an explicit fallback for owned names.
    #[must_use]
    pub fn as_static(&self) -> Option<&'static str> {
        match self {
            Self::Static(s) => Some(s),
            #[cfg(all(feature = "alloc", target_has_atomic = "ptr"))]
            Self::Owned(_) => None,
        }
    }

    /// Wraps a runtime string in the shared owned arm.
    #[cfg(all(feature = "alloc", target_has_atomic = "ptr"))]
    #[must_use]
    pub fn owned(name: impl Into<Arc<str>>) -> Self {
        Self::Owned(name.into())
    }

    /// The INLINE label of this name (the name itself, not a marker).
    ///
    /// `Copy`, `core`-only, allocation-free: it copies at most 23 bytes
    /// and hashes the rest. This is what the telemetry frames carry, so a
    /// runtime-named node stays visible in the anomaly rows, the metric
    /// export and the post-mortem dump.
    #[must_use]
    pub fn label(&self) -> NodeLabel {
        NodeLabel::new(self.as_str())
    }
}

impl Default for NodeName {
    #[inline]
    fn default() -> Self {
        Self::Static("")
    }
}

impl From<&'static str> for NodeName {
    #[inline]
    fn from(name: &'static str) -> Self {
        Self::Static(name)
    }
}

#[cfg(all(feature = "alloc", target_has_atomic = "ptr"))]
impl From<alloc::string::String> for NodeName {
    #[inline]
    fn from(name: alloc::string::String) -> Self {
        Self::Owned(Arc::from(name))
    }
}

#[cfg(all(feature = "alloc", target_has_atomic = "ptr"))]
impl From<Arc<str>> for NodeName {
    #[inline]
    fn from(name: Arc<str>) -> Self {
        Self::Owned(name)
    }
}

impl fmt::Display for NodeName {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Debug for NodeName {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Same shape as `&str`'s Debug: `"super/worker"`.
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl PartialEq for NodeName {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for NodeName {}

impl Hash for NodeName {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

impl PartialEq<str> for NodeName {
    #[inline]
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for NodeName {
    #[inline]
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<NodeName> for str {
    #[inline]
    fn eq(&self, other: &NodeName) -> bool {
        self == other.as_str()
    }
}

impl PartialEq<NodeName> for &str {
    #[inline]
    fn eq(&self, other: &NodeName) -> bool {
        *self == other.as_str()
    }
}

/// Bytes of the node name carried inline in a [`NodeLabel`].
///
/// 23 bytes + a 1-byte length + an 8-byte hash = the 32 bytes the 512 B
/// snapshot frame had free. The name is READABLE in the frame, not a
/// marker: `"shard-17"` is right there in the dump.
pub const NODE_LABEL_PREFIX: usize = 23;

/// FNV-1a 64-bit offset basis.
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
/// FNV-1a 64-bit prime.
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// FNV-1a over the FULL name: two 50-character names that share a 23-byte
/// prefix still get different hashes.
#[must_use]
pub fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash = FNV_OFFSET;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

/// A `Copy` node label that carries the NAME ITSELF.
///
/// The telemetry frames used to carry `&'static str` and exported the
/// marker `<owned>` for a runtime-named node. That made Layer 5 blind at
/// the exact moment it matters: 32 shards produced 32 identical anomaly
/// rows (`[DIAG 0x8FA3 <owned> bulkhead_starvation 92%]`), the metric
/// export collapsed them into one series, and a post-mortem dump lost the
/// link to the shard that died.
///
/// The label is INLINE instead: the first [`NODE_LABEL_PREFIX`] bytes of
/// the name (readable with the eyes) plus a 64-bit FNV-1a hash of the
/// FULL name, so a truncated name is still unambiguous.
///
/// 32 bytes, `Copy`, `core`-only, no allocation: it fits the 512 B
/// snapshot frame without changing the frame size.
///
/// ```rust
/// use snubber::NodeLabel;
///
/// let label = NodeLabel::new("shard-17");
/// assert_eq!(label.as_str(), "shard-17");
/// assert!(!label.is_truncated());
/// ```
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct NodeLabel {
    /// Valid bytes in `prefix`.
    len: u8,
    /// The first bytes of the name (UTF-8, cut on a char boundary).
    prefix: [u8; NODE_LABEL_PREFIX],
    /// FNV-1a 64 of the FULL name.
    hash: u64,
}

impl NodeLabel {
    /// Labels a node by name.
    ///
    /// Names longer than [`NODE_LABEL_PREFIX`] bytes are cut on a char
    /// boundary; the hash still covers the whole name.
    #[must_use]
    pub fn new(name: &str) -> Self {
        let bytes = name.as_bytes();
        let mut len = bytes.len().min(NODE_LABEL_PREFIX);
        while len > 0 && !name.is_char_boundary(len) {
            len -= 1;
        }
        let mut prefix = [0u8; NODE_LABEL_PREFIX];
        prefix[..len].copy_from_slice(&bytes[..len]);
        Self {
            len: len as u8,
            prefix,
            hash: fnv1a_64(bytes),
        }
    }

    /// The visible bytes of the name (the prefix).
    ///
    /// Always valid UTF-8 (it was cut on a char boundary).
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.prefix[..usize::from(self.len)]
    }

    /// The visible part of the name.
    ///
    /// Always valid UTF-8 (it was cut on a char boundary).
    #[must_use]
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.prefix[..usize::from(self.len)]).unwrap_or("")
    }

    /// `true` when the name did NOT fit in the visible prefix.
    #[must_use]
    pub fn is_truncated(&self) -> bool {
        fnv1a_64(&self.prefix[..usize::from(self.len)]) != self.hash
    }

    /// Length of the visible name in bytes.
    #[must_use]
    pub fn prefix_len(&self) -> u8 {
        self.len
    }

    /// The raw prefix bytes (the wire form of the visible name).
    #[must_use]
    pub(crate) fn prefix(&self) -> &[u8; NODE_LABEL_PREFIX] {
        &self.prefix
    }

    /// Rebuilds a label from its wire bytes (the snapshot codec).
    #[must_use]
    pub(crate) fn from_raw(len: u8, prefix: [u8; NODE_LABEL_PREFIX], hash: u64) -> Self {
        Self { len, prefix, hash }
    }

    /// FNV-1a 64 of the FULL name.
    #[must_use]
    pub fn hash(&self) -> u64 {
        self.hash
    }

    /// `true` when both labels name the same node.
    ///
    /// Compares the FULL-name hash, not the visible prefix: two names that
    /// share a prefix are different nodes.
    #[must_use]
    pub fn same_name(&self, other: &Self) -> bool {
        self.hash == other.hash
    }
}

impl Default for NodeLabel {
    #[inline]
    fn default() -> Self {
        Self::new("")
    }
}

impl From<&str> for NodeLabel {
    #[inline]
    fn from(name: &str) -> Self {
        Self::new(name)
    }
}

impl fmt::Display for NodeLabel {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Debug for NodeLabel {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_truncated() {
            write!(f, "{}#{:016x}", self.as_str(), self.hash)
        } else {
            write!(f, "{}", self.as_str())
        }
    }
}
