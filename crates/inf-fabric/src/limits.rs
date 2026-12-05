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

/// Progress requests in flight per directed pair that a mesh reserves at
/// least, apart from its data credits (ADR-0212 D3): 1. Owner:
/// [`crate::MeshConfig::has_reply_headroom`], which refuses a mesh with
/// fewer. Crossing: none at run time; a mesh below it fails the ring check
/// at construction, so a stream's Next or Cancel always has a credit that
/// no data op can hold.
pub const PROGRESS_CREDITS_PER_RING: u32 = 1;

/// Slots of a directed ring in [`crate::MeshConfig::default`]: 1,024, a
/// power of two. Owner: the default mesh, whose data credits are derived
/// from it and [`PROGRESS_CREDITS_PER_RING`], never written as a literal
/// (ADR-0212 D3). Crossing: none; a configured mesh names its own ring.
pub const DEFAULT_RING_CAPACITY: usize = 1024;
