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

/// Encoded reply bytes one stream chunk carries at most, and the largest
/// reply that travels inline (ADR-0212 D3): 65,536. Owner: the codec, which
/// refuses a larger chunk at decode and cannot build one to encode, and the
/// server's producers, which yield before passing it. Crossing: a larger
/// reply streams in chunks; no reply is refused for its size here.
pub const REPLY_CHUNK_BYTES_MAX: usize = 65_536;

/// Records one index entry denotes at most, an alias group's view (the
/// store's `IDX_ALIAS_GROUP_MAX`, const-asserted equal where both are
/// seen): a count leg's reply matching more than this many an examined
/// entry is refused by its reader, since no leg counts them.
pub const COUNT_ENTRY_MEMBERS_MAX: u32 = 8;

/// Bytes of a query leg's page head the step writer's gap may hold: a head
/// is inside its reply, and a reply travels inline at most one chunk. Owner:
/// the page writer, whose `begin` asserts its gap under it, so the gap's end
/// cannot saturate. Crossing: none; a caller's head bound is under it.
pub const PAGE_HEAD_BYTES_MAX: usize = REPLY_CHUNK_BYTES_MAX;

/// Bytes of a `.SCAN` leg's reply before its items (ADR-0237 A2.3): its end
/// (1), an in-group `next` (1 + 8 + 8 + 8 + 4 + 1) and its item count's
/// varint (at most 5 for a `u32`). Owner: the scan reply's writer, whose
/// gap it is, and its reader. Crossing: none; a term, held under the leg
/// header's bound where the leg writer sizes its frame.
pub const SCAN_REPLY_HEAD_BYTES_MAX: usize = 1 + (1 + 8 + 8 + 8 + 4 + 1) + 5;
const _: () = assert!(SCAN_REPLY_HEAD_BYTES_MAX == 36, "A2.3's head");
const _: () = assert!(SCAN_REPLY_HEAD_BYTES_MAX <= PAGE_HEAD_BYTES_MAX, "a gap the writer admits");

/// Bytes a `StreamResult` frame's payload adds before its chunk's bytes
/// (ADR-0212 D3, D4): the progress token (8), the stream (16), the sequence
/// (8), the result (1), `last` (1) and the length (4). Owner: the codec,
/// whose encoder writes exactly these. Crossing: none; a term of the frame
/// relation below.
pub const STREAM_RESULT_HEADER_BYTES: usize = 8 + 16 + 8 + 1 + 1 + 4;

/// Payload bytes one fabric frame carries at most: the header's `len`
/// field's width, `u32::MAX`. Owner: the codec, which reads `len` as a
/// `u32` and refuses to encode a longer payload. Crossing: an encoder past
/// it is a programming error; a decoder cannot be offered one.
pub const FABRIC_FRAME_PAYLOAD_BYTES_MAX: usize = u32::MAX as usize;

// A chunk and its header fit one frame (ADR-0212 D3).
const _: () = assert!(
    REPLY_CHUNK_BYTES_MAX + STREAM_RESULT_HEADER_BYTES <= FABRIC_FRAME_PAYLOAD_BYTES_MAX,
    "a reply chunk and its header fit one fabric frame"
);
