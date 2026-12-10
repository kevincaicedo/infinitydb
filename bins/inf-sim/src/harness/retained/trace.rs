//! The model's trace, read back (DRR REPLY-BYTES-oracle §1.7; the model's
//! README, *The trace*, format 1): the checked-in fixtures alone, so it
//! decodes no untrusted bytes and L9's fuzz target does not bind it. It is
//! total all the same: a bad line is a typed error naming its line.

use std::collections::BTreeMap;

use super::oracle::{Atom, Config, Effect, Letter, Seen, Sid, VKind, Vid};

/// The trace format this reader takes.
const TRACE_FORMAT: i64 = 1;

/// One traced step: the oracle's step number, the command, the effects,
/// the cell's five counts and its queue, the violations the step added.
pub(crate) struct Step {
    pub(crate) tick: i64,
    pub(crate) command: Vec<Atom>,
    pub(crate) effects: Vec<Effect>,
    pub(crate) seen: Seen,
    pub(crate) found: Vec<(Letter, i64)>,
}

/// A trace read whole.
pub(crate) struct Trace {
    pub(crate) plant: Option<String>,
    pub(crate) config: Config,
    pub(crate) steps: Vec<Step>,
    pub(crate) drained: Vec<(Letter, i64)>,
    pub(crate) engaged: BTreeMap<String, i64>,
    /// `None` green, else the letters red, sorted.
    pub(crate) red: Option<Vec<Letter>>,
}

/// A line the reader refuses, with its 1-based number.
#[derive(Debug)]
pub(crate) struct BadLine {
    pub(crate) line: usize,
    pub(crate) why: String,
}

type Parsed<T> = Result<T, String>;

/// One token: an int, `-` for none, a word, or a tuple of those as `[a,b]`.
pub(crate) fn parse_atom(token: &str) -> Parsed<Atom> {
    if token == "-" {
        return Ok(Atom::None);
    }
    if let Some(inner) = token.strip_prefix('[').and_then(|t| t.strip_suffix(']')) {
        if inner.is_empty() {
            return Ok(Atom::Tuple(Vec::new()));
        }
        return inner.split(',').map(parse_scalar).collect::<Parsed<Vec<_>>>().map(Atom::Tuple);
    }
    parse_scalar(token)
}

fn parse_scalar(token: &str) -> Parsed<Atom> {
    if token == "-" {
        return Ok(Atom::None);
    }
    let digits = token.strip_prefix('-').unwrap_or(token);
    if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
        return token.parse::<i64>().map(Atom::Int).map_err(|e| format!("{token:?}: {e}"));
    }
    let mut bytes = token.bytes();
    let word = bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if word { Ok(Atom::Word(token.to_owned())) } else { Err(format!("no atom: {token:?}")) }
}

fn int(atom: &Atom) -> Parsed<i64> {
    match atom {
        Atom::Int(value) => Ok(*value),
        Atom::None | Atom::Word(_) | Atom::Tuple(_) => Err(format!("{atom:?} is not an int")),
    }
}

fn opt_int(atom: &Atom) -> Parsed<Option<i64>> {
    match atom {
        Atom::None => Ok(None),
        Atom::Int(_) | Atom::Word(_) | Atom::Tuple(_) => int(atom).map(Some),
    }
}

fn word(atom: &Atom) -> Parsed<&str> {
    match atom {
        Atom::Word(text) => Ok(text),
        Atom::None | Atom::Int(_) | Atom::Tuple(_) => Err(format!("{atom:?} is not a word")),
    }
}

fn opt_word(atom: &Atom) -> Parsed<Option<String>> {
    match atom {
        Atom::None => Ok(None),
        Atom::Int(_) | Atom::Word(_) | Atom::Tuple(_) => word(atom).map(|w| Some(w.to_owned())),
    }
}

fn ints(atom: &Atom) -> Parsed<Vec<i64>> {
    match atom {
        Atom::Tuple(items) => items.iter().map(int).collect(),
        Atom::None | Atom::Int(_) | Atom::Word(_) => Err(format!("{atom:?} is not a tuple")),
    }
}

fn letter(text: &str) -> Parsed<Letter> {
    let mut chars = text.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => Letter::of(c).ok_or_else(|| format!("no letter {c:?}")),
        _ => Err(format!("no letter {text:?}")),
    }
}

/// One `effect` line's tokens as the oracle reads them: its kind and fields.
pub(crate) fn effect(atoms: &[Atom]) -> Parsed<Effect> {
    let (kind, f) = atoms.split_first().ok_or("an empty effect")?;
    let arity = |n: usize| {
        if f.len() == n {
            Ok(())
        } else {
            Err(format!("{kind:?} takes {n} fields, has {}", f.len()))
        }
    };
    let vid = |i: usize| -> Parsed<Vid> { int(&f[i]) };
    let sid = |i: usize| -> Parsed<Sid> { int(&f[i]) };
    Ok(match word(kind)? {
        "alloc" => {
            arity(6)?;
            let kind = VKind::of(word(&f[1])?).ok_or_else(|| format!("no kind {:?}", f[1]))?;
            Effect::Alloc {
                vid: vid(0)?,
                kind,
                store: f[2].clone(),
                size: int(&f[4])?,
                owner: opt_int(&f[5])?,
            }
        }
        "link" => {
            arity(3)?;
            Effect::Link { vid: vid(0)?, store: f[1].clone(), key: f[2].clone() }
        }
        "unlink" => {
            arity(3)?;
            let held = match word(&f[2])? {
                "held" => true,
                "unheld" => false,
                other => return Err(format!("no answer {other:?}")),
            };
            Effect::Unlink { vid: vid(0)?, cause: word(&f[1])?.to_owned(), held }
        }
        "edit" => {
            arity(2)?;
            Effect::Edit { vid: vid(0)?, size: int(&f[1])? }
        }
        "free" => {
            arity(3)?;
            Effect::Free { vid: vid(0)?, store: f[2].clone() }
        }
        "arena_drop" => {
            arity(2)?;
            Effect::ArenaDrop { store: f[0].clone(), vids: ints(&f[1])? }
        }
        "ask" => {
            arity(1)?;
            Effect::Ask { sid: sid(0)? }
        }
        "admit" => {
            arity(2)?;
            Effect::Admit { sid: sid(0)? }
        }
        "charge_result" => {
            arity(2)?;
            Effect::ChargeResult { sid: sid(0)? }
        }
        "refuse" => {
            arity(1)?;
            Effect::Refuse { sid: sid(0)? }
        }
        "read" => {
            arity(2)?;
            Effect::Read { sid: sid(0)?, vid: vid(1)? }
        }
        "refill" => {
            arity(2)?;
            Effect::Refill { sid: sid(0)?, vid: vid(1)? }
        }
        "grow" => {
            arity(3)?;
            Effect::Grow { sid: sid(0)?, vid: vid(1)?, size: int(&f[2])? }
        }
        "drop_copy" => {
            arity(2)?;
            Effect::DropCopy { sid: sid(0)?, vid: vid(1)? }
        }
        "scan" => {
            arity(2)?;
            Effect::Scan { sid: sid(0)?, store: f[1].clone() }
        }
        "visit_end" => {
            arity(1)?;
            Effect::VisitEnd { sid: sid(0)? }
        }
        "answer" => {
            arity(3)?;
            Effect::Answer { sid: sid(0)?, what: word(&f[1])?.to_owned(), cause: opt_word(&f[2])? }
        }
        "doom" => {
            arity(1)?;
            Effect::Doom { sid: sid(0)? }
        }
        "return" => {
            arity(2)?;
            Effect::Return { sid: sid(0)?, vid: vid(1)? }
        }
        "end" => {
            arity(2)?;
            Effect::End { sid: sid(0)? }
        }
        other => return Err(format!("no effect kind {other:?}")),
    })
}

fn config(tokens: &[&str]) -> Parsed<Config> {
    let mut config = Config::default();
    if !tokens.len().is_multiple_of(2) {
        return Err("a config line is name value pairs".to_owned());
    }
    for pair in tokens.chunks(2) {
        let value = int(&parse_atom(pair[1])?)?;
        let field = match pair[0] {
            "max_value" => &mut config.max_value,
            "retained_cap" => &mut config.retained_cap,
            "result_cap" => &mut config.result_cap,
            "holder_cap" => &mut config.holder_cap,
            "ref_bytes" => &mut config.ref_bytes,
            "releases_per_turn" => &mut config.releases_per_turn,
            "charge_floor" => &mut config.charge_floor,
            "stall" => &mut config.stall,
            "reserve" => &mut config.reserve,
            // The driver's bound and the writer's answer: the oracle reads neither.
            "keys_per_stream_max" | "retained_spares_live" => continue,
            other => return Err(format!("no config field {other:?}")),
        };
        *field = value;
    }
    Ok(config)
}

fn violation(rest: &str) -> Parsed<(Letter, i64)> {
    let mut parts = rest.splitn(3, ' ');
    let which = letter(parts.next().unwrap_or_default())?;
    let tick = int(&parse_atom(parts.next().unwrap_or_default())?)?;
    Ok((which, tick))
}

fn counts(tokens: &[&str]) -> Parsed<[Option<i64>; 5]> {
    if tokens.len() != 5 {
        return Err(format!("counts takes five, has {}", tokens.len()));
    }
    let mut out = [None; 5];
    for (slot, token) in out.iter_mut().zip(tokens) {
        *slot = Some(int(&parse_atom(token)?)?);
    }
    Ok(out)
}

/// Where a `violation` line lands: the last step's, or the drain's.
enum Place {
    Nowhere,
    Step,
    Drained,
}

impl Trace {
    /// Reads a whole trace; the first bad line is the error.
    pub(crate) fn read(text: &str) -> Result<Trace, BadLine> {
        let body = text.strip_suffix('\n').ok_or(BadLine { line: 0, why: "no final LF".into() })?;
        let mut trace = Trace {
            plant: None,
            config: Config::default(),
            steps: Vec::new(),
            drained: Vec::new(),
            engaged: BTreeMap::new(),
            red: None,
        };
        let mut place = Place::Nowhere;
        let mut verdict = false;
        for (index, line) in body.split('\n').enumerate() {
            let bad = |why: String| BadLine { line: index + 1, why };
            if verdict {
                return Err(bad("a line after the verdict".into()));
            }
            trace.line(line, &mut place, &mut verdict).map_err(bad)?;
        }
        if verdict { Ok(trace) } else { Err(BadLine { line: 0, why: "no verdict".into() }) }
    }

    fn line(&mut self, line: &str, place: &mut Place, verdict: &mut bool) -> Parsed<()> {
        let (kind, rest) = line.split_once(' ').unwrap_or((line, ""));
        if kind == "violation" {
            let found = violation(rest)?;
            match place {
                Place::Step => self.last()?.found.push(found),
                Place::Drained => self.drained.push(found),
                Place::Nowhere => return Err("a violation before any step".into()),
            }
            return Ok(());
        }
        let tokens: Vec<&str> =
            if rest.is_empty() { Vec::new() } else { rest.split(' ').collect() };
        match kind {
            "trace" => {
                if tokens.first().map(|t| t.parse::<i64>()) != Some(Ok(TRACE_FORMAT)) {
                    return Err(format!(
                        "format {:?}, this reader takes {TRACE_FORMAT}",
                        tokens.first()
                    ));
                }
                let plant = tokens.windows(2).find(|w| w[0] == "plant").map(|w| parse_atom(w[1]));
                self.plant = match plant.transpose()? {
                    Some(Atom::Word(name)) => Some(name),
                    Some(Atom::None) | None => None,
                    Some(other) => return Err(format!("plant {other:?}")),
                };
            }
            "config" => self.config = config(&tokens)?,
            "step" => {
                let (tick, command) = tokens.split_first().ok_or("an empty step")?;
                let command = command.iter().map(|t| parse_atom(t)).collect::<Parsed<Vec<_>>>()?;
                let tick = int(&parse_atom(tick)?)?;
                let seen = Seen { counts: [Some(0); 5], queue: Vec::new() };
                self.steps.push(Step {
                    tick,
                    command,
                    effects: Vec::new(),
                    seen,
                    found: Vec::new(),
                });
                *place = Place::Step;
            }
            "result" => {}
            "effect" => {
                let atoms = tokens.iter().map(|t| parse_atom(t)).collect::<Parsed<Vec<_>>>()?;
                let effect = effect(&atoms)?;
                self.last()?.effects.push(effect);
            }
            "counts" => self.last()?.seen.counts = counts(&tokens)?,
            "queue" => {
                let queue: Parsed<Vec<Vid>> =
                    tokens.iter().map(|t| parse_atom(t).and_then(|a| int(&a))).collect();
                self.last()?.seen.queue = queue?;
            }
            "drained" => *place = Place::Drained,
            "engaged" => {
                let [key, count] = tokens[..] else { return Err("engaged takes two".into()) };
                parse_atom(key)?;
                self.engaged.insert(key.to_owned(), int(&parse_atom(count)?)?);
            }
            "verdict" => {
                *verdict = true;
                self.red = match tokens[..] {
                    ["green"] => None,
                    ["red", letters] => Some(
                        letters.chars().map(|c| letter(&c.to_string())).collect::<Parsed<_>>()?,
                    ),
                    _ => return Err(format!("no verdict {rest:?}")),
                };
            }
            other => return Err(format!("no record {other:?}")),
        }
        Ok(())
    }

    fn last(&mut self) -> Parsed<&mut Step> {
        self.steps.last_mut().ok_or_else(|| "a step's line before any step".to_owned())
    }
}
