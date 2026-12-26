//! Where a command goes: the routing pass of its keys, and what the pass
//! read, handed to the send as one value.

use inf_foundation::{CellId, KeySlot};
use inf_store::SlotRouter;
use inf_wire::CommandMeta;

use super::scatter::extract_keys_iter;

/// A command's owner with the slot of the key it was found by: its first.
/// Only a pass of this module makes one, so a slot never travels beside an
/// owner that another key named.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) struct Routed {
    owner: CellId,
    slot: KeySlot,
}

impl Routed {
    fn of_key(router: SlotRouter, key: &[u8]) -> Routed {
        let slot = SlotRouter::slot_of(key);
        Routed { owner: router.cell_of(slot), slot }
    }

    pub(super) fn owner(self) -> CellId {
        self.owner
    }

    /// Canary: the slot handed on is the command's last key's.
    #[cfg(inf_canary_routed_slot_of_last_key)]
    fn at_last_of<'k>(self, keys: impl Iterator<Item = &'k [u8]>) -> Routed {
        keys.last().map_or(self, |key| Routed { slot: SlotRouter::slot_of(key), ..self })
    }
}

/// The pass of a command whose keys may stand at several cells: its first
/// key's owner where some key is another cell's than `cell`, `None` where
/// every key is `cell`'s own or the command has none. It stops at the first
/// key that is another cell's.
pub(super) fn beyond_cell(
    router: SlotRouter,
    cell: CellId,
    meta: &CommandMeta,
    argv: &[&[u8]],
) -> Option<Routed> {
    let mut first = None;
    for key in extract_keys_iter(meta, argv) {
        let routed = Routed::of_key(router, key);
        let first = *first.get_or_insert(routed);
        if routed.owner != cell {
            #[cfg(inf_canary_routed_slot_of_last_key)]
            let first = first.at_last_of(extract_keys_iter(meta, argv));
            return Some(first);
        }
    }
    None
}

/// The pass of a command whose keys must stand at one cell: their owner, or
/// `None` where two of `keys` have two, and where there are none.
pub(super) fn one_owner(router: SlotRouter, keys: &[&[u8]]) -> Option<Routed> {
    let (first, rest) = keys.split_first()?;
    let routed = Routed::of_key(router, first);
    #[cfg(inf_canary_routed_slot_of_last_key)]
    let routed = routed.at_last_of(keys.iter().copied());
    let together = rest.iter().all(|key| Routed::of_key(router, key).owner == routed.owner);
    together.then_some(routed)
}

/// Where one op goes: to the owner its command was routed to, or to a cell
/// its sender names, a fan's leg or a command with no key.
#[derive(Copy, Clone, Debug)]
pub(super) enum Destination {
    Owner(Routed),
    Cell(CellId),
}

impl Destination {
    pub(super) fn cell(self) -> CellId {
        match self {
            Destination::Owner(routed) => routed.owner,
            Destination::Cell(cell) => cell,
        }
    }

    /// The slot in the op's frame: the routed key's, not hashed again. It
    /// is advisory, as no owner reads it; for a cell named by its sender it
    /// is that of the argument behind the op's name, or of none.
    pub(super) fn slot(self, argv: &[&[u8]]) -> KeySlot {
        match self {
            Destination::Owner(routed) => routed.slot,
            Destination::Cell(_) => SlotRouter::slot_of(argv.get(1).copied().unwrap_or(b"")),
        }
    }
}

impl From<Routed> for Destination {
    fn from(routed: Routed) -> Destination {
        Destination::Owner(routed)
    }
}

impl From<CellId> for Destination {
    fn from(cell: CellId) -> Destination {
        Destination::Cell(cell)
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_types, reason = "test-only: std containers in test code (ADR-0163 D2)")]
mod tests {
    use inf_foundation::time::Clock as _;
    use inf_store::{NsId, NsMode, NsSpec};

    use super::*;
    use crate::plane::fabric::handle_fabric_op;
    use crate::plane::wire_rig::{Rig, frame};
    use crate::plane::*;

    const NS: NsId = NsId(21);
    const NS_NAME: &[u8] = b"routed";
    const CLIENT: RawFd = 7;
    /// The cell of the client, and the owner whose ring is read.
    const HERE: usize = 0;
    const OWNER: u16 = 1;

    fn node(named: bool) -> Rig {
        let spec = NsSpec {
            id: NS,
            name: NS_NAME.to_vec(),
            mode: NsMode::Memory,
            fsync: None,
            policy: None,
            maxmemory: None,
            tier: None,
            path_entries_max: None,
        };
        let rig = Rig::with_namespaces(2, &[spec]);
        let default_ns = named.then(|| NS_NAME.to_vec());
        *rig.cells[HERE].plane.shared.node.conn_default_ns.borrow_mut() = default_ns;
        rig
    }

    /// The slot and the words of the one op `argv` sends to the owner, in the connection's scope.
    fn sent(named: bool, short: bool, argv: &[&[u8]]) -> (KeySlot, Vec<Vec<u8>>) {
        let mut rig = node(named);
        rig.cells[HERE].plane.shared.deasync_dispatch.set(short);
        rig.accept(HERE, CLIENT);
        rig.rounds(2);
        rig.freeze(usize::from(OWNER), true);
        rig.send(HERE, CLIENT, &frame(argv));
        rig.rounds(8);
        let mut ops = Vec::new();
        let owner = &rig.cells[usize::from(OWNER)].plane.shared;
        owner.fabric.borrow_mut().drain(16, |_, op, _| {
            assert_eq!(matches!(op, Op::ApplyNs { .. }), named, "THE SCOPE IS ANOTHER: {op:?}");
            let (Op::Apply { slot, args, .. } | Op::ApplyNs { slot, args, .. }) = op else {
                panic!("a routed command crosses as an apply: {op:?}");
            };
            ops.push((slot, args.iter().map(|word| word.to_vec()).collect::<Vec<_>>()));
        });
        assert_eq!(ops.len(), 1, "VACUOUS: {argv:?} crosses once: {ops:?}");
        ops.remove(0)
    }

    /// The slot a frame carries is its command's first key's, on both paths and under both scopes:
    /// where that key is not its first argument, and where it has a second key of another slot.
    #[test]
    fn a_frame_carries_the_slot_of_its_command_s_first_key() {
        let keys = node(false).keys_on(OWNER, "k", 2);
        let [first, second] = [&keys[0][..], &keys[1][..]];
        assert_ne!(SlotRouter::slot_of(first), SlotRouter::slot_of(second), "two slots");
        assert_ne!(SlotRouter::slot_of(first), SlotRouter::slot_of(b"ENCODING"), "two slots");
        let commands: [&[&[u8]]; 4] = [
            &[b"GET", first],
            &[b"SET", first, b"v"],
            &[b"OBJECT", b"ENCODING", first],
            &[b"RENAME", first, second],
        ];
        for argv in commands {
            for (named, short) in [(false, false), (false, true), (true, false), (true, true)] {
                let (slot, words) = sent(named, short, argv);
                let leg = format!("{argv:?}, named {named}, short {short}");
                assert_eq!(words, argv, "{leg}");
                assert_eq!(slot, SlotRouter::slot_of(first), "THE FRAME'S SLOT IS ANOTHER: {leg}");
            }
        }
    }

    /// A node of islands sends no command out: its cells answer every key, on both paths, with
    /// the cell the router names stopped.
    #[test]
    fn an_island_answers_every_key_itself() {
        for short in [false, true] {
            let mut rig = Rig::local_only(2);
            rig.cells[HERE].plane.shared.deasync_dispatch.set(short);
            let keys = rig.keys_on(OWNER, "k", 2);
            rig.accept(HERE, CLIENT);
            rig.freeze(usize::from(OWNER), true);
            // Each behind a `PUBLISH`, the pump's on an island too, so none runs in PARSE.
            let commands: [&[&[u8]]; 3] =
                [&[b"SET", &keys[0], b"v"], &[b"RENAME", &keys[0], &keys[1]], &[b"GET", &keys[1]]];
            for argv in commands {
                rig.send(HERE, CLIENT, &[frame(&[b"PUBLISH", b"c", b"m"]), frame(argv)].concat());
            }
            rig.rounds(64);
            let read = rig.written(HERE, CLIENT);
            assert!(read.ends_with(b"$1\r\nv\r\n"), "ROUTED OUT: short {short}: {read:?}");
        }
    }

    /// A command is read whole at each width about the inline views' room, on both paths.
    #[test]
    fn a_command_of_each_width_is_read_whole() {
        let mut rig = Rig::new(2);
        let keys: Vec<Vec<u8>> = (0..ARGV_INLINE).map(|n| format!("k{n}").into_bytes()).collect();
        rig.accept(HERE, CLIENT);
        for key in &keys {
            rig.send(HERE, CLIENT, &frame(&[b"SET", key, key]));
        }
        rig.rounds(16);
        for short in [false, true] {
            rig.cells[HERE].plane.shared.deasync_dispatch.set(short);
            for argc in ARGV_INLINE - 1..=ARGV_INLINE + 1 {
                let named = &keys[..argc - 1];
                let mut argv: Vec<&[u8]> = vec![b"MGET"];
                argv.extend(named.iter().map(Vec::as_slice));
                let before = rig.written(HERE, CLIENT).len();
                rig.send(HERE, CLIENT, &frame(&argv));
                rig.rounds(16);
                let read = &rig.written(HERE, CLIENT)[before..];
                let named: Vec<&[u8]> = named.iter().map(Vec::as_slice).collect();
                assert_eq!(read, frame(&named), "{argc} words, short {short}");
            }
        }
    }

    /// The commands of one pipeline each go to their own key's owner, on both paths.
    #[test]
    fn each_command_of_a_pipeline_goes_to_its_own_owner() {
        for short in [false, true] {
            let mut rig = Rig::new(3);
            rig.cells[HERE].plane.shared.deasync_dispatch.set(short);
            let owned = [1, 2].map(|owner| rig.keys_on(owner, "k", 2));
            rig.accept(HERE, CLIENT);
            [1, 2].into_iter().for_each(|owner| rig.freeze(owner, true));
            let pipeline = [&owned[0][0], &owned[1][0], &owned[0][1], &owned[1][1]];
            let frames: Vec<Vec<u8>> = pipeline.iter().map(|key| frame(&[b"GET", key])).collect();
            rig.send(HERE, CLIENT, &frames.concat());
            rig.rounds(8);
            for (owner, keys) in [1, 2].into_iter().zip(&owned) {
                let mut read = Vec::new();
                rig.cells[owner].plane.shared.fabric.borrow_mut().drain(16, |_, op, _| {
                    let Op::Apply { args, .. } = op else { panic!("a read crosses as an apply") };
                    read.push(args.iter().nth(1).expect("a key").to_vec());
                });
                assert_eq!(&read, keys, "ANOTHER OWNER'S KEY: cell {owner}, short {short}");
            }
        }
    }

    /// While one pump waits in a dispatch its cell runs another's, on both paths: each goes on
    /// under its own connection.
    #[test]
    fn pumps_that_wait_at_once_go_on_under_their_own_connections() {
        const OTHER: RawFd = 8;
        for short in [false, true] {
            let mut rig = Rig::new(2);
            rig.cells[HERE].plane.shared.deasync_dispatch.set(short);
            let channel = rig.key_on(OWNER, "c");
            [CLIENT, OTHER].into_iter().for_each(|fd| rig.accept(HERE, fd));
            rig.send(
                HERE,
                CLIENT,
                &[frame(&[b"HELLO", b"3"]), frame(&[b"CLIENT", b"ID"])].concat(),
            );
            rig.rounds(8);
            let id = |read: &[u8]| {
                read[read.iter().rposition(|&b| b == b':').expect("an id")..].to_vec()
            };
            let own = id(&rig.written(HERE, CLIENT));
            // The subscription waits for the channel's owner, its pump inside the dispatch.
            rig.freeze(usize::from(OWNER), true);
            let waits = [frame(&[b"SUBSCRIBE", &channel]), frame(&[b"CLIENT", b"ID"])].concat();
            rig.send(HERE, CLIENT, &waits);
            rig.rounds(4);
            let waited = rig.written(HERE, CLIENT).len();
            rig.send(HERE, OTHER, &frame(&[b"GET", &channel]));
            rig.rounds(4);
            assert_eq!(rig.written(HERE, CLIENT).len(), waited, "engagement: it waits");
            rig.freeze(usize::from(OWNER), false);
            rig.rounds(16);
            assert_eq!(rig.written(HERE, OTHER), b"$-1\r\n", "ANOTHER'S PROTOCOL: short {short}");
            assert_eq!(id(&rig.written(HERE, CLIENT)), own, "ANOTHER'S ID: short {short}");
        }
    }

    /// Two connections of a cell in turn, on both paths: each runs under its own id and its own
    /// protocol, and a close ends the one that asked.
    #[test]
    fn a_command_runs_under_its_own_connection() {
        const OTHER: RawFd = 8;
        for short in [false, true] {
            let mut rig = Rig::new(2);
            rig.cells[HERE].plane.shared.deasync_dispatch.set(short);
            let channel = rig.key_on(OWNER, "c");
            rig.accept(HERE, CLIENT);
            rig.accept(HERE, OTHER);
            // Behind a `PUBLISH`, which the pump takes, so none runs in PARSE.
            let mut answer = |fd: RawFd, argv: &[&[u8]]| {
                let before = rig.written(HERE, fd).len();
                let publish = frame(&[b"PUBLISH", &channel, b"m"]);
                rig.send(HERE, fd, &[publish, frame(argv)].concat());
                rig.rounds(8);
                let read = rig.written(HERE, fd)[before..].to_vec();
                read.strip_prefix(b":0\r\n").expect("the publish is answered first").to_vec()
            };
            let ids = [CLIENT, OTHER].map(|fd| answer(fd, &[b"CLIENT", b"ID"]));
            assert_ne!(ids[0], ids[1], "ANOTHER'S ID: short {short}");
            assert!(answer(OTHER, &[b"HELLO", b"3"]).starts_with(b"%"), "short {short}");
            for (fd, nil) in [(CLIENT, &b"$-1\r\n"[..]), (OTHER, b"_\r\n"), (CLIENT, b"$-1\r\n")] {
                assert_eq!(
                    answer(fd, &[b"GET", &channel]),
                    nil,
                    "ANOTHER'S PROTOCOL: short {short}"
                );
            }
            // The cell's last own command is the other's: a close takes no key of it.
            assert_eq!(answer(CLIENT, &[b"CLIENT", b"ID"]), ids[0]);
            assert_eq!(answer(OTHER, &[b"QUIT"]), b"+OK\r\n");
            assert_eq!(answer(CLIENT, &[b"PING"]), b"+PONG\r\n", "ANOTHER'S CLOSE: short {short}");
            assert_eq!(rig.closed(HERE), [OTHER], "ANOTHER'S CLOSE: short {short}");
        }
    }

    /// What a client reads from a node of `cells` cells: `commands`, one pipeline each.
    fn read_from(cells: u16, short: bool, batch: bool, commands: &[Vec<&[u8]>]) -> Vec<Vec<u8>> {
        let mut rig = Rig::new(cells);
        for cell in &mut rig.cells {
            cell.plane.shared.deasync_dispatch.set(short);
            cell.plane.set_fabric_apply_prefetch(batch);
        }
        rig.accept(HERE, CLIENT);
        let answer = |argv: &Vec<&[u8]>| {
            let before = rig.written(HERE, CLIENT).len();
            rig.send(HERE, CLIENT, &frame(argv));
            rig.rounds(16);
            rig.written(HERE, CLIENT)[before..].to_vec()
        };
        commands.iter().map(answer).collect()
    }

    /// A command of keys of two cells answers as a node of one cell does, and leaves the same
    /// values: the part its connection's cell runs and each leg it sends out, a key named twice
    /// on either side among them. Read on both dispatch paths, the owner's applies one by one and
    /// as a batch.
    #[test]
    fn a_command_of_two_cells_keys_answers_as_one_cell_does() {
        let node = node(false);
        let (here, there) = (node.keys_on(HERE as u16, "h", 3), node.keys_on(OWNER, "t", 3));
        let [h0, h1, h2] = [&here[0][..], &here[1][..], &here[2][..]];
        let [t0, t1, t2] = [&there[0][..], &there[1][..], &there[2][..]];
        let all: Vec<&[u8]> = vec![b"MGET", h0, t0, h1, t1, h2, t2];
        let commands: Vec<Vec<&[u8]>> = vec![
            vec![b"MSET", h0, b"1", t0, b"2", h1, b"3", t1, b"4"],
            all.clone(),
            vec![b"MSET", t0, b"5", h0, b"6", t0, b"7", h0, b"8"],
            all.clone(),
            vec![b"MSETNX", h2, b"9", t0, b"9"],
            all.clone(),
            vec![b"MSETNX", h2, b"10", t2, b"11"],
            all.clone(),
            vec![b"EXISTS", h0, t0, h0, t0, b"none"],
            vec![b"TOUCH", h1, t1, t1],
            vec![b"DEL", h0, t0, h0],
            vec![b"UNLINK", t1, h1, t1],
            all,
        ];
        let want = read_from(1, false, false, &commands);
        assert!(want.iter().all(|reply| !reply.starts_with(b"-")), "VACUOUS: {want:?}");
        for (short, batch) in [(false, false), (false, true), (true, false), (true, true)] {
            let read = read_from(2, short, batch, &commands);
            for ((argv, want), read) in commands.iter().zip(&want).zip(&read) {
                let [want, read] = [want, read].map(|reply| String::from_utf8_lossy(reply));
                let words: Vec<_> = argv.iter().map(|word| String::from_utf8_lossy(word)).collect();
                assert_eq!(read, want, "{words:?}, short {short}, batch {batch}");
            }
        }
    }

    /// A client that types a program's command is told it is unknown, and nothing runs (ADR-0115):
    /// read in PARSE or behind a command of the pump's, on both dispatch paths, in both scopes, its
    /// key this cell's or another's.
    #[test]
    fn a_program_s_command_is_unknown_to_a_client_on_every_path() {
        let internal = |meta: &&inf_wire::CommandMeta| meta.flags.contains(CmdFlags::INTERNAL);
        let names: Vec<&str> = inf_wire::COMMANDS.iter().filter(internal).map(|m| m.name).collect();
        assert!(names.contains(&"INF.TAKE") && names.contains(&"INF.PUT"), "VACUOUS: {names:?}");
        for (named, short) in [(false, false), (false, true), (true, false), (true, true)] {
            let mut rig = node(named);
            rig.cells[HERE].plane.shared.deasync_dispatch.set(short);
            rig.accept(HERE, CLIENT);
            for key in [rig.key_on(HERE as u16, "h"), rig.key_on(OWNER, "t")] {
                for (name, queued) in names.iter().flat_map(|name| [(name, false), (name, true)]) {
                    let before = rig.written(HERE, CLIENT).len();
                    let ahead = if queued { frame(&[b"PUBLISH", b"c", b"m"]) } else { Vec::new() };
                    let typed = frame(&[name.as_bytes(), &key, b"new", b"-1"]);
                    let (set, get) = (frame(&[b"SET", &key, b"old"]), frame(&[b"GET", &key]));
                    rig.send(HERE, CLIENT, &[set, ahead, typed, get].concat());
                    rig.rounds(32);
                    let read = String::from_utf8(rig.written(HERE, CLIENT)[before..].to_vec());
                    let read = read.expect("text");
                    let leg = format!("{name}, named {named}, short {short}, queued {queued}");
                    let sent = if queued { "+OK\r\n:0\r\n" } else { "+OK\r\n" };
                    let refused = format!("{sent}-ERR unknown command '{name}'");
                    assert!(read.starts_with(&refused), "IT RAN: {leg}: {read:?}");
                    assert!(read.ends_with("\r\n$3\r\nold\r\n"), "IT WROTE: {leg}: {read:?}");
                }
            }
        }
    }

    /// The owner's replies to `argvs`, one apply each at `slot`, or at each command's own.
    fn replies(named: bool, slot: Option<KeySlot>, argvs: &[&[&[u8]]]) -> Vec<Vec<u8>> {
        let rig = node(named);
        let (owner, now) = (&rig.cells[usize::from(OWNER)].plane.shared, rig.clock.now());
        let reply = |argv: &&[&[u8]]| {
            let args = ApplyArgs::new(argv).expect("args fit");
            let slot = slot.unwrap_or_else(|| SlotRouter::slot_of(argv[1]));
            let (token, cmd, program) = (FabricToken(1), 2, false);
            let op = match named {
                false => Op::Apply { token, slot, cmd, args, program },
                true => {
                    let lane = inf_fabric::LaneNumber::default();
                    Op::ApplyNs { token, slot, cmd, ns: NS.0, args, program, lane }
                }
            };
            let mut scratch = ReplyStream::new(Vec::new());
            let (mut staged, mut orphans) = (Vec::new(), 0);
            let from = CellId(HERE as u16);
            handle_fabric_op(owner, now, from, op, &mut scratch, &mut staged, &mut orphans);
            match staged.first() {
                Some((_, _, StagedReply::Bytes(start, end, _))) => {
                    scratch.as_bytes()[*start..*end].to_vec()
                }
                // One key's `DEL` answers its count, for its origin to add up.
                Some((_, _, StagedReply::Int(count))) => format!("int {count}").into_bytes(),
                _ => panic!("{argv:?} is answered with bytes or a count"),
            }
        };
        argvs.iter().map(reply).collect()
    }

    /// No owner reads the slot of a frame: its replies are the same at any.
    #[test]
    fn an_owner_s_replies_are_equal_at_any_slot() {
        let key = &node(false).key_on(OWNER, "k")[..];
        let argvs: [&[&[u8]]; 6] = [
            &[b"SET", key, b"value"],
            &[b"GET", key],
            &[b"OBJECT", b"ENCODING", key],
            &[b"INCR", key],
            &[b"DEL", key],
            &[b"GET", key],
        ];
        for named in [false, true] {
            let own = replies(named, None, &argvs);
            assert_eq!(own[1], b"$5\r\nvalue\r\n", "VACUOUS: the owner holds what it is sent");
            assert_ne!(own[5], own[1], "VACUOUS: the owner ends what it held");
            for slot in [0, 1, 8_191, 8_192, 16_383] {
                let slot = KeySlot::new(slot).expect("a slot");
                assert_eq!(replies(named, Some(slot), &argvs), own, "named {named}, {slot}");
            }
        }
    }

    /// Both passes over every command's keys, against the plain reading of them: each key's owner,
    /// the first's kept.
    #[test]
    fn the_passes_answer_as_the_keys_read_one_by_one() {
        let words: Vec<Vec<u8>> = (0..12).map(|n| format!("w{n}").into_bytes()).collect();
        let mut seen = [0u32; 3];
        for cells in 1..=4 {
            let router = SlotRouter::new_contiguous(cells);
            let (cell, owner) = (CellId(0), |key: &[u8]| router.cell_of(SlotRouter::slot_of(key)));
            for meta in &inf_wire::COMMANDS {
                for (len, start) in (1..=5).flat_map(|len| (0..8).map(move |start| (len, start))) {
                    let mut argv: Vec<&[u8]> = vec![meta.name.as_bytes()];
                    argv.extend(words[start..].iter().take(len).map(Vec::as_slice));
                    let keys: Vec<&[u8]> = extract_keys_iter(meta, &argv).collect();
                    let first = keys.first().map(|key| (owner(key), SlotRouter::slot_of(key)));
                    let read = |routed: Routed| (routed.owner, routed.slot);
                    let beyond = keys.iter().any(|key| owner(key) != cell);
                    let together = keys.iter().all(|key| Some(owner(key)) == first.map(|f| f.0));
                    let leg = format!("{argv:?} of {cells} cells");
                    let got = beyond_cell(router, cell, meta, &argv).map(read);
                    assert_eq!(got, first.filter(|_| beyond), "beyond: {leg}");
                    let got = one_owner(router, &keys).map(read);
                    assert_eq!(got, first.filter(|_| together), "one owner: {leg}");
                    seen[0] += u32::from(beyond);
                    seen[1] += u32::from(!together);
                    seen[2] += u32::from(first.is_none());
                }
            }
        }
        assert!(seen.iter().all(|&count| count > 0), "VACUOUS: {seen:?}");
    }
}
