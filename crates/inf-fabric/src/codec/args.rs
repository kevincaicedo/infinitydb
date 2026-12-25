//! An op's arguments, borrowed from where they lie (ADR-0120 A1): the sender's
//! slices, or a frame the decoder checked whole. The one constructor of a
//! frame's view is this module's, [`Reader::apply_args`] its one door.
// ADR-0144 D2/D3: a decoder scope; docs/lint-scopes.tsv names its tier per lint family.
#![cfg_attr(
    not(test),
    deny(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_possible_wrap,
        clippy::arithmetic_side_effects
    )
)]

use core::fmt;

#[cfg(doc)]
use super::Op;
use super::{CodecError, MAX_APPLY_ARGS, Reader};

/// Argument slices an [`ArgvTable`] holds in place — the allocation-free
/// width every plane-composed program and every client command up to
/// this width rides (ADR-0120 A1).
pub const MAX_INLINE_APPLY_ARGS: usize = 16;

/// The arguments of an [`Op::Apply`] / [`Op::ApplyNs`], at most
/// [`MAX_APPLY_ARGS`], borrowed from where they lie (ADR-0120 A1): the
/// sender's own slices, or the bytes of a frame whose every length the decoder
/// checked. A view of a few words: an op is copied with no slice of its own,
/// and nothing is allocated at any width. A handler that needs the arguments
/// side by side lays them in an [`ArgvTable`].
#[derive(Clone, Copy)]
pub struct ApplyArgs<'a> {
    at: ArgsAt<'a>,
}

#[derive(Clone, Copy)]
enum ArgsAt<'a> {
    Slices(&'a [&'a [u8]]),
    Frame(CheckedArgs<'a>),
}

/// `count` arguments as a frame holds them, each its length and its bytes, and
/// no byte past the last. [`CheckedArgs::read`] alone makes one, once it read
/// every length: no other module can name these fields.
#[derive(Clone, Copy)]
struct CheckedArgs<'a> {
    count: u16,
    bytes: &'a [u8],
}

impl<'a> CheckedArgs<'a> {
    /// The next `count` arguments of `reader`, each length checked against the
    /// frame's end.
    #[allow(
        clippy::arithmetic_side_effects,
        reason = "bound: at < count, so count - 1 >= at; the reader only moves forward in start"
    )]
    #[inline]
    fn read(reader: &mut Reader<'a>, count: u16) -> Result<CheckedArgs<'a>, CodecError> {
        let start = reader.buf;
        for at in 0..count {
            // Canary: the last argument's length is taken unread.
            if cfg!(inf_canary_args_unchecked_tail) && at == count - 1 {
                reader.buf = &[];
                break;
            }
            reader.bytes()?;
        }
        let taken = start.len() - reader.buf.len();
        Ok(CheckedArgs { count, bytes: &start[..taken] })
    }
}

impl<'a> ApplyArgs<'a> {
    /// No arguments.
    pub const EMPTY: ApplyArgs<'static> = ApplyArgs { at: ArgsAt::Slices(&[]) };

    /// Borrows the sender's slices; `None` if more than [`MAX_APPLY_ARGS`].
    #[inline]
    pub fn new(args: &'a [&'a [u8]]) -> Option<ApplyArgs<'a>> {
        (args.len() <= MAX_APPLY_ARGS).then_some(ApplyArgs { at: ArgsAt::Slices(args) })
    }

    /// The arguments in order.
    #[inline]
    pub fn iter(&self) -> ArgsIter<'a> {
        ArgsIter { rest: self.at }
    }

    /// Number of arguments.
    #[inline]
    pub fn len(&self) -> usize {
        match self.at {
            ArgsAt::Slices(slices) => slices.len(),
            ArgsAt::Frame(checked) => usize::from(checked.count),
        }
    }

    /// True when there are no arguments.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// [`ApplyArgs::iter`]'s walk: one step an argument, its length read again from
/// a frame that was checked.
#[derive(Clone)]
pub struct ArgsIter<'a> {
    rest: ArgsAt<'a>,
}

impl<'a> Iterator for ArgsIter<'a> {
    type Item = &'a [u8];

    #[inline]
    fn next(&mut self) -> Option<&'a [u8]> {
        match &mut self.rest {
            ArgsAt::Slices(slices) => {
                let (first, rest) = slices.split_first()?;
                *slices = rest;
                Some(first)
            }
            ArgsAt::Frame(CheckedArgs { count, bytes }) => {
                *count = count.checked_sub(1)?;
                let mut reader = Reader { buf: bytes };
                let arg = reader.bytes();
                debug_assert!(arg.is_ok(), "a view is made once every length was checked");
                *bytes = reader.buf;
                arg.ok()
            }
        }
    }
}

/// One op's arguments side by side, for a handler that indexes them (ADR-0120
/// A1): up to [`MAX_INLINE_APPLY_ARGS`] in place, a wider argv in one
/// exact-sized `Vec`.
pub struct ArgvTable<'a> {
    inline: [&'a [u8]; MAX_INLINE_APPLY_ARGS],
    spill: Vec<&'a [u8]>,
}

impl<'a> ArgvTable<'a> {
    #[inline]
    pub const fn new() -> ArgvTable<'a> {
        ArgvTable { inline: [&[]; MAX_INLINE_APPLY_ARGS], spill: Vec::new() }
    }

    /// `args` as one slice: a sender's own, or a frame's laid here by one walk.
    #[inline]
    pub fn lay<'t>(&'t mut self, args: ApplyArgs<'a>) -> &'t [&'a [u8]] {
        let checked = match args.at {
            ArgsAt::Slices(slices) => return slices,
            ArgsAt::Frame(checked) => checked,
        };
        let count = usize::from(checked.count);
        let Some(places) = self.inline.get_mut(..count) else {
            self.spill.clear();
            self.spill.reserve_exact(count);
            self.spill.extend(args.iter());
            return &self.spill;
        };
        for (place, arg) in places.iter_mut().zip(args.iter()) {
            *place = arg;
        }
        places
    }
}

impl Default for ArgvTable<'_> {
    fn default() -> Self {
        ArgvTable::new()
    }
}

impl fmt::Debug for ApplyArgs<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

impl PartialEq for ApplyArgs<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.iter().eq(other.iter())
    }
}

impl Eq for ApplyArgs<'_> {}

impl<'a> Reader<'a> {
    /// `argc` then `argc` byte slices, as a view of the frame made only once
    /// each length was read inside it. Every slice costs at least its one-byte
    /// length, so an argc the frame cannot carry is `Truncated` before the walk.
    pub(super) fn apply_args(&mut self) -> Result<ApplyArgs<'a>, CodecError> {
        let argc = self.varint()?;
        if argc > MAX_APPLY_ARGS as u64 {
            return Err(CodecError::TooManyArgs(argc));
        }
        let count = u16::try_from(argc).map_err(|_| CodecError::TooManyArgs(argc))?;
        if usize::from(count) > self.buf.len() {
            return Err(CodecError::Truncated);
        }
        Ok(ApplyArgs { at: ArgsAt::Frame(CheckedArgs::read(self, count)?) })
    }
}

#[cfg(test)]
mod tests {
    use super::{ApplyArgs, ArgvTable, MAX_INLINE_APPLY_ARGS, Reader};

    /// A table allocates nothing up to its inline width, and past it once, at
    /// the size of the op's count.
    #[test]
    fn a_table_past_its_width_is_one_allocation_of_the_count() {
        for count in [0, 1, MAX_INLINE_APPLY_ARGS, MAX_INLINE_APPLY_ARGS + 1, 1_000] {
            let mut frame = Vec::new();
            inf_foundation::varint::encode_u64(count as u64, &mut frame);
            // As many arguments of no byte.
            frame.resize(frame.len() + count, 0);
            let args = Reader { buf: &frame }.apply_args().expect("a frame of ours");
            let mut table = ArgvTable::new();
            assert_eq!(table.lay(args).len(), count);
            let held = if count > MAX_INLINE_APPLY_ARGS { count } else { 0 };
            assert_eq!(table.spill.capacity(), held, "{count} arguments");
            let slices = vec![&b""[..]; count];
            let args = ApplyArgs::new(&slices).expect("within the cap");
            let mut table = ArgvTable::new();
            assert_eq!(table.lay(args).as_ptr(), slices.as_ptr(), "the sender's own slices");
            assert_eq!(table.spill.capacity(), 0, "{count} of the sender's");
        }
    }

    /// Two views are equal when they hold the same arguments, and as many: a view is not equal to
    /// the arguments ahead of its last, whichever side is shorter and wherever each lies.
    #[test]
    fn a_view_is_not_equal_to_its_own_beginning() {
        let slices: [&[u8]; 3] = [b"SET", b"k", b"v"];
        let frame = |args: &[&[u8]]| {
            let mut frame = Vec::new();
            inf_foundation::varint::encode_u64(args.len() as u64, &mut frame);
            for arg in args {
                inf_foundation::varint::encode_u64(arg.len() as u64, &mut frame);
                frame.extend_from_slice(arg);
            }
            frame
        };
        for (left, right) in (0..=3).flat_map(|l| (0..=3).map(move |r| (l, r))) {
            let (one, other) = (frame(&slices[..left]), frame(&slices[..right]));
            let views = |bytes, count: usize| {
                let framed = Reader { buf: bytes }.apply_args().expect("a frame of ours");
                [ApplyArgs::new(&slices[..count]).expect("within the cap"), framed]
            };
            for a in views(&one, left) {
                for b in views(&other, right) {
                    assert_eq!(a == b, left == right, "{left} arguments against {right}");
                }
            }
        }
    }
}
