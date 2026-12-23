//! The reply account alone (ADR-0249 D8): what it holds is what it charges, over every order of
//! its functions. The judge is the walk over the buffers and the harness's own count of the
//! receivers it was promised, never the account's sums.

use inf_foundation::rng::{Entropy, SplitMix64};

use super::*;

const CHUNK: usize = REPLY_CHUNK_BYTES_MAX;
const PROTO: Protocol = Protocol::Resp2;

fn reply(length_bytes: usize) -> OwnedReply {
    let mut reply = OpenReply::new(Vec::new());
    RespWriter::new(reply.reply(), PROTO).encoded(&vec![b'x'; length_bytes]);
    reply.finish()
}

fn granted(account: &mut ConnReplyBytes, receivers: u32) -> ReplyGrant {
    account.reserve(Wants { receivers }).expect("the account has room")
}

/// RESPOND's sends until nothing is unsent, 4 KiB at a time; whether a stream's chunk left whole.
fn send_all(account: &mut ConnReplyBytes) -> bool {
    let mut left = false;
    while !account.out_is_empty() {
        left |= account.sent(account.unsent().len().min(4_096));
    }
    left
}

/// A block half sent is held whole, so it is charged whole: a full account whose client read all
/// but a byte of its oldest block has no room, though its unsent bytes alone would leave a chunk.
#[test]
fn a_half_sent_block_is_charged_whole() {
    let mut account = ConnReplyBytes::new(4);
    for length_bytes in [CHUNK, CHUNK, CHUNK, 40_000] {
        let grant = granted(&mut account, 1);
        account.settle(grant, &reply(length_bytes));
    }
    assert_eq!(account.charged(), 4 * CHUNK, "engagement: the account is full");
    let _ = account.sent(CHUNK - 1);
    assert_eq!(account.unsent().len(), 1);
    assert!(account.unsent_bytes() <= 3 * CHUNK, "engagement: the unsent bytes leave a chunk");
    let wants = Wants::ONE;
    let refused = account.reserve(wants);
    assert_eq!(refused.err(), Some(wants), "a half-sent block's room was given twice");
    let _ = account.sent(1);
    assert!(account.made_room(wants), "the block left with its last byte");
}

/// A stream's nonterminal chunk moves its charge into `out` where both do not fit: the receiver
/// leaves with its buffer, and is promised again in the step the chunk's bytes left. Where both
/// fit it stays.
#[test]
fn a_copied_chunk_is_charged_once() {
    let mut account = ConnReplyBytes::new(3);
    let stream = granted(&mut account, 1);
    assert!(account.copy_chunk(&stream, PROTO, None, &vec![b'x'; CHUNK]), "both fit");
    assert_eq!(account.charged(), 2 * CHUNK);
    assert!(send_all(&mut account), "the chunk left whole");
    for _ in 0..2 {
        let grant = granted(&mut account, 1);
        account.settle(grant, &reply(CHUNK));
    }
    let stays = account.copy_chunk(&stream, PROTO, None, &vec![b'x'; CHUNK]);
    let charged = account.charged();
    assert!(charged <= 3 * CHUNK, "a copied chunk was charged twice: {charged} B");
    assert!(!stays, "the receiver leaves where both do not fit");
    assert!(send_all(&mut account), "the chunk left whole");
    let promised = account.reserved as usize;
    assert_eq!(promised, 1, "its receiver is promised again");
    account.copy_last_chunk(stream, PROTO, None, b"end");
    assert!(send_all(&mut account) || account.reserved == 0);
    assert_eq!(account.reserved, 0);
}

/// The frames that wait are charged by their buffers: behind an open bulk frame, stashed for a
/// publish's reply, and in the window behind one; and they leave with their frame.
#[test]
fn a_frame_that_waits_is_charged() {
    let mut account = ConnReplyBytes::new(32);
    let stream = granted(&mut account, 1);
    let _ = account.copy_chunk(&stream, PROTO, None, b"$9\r\nabcd");
    account.push(|out| RespWriter::new(out, PROTO).encoded(&[b'p'; 9_000]));
    account.stash_self_push(7, vec![b's'; 5_000]);
    let own = reply(3_000);
    let frames = account.hold_frames(&own);
    // The stream's receiver is charged beside the buffers.
    let (charged, held) = (account.charged(), CHUNK + account.walked_bytes() + own.capacity());
    assert_eq!(charged, held, "a frame that waits is uncharged: {charged} of {held}");
    assert!(send_all(&mut account));
    account.copy_last_chunk(stream, PROTO, None, b"efghi\r\n");
    assert!(account.unsent().starts_with(b"efghi\r\npppp"), "the push follows its frame");
    assert_eq!(account.take_self_push(7).map(|frames| frames.len()), Some(5_000));
    account.settle(frames, &own);
    let _ = send_all(&mut account);
    assert_eq!((account.reserved, account.frames_bytes()), (0, 0));
}

/// The wake's test is the reservation's: at an empty output the widest command fits, the block
/// kept for the next reply counted as room, since the reservation frees it.
#[test]
fn a_sleeper_wakes_at_an_empty_output() {
    let widest = Wants { receivers: 4 };
    let mut account = ConnReplyBytes::new(4);
    let grant = granted(&mut account, 1);
    account.settle(grant, &reply(100));
    assert_eq!(account.reserve(widest).err(), Some(widest));
    let _ = send_all(&mut account);
    assert!(account.walked_bytes() > 0, "engagement: an empty block is kept");
    assert!(account.made_room(widest), "an empty output woke no held command");
    let _ = granted(&mut account, 4);
    assert_eq!(account.walked_bytes(), 0, "the kept block was in the way");
}

/// The seeds of [`what_the_account_holds_is_what_it_charges`], each a run of [`STEPS`] steps.
const SEEDS: u64 = 400;
const STEPS: usize = 150;

/// A run's draws: a failure names its seed.
struct Draws(SplitMix64);

impl Draws {
    fn below(&mut self, bound: usize) -> usize {
        usize::try_from(self.0.next_u64() % bound as u64).expect("under a usize")
    }

    /// A reply's length: small, any up to a chunk, or a chunk whole.
    fn length(&mut self) -> usize {
        match self.below(6) {
            0 | 1 => 1 + self.below(200),
            2..=4 => 1 + self.below(CHUNK),
            _ => CHUNK,
        }
    }
}

/// The account beside what a run was promised.
struct Run {
    account: ConnReplyBytes,
    grants: Vec<(ReplyGrant, u32)>,
    /// The oldest grant's chunk is in `out`; whether its receiver stayed.
    copied: Option<bool>,
    refused: u32,
    left: u32,
    staged: u32,
}

impl Run {
    fn step(&mut self, draws: &mut Draws) {
        let oldest_free = self.copied.is_none() && !self.grants.is_empty();
        match draws.below(26) {
            0..6 => {
                let receivers = 1 + u32::from(draws.below(2) == 1);
                match self.account.reserve(Wants { receivers }) {
                    Ok(grant) => self.grants.push((grant, receivers)),
                    Err(_) => self.refused += 1,
                }
            }
            6..10 if oldest_free => {
                self.account.settle(self.grants.remove(0).0, &reply(draws.length()));
            }
            10..12 if oldest_free => {
                let bytes = vec![b'x'; draws.length()];
                self.account.write(self.grants.remove(0).0, |out| {
                    RespWriter::new(out, PROTO).encoded(&bytes);
                });
            }
            12 if oldest_free => self.account.give_back(self.grants.remove(0).0),
            13..15 if oldest_free && self.grants[0].1 == 1 => {
                let chunk = vec![b'x'; draws.length()];
                let stays = self.account.copy_chunk(&self.grants[0].0, PROTO, None, &chunk);
                self.left += u32::from(!stays);
                self.copied = Some(stays);
            }
            23.. if self.copied.is_none() => self.stage(draws),
            15.. => {
                let n = self.account.unsent().len().min(1 + draws.below(CHUNK));
                if self.account.sent(n) {
                    assert!(self.copied.take().is_some(), "a chunk left that was not copied");
                    assert!(self.account.out_is_empty(), "a chunk is `out`'s last byte");
                }
            }
            _ => {}
        }
    }

    /// PARSE's stage: a run of all the room, some of it taken, its replies written as it leaves.
    fn stage(&mut self, draws: &mut Draws) {
        let fits = self.account.fits(Wants::ONE);
        let Some(mut run) = self.account.reserve_run() else {
            assert!(!fits, "a run was refused beside room for a receiver");
            self.refused += 1;
            return;
        };
        assert!(fits, "a run was promised where no receiver fits");
        let out = self.account.walked_bytes();
        assert!(!self.account.fits_beside(Wants::ONE, out), "a run left a receiver behind");
        let taken = draws.below(self.account.receivers as usize + 2);
        let taken = (0..taken).filter(|_| run.take()).count();
        let RunReplies::Out(replies) = self.account.write_run(run) else {
            panic!("the output is not cut");
        };
        for _ in 0..taken {
            RespWriter::new(replies.open_next(), PROTO).encoded(&vec![b'x'; draws.length()]);
        }
        self.staged += 1;
    }

    /// Q1: the charge is what the buffers and the promised receivers hold, never past the bound,
    /// and with nothing promised or unsent the widest command fits.
    fn judge(&self, bound: u32, seed: u64) {
        let promised: u32 = self.grants.iter().map(|(_, receivers)| receivers).sum();
        let promised = promised as usize - usize::from(self.copied == Some(false));
        let held = promised * CHUNK + self.account.walked_bytes();
        assert_eq!(self.account.charged(), held, "seed {seed}: the charge is not what is held");
        assert!(held <= bound as usize * CHUNK, "seed {seed}: {held} B held past the bound");
        assert!(self.account.unsent_bytes() <= self.account.walked_bytes(), "seed {seed}");
        if self.grants.is_empty() && self.account.out_is_empty() {
            assert!(self.account.fits(Wants { receivers: bound }), "seed {seed}: no room empty");
        }
    }
}

/// Q1 and Q5 over the account's functions in every order a pump and RESPOND can call them.
#[test]
fn what_the_account_holds_is_what_it_charges() {
    const BOUND: u32 = 3;
    let (mut refused, mut left, mut staged) = (0, 0, 0);
    for seed in 0..SEEDS {
        let mut draws = Draws(SplitMix64::new(seed));
        let account = ConnReplyBytes::new(BOUND);
        let grants = Vec::new();
        let mut run = Run { account, grants, copied: None, refused: 0, left: 0, staged: 0 };
        for _ in 0..STEPS {
            run.step(&mut draws);
            run.judge(BOUND, seed);
        }
        refused += run.refused;
        left += run.left;
        staged += run.staged;
    }
    assert!(refused > 0, "VACUOUS: no reservation was refused");
    assert!(left > 0, "VACUOUS: no copied chunk's receiver left the account");
    assert!(staged > 0, "VACUOUS: no run was staged");
}

/// The block kept between two runs is freed only where a run finds no other room: freed at each,
/// the next feed's replies would grow a new one.
#[test]
fn a_run_frees_the_kept_block_only_in_its_way() {
    for (bound, kept) in [(2, true), (1, false)] {
        let mut account = ConnReplyBytes::new(bound);
        let grant = granted(&mut account, 1);
        account.settle(grant, &reply(100));
        let _ = send_all(&mut account);
        assert!(account.walked_bytes() > 0, "engagement: an empty block is kept");
        let mut run = account.reserve_run().expect("an empty output has room");
        assert_eq!(account.walked_bytes() > 0, kept, "bound {bound}: the kept block");
        assert!(run.take() && !run.take(), "bound {bound}: one receiver fits");
        let _ = account.write_run(run);
        assert_eq!(account.charged(), account.walked_bytes(), "the run left the account");
    }
}

/// A run of an output that is cut leaves the account, and its replies are read by no client.
#[test]
fn a_cut_output_takes_no_reply_of_a_run() {
    let mut account = ConnReplyBytes::new(4);
    let mut run = account.reserve_run().expect("room");
    assert!(run.take(), "engagement: a command is staged");
    account.cut();
    let RunReplies::Dropped(mut dropped) = account.write_run(run) else {
        panic!("cut-output-written: a staged reply");
    };
    for text in ["PONG", "OK"] {
        let reply = dropped.open_next();
        RespWriter::new(&mut *reply, PROTO).simple(text);
        assert_eq!(reply.bytes(), format!("+{text}\r\n").as_bytes(), "each over the one before");
    }
    assert_eq!(account.charged(), 0, "every receiver left the account");
}

/// A cut output takes nothing more, by any way a reply or a push is written, and each grant still
/// leaves the account (ADR-0249 D4): a byte there would be read inside the lost stream's frame.
#[test]
fn a_cut_output_takes_no_reply_and_no_push() {
    let mut account = ConnReplyBytes::new(4);
    let [settled, written] = [(); 2].map(|()| account.reserve(Wants::ONE).expect("room"));
    account.cut();
    let mut reply = OpenReply::new(Vec::new());
    RespWriter::new(reply.reply(), Protocol::Resp2).simple("PONG");
    assert!(!account.settle(settled, &reply.finish()), "cut-output-written: a settled reply");
    account.write(written, |out| RespWriter::new(out, Protocol::Resp2).simple("OK"));
    account.push(|out| RespWriter::new(out, Protocol::Resp3).simple("push"));
    assert!(account.out_is_empty(), "cut-output-written: {:?}", account.unsent());
    assert_eq!(account.charged(), 0, "every grant left the account");
}
