//! Where a completion goes: one exhaustive match over the token's class in
//! each of the five results that more than one class ends in (ADR-0261 D1).
//! No match has a wildcard, a test of the class ahead of it or a tail, so a new
//! class is a compile error in five places, and a class that a result cannot
//! carry stops the cell: past it the completion would end another owner's op.

use super::*;

impl<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static> ServerPlane<O, F> {
    /// An open or a create ended in `fd`, which its owner closes.
    pub(super) fn on_tier_opened(token: CompletionToken) {
        match token.class() {
            TokenClass::TierOpen | TokenClass::TierCreate => {
                unreachable!("no op of the plane opens a tier file")
            }
            TokenClass::Accept
            | TokenClass::Recv
            | TokenClass::Send
            | TokenClass::Close
            | TokenClass::Wake
            | TokenClass::LogWrite
            | TokenClass::Fsync
            | TokenClass::CkptWrite
            | TokenClass::CkptSync
            | TokenClass::ManifestSync
            | TokenClass::TierRead
            | TokenClass::TierFlushWrite
            | TokenClass::TierFlushSync
            | TokenClass::ZeroFillWrite
            | TokenClass::TierClose
            | TokenClass::DirSync
            | TokenClass::ExtentWrite
            | TokenClass::ExtentSync
            | TokenClass::ExtentClose => {
                unreachable!("only an open or a create ends in a descriptor")
            }
        }
    }

    /// A write reached the kernel: a round's count, a checkpoint's progress,
    /// the rotor's zero cursor (ADR-0086 D4), or the log frame's lease.
    pub(super) fn on_written(&self, cx: &mut LoopCx<'_>, token: CompletionToken) {
        match token.class() {
            // Never the WAL frame lease's custody (ADR-0084 D3).
            TokenClass::TierFlushWrite => self.on_flush_op(token, None),
            TokenClass::LogWrite => self.with_durable(|cell| cell.on_log_written(cx, token)),
            TokenClass::CkptWrite => self.with_durable(DurableCell::on_ckpt_written),
            TokenClass::ZeroFillWrite => self.with_durable(DurableCell::on_zero_fill_written),
            TokenClass::ExtentWrite => unreachable!("no op of the plane writes an extent"),
            TokenClass::Accept
            | TokenClass::Recv
            | TokenClass::Send
            | TokenClass::Close
            | TokenClass::Wake
            | TokenClass::Fsync
            | TokenClass::CkptSync
            | TokenClass::ManifestSync
            | TokenClass::TierRead
            | TokenClass::TierFlushSync
            | TokenClass::TierOpen
            | TokenClass::TierClose
            | TokenClass::TierCreate
            | TokenClass::DirSync
            | TokenClass::ExtentSync
            | TokenClass::ExtentClose => unreachable!("only a file's write ends as written"),
        }
    }

    /// A barrier ended: a round's, applied at MAINTAIN (ADR-0084 D1), a
    /// checkpoint's, a MANIFEST swap's step, or the log's, which moves the
    /// watermark and wakes the gated acks.
    pub(super) fn on_barrier(&self, cx: &mut LoopCx<'_>, c: &Completion) {
        let token = c.token;
        match token.class() {
            TokenClass::TierFlushSync => self.on_flush_op(token, None),
            TokenClass::Fsync => self.with_durable(|cell| cell.on_synced(cx, token)),
            TokenClass::CkptSync => self.with_durable(DurableCell::on_ckpt_synced),
            TokenClass::ManifestSync => {
                let landed = crate::ckpt::Landed::of(c).expect("a swap's step that ended landed");
                self.with_durable(|cell| cell.on_manifest_synced(landed));
            }
            // Its slot is no ticket of the WAL's commit ledger.
            TokenClass::DirSync => self.with_durable(|cell| cell.extents.synced(token)),
            TokenClass::ExtentSync => unreachable!("no op of the plane syncs an extent"),
            TokenClass::Accept
            | TokenClass::Recv
            | TokenClass::Send
            | TokenClass::Close
            | TokenClass::Wake
            | TokenClass::LogWrite
            | TokenClass::CkptWrite
            | TokenClass::TierRead
            | TokenClass::TierFlushWrite
            | TokenClass::ZeroFillWrite
            | TokenClass::TierOpen
            | TokenClass::TierClose
            | TokenClass::TierCreate
            | TokenClass::ExtentWrite
            | TokenClass::ExtentClose => unreachable!("only a barrier ends as synced"),
        }
    }

    /// A descriptor closed.
    pub(super) fn on_close_ended(&mut self, cx: &mut LoopCx<'_>, token: CompletionToken) {
        match token.class() {
            TokenClass::Close => self.on_closed(cx, Self::key_of(token)),
            // Its slot is no connection's, and would name whichever has it.
            TokenClass::TierClose => unreachable!("no op of the plane closes a tier file"),
            TokenClass::ExtentClose => unreachable!("no op of the plane closes an extent"),
            TokenClass::Accept
            | TokenClass::Recv
            | TokenClass::Send
            | TokenClass::Wake
            | TokenClass::LogWrite
            | TokenClass::Fsync
            | TokenClass::CkptWrite
            | TokenClass::CkptSync
            | TokenClass::ManifestSync
            | TokenClass::TierRead
            | TokenClass::TierFlushWrite
            | TokenClass::TierFlushSync
            | TokenClass::ZeroFillWrite
            | TokenClass::TierOpen
            | TokenClass::TierCreate
            | TokenClass::DirSync
            | TokenClass::ExtentWrite
            | TokenClass::ExtentSync => unreachable!("only a close ends as closed"),
        }
    }

    /// An op failed: its owner's to classify, by its class. A buffer it
    /// carried is back in the pool.
    pub(super) fn on_op_error(&mut self, cx: &mut LoopCx<'_>, token: CompletionToken, errno: i32) {
        match token.class() {
            TokenClass::Accept => self.on_accept_error(cx),
            TokenClass::Recv | TokenClass::Send | TokenClass::Close => {
                self.on_conn_error(cx, token);
            }
            // The round's to classify at the next MAINTAIN: ENOSPC latches
            // admission and retries, a failed barrier is fatal there
            // (ADR-0084 D4).
            TokenClass::TierFlushWrite | TokenClass::TierFlushSync => {
                self.on_flush_op(token, Some(errno));
            }
            // Fail-stop territory, a zero-fill write's too: the device refused
            // a log write. `-> !`: the empty match pins the divergence here.
            TokenClass::LogWrite | TokenClass::Fsync | TokenClass::ZeroFillWrite => {
                self.with_durable(|cell| match cell.on_log_error(token, errno) {});
            }
            // The checkpoint aborts, never the process (ADR-0221 D10): the old
            // checkpoint and its log stay valid.
            TokenClass::CkptWrite | TokenClass::CkptSync => {
                self.with_durable(|cell| cell.on_ckpt_error(errno));
            }
            // The old recovery unit is kept (ADR-0221 D15).
            TokenClass::ManifestSync => self.with_durable(|cell| cell.on_manifest_error(errno)),
            // The waiters observe the typed errno and the command layer answers
            // a typed error. The next turn's `before_execute` delivers the
            // receipt's members (ADR-0181 R1).
            TokenClass::TierRead => self.on_cold_receipt(cx, token, Err(errno)),
            TokenClass::TierOpen | TokenClass::TierClose => {
                unreachable!("no op of the plane opens or closes a sealed tier file")
            }
            TokenClass::TierCreate
            | TokenClass::ExtentWrite
            | TokenClass::ExtentSync
            | TokenClass::ExtentClose => unreachable!("no op of the plane makes an extent"),
            // Canary: a failed sync proves its names.
            #[cfg(inf_canary_dir_sync_error_swallowed)]
            TokenClass::DirSync => self.with_durable(|cell| cell.extents.synced(token)),
            #[cfg(not(inf_canary_dir_sync_error_swallowed))]
            TokenClass::DirSync => {
                self.with_durable(|cell| match cell.on_dir_sync_error(token, errno) {});
            }
            TokenClass::Wake => unreachable!("no op carries the class reserved for a wake"),
        }
    }

    /// A cold read's receipt, routed into the custody table: this iteration's
    /// `before_execute` delivers its members, so their futures run in this
    /// iteration's EXECUTE slice (ADR-0181 R1, R2).
    pub(super) fn on_cold_receipt(
        &self,
        cx: &LoopCx<'_>,
        token: CompletionToken,
        result: Result<(), i32>,
    ) {
        let tier = self.shared.tier.borrow();
        let cold = tier
            .as_ref()
            .and_then(|t| t.cold.as_ref())
            .expect("TierRead completion implies a live cold-read engine");
        match cold.record_completion(token, result, cx.now.as_micros()) {
            // A foreign receipt is the engine's to count.
            inf_runtime::ColdReceipt::Recorded | inf_runtime::ColdReceipt::Foreign => {}
        }
    }

    /// Accept-path failures belong to the listener, never to a connection:
    /// count them. The driver delivers one only when it parks the arm, on an
    /// exhaustion or a broken-listener errno (`classify_accept_errno`); a
    /// transient one never surfaces. The accept-retry owner re-arms the
    /// listener a retry window later, the only way back for a broken one
    /// (ADR-0118 D2). Armed only from Idle: failures inside a window coalesce
    /// into its one arm.
    fn on_accept_error(&self, cx: &mut LoopCx<'_>) {
        self.shared.accept_errors.set(self.shared.accept_errors.get() + 1);
        // Canary: the failure re-arms the listener at once, the spin into a
        // persistent failure the window prevents.
        #[cfg(inf_canary_accept_retry_at_once)]
        cx.push(IoOp::AcceptArm {
            listener: self.listener,
            token: CompletionToken::new(TokenClass::Accept, CONN_SLOT_CAP, 0),
        });
        let owner = &self.accept_retry;
        #[cfg(not(inf_canary_accept_retry_late))]
        let deadline = cx.now.saturating_add(ACCEPT_RETRY);
        // Canary: the retry falls due 2 ms past its window.
        #[cfg(inf_canary_accept_retry_late)]
        let deadline = cx.now.saturating_add(ACCEPT_RETRY).saturating_add(Nanos::from_millis(2));
        let mut timers = cx.timers();
        if timers.phase(owner) == OwnerPhase::Idle {
            timers
                .arm(owner, deadline)
                .expect("the accept retry arms from Idle inside the clock's range");
        }
    }

    /// A socket's op failed: a receive's, a send's or a close's.
    fn on_conn_error(&mut self, cx: &mut LoopCx<'_>, token: CompletionToken) {
        let class = token.class();
        // The reserved slot is a refused accept (ADR-0123 D1): a failed
        // refusal send still closes its fd; nothing else rides that slot.
        if token.slot() == CONN_SLOT_CAP {
            if class == TokenClass::Send {
                self.close_refused(cx, token);
            }
            return;
        }
        // `close(2)` releases the descriptor whatever it returns, so a
        // `Close`-class error is the op's terminal completion, as `Closed` is;
        // a receive or send error is the peer gone.
        let key = Self::key_of(token);
        if class == TokenClass::Close {
            self.on_closed(cx, key);
        } else {
            self.peer_gone(cx, key);
        }
    }

    /// A flush round's op ended, with its errno if it failed.
    fn on_flush_op(&self, token: CompletionToken, errno: Option<i32>) {
        let mut tier = self.shared.tier.borrow_mut();
        let tier = tier.as_mut().expect("tier-flush completion implies tier state");
        tier.on_flush_completion(token, errno);
    }

    /// The durable cell, for the end of an op it pushed.
    fn with_durable<R>(&self, end: impl FnOnce(&mut DurableCell<F>) -> R) -> R {
        let mut durable = self.shared.durable.borrow_mut();
        end(durable.as_mut().expect("a file op's completion implies the durable plane"))
    }
}
