//! What a run of the pump may use of its cell while it holds its connection.
//!
//! A run borrows the cell's connections once for all that it does, so a callee
//! that asks for a connection would borrow them twice, and that panic stops the
//! node. A run is therefore given its connection and a [`Beside`], and the cell
//! behind it is private to this module: such a callee does not compile. What a
//! run needs of its cell is named here, one method each; a connection, the
//! store and an execution never are.

use super::*;

/// The cell beside a connection that a run holds.
pub(super) struct Beside<'a, O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static> {
    shared: &'a Shared<O, F>,
}

impl<'a, O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static> Beside<'a, O, F> {
    pub(super) fn of(shared: &'a Shared<O, F>) -> Beside<'a, O, F> {
        Beside { shared }
    }

    /// [`Shared::take_reply_buf`].
    pub(super) fn take_reply_buf(&self) -> Vec<u8> {
        self.shared.take_reply_buf()
    }

    /// [`Shared::recycle_reply_buf`].
    pub(super) fn recycle_reply_buf(&self, buf: Vec<u8>) {
        self.shared.recycle_reply_buf(buf);
    }
}
