//! Representation limits owned by the RESP decoder and the reply writer.

use crate::writer::REPLY_BLOCK_BYTES;

/// Bytes addressed by one argv frame's u32 offsets. Larger declarations
/// return `WireError::FrameTooLong` before any payload is buffered.
pub const ARGV_FRAME_BYTES_MAX: usize = u32::MAX as usize;

/// Entries represented by one argv's u32 count. Larger declarations
/// return `WireError::TooManyArgs` before any argv storage grows.
pub const ARGV_ENTRIES_MAX: usize = u32::MAX as usize;

/// Bytes a patched bulk's reserved length header can shrink by when it is
/// patched: the reserve is `PATCHED_DIGITS` digits and a length needs at
/// least one. A reply account that bounds a patched bulk while its payload
/// is still being written lets the payload run this far past the account,
/// then checks the patched frame; a frame over the account is rolled back
/// and refused (ADR-0099 A1).
pub const PATCHED_HEADER_SLACK_BYTES: usize = crate::writer::PATCHED_DIGITS - 1;

/// The longest frame one `f64` reply takes: the RESP2 bulk
/// `$336\r\n<336 bytes>\r\n` (344 B; the RESP3 `,<336 bytes>\r\n` is
/// 339 B), with 336 the longest `Display` of an `f64`. A reply account that
/// must admit a double before its value exists reserves this much; no
/// double reply writes more (ADR-0099 A1).
pub const DOUBLE_REPLY_BYTES_MAX: usize = {
    let display = crate::writer::F64_DISPLAY_MAX;
    let resp2 = 1 + decimal_digits(display) + 2 + display + 2;
    let resp3 = 1 + display + 2;
    if resp2 > resp3 { resp2 } else { resp3 }
};

const _: () = assert!(DOUBLE_REPLY_BYTES_MAX == 344, "the widest double frame is 344 bytes");

/// Bytes of the longest text a row that may stream writes whole: its bulk
/// form, `$65526\r\n<text>\r\n`, is one [`REPLY_BLOCK_BYTES`], which is one
/// reply chunk. Unit: text bytes. Owner: `InlineText::of`. Crossing: the
/// text has no inline form, and its reply streams (ADR-0249 D1). A row reads
/// its string under this bound and not under the chunk: a text between the
/// two would be counted as served, and then stream.
pub const INLINE_TEXT_BYTES_MAX: usize =
    REPLY_BLOCK_BYTES - (1 + decimal_digits(REPLY_BLOCK_BYTES) + 2 + 2);

const _: () = {
    let longest = INLINE_TEXT_BYTES_MAX;
    let bulk = 1 + decimal_digits(longest) + 2 + longest + 2;
    assert!(bulk == REPLY_BLOCK_BYTES, "the longest inline text's bulk fills a block");
};

/// Sub-rows one row of the command table may declare, so a sub-row lookup
/// compares at most this many names. A row with more fails the build.
pub const SUB_ROWS_MAX: usize = 16;

/// Bytes of a sub-row's name, the longest container word the legacy
/// registry answers (`SET-ACTIVE-EXPIRE`). A longer one fails the build; a
/// longer `argv[1]` names no sub-row, by its length, before any byte is
/// read (ADR-0143 A2.2).
pub const SUB_NAME_LEN_MAX: usize = 17;

/// Client bytes one unknown-subcommand reply repeats: the word's first
/// bytes, as Redis bounds them. The rest of the word is not repeated
/// (ADR-0143 A2.2).
pub const ECHO_BYTES_MAX: usize = 128;

/// Decimal digits of `value`: the width of a RESP length header.
const fn decimal_digits(mut value: usize) -> usize {
    let mut digits = 1;
    while value >= 10 {
        value /= 10;
        digits += 1;
    }
    digits
}
