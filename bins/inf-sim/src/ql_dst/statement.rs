//! A statement as the harness drives it: one value that renders its text and
//! is the oracle's own evaluator over the fields the harness generated. No
//! text is parsed and no compiler or predicate machine is called: the text is
//! rendered from this value, and the evaluator reads the same value.

/// A document's fields, as the harness generated them: `{"p":<p>,"t":"<t>",
/// "v":<stamp>,"x":"<pad>"}`. The pad's length and seed are kept; its bytes
/// are a function of the seed, the stamp of the whole write that set it, so a
/// merge of `t` and `v`, which replaces those two members in place, keeps it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Fields {
    pub(crate) p: i64,
    pub(crate) t: u8,
    pub(crate) pad: u32,
    pub(crate) seed: u64,
}

impl Fields {
    /// The byte the pad repeats.
    pub(crate) fn pad_byte(&self) -> u8 {
        b'a' + (self.seed % 26) as u8
    }
}

/// What a statement's access step reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Access {
    /// `FROM ns.by_p WHERE p >= lo AND p < hi`: half-open.
    Named { lo: i64, hi: i64 },
    /// `FROM ns WHERE p BETWEEN lo AND hi`: both bounds held.
    Path { lo: i64, hi: i64 },
    /// `FROM ns WHERE $key = 'pk'`.
    Point { pk: Vec<u8> },
    /// `FROM ns.by_x WHERE x = '<byte, len times>'`: the pads of one text.
    Text { byte: u8, len: u32 },
    /// `FROM ns.SCAN`: every document, in no order the client may assume.
    Scan,
}

/// The residual over `t`, a string every document carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Residual {
    None,
    Equals(u8),
    Differs(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Projection {
    Rows,
    Count,
}

/// One statement: its namespace, its index's name, its access step, its
/// residual, its projection and its `LIMIT`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Statement {
    pub(crate) ns: &'static str,
    pub(crate) index: &'static str,
    pub(crate) access: Access,
    pub(crate) residual: Residual,
    pub(crate) projection: Projection,
    pub(crate) limit: Option<u32>,
}

impl Statement {
    /// The statement's text, rendered from this value alone.
    pub(crate) fn text(&self) -> Vec<u8> {
        let head = match self.projection {
            Projection::Rows => "SELECT *",
            Projection::Count => "SELECT COUNT(*)",
        };
        let (ns, index) = (self.ns, self.index);
        let mut conditions: Vec<String> = Vec::new();
        let from = match &self.access {
            Access::Named { lo, hi } => {
                conditions.push(format!("p >= {lo} AND p < {hi}"));
                format!("{ns}.{index}")
            }
            Access::Path { lo, hi } => {
                conditions.push(format!("p BETWEEN {lo} AND {hi}"));
                ns.to_owned()
            }
            Access::Point { pk } => {
                conditions.push(format!("$key = '{}'", String::from_utf8_lossy(pk)));
                ns.to_owned()
            }
            Access::Text { byte, len } => {
                let text = char::from(*byte).to_string().repeat(*len as usize);
                conditions.push(format!("x = '{text}'"));
                format!("{ns}.{index}")
            }
            Access::Scan => format!("{ns}.SCAN"),
        };
        match self.residual {
            Residual::None => {}
            Residual::Equals(t) => conditions.push(format!("t = '{}'", char::from(t))),
            Residual::Differs(t) => conditions.push(format!("t != '{}'", char::from(t))),
        }
        let mut text = format!("{head} FROM {from}");
        if !conditions.is_empty() {
            text.push_str(" WHERE ");
            text.push_str(&conditions.join(" AND "));
        }
        if let Some(n) = self.limit {
            text.push_str(&format!(" LIMIT {n}"));
        }
        text.into_bytes()
    }

    /// Whether the document `pk` with `fields` meets the access step's range
    /// and the residual: the oracle's own evaluator.
    pub(crate) fn satisfies(&self, pk: &[u8], fields: &Fields) -> bool {
        let in_access = match &self.access {
            Access::Named { lo, hi } => *lo <= fields.p && fields.p < *hi,
            Access::Path { lo, hi } => *lo <= fields.p && fields.p <= *hi,
            Access::Point { pk: want } => want.as_slice() == pk,
            Access::Text { byte, len } => fields.pad_byte() == *byte && fields.pad == *len,
            Access::Scan => true,
        };
        let residual = match self.residual {
            Residual::None => true,
            Residual::Equals(t) => fields.t == t,
            Residual::Differs(t) => fields.t != t,
        };
        in_access && residual
    }

    /// Whether the statement's items rise in `p`: a range of `p` does, a
    /// point holds one item, a text's items are in their references' order
    /// and `.SCAN` pages in no order a client may assume.
    pub(crate) fn ordered(&self) -> bool {
        match self.access {
            Access::Named { .. } | Access::Path { .. } => true,
            Access::Point { .. } | Access::Text { .. } | Access::Scan => false,
        }
    }

    pub(crate) fn is_scan(&self) -> bool {
        matches!(self.access, Access::Scan)
    }

    pub(crate) fn is_point(&self) -> bool {
        matches!(self.access, Access::Point { .. })
    }
}

/// The text of the document `stamp` names: generated again from its fields to
/// compare with the bytes a page served.
pub(crate) fn document(stamp: u64, fields: &Fields) -> Vec<u8> {
    let mut text =
        format!(r#"{{"p":{},"t":"{}","v":{stamp},"x":""#, fields.p, char::from(fields.t))
            .into_bytes();
    text.resize(text.len() + fields.pad as usize, fields.pad_byte());
    text.extend_from_slice(br#""}"#);
    text
}

/// The patch of a merge that writes `fields`' `t` and the version `stamp`:
/// both members present, neither null nor an array, so each is replaced in
/// place and the document keeps its other members in their order.
pub(crate) fn merge_patch(stamp: u64, fields: &Fields) -> Vec<u8> {
    format!(r#"{{"t":"{}","v":{stamp}}}"#, char::from(fields.t)).into_bytes()
}

/// The stamp a document's text names: the digits after its `"v":`, read from
/// its first bytes, where the harness writes it.
pub(crate) fn stamp_of(text: &[u8]) -> Option<u64> {
    let at = text.windows(4).position(|w| w == br#""v":"#)? + 4;
    let digits = text[at..].iter().take_while(|b| b.is_ascii_digit()).count();
    std::str::from_utf8(&text[at..at + digits]).ok()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::{Access, Fields, Projection, Residual, Statement, document, merge_patch, stamp_of};

    fn range(projection: Projection, residual: Residual, limit: Option<u32>) -> Statement {
        let access = Access::Named { lo: 10, hi: 20 };
        Statement { ns: "qs", index: "by_p", access, residual, projection, limit }
    }

    #[test]
    fn the_forms_render_the_published_grammar() {
        let named = range(Projection::Rows, Residual::Equals(b'a'), None);
        assert_eq!(named.text(), b"SELECT * FROM qs.by_p WHERE p >= 10 AND p < 20 AND t = 'a'");
        let count = range(Projection::Count, Residual::Differs(b'b'), None);
        let want = b"SELECT COUNT(*) FROM qs.by_p WHERE p >= 10 AND p < 20 AND t != 'b'";
        assert_eq!(count.text(), want);
        let limit = range(Projection::Rows, Residual::None, Some(7));
        assert_eq!(limit.text(), b"SELECT * FROM qs.by_p WHERE p >= 10 AND p < 20 LIMIT 7");
        let path = Statement { access: Access::Path { lo: 1, hi: 2 }, ..limit.clone() };
        assert_eq!(path.text(), b"SELECT * FROM qs WHERE p BETWEEN 1 AND 2 LIMIT 7");
        let point = Statement {
            access: Access::Point { pk: b"d:1".to_vec() },
            residual: Residual::Equals(b'c'),
            limit: None,
            ..limit.clone()
        };
        assert_eq!(point.text(), b"SELECT * FROM qs WHERE $key = 'd:1' AND t = 'c'");
        let scan = Statement { access: Access::Scan, residual: Residual::None, ..point };
        assert_eq!(scan.text(), b"SELECT * FROM qs.SCAN");
        let access = Access::Text { byte: b'c', len: 3 };
        let text = Statement { index: "by_x", access, ..scan };
        assert_eq!(text.text(), b"SELECT * FROM qs.by_x WHERE x = 'ccc'");
    }

    #[test]
    fn the_evaluator_holds_each_bound_as_its_form_states_it() {
        let fields = |p, t| Fields { p, t, pad: 0, seed: 0 };
        let named = range(Projection::Rows, Residual::Equals(b'a'), None);
        assert!(named.satisfies(b"k", &fields(10, b'a')));
        assert!(!named.satisfies(b"k", &fields(20, b'a')));
        assert!(!named.satisfies(b"k", &fields(15, b'b')));
        let path = Statement { access: Access::Path { lo: 10, hi: 20 }, ..named };
        assert!(path.satisfies(b"k", &fields(20, b'a')));
        let differs = range(Projection::Count, Residual::Differs(b'b'), None);
        assert!(!differs.satisfies(b"k", &fields(12, b'b')));
        assert!(differs.satisfies(b"k", &fields(12, b'z')));
        let access = Access::Text { byte: b'c', len: 3 };
        let text = Statement { access, residual: Residual::None, ..differs };
        let pad = |pad, seed| Fields { p: 1, t: b'a', pad, seed };
        assert!(text.satisfies(b"k", &pad(3, 2)));
        assert!(!text.satisfies(b"k", &pad(4, 2)));
        assert!(!text.satisfies(b"k", &pad(3, 3)));
    }

    #[test]
    fn a_document_names_its_stamp_in_its_first_bytes() {
        let text = document(4_321, &Fields { p: -3, t: b'z', pad: 300, seed: 4_321 });
        assert!(text.starts_with(br#"{"p":-3,"t":"z","v":4321,"x":""#));
        assert_eq!(stamp_of(&text[..64]), Some(4_321));
        assert_eq!(text.len(), 30 + 300 + 2);
    }

    /// A merge's version keeps the pad its seed drew: only `t` and `v` move,
    /// in place, so the text differs from the base's in those bytes alone.
    #[test]
    fn a_merged_version_keeps_its_pad_by_its_seed() {
        let base = Fields { p: 7, t: b'a', pad: 40, seed: 11 };
        let merged = Fields { t: b'z', ..base };
        let (before, after) = (document(11, &base), document(12, &merged));
        assert!(after.starts_with(br#"{"p":7,"t":"z","v":12,"x":"lll"#));
        assert_eq!(before[before.len() - 42..], after[after.len() - 42..]);
        assert_eq!(merge_patch(12, &merged), br#"{"t":"z","v":12}"#);
        assert_ne!(document(12, &Fields { seed: 12, ..merged }), after);
    }
}
