//! A row's reply is of its class (ADR-0143 A1.2): every row of both
//! registries is run at its longest replies, and what a reply is made of is
//! read from its bytes and from what the test stored, never from the row.

use super::*;

use inf_server::limits::{
    JSON_FIXED_REPLY_BYTES_MAX, NOTICE_REPLY_BYTES_MAX, fixed_reply_bytes_max,
};
use inf_server::{ConnCx, execute_slices};
use inf_store::Keyspace;
use inf_wire::{COMMANDS, CmdFlags, FixedShape, Protocol, ReadSpec, ReplyClass};

/// `{S}` of a fixture: a stored string over a chunk.
static STORED: [u8; 70_000] = [b's'; 70_000];
/// `{A}`: an argument over a chunk.
static ARGUMENT: [u8; 70_000] = [b'a'; 70_000];
/// `{N}`: a key's or a channel's name, as a key the first cell's, where a
/// `SCAN` begins; `k` and `l` are the second's and the third's of four.
const NAME: [u8; 198] = [b'n'; 198];
/// Members of `{D}`, so a path's matches answer more than any fixed shape.
const MEMBERS: usize = 200;
/// Rows whose longest reply a fixed shape would hold and whose class is one
/// above: they are promised more than they write, never less.
const ABOVE: [(&str, ReplyClass); 1] = [("DEBUG", ReplyClass::Generated)];

/// `{D}`: a document of [`MEMBERS`] members.
fn document() -> Vec<u8> {
    let member = r#"{"s":"ab","a":[1,2],"o":{"x":0},"n":1,"b":true}"#;
    format!("[{}]", vec![member; MEMBERS].join(",")).into_bytes()
}

/// The longest replies of the forms every build answers, a run a line: the
/// commands it needs and last the one that is judged, none of them answering
/// an error. `{U}` is a number no other run has, `{L}` 56 letters, `~` a space
/// inside an argument.
const EVERYWHERE: &str = "
PING {A}
ECHO {A}
HELLO
QUIT
SET k {S} | GET k
SET k {S} | SET k v
SET k {S} | SET k v NX
SETNX k v
SET k {S} | SETNX k v
SETEX k 100 v
PSETEX k 100000 v
SET k {S} | GETSET k v
SET k {S} | GETDEL k
MSET k {S} l v | DEL k l
MSET k {S} l v | EXISTS k l
SET k {S} | TYPE k
SET k 41 | INCR k
SET k -9223372036854775807 | DECR k
SET k 41 | INCRBY k 9000
SET k 41 | DECRBY k 9000
SET k {S} | APPEND k v
SET k {S} | STRLEN k
SET k {S} | EXPIRE k 100
SET k {S} | PEXPIRE k 100000
SETEX k 100000 v | TTL k
SETEX k 100000 v | PTTL k
SETEX k 100 {S} | PERSIST k
INFO
COMMAND
MSET k {S} l {S} | MGET k l
MSET k {S} l {S}
MSETNX k {S} l {S}
SET l v | MSETNX k v l v
SET k {S} | GETRANGE k 0 -1
SET k {S} | SETRANGE k 5 v
SET k {S} | GETEX k EX 100
SET k -2.2250738585072014e-308 | INCRBYFLOAT k 0
SET k {S} | SUBSTR k 0 -1
SET k {S} | RENAME k l
SET k {S} | RENAMENX k l
SET k {S} | COPY k l
MSET k {S} l v | TOUCH k l
MSET k {S} l v | UNLINK k l
MSET k {S} l v | DBSIZE
SET {N} v | KEYS n*
SET {N} v | RANDOMKEY
SET {N} v | SCAN 0 COUNT 100000
SET k {S} | FLUSHDB
SET k {S} | FLUSHALL
OBJECT HELP
SET k {S} | OBJECT ENCODING k
SET k {S} | DEBUG OBJECT k
SET k {S} | EXPIREAT k 99999999999
SET k {S} | PEXPIREAT k 99999999999999
SETEX k 100 {S} | EXPIRETIME k
SETEX k 100 {S} | PEXPIRETIME k
SELECT 1
CONFIG GET *
CLIENT SETNAME {N} | CLIENT LIST
LOLWUT
SUBSCRIBE {N} m
SUBSCRIBE {N} | SUBSCRIBE m | UNSUBSCRIBE
PSUBSCRIBE {N} m
PSUBSCRIBE {N} | PSUBSCRIBE m | PUNSUBSCRIBE
PUBLISH {N} v
PUBSUB CHANNELS
INF.NS CREATE w{U}{L} | INF.NS CREATE x{U}{L} | INF.NS CREATE y{U}{L} | INF.NS LIST
INF.CKPT WAIT
INF.CKPT WAIT | BGSAVE
INF.CKPT WAIT | LASTSAVE
SET k {S} | INF.TAKE k
SET k {S} | INF.PEEK k
INF.PUT k {S} -1
SET k {S} | INF.PUT k v -1 NX
";

/// The document engine's.
const DOCUMENTS: &str = r#"
JSON.SET k $ {D}
JSON.SET k $ {D} | JSON.SET k $ 1 NX
JSON.SET k $ {D} | JSON.GET k
JSON.SET k $ {D} | JSON.MGET k k $
JSON.SET k $ {D} | JSON.DEL k $[*].n
JSON.SET k $ {D} | JSON.FORGET k $[*].n
JSON.SET k $ {D} | JSON.TYPE k $[*].s
JSON.SET k $ {D} | JSON.NUMINCRBY k $[*].n 1
JSON.SET k $ {D} | JSON.NUMMULTBY k $[*].n 2
JSON.SET k $ {D} | JSON.STRAPPEND k $[*].s "c"
JSON.SET k $ {D} | JSON.STRLEN k $[*].s
JSON.SET k $ {D} | JSON.TOGGLE k $[*].b
JSON.SET k $ {D} | JSON.CLEAR k $[*].a
JSON.SET k $ {D} | JSON.ARRAPPEND k $[*].a 3
JSON.SET k $ {D} | JSON.ARRINSERT k $[*].a 0 3
JSON.SET k $ {D} | JSON.ARRINDEX k $[*].a 2
JSON.SET k $ {D} | JSON.ARRLEN k $[*].a
JSON.SET k $ {D} | JSON.ARRPOP k $[*].a
JSON.SET k $ {D} | JSON.ARRTRIM k $[*].a 0 0
JSON.SET k $ {D} | JSON.OBJKEYS k $[*].o
JSON.SET k $ {D} | JSON.OBJLEN k $[*].o
JSON.SET k $ {D} | JSON.MERGE k $ {"x":1}
JSON.SET k $ {D} | JSON.DEBUG MEMORY k
JSON.DEBUG MEMORY m
"#;

/// The command table's.
const QUERIES: &str = "
INF.NS CREATE c{U} | INF.IDX CREATE i ON c{U} PATH $.n TYPE f64
INF.NS CREATE d{U} | INF.IDX CREATE i ON d{U} PATH $.n TYPE f64 | INF.IDX DROP i ON d{U}
INF.IDX LIST
INF.NS CREATE r{U} | INF.IDX CREATE i ON r{U} PATH $.n TYPE f64 | INF.IDX REBUILD i ON r{U}
INF.NS CREATE q{U} | INF.NS USE q{U} | JSON.SET {N} $ {D} | \
INF.QL SELECT~*~FROM~q{U}~WHERE~$key~=~'{N}'
INF.NS CREATE e{U} | INF.QL EXPLAIN SELECT~*~FROM~e{U}~WHERE~$key~=~'{N}'~AND~s~=~'{N}'
";

fn argv_of(command: &str, run: usize) -> Vec<Vec<u8>> {
    let name = String::from_utf8(NAME.to_vec()).expect("ascii");
    let argument = |word: &str| match word {
        "{S}" => STORED.to_vec(),
        "{A}" => ARGUMENT.to_vec(),
        "{D}" => document(),
        _ => {
            let word = word.replace("{N}", &name).replace("{L}", &"l".repeat(56));
            word.replace("{U}", &run.to_string()).replace('~', " ").into_bytes()
        }
    };
    command.split(' ').map(argument).collect()
}

/// Whether the command a run ends with is the form `name`: its first word,
/// or its first two where they name a form of `forms`.
fn names(run: &str, name: &str, forms: &[&str]) -> bool {
    let command = run.rsplit(" | ").next().expect("a run has a command");
    let mut words = command.match_indices(' ').map(|(at, _)| &command[..at]).chain([command]);
    let one = words.next().expect("a command has a name");
    words.next().filter(|two| forms.contains(two)).unwrap_or(one) == name
}

/// Who asks: a client of the node, or a program's context, which alone may
/// name an `INTERNAL` row.
enum Asker {
    Client(TcpStream),
    Program(Box<Keyspace>, Box<ConnCx>),
}

impl Asker {
    fn new(node: &Node, internal: bool, proto: Protocol) -> Asker {
        if internal {
            let census = inf_foundation::bounded::CapCensus::new(CellId(0)).0;
            let store = Keyspace::new(StoreConfig::default(), &census);
            let cx = ConnCx::try_default().expect("fixture cache allocation");
            return Asker::Program(
                Box::new(store),
                Box::new(ConnCx { proto, program: true, ..cx }),
            );
        }
        let mut client = Asker::Client(node.connect());
        if proto == Protocol::Resp3 {
            let hello = client.ask(&argv_of("HELLO 3", 0));
            assert!(hello.starts_with(b"%"), "RESP3");
        }
        client
    }

    /// Everything the command answers; a client that `QUIT` closed too.
    fn ask(&mut self, argv: &[Vec<u8>]) -> Vec<u8> {
        let argv: Vec<&[u8]> = argv.iter().map(Vec::as_slice).collect();
        match self {
            Asker::Client(stream) => {
                stream.write_all(&cmd(&argv)).expect("write");
                match read_through_ping(stream) {
                    Ok(reply) | Err(reply) => reply,
                }
            }
            Asker::Program(store, cx) => {
                let mut reply = inf_wire::OpenReply::new(Vec::new());
                execute_slices(&argv, store, cx, Nanos(1), reply.reply());
                reply.finish().into_bytes()
            }
        }
    }
}

/// A form of either registry, as the test reads it.
struct Row {
    name: String,
    reply: ReplyClass,
    write: bool,
    internal: bool,
    /// The position of its first key; 0 without one.
    first_key: usize,
    reads: ReadSpec,
}

/// Every form of both registries that this build answers.
fn rows() -> Vec<Row> {
    let legacy = COMMANDS.iter().filter(|m| cfg!(feature = "doc") || !m.name.starts_with("JSON."));
    let mut rows: Vec<Row> = legacy
        .map(|meta| Row {
            name: meta.name.to_owned(),
            reply: meta.reply,
            write: meta.flags.contains(CmdFlags::WRITE),
            internal: meta.flags.contains(CmdFlags::INTERNAL),
            first_key: usize::from(meta.keys.first),
            reads: meta.reads,
        })
        .collect();
    let mut form = |name: String, reply: ReplyClass| {
        let reads = ReadSpec::None;
        rows.push(Row { name, reply, write: false, internal: false, first_key: 0, reads });
    };
    for listed in inf_wire::rows().filter(|_| cfg!(feature = "query")) {
        if let Some(reply) = listed.reply {
            form(listed.name.to_owned(), reply);
        }
        for sub in listed.subs {
            form(format!("{} {}", listed.name, sub.name), sub.form.reply);
        }
    }
    rows
}

/// The class `reply` shows, by the bytes it holds of what the test stored
/// and sent, and else by its length.
fn class_of(row: &Row, reply: &[u8], read_document: bool) -> ReplyClass {
    let held = |bytes: &[u8]| {
        let frame = bulk_frame(bytes);
        reply.windows(frame.len()).filter(|window| *window == frame).count()
    };
    let line = reply.iter().position(|&byte| byte == b'\n').map_or(0, |at| at + 1);
    let verb = bulk_frame(row.name.to_ascii_lowercase().as_bytes());
    let long = reply.len() > JSON_FIXED_REPLY_BYTES_MAX;
    match (held(&STORED), held(&NAME) > 0) {
        _ if reply[line..].starts_with(&verb) => ReplyClass::Confirmation,
        (0, true) if held(&document()) > 0 => ReplyClass::Page,
        (0, true) => ReplyClass::Enumeration,
        (0, false) if held(&ARGUMENT) > 0 => ReplyClass::Argv,
        (0, false) if !long => ReplyClass::Fixed(shape_of(&[reply])),
        (0, false) if !read_document => ReplyClass::Generated,
        (_, _) if row.write => ReplyClass::OwnResult,
        (0, false) => ReplyClass::Documents,
        (1, _) => ReplyClass::Value,
        (_, _) => ReplyClass::Values,
    }
}

/// The narrowest shape that holds every reply, by their form alone.
fn shape_of(replies: &[&[u8]]) -> FixedShape {
    let null = |reply: &[u8]| matches!(reply, b"$-1\r\n" | b"_\r\n");
    let integer = |reply: &[u8]| reply.starts_with(b":");
    let number = |reply: &[u8]| {
        let text = String::from_utf8_lossy(reply);
        let payload = text.lines().nth(1).map(str::parse::<f64>);
        reply.starts_with(b"$") && matches!(payload, Some(Ok(_)))
    };
    let all = |of: &dyn Fn(&[u8]) -> bool| replies.iter().all(|reply| of(reply));
    if all(&|reply| matches!(reply, b":0\r\n" | b":1\r\n")) {
        FixedShape::Count
    } else if all(&|reply| reply == b"+OK\r\n" || null(reply)) {
        FixedShape::Status
    } else if all(&|reply| integer(reply) || null(reply)) {
        FixedShape::Integer
    } else if all(&number) {
        FixedShape::Number
    } else {
        FixedShape::Notice
    }
}

/// A command run after what it needs, on a connection of its own over an
/// empty keyspace: its reply and the class it shows.
fn run(
    node: &Node,
    row: &Row,
    commands: &[Vec<Vec<u8>>],
    proto: Protocol,
) -> (Vec<u8>, ReplyClass) {
    let mut asker = Asker::new(node, row.internal, proto);
    assert_eq!(asker.ask(&argv_of("FLUSHALL", 0)), b"+OK\r\n", "no key of an earlier run");
    let (last, needed) = commands.split_last().expect("a run has a command");
    // An error line is of no class, and by its form alone it would pass for a
    // notice: so no command of a run answers one, the judged one included.
    let mut answer = |argv: &[Vec<u8>]| {
        let reply = asker.ask(argv);
        let shown = String::from_utf8_lossy(&reply[..reply.len().min(80)]).into_owned();
        assert!(!reply.starts_with(b"-"), "{}: a command of its run: {shown}", row.name);
        reply
    };
    for argv in needed {
        answer(argv);
    }
    let key = last.get(row.first_key).filter(|_| row.first_key > 0);
    let read_document =
        key.is_some_and(|key| answer(&[b"TYPE".to_vec(), key.clone()]) == b"+ReJSON-RL\r\n");
    let reply = answer(last);
    let class = class_of(row, &reply, read_document);
    (reply, class)
}

/// Each row's longest replies, in RESP2 and RESP3, are of the class its
/// column states; a fixed row's are of the narrowest shape that holds them
/// and within its bound, and its option, where it has one, answers the
/// stored value. A row without a run is red, and so is a run that no row
/// names. On one cell each command runs where its client is; on four its
/// reply is another cell's, or gathered of several.
#[test]
fn every_row_answers_a_reply_of_its_class() {
    for cells in [1, 4] {
        every_row_of_a_node(cells);
    }
}

fn every_row_of_a_node(cells: u16) {
    let dir = temp_data_dir(&format!("reply-class-{cells}"));
    let node = Node::start_durable(cells, &dir);
    let mut audience = node.connect();
    for command in ["SUBSCRIBE {N}", "PSUBSCRIBE {N}"] {
        let argv = argv_of(command, 0);
        audience.write_all(&cmd(&[&argv[0], &argv[1]])).expect("write");
        assert!(read_through_ping(&mut audience).is_ok(), "an audience of two subscriptions");
    }
    let engines = [
        (EVERYWHERE, true),
        (DOCUMENTS, cfg!(feature = "doc")),
        (QUERIES, cfg!(feature = "query")),
    ];
    let built = engines.iter().filter(|(_, built)| *built).flat_map(|(runs, _)| runs.lines());
    let mut fixtures: Vec<&str> = built.filter(|line| !line.is_empty()).collect();
    let mut longest = vec![0; FixedShape::ALL.len()];
    let mut runs = 0;
    let mut red = Vec::new();
    let rows = rows();
    let forms: Vec<&str> = rows.iter().map(|row| row.name.as_str()).collect();
    for row in &rows {
        let (of_row, others) = fixtures.iter().partition(|line| names(line, &row.name, &forms));
        fixtures = others;
        if of_row.is_empty() {
            red.push(format!("{}: no fixture", row.name));
        }
        let mut replies = Vec::new();
        for proto in [Protocol::Resp2, Protocol::Resp3] {
            for line in &of_row {
                runs += 1;
                let commands: Vec<_> = line.split(" | ").map(|text| argv_of(text, runs)).collect();
                replies.push(run(&node, row, &commands, proto));
                let ReadSpec::WithOption(option) = row.reads else { continue };
                let mut with_option = commands;
                with_option.last_mut().expect("a command").push(option.to_vec());
                let (_, class) = run(&node, row, &with_option, proto);
                if class != ReplyClass::OwnResult {
                    red.push(format!("{}: its option answers {class:?}", row.name));
                }
            }
        }
        let bytes: Vec<&[u8]> = replies.iter().map(|(reply, _)| reply.as_slice()).collect();
        let above = ABOVE.iter().find(|(name, _)| *name == row.name);
        for (reply, class) in &replies {
            let class = match (class, above) {
                (ReplyClass::Fixed(_), Some((_, above))) => *above,
                (ReplyClass::Fixed(_), None) => ReplyClass::Fixed(shape_of(&bytes)),
                (_, _) => *class,
            };
            if class != row.reply {
                let shown = String::from_utf8_lossy(&reply[..reply.len().min(60)]).into_owned();
                let stated = row.reply;
                red.push(format!("{}: {stated:?}, and {class:?} by {shown:?}", row.name));
            }
            if let ReplyClass::Fixed(shape) = row.reply {
                let bound = fixed_reply_bytes_max(shape);
                if reply.len() > bound {
                    red.push(format!("{}: {} B over {shape:?}'s {bound}", row.name, reply.len()));
                }
                let at = FixedShape::ALL.iter().position(|of| *of == shape).expect("in ALL");
                longest[at] = longest[at].max(reply.len());
            }
        }
    }
    assert!(red.is_empty(), "{} red:\n{}", red.len(), red.join("\n"));
    assert!(fixtures.is_empty(), "no row is named by {fixtures:?}");
    for (shape, longest) in FixedShape::ALL.iter().zip(&longest) {
        if matches!(shape, FixedShape::Status | FixedShape::Count | FixedShape::Integer) {
            assert_eq!(*longest, fixed_reply_bytes_max(*shape), "{shape:?}'s bound is reached");
        }
    }
    drop(audience);
    node.stop();
    std::fs::remove_dir_all(&dir).ok();
}

/// The widest notice is `HELLO`'s map, its client id the longest integer:
/// exactly the shape's bound, so a longer version or field moves the bound.
#[test]
fn hello_is_the_widest_notice() {
    let mut store = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(CellId(0)).0,
    );
    let cx = ConnCx::try_default().expect("fixture cache allocation");
    let mut cx = ConnCx { id: 1 << 63, ..cx };
    let mut widest = 0;
    for proto in [b"2".as_slice(), b"3"] {
        let mut reply = inf_wire::OpenReply::new(Vec::new());
        execute_slices(&[b"HELLO", proto], &mut store, &mut cx, Nanos(1), reply.reply());
        widest = widest.max(reply.finish().into_bytes().len());
    }
    assert_eq!(widest, NOTICE_REPLY_BYTES_MAX);
}
