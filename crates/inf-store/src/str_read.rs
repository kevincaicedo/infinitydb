//! What a string row learns of a stored string before it writes its reply
//! (ADR-0249 D1): the text, or that it is longer than the row may write
//! whole.

/// A stored string read under a bound: what
/// [`StoreMut::read_str`](crate::StoreMut::read_str) answers.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
#[must_use]
pub enum StrRead<'a> {
    /// No live record: a miss, counted.
    Miss,
    /// The whole string, of at most the bound's bytes: a hit, counted, its
    /// access marked.
    Text(&'a [u8]),
    /// The length of a string over the bound, in bytes. The read counted no
    /// hit and marked no access: the caller reads the string again under a
    /// wider bound, or as its stream opens, and that read counts.
    Over(usize),
}
