//! A client past its connection's queue: statements that run one after
//! another, then more frames than the queue holds, so its reader stops and
//! what the net still delivers is kept aside. Where that keeping is refused
//! the connection closes, its replies lost and no state moved.

use std::collections::VecDeque;

use inf_server::fault::CONN_STASH_RESERVE_FAIL;
use inf_server::limits::CONN_QUEUE_ENTRIES_HIGH_WATER;
use inf_store::NsId;

use super::super::Life;
use super::super::judge::Open;
use super::clients::{judged, statement_count};
use super::watch::Watch;

/// Statements at a pipeline's head: the queue fills while they run.
const HEADS: usize = 12;
/// `PING`s behind them: the queue's own count, and what passes it.
const PINGS: usize = CONN_QUEUE_ENTRIES_HIGH_WATER + 500;

#[derive(Debug, Default)]
pub(super) struct Pipeliner {
    cell: usize,
    left: u32,
    think: u64,
    /// None once the server closed it: the next pipeline opens another.
    conn: Option<usize>,
    /// The step the open pipeline was sent before, its statements unanswered
    /// and its `PONG`s owed.
    sent: Option<u64>,
    heads: VecDeque<Open>,
    pongs: usize,
}

impl Pipeliner {
    pub(super) fn new(cell: usize, left: u32) -> Pipeliner {
        Pipeliner { cell, left, ..Pipeliner::default() }
    }

    pub(super) fn in_flight(&self) -> bool {
        self.sent.is_some()
    }

    pub(super) fn send(&mut self, life: &mut Life, ns: NsId) {
        if self.sent.is_some() || self.left == 0 {
            return;
        }
        if self.think > 0 {
            self.think -= 1;
            return;
        }
        self.left -= 1;
        let conn = match self.conn {
            Some(conn) => conn,
            None => *self.conn.insert(life.connect(self.cell)),
        };
        self.sent = Some(life.steps);
        for nth in 0..HEADS {
            let label = format!("pipelined statement {nth} at step {}", life.steps);
            let mut open = Open::new(statement_count(life), ns, life.mark(), label);
            open.sent = life.send(conn, &open.argv());
            self.heads.push_back(open);
        }
        for _ in 0..PINGS {
            life.conns[conn].send(&mut life.node, &[b"PING"]);
        }
        self.pongs = PINGS;
    }

    /// Every reply that came, in order; then whether the server closed the
    /// connection, which only a refused stash may do.
    pub(super) fn read(&mut self, life: &mut Life, watch: &mut Watch) {
        let (Some(conn), Some(sent)) = (self.conn, self.sent) else { return };
        while let Some(reply) = life.recv(conn) {
            if let Some(open) = self.heads.pop_front() {
                judged(life, watch, (open, sent), &reply);
            } else if reply == b"+PONG\r\n" && self.pongs > 0 {
                self.pongs -= 1;
            } else {
                let got = String::from_utf8_lossy(&reply).into_owned();
                life.violations.push_named("amb-line", format!("a pipelined PING: {got:?}"));
            }
        }
        if self.heads.is_empty() && self.pongs == 0 {
            self.done(life);
        } else if life.conns[conn].closed(&life.node) {
            if !watch.strikes.spend(&[CONN_STASH_RESERVE_FAIL], sent) {
                let text = format!("a pipeline lost {} PONGs with no strike", self.pongs);
                life.violations.push_named("amb-line", text);
            }
            self.conn = None;
            self.done(life);
        }
    }

    fn done(&mut self, life: &mut Life) {
        self.heads.clear();
        (self.pongs, self.sent, self.think) = (0, None, life.draw(200));
    }

    pub(super) fn idle(&self) -> bool {
        self.left == 0 && self.sent.is_none()
    }
}
