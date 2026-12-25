//! The reply account alone (ADR-0249 D8): what it holds is what it charges, over every order of
//! its functions. The judge is the walk over the buffers and the harness's own count of the
//! receivers it was promised, never the account's sums.

use inf_foundation::rng::{Entropy, SplitMix64};
use inf_wire::RespWriter;

use super::super::column::{ConfirmWindow, confirm_window};
use super::*;
use crate::pubsub::CONFIRMATION_BYTES_MAX;

const CHUNK: usize = REPLY_CHUNK_BYTES_MAX;
const PROTO: Protocol = Protocol::Resp2;

fn reply(length_bytes: usize) -> OwnedReply {
    let mut reply = OpenReply::new(Vec::new());
    RespWriter::new(reply.reply(), PROTO).encoded(&vec![b'x'; length_bytes]);
    reply.finish()
}

/// A message of `length_bytes`, written in a byte no reply of this file holds, so a walk reads
/// from a block's bytes whose they are.
fn message(length_bytes: usize) -> impl FnOnce(MessageFrame<'_>) {
    move |frame| frame.writer().encoded(&vec![b'p'; length_bytes])
}

/// What the buffers hold, by column: the capacities of the blocks of replies alone, the reply
/// bytes of the blocks a message entered, and the rest of theirs with the frames that wait.
fn walked(account: &ConnReplyBytes) -> [usize; 3] {
    let held = account.buffers();
    let mut columns = [0, 0, held.waiting.iter().map(|(_, capacity)| capacity).sum()];
    for (bytes, capacity) in held.blocks {
        if !bytes.contains(&b'p') {
            columns[0] += capacity;
        } else {
            let replies = bytes.iter().filter(|&&byte| byte != b'p').count();
            columns[1] += replies;
            columns[2] += capacity - replies;
        }
    }
    columns
}

/// The bytes the client has not been sent, in the output and waiting.
fn walked_unsent(account: &ConnReplyBytes) -> usize {
    let held = account.buffers();
    let staged: usize = held.blocks.iter().map(|(bytes, _)| bytes.len()).sum();
    staged - held.sent + held.waiting.iter().map(|(bytes, _)| bytes).sum::<usize>()
}

fn walked_bytes(account: &ConnReplyBytes) -> usize {
    walked(account).iter().sum()
}

fn granted(account: &mut ConnReplyBytes, receivers: u32) -> ReplyGrant {
    account.reserve(Wants::for_test(receivers)).expect("the account has room")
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
    let mut stream = granted(&mut account, 1);
    assert!(account.copy_chunk(&mut stream, PROTO, None, &vec![b'x'; CHUNK]), "both fit");
    assert_eq!(account.charged(), 2 * CHUNK);
    assert!(send_all(&mut account), "the chunk left whole");
    for _ in 0..2 {
        let grant = granted(&mut account, 1);
        account.settle(grant, &reply(CHUNK));
    }
    let stays = account.copy_chunk(&mut stream, PROTO, None, &vec![b'x'; CHUNK]);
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

/// The frames that wait are charged by their buffers, behind an open bulk frame and behind their
/// publish's reply, and follow what they waited for; none of them is in the replies' column.
#[test]
fn a_frame_that_waits_is_charged() {
    let mut account = ConnReplyBytes::new(32);
    let mut stream = granted(&mut account, 1);
    let _ = account.copy_chunk(&mut stream, PROTO, None, b"$9\r\nabcd");
    let replies = account.charged();
    let _ = account.push(PROTO, message(9_000));
    let _ = account.hold_own(7, PROTO, message(5_000));
    let _ = account.hold_own(8, PROTO, message(10));
    let _ = account.hold_own(7, PROTO, message(5_000));
    let held = walked(&account);
    assert!(held[2] >= 19_010, "engagement: the frames wait: {held:?}");
    assert_eq!(account.columns(), held, "a frame that waits is uncharged");
    assert_eq!(account.charged(), replies, "a frame that waits is charged as a reply");
    assert!(send_all(&mut account));
    account.copy_last_chunk(stream, PROTO, None, b"efghi\r\n");
    assert!(account.unsent().starts_with(b"efghi\r\npppp"), "the push follows its frame");
    assert_eq!(account.unsent_bytes(), 7 + 9_000 + 10_010, "a frame that waits is unread");
    let grant = granted(&mut account, 1);
    account.settle(grant, &reply(3));
    account.push_own(7);
    account.push_own(9);
    let front = account.unsent().len();
    assert_eq!(account.unsent()[7 + 9_000..], [&b"xxx"[..], &[b'p'; 10_000]].concat()[..]);
    assert_eq!((front, account.waiting().own.len()), (7 + 9_000 + 3 + 10_000, 1));
    assert_eq!(account.columns(), walked(&account));
    account.push_own(8);
    let _ = send_all(&mut account);
    assert_eq!((account.reserved, account.frames_bytes()), (0, 0));
}

/// A message is in no command's way: behind any number of them the widest command fits an account
/// that holds no reply, a run is promised every receiver, and only a reply's bytes take room.
#[test]
fn a_message_takes_no_receivers_room() {
    let widest = Wants::for_test(4);
    let mut account = ConnReplyBytes::new(4);
    for _ in 0..9 {
        let _ = account.push(PROTO, message(CHUNK - 100));
    }
    assert!(walked(&account)[2] >= 9 * (CHUNK - 100), "engagement: the messages are held");
    assert!(account.fits(widest), "messages stand in a command's way");
    let run = account.reserve_run().expect("a run fits beside messages");
    assert!(!account.fits(Wants::ONE), "the run took every receiver");
    let _ = account.write_run(run);
    let grant = granted(&mut account, 1);
    account.settle(grant, &reply(10));
    assert_eq!(account.reserve(widest).err(), Some(widest), "ten bytes of a reply take a chunk");
    assert_eq!(account.charged(), 10, "a mixed block's messages were charged to its replies");
    let _ = granted(&mut account, 3);
}

/// Whatever the emptied block held, it is a reply's again: kept, it would stand beside receivers
/// promised to the bound. Where it fits it stays.
#[test]
fn an_emptied_block_is_freed_beside_a_full_column() {
    for (promised, kept) in [(4, false), (3, true)] {
        let mut account = ConnReplyBytes::new(4);
        let _ = account.push(PROTO, message(100));
        let grant = granted(&mut account, promised);
        assert_eq!(account.held().chunks(), promised as usize, "the message takes no room");
        let _ = send_all(&mut account);
        let chunks = account.held().chunks();
        assert!(chunks <= 4, "emptied-block-kept: {chunks} chunks held of 4");
        assert_eq!(walked_bytes(&account) > 0, kept, "{promised} promised: the emptied block");
        account.give_back(grant);
    }
}

/// The emptied block stays up to [`CONN_OUT_KEEP_BYTES`] of capacity, whatever else fits.
#[test]
fn an_emptied_block_past_the_keep_is_freed() {
    for (length, kept) in [(CONN_OUT_KEEP_BYTES, true), (CONN_OUT_KEEP_BYTES + 1, false)] {
        let mut account = ConnReplyBytes::new(4);
        let _ = account.push(PROTO, message(length));
        let held = walked_bytes(&account);
        assert_eq!(held == CONN_OUT_KEEP_BYTES, kept, "engagement: a block of {held} B");
        let _ = send_all(&mut account);
        assert_eq!(walked_bytes(&account) > 0, kept, "a block of {length} B");
    }
}

/// A gather's receivers are its command's own grant widened, whole or not at all: refused, the one
/// it was popped with goes back too, so what waits for the whole of them waits behind nothing of
/// its own (ADR-0249 D8).
#[test]
fn a_widened_grant_is_whole_or_gone() {
    let mut account = ConnReplyBytes::new(4);
    let other = granted(&mut account, 1);
    let grant = granted(&mut account, 1);
    let grant = account.widen(grant, Wants::for_test(3)).expect("two more fit");
    assert_eq!((grant.receivers(), account.reserved), (3, 4), "three legs and the other");
    account.settle(grant, &reply(10));
    assert_eq!(account.reserved, 1, "the reply spent the whole grant");
    let grant = granted(&mut account, 1);
    let hold = account.widen(grant, Wants::for_test(3)).expect_err("a receiver is short");
    assert_eq!(hold.wants(), Wants::for_test(3), "it waits for the whole of them");
    assert_eq!(account.reserved, 1, "a held command kept the receiver it was popped with");
    account.give_back(other);
    let _ = send_all(&mut account);
    assert!(account.made_room(Wants::for_test(4)), "nothing stands in its way");
}

/// A fan takes what fits beside the one it holds and is never refused, past its legs or not; the
/// block kept for the next reply is no room it goes without.
#[test]
fn a_fan_takes_what_fits() {
    // The receivers held, the legs asked for, what the fan takes, and whether the empty block
    // stays: it is freed only where it is in the way.
    let cases = [(0, 9, 4, false), (0, 3, 3, true), (0, 2, 2, true), (2, 9, 2, false)];
    for (others, legs, want, kept) in cases.into_iter().chain([(3, 9, 1, false), (0, 0, 1, true)]) {
        let mut account = ConnReplyBytes::new(4);
        let first = granted(&mut account, 1);
        account.settle(first, &reply(10));
        let _ = send_all(&mut account);
        assert!(walked_bytes(&account) > 0, "engagement: an empty block is kept");
        let _others: Vec<ReplyGrant> = (0..others).map(|_| granted(&mut account, 1)).collect();
        let grant = granted(&mut account, 1);
        let grant = account.widen_to_fit(grant, Wants::for_test(legs));
        let took = grant.receivers();
        assert_eq!(took, want, "fold-takes-all: {took} receivers of {legs} legs, {others} held");
        assert_eq!(account.reserved, others + want, "each is promised once");
        assert!(account.held().chunks() <= 4, "past the bound");
        assert_eq!(walked_bytes(&account) > 0, kept, "the empty block, {others} held, {legs} legs");
    }
}

/// A page's head stands beside its one document's first chunk under two receivers, and both enter
/// the output in the step the head's leaves: from there the page is a stream of one (ADR-0249
/// D8).
#[test]
fn a_page_narrows_to_its_stream() {
    let head = b"*2\r\n$-1\r\n*1\r\n*2\r\n$1\r\nk\r\n";
    let mut account = ConnReplyBytes::new(5);
    let grant = granted(&mut account, 1);
    let mut grant = account.widen(grant, Wants::for_test(5)).expect("a page alone fits");
    account.narrow(&mut grant, Wants::for_test(2));
    assert_eq!((grant.receivers(), account.reserved), (2, 2), "its legs' go back");
    let stays = account.copy_chunk(&mut grant, PROTO, Some(head), &vec![b'x'; CHUNK]);
    assert!(stays, "its stream's own fits beside the chunk");
    assert_eq!(account.reserved, 1, "the head's receiver left with its bytes");
    assert_eq!(account.unsent_bytes(), head.len() + CHUNK, "the head, then the chunk");
    assert_eq!(account.columns(), walked(&account));
    let _ = send_all(&mut account);
    account.copy_last_chunk(grant, PROTO, None, b"end");
    let _ = send_all(&mut account);
    assert_eq!(account.reserved, 0, "the page is over");
}

/// The wake's test is the reservation's: at an empty output the widest command fits, the block
/// kept for the next reply counted as room, since the reservation frees it.
#[test]
fn a_sleeper_wakes_at_an_empty_output() {
    let widest = Wants::for_test(4);
    let mut account = ConnReplyBytes::new(4);
    let grant = granted(&mut account, 1);
    account.settle(grant, &reply(100));
    assert_eq!(account.reserve(widest).err(), Some(widest));
    let _ = send_all(&mut account);
    assert!(walked_bytes(&account) > 0, "engagement: an empty block is kept");
    assert!(account.made_room(widest), "an empty output woke no held command");
    let _ = granted(&mut account, 4);
    assert_eq!(walked_bytes(&account), 0, "the kept block was in the way");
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
    /// Grants a widening found no room for.
    held: u32,
    left: u32,
    staged: u32,
    /// Steps that found reply bytes beside a message's in one block.
    mixed: u32,
}

impl Run {
    fn step(&mut self, draws: &mut Draws) {
        let oldest_free = self.copied.is_none() && !self.grants.is_empty();
        match draws.below(40) {
            34.. if self.copied.is_none() => self.regrant(draws),
            0..6 => {
                let receivers = 1 + u32::from(draws.below(2) == 1);
                match self.account.reserve(Wants::for_test(receivers)) {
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
            13..15 if oldest_free => {
                let chunk = vec![b'x'; draws.length()];
                let stays = self.account.copy_chunk(&mut self.grants[0].0, PROTO, None, &chunk);
                self.grants[0].1 = 1;
                self.left += u32::from(!stays);
                self.copied = Some(stays);
            }
            23..26 if self.copied.is_none() => self.stage(draws),
            26..29 => {
                let _ = self.account.push(PROTO, message(1 + draws.below(9_000)));
            }
            29..32 => {
                let sequence = draws.below(3) as u64;
                let _ = self.account.hold_own(sequence, PROTO, message(1 + draws.below(200)));
            }
            32.. if self.copied.is_none() => self.account.push_own(draws.below(3) as u64),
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

    /// A dispatched command's grant, the newest: widened whole or gone, widened by what fits, or
    /// narrowed.
    fn regrant(&mut self, draws: &mut Draws) {
        let Some((mut grant, held)) = self.grants.pop() else { return };
        let bound = self.account.receivers;
        let to = 1 + u32::try_from(draws.below(bound as usize)).expect("a receiver count");
        let promised = self.account.reserved;
        let kept = match draws.below(3) {
            0 => match self.account.widen(grant, Wants::for_test(to)) {
                Ok(grant) => Some((grant, to.max(held))),
                Err(hold) => {
                    assert_eq!(hold.wants(), Wants::for_test(to), "held for the whole of it");
                    assert_eq!(self.account.reserved, promised - held, "a held command kept one");
                    self.held += 1;
                    None
                }
            },
            1 => {
                let grant = self.account.widen_to_fit(grant, Wants::for_test(to));
                let took = self.account.reserved - promised;
                assert!(held + took <= to.max(held), "past what its legs want");
                let short = held + took < to;
                assert!(!short || !self.account.fits(Wants::ONE), "a leg went without beside room");
                Some((grant, held + took))
            }
            _ => {
                self.account.narrow(&mut grant, Wants::for_test(to));
                Some((grant, held.min(to)))
            }
        };
        self.grants.extend(kept);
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
        let held = self.account.held();
        assert!(!held.fits(Wants::ONE, self.account.receivers), "a run left a receiver behind");
        let taken = draws.below(self.account.receivers as usize + 2);
        let taken: Vec<Spent> = (0..taken).map_while(|_| run.take()).collect();
        let RunReplies::Out(mut replies) = self.account.write_run(run) else {
            panic!("the output is not cut");
        };
        for receiver in taken {
            let bytes = vec![b'x'; draws.length()];
            RespWriter::new(replies.open_next(receiver), PROTO).encoded(&bytes);
        }
        self.staged += 1;
    }

    /// Q1: each column is what the buffers hold of it, the replies' beside the promised receivers
    /// is never past the bound, each term in whole chunks, and with nothing promised and no reply
    /// byte in the output the widest command fits, whatever the messages hold.
    fn judge(&mut self, bound: u32, seed: u64) {
        let promised: u32 = self.grants.iter().map(|(_, receivers)| receivers).sum();
        let promised = promised as usize - usize::from(self.copied == Some(false));
        let held = walked(&self.account);
        let [whole, mixed, _] = held;
        assert_eq!(self.account.columns(), held, "seed {seed}: a column is not what is held");
        let charged = promised * CHUNK + whole + mixed;
        assert_eq!(self.account.charged(), charged, "seed {seed}: the charge is not what is held");
        let chunks = promised + whole.div_ceil(CHUNK) + mixed.div_ceil(CHUNK);
        assert!(chunks <= bound as usize, "seed {seed}: {chunks} chunks held past the bound");
        let unsent = self.account.unsent_bytes();
        assert_eq!(unsent, walked_unsent(&self.account), "seed {seed}: the unread bytes");
        let unanswered = self
            .account
            .buffers()
            .blocks
            .iter()
            .all(|(bytes, _)| bytes.is_empty() || bytes.iter().all(|&byte| byte == b'p'));
        if self.grants.is_empty() && unanswered {
            assert!(self.account.fits(Wants::for_test(bound)), "seed {seed}: no room empty");
        }
        self.mixed += u32::from(mixed > 0);
    }
}

/// Q1 and Q5 over the account's functions in every order a pump and RESPOND can call them.
#[test]
fn what_the_account_holds_is_what_it_charges() {
    const BOUND: u32 = 3;
    let (mut refused, mut held, mut left, mut staged, mut mixed) = (0, 0, 0, 0, 0);
    for seed in 0..SEEDS {
        let mut draws = Draws(SplitMix64::new(seed));
        let account = ConnReplyBytes::new(BOUND);
        let grants = Vec::new();
        let mut run = Run {
            account,
            grants,
            copied: None,
            refused: 0,
            held: 0,
            left: 0,
            staged: 0,
            mixed: 0,
        };
        for _ in 0..STEPS {
            run.step(&mut draws);
            run.judge(BOUND, seed);
        }
        refused += run.refused;
        held += run.held;
        left += run.left;
        staged += run.staged;
        mixed += run.mixed;
    }
    assert!(refused > 0, "VACUOUS: no reservation was refused");
    assert!(held > 0, "VACUOUS: no widening was refused");
    assert!(left > 0, "VACUOUS: no copied chunk's receiver left the account");
    assert!(staged > 0, "VACUOUS: no run was staged");
    assert!(mixed > 0, "VACUOUS: no reply shared a message's block");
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
        assert!(walked_bytes(&account) > 0, "engagement: an empty block is kept");
        let mut run = account.reserve_run().expect("an empty output has room");
        assert_eq!(walked_bytes(&account) > 0, kept, "bound {bound}: the kept block");
        let took = [run.take().is_some(), run.take().is_some()];
        assert_eq!(took, [true, false], "bound {bound}: one receiver fits");
        let _ = account.write_run(run);
        assert_eq!(account.charged(), walked_bytes(&account), "the run left the account");
    }
}

/// A run of an output that is cut leaves the account, and its replies are read by no client.
#[test]
fn a_cut_output_takes_no_reply_of_a_run() {
    let mut account = ConnReplyBytes::new(4);
    let mut run = account.reserve_run().expect("room");
    let receivers = [run.take(), run.take()].map(|taken| taken.expect("two commands staged"));
    account.cut();
    let RunReplies::Dropped(mut dropped) = account.write_run(run) else {
        panic!("cut-output-written: a staged reply");
    };
    for (text, receiver) in ["PONG", "OK"].into_iter().zip(receivers) {
        let reply = dropped.open_next(receiver);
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
    let _ = account.push(Protocol::Resp3, message(4));
    let _ = account.hold_own(1, Protocol::Resp3, message(4));
    account.push_own(1);
    assert!(account.out_is_empty(), "cut-output-written: {:?}", account.unsent());
    assert_eq!(account.charged(), 0, "every grant left the account");
}

/// A window is as many names as the account confirms, and one at the least: a name whose
/// confirmation ends at the last receiver's last byte is in it, one a byte longer begins the next.
/// None at all is the one frame that answers a bare form with nothing to end, and a name past the
/// account asks for all of it, its bytes as they are.
#[test]
fn a_window_ends_at_the_account() {
    const RECEIVERS: u32 = 4;
    const MOST: usize = RECEIVERS as usize * CHUNK;
    const HALF: usize = MOST / 2 - CONFIRMATION_BYTES_MAX;
    for (lengths, count, bytes, receivers) in [
        (&[HALF, HALF][..], 2, MOST, 4),
        (&[HALF, HALF, 0], 2, MOST, 4),
        (&[HALF, HALF + 1], 1, MOST / 2, 2),
        (&[HALF + 1, HALF], 1, MOST / 2 + 1, 3),
        (&[], 0, CONFIRMATION_BYTES_MAX, 1),
        (&[CHUNK - CONFIRMATION_BYTES_MAX], 1, CHUNK, 1),
        (&[CHUNK - CONFIRMATION_BYTES_MAX + 1], 1, CHUNK + 1, 2),
        (&[MOST, 0], 1, MOST + CONFIRMATION_BYTES_MAX, 4),
    ] {
        let names: Vec<Vec<u8>> = lengths.iter().map(|&length| vec![b'n'; length]).collect();
        let window = confirm_window(names.iter().map(Vec::as_slice), RECEIVERS);
        let want = ConfirmWindow { count, bytes, wants: Wants::for_test(receivers) };
        assert_eq!(window, want, "names of {lengths:?}");
    }
}
