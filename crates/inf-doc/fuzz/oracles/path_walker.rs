//! The reference walker of a path walk (ADR-0217 D6): what a program matches,
//! and the document entries its walk charges, in the order it charges them.
//!
//! It interprets the program's AST over the document's model and recurses
//! where the engine keeps frames; a document nests at most 128 containers,
//! which bounds it. It shares with the engine only the AST and the model, and
//! names only what the crate exports, so `path_program` and inf-doc's
//! `path_meter` test compile this one copy.

use inf_doc::model::Value;
use inf_doc::path::{Member, PathProgram, Segment, SliceSpec};

/// A row of the walk's charge rule, for the engagement check.
#[derive(Copy, Clone, Debug)]
pub enum Row {
    DescendSelf,
    DescendChild,
    AnyChild,
    UnionMember,
    KeyFound,
    KeyAbsent,
    KeyCompare,
    IndexFound,
    IndexAbsent,
    IndexFromEnd,
    SliceForward,
    SliceFromEnd,
    SliceBackward,
}

pub const ROWS: [Row; 13] = [
    Row::DescendSelf,
    Row::DescendChild,
    Row::AnyChild,
    Row::UnionMember,
    Row::KeyFound,
    Row::KeyAbsent,
    Row::KeyCompare,
    Row::IndexFound,
    Row::IndexAbsent,
    Row::IndexFromEnd,
    Row::SliceForward,
    Row::SliceFromEnd,
    Row::SliceBackward,
];

/// What a walk charged, whether it passed its limit, and what it matched.
pub struct Walker<'v> {
    limit: u64,
    pub spent: u64,
    /// The charge past the limit: it spends nothing and ends the walk.
    pub refused: bool,
    /// Charges made under each row of the rule.
    pub rows: [u64; ROWS.len()],
    at: Vec<u32>,
    pub matches: Vec<(Vec<u32>, &'v Value)>,
}

/// The walk is past its limit and goes no further.
struct Refused;

type Walk = Result<(), Refused>;

/// Bytes one charge of a compare covers, spelled here from the rule.
pub const BLOCK: usize = 64;

impl<'v> Walker<'v> {
    /// The whole walk, whatever it charges.
    pub fn run(program: &PathProgram, root: &'v Value) -> Walker<'v> {
        Walker::run_within(program, root, u64::MAX)
    }

    /// The walk a meter of `limit` entries admits.
    pub fn run_within(program: &PathProgram, root: &'v Value, limit: u64) -> Walker<'v> {
        let mut walker = Walker {
            limit,
            spent: 0,
            refused: false,
            rows: [0; ROWS.len()],
            at: Vec::new(),
            matches: Vec::new(),
        };
        walker.refused = walker.walk(&program.decode().segments, root).is_err();
        walker
    }

    fn charge(&mut self, entries: usize, row: Row) -> Walk {
        let charged = self.spent + entries as u64;
        if charged > self.limit {
            return Err(Refused);
        }
        self.spent = charged;
        if entries > 0 {
            self.rows[row as usize] += 1;
        }
        Ok(())
    }

    fn walk(&mut self, path: &[Segment], node: &'v Value) -> Walk {
        let Some((segment, rest)) = path.split_first() else {
            self.matches.push((self.at.clone(), node));
            return Ok(());
        };
        match segment {
            Segment::Descend(inner) => self.descend(inner, rest, node),
            selector => self.select(selector, rest, node),
        }
    }

    /// The node itself, then each child the same way.
    fn descend(&mut self, inner: &Segment, rest: &[Segment], node: &'v Value) -> Walk {
        self.charge(1, Row::DescendSelf)?;
        self.select(inner, rest, node)?;
        for (ord, child) in children(node) {
            self.charge(1, Row::DescendChild)?;
            self.at.push(ord);
            self.descend(inner, rest, child)?;
            self.at.pop();
        }
        Ok(())
    }

    fn select(&mut self, selector: &Segment, rest: &[Segment], node: &'v Value) -> Walk {
        match (selector, node) {
            (Segment::Child(name), Value::Obj(entries)) => self.key(name, rest, entries),
            (Segment::ChildAny, _) => {
                for (ord, child) in children(node) {
                    self.charge(1, Row::AnyChild)?;
                    self.enter(ord as usize, child, rest)?;
                }
                Ok(())
            }
            (Segment::Index(index), Value::Arr(items)) => self.index(*index, rest, items),
            (Segment::Slice(spec), Value::Arr(items)) => self.slice(spec, rest, items),
            (Segment::Union(members), _) => {
                for member in members {
                    self.charge(1, Row::UnionMember)?;
                    let member = match member {
                        Member::Name(name) => Segment::Child(name.clone()),
                        Member::Index(index) => Segment::Index(*index),
                        Member::Slice(spec) => Segment::Slice(*spec),
                    };
                    self.select(&member, rest, node)?;
                }
                Ok(())
            }
            (Segment::Descend(_), _) => panic!("the grammar nests no descend"),
            (Segment::Child(_) | Segment::Index(_) | Segment::Slice(_), _) => Ok(()),
        }
    }

    fn enter(&mut self, ord: usize, child: &'v Value, rest: &[Segment]) -> Walk {
        self.at.push(u32::try_from(ord).expect("a test document"));
        self.walk(rest, child)?;
        self.at.pop();
        Ok(())
    }

    /// One an entry passed, and one more a block past the first for a key of
    /// the needle's length.
    fn key(&mut self, name: &[u8], rest: &[Segment], entries: &'v [(String, Value)]) -> Walk {
        let blocks = if name.len() > BLOCK { name.len().div_ceil(BLOCK) } else { 1 };
        let found = entries.iter().position(|(key, _)| key.as_bytes() == name);
        let passed = found.map_or(entries.len(), |ord| ord + 1);
        for (key, _) in &entries[..passed] {
            match key.len() == name.len() {
                true if blocks > 1 => self.charge(blocks, Row::KeyCompare)?,
                _ if found.is_some() => self.charge(1, Row::KeyFound)?,
                _ => self.charge(1, Row::KeyAbsent)?,
            }
        }
        match found {
            Some(ord) => self.enter(ord, &entries[ord].1, rest),
            None => Ok(()),
        }
    }

    fn index(&mut self, index: i64, rest: &[Segment], items: &'v [Value]) -> Walk {
        let len = i128::try_from(items.len()).expect("a length");
        let mut ordinal = i128::from(index);
        if index < 0 {
            self.charge(items.len(), Row::IndexFromEnd)?;
            ordinal += len;
            if ordinal < 0 {
                return Ok(());
            }
        }
        if ordinal >= len {
            return self.charge(items.len(), Row::IndexAbsent);
        }
        let ord = usize::try_from(ordinal).expect("in the array");
        self.charge(ord + 1, Row::IndexFound)?;
        self.enter(ord, &items[ord], rest)
    }

    fn slice(&mut self, spec: &SliceSpec, rest: &[Segment], items: &'v [Value]) -> Walk {
        let len = i128::try_from(items.len()).expect("a length");
        let step = i128::from(spec.step.unwrap_or(1));
        let bound = |bound: Option<i64>| {
            let bound = i128::from(bound?);
            Some(if bound < 0 { bound + len } else { bound })
        };
        let negative = |bound: Option<i64>| bound.is_some_and(|bound| bound < 0);
        if step < 0 {
            self.charge(items.len(), Row::SliceBackward)?;
            let mut at = bound(spec.start).unwrap_or(len - 1).clamp(-1, len - 1);
            let stop = bound(spec.end).unwrap_or(-1).clamp(-1, len - 1);
            while at > stop {
                let ord = usize::try_from(at).expect("in the array");
                self.charge(ord + 1, Row::SliceBackward)?;
                self.enter(ord, &items[ord], rest)?;
                at += step;
            }
            return Ok(());
        }
        if negative(spec.start) || negative(spec.end) {
            self.charge(items.len(), Row::SliceFromEnd)?;
        }
        let start = bound(spec.start).unwrap_or(0).max(0);
        let stop = bound(spec.end).unwrap_or(len).clamp(0, len);
        for (ord, item) in items.iter().enumerate() {
            let at = i128::try_from(ord).expect("an ordinal");
            if at >= stop {
                return Ok(());
            }
            self.charge(1, Row::SliceForward)?;
            if at >= start && (at - start) % step == 0 {
                self.enter(ord, item, rest)?;
            }
        }
        Ok(())
    }
}

fn children(node: &Value) -> Vec<(u32, &Value)> {
    let values: Vec<&Value> = match node {
        Value::Obj(entries) => entries.iter().map(|(_, value)| value).collect(),
        Value::Arr(items) => items.iter().collect(),
        Value::Null | Value::Bool(_) | Value::I64(_) | Value::F64(_) | Value::Str(_) => Vec::new(),
    };
    (0u32..).zip(values).collect()
}
