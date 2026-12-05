//! `inf-fabric` limits: one `const` per bound, with its unit, its owner and
//! what a caller observes when it is crossed (INFINITY_STYLE "Put a limit
//! on everything").

/// Requested bytes one retained-ring allocation may take (ADR-0157 D1):
/// 65,536, for the slot block and for the shared header block alike. Owner:
/// the retained ring's admission, which reads both layouts before it
/// allocates anything. Crossing: a payload whose slot block or header is
/// larger is refused with `RingLayoutRefused`, before any allocation or
/// endpoint exists; the bound never truncates a path or a reply.
pub const RETAINED_RING_BACKING_BYTES_MAX: usize = 65_536;

/// Bytes an `Apply` or `ApplyNs` frame adds to its arguments' encoded
/// bytes, at most (ADR-0212 D7): the frame header (8), the token (8), the
/// slot (2), the command byte (1), the namespace id (4) and the argument
/// count's varint at `MAX_APPLY_ARGS` (2). Owner: the codec, whose
/// `encoded_len` the plane charges a request's pair account with. Crossing:
/// none; it is a term of the plane's frame bound, `Fmax`, which adds it to
/// the largest argument bytes a client or a program sends.
pub const APPLY_FRAME_OVERHEAD_BYTES_MAX: usize = 8 + 8 + 2 + 1 + 4 + 2;
