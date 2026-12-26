//! What the build refuses, one doctest for each refusal and shape, beside a
//! twin that builds: the macro writes both from one text, so the twin
//! differs from the refused code by the fault alone (ADR-0143 A2.5). The
//! twin is the guard on stable, where rustdoc does not compare the code.

macro_rules! prelude {
    () => {
        "use inf_wire::{check_legacy_rows, check_rows, CmdFlags, CommandId, CommandMeta};
use inf_wire::{CommandRow, Fan, Form, Forms, InSubscriberMode, KeySpec, SubId, SubRow, TableId};
use inf_wire::{ReadSpec, ReplyClass, ValueSpec, WhenUnavailable};
macro_rules! formf { ($id:ident, $arity:expr, $flags:ident) => { Form { sub: SubId::$id,
    arity: $arity, flags: CmdFlags::$flags, unavailable: WhenUnavailable::Refused,
    subscriber: InSubscriberMode::Refused, fan: Fan::Local,
    reply: ReplyClass::Generated } } }
macro_rules! form { ($id:ident, $arity:expr) => { formf!($id, $arity, NONE) } }
macro_rules! sub { ($name:expr, $id:ident, $arity:expr) => {
    SubRow { name: $name, form: form!($id, $arity) } } }
macro_rules! row { ($id:ident, $name:expr, $flags:ident, $forms:expr) => {
    CommandRow { id: TableId::$id, name: $name, row_flags: CmdFlags::$flags, forms: $forms } } }
"
    };
}

macro_rules! refused {
    ($name:ident, $code:literal, $head:expr, [$fault:literal, $fix:literal], $tail:literal) => {
        #[doc = concat!("```compile_fail,", $code, "\n", prelude!(), $head, $fault, $tail, "\n```")]
        #[doc = concat!("\n```\n", prelude!(), $head, $fix, $tail, "\n```")]
        mod $name {}
    };
}

/// One refusal of a sub-row list, at each shape that holds one.
macro_rules! refused_subs {
    ($subs:ident, $subs_or_other:ident, [$fault:literal, $fix:literal], $rest:literal) => {
        refused!(
            $subs,
            "E0080",
            concat!("const _: () = Forms::Subs { subs: &["),
            [$fault, $fix],
            $rest
        );
        refused!(
            $subs_or_other,
            "E0080",
            concat!("const _: () = Forms::SubsOrOther { base: form!(Ql, -2), subs: &["),
            [$fault, $fix],
            $rest
        );
    };
}

refused_subs!(no_sub_row, no_sub_row_or_other, ["", "sub!(\"A\", IdxDrop, 2)"], "] }.check();");
refused_subs!(
    sub_rows_over_max,
    sub_rows_over_max_or_other,
    ["sub!(\"Q\", IdxDrop, 2), ", ""],
    "sub!(\"A\", IdxDrop, 2), sub!(\"B\", IdxDrop, 2), sub!(\"C\", IdxDrop, 2),
    sub!(\"D\", IdxDrop, 2), sub!(\"E\", IdxDrop, 2), sub!(\"F\", IdxDrop, 2),
    sub!(\"G\", IdxDrop, 2), sub!(\"H\", IdxDrop, 2), sub!(\"I\", IdxDrop, 2),
    sub!(\"J\", IdxDrop, 2), sub!(\"K\", IdxDrop, 2), sub!(\"L\", IdxDrop, 2),
    sub!(\"M\", IdxDrop, 2), sub!(\"N\", IdxDrop, 2), sub!(\"O\", IdxDrop, 2),
    sub!(\"P\", IdxDrop, 2)] }.check();"
);
refused_subs!(
    sub_name_empty,
    sub_name_empty_or_other,
    ["sub!(\"\"", "sub!(\"A\""],
    ", IdxDrop, 2)] }.check();"
);
refused_subs!(
    sub_name_over_bound,
    sub_name_over_bound_or_other,
    ["sub!(\"AAAAAAAAAAAAAAAAAA\"", "sub!(\"AAAAAAAAAAAAAAAAA\""],
    ", IdxDrop, 2)] }.check();"
);
refused_subs!(
    sub_name_lower_case,
    sub_name_lower_case_or_other,
    ["sub!(\"AbC\"", "sub!(\"ABC\""],
    ", IdxDrop, 2)] }.check();"
);
refused_subs!(
    sub_name_outside_the_set,
    sub_name_outside_the_set_or_other,
    ["sub!(\"A_C\"", "sub!(\"A-C\""],
    ", IdxDrop, 2)] }.check();"
);
refused_subs!(
    sub_name_twice,
    sub_name_twice_or_other,
    ["sub!(\"B\"", "sub!(\"C\""],
    ", IdxDrop, 2), sub!(\"A\", IdxList, 2), sub!(\"B\", IdxCreate, 2)] }.check();"
);
refused_subs!(
    sub_arity_unreachable,
    sub_arity_unreachable_or_other,
    ["sub!(\"A\", IdxDrop, 1)", "sub!(\"A\", IdxDrop, 2)"],
    "] }.check();"
);

/// A flag no form may hold, at each shape: the fence is the row's, a write
/// class is no flag of a form, and no form streams by a flag.
macro_rules! refused_flag {
    ($plain:ident, $subs:ident, $base:ident, $sub_of_other:ident, $flag:literal) => {
        refused!(
            $plain,
            "E0080",
            "const _: () = Forms::Plain(formf!(Ql, -2, ",
            [$flag, "LOADING"],
            ")).check();"
        );
        refused!(
            $subs,
            "E0080",
            "const _: () = Forms::Subs { subs: &[SubRow { name: \"A\",
    form: formf!(IdxDrop, 2, ",
            [$flag, "DENYOOM"],
            ") }] }.check();"
        );
        refused!(
            $base,
            "E0080",
            "const _: () = Forms::SubsOrOther { base: formf!(Ql, -2, ",
            [$flag, "FAST"],
            "), subs: &[sub!(\"A\", IdxDrop, 2)] }.check();"
        );
        refused!(
            $sub_of_other,
            "E0080",
            "const _: () = Forms::SubsOrOther { base: form!(Ql, -2),
    subs: &[SubRow { name: \"A\", form: formf!(IdxDrop, 2, ",
            [$flag, "ADMIN"],
            ") }] }.check();"
        );
    };
}

refused_flag!(plain_internal, subs_internal, base_internal, other_sub_internal, "INTERNAL");
refused_flag!(plain_readonly, subs_readonly, base_readonly, other_sub_readonly, "READONLY");
refused_flag!(plain_write, subs_write, base_write, other_sub_write, "WRITE");
refused_flag!(plain_streamed, subs_streamed, base_streamed, other_sub_streamed, "STREAMED");

refused!(
    base_refuses_argc_2,
    "E0080",
    "const _: () = Forms::SubsOrOther { base: form!(Ql, ",
    ["-3", "-2"],
    "), subs: &[sub!(\"A\", IdxDrop, 3)] }.check();"
);
refused!(
    base_refuses_an_exact_sub_row,
    "E0080",
    "const _: () = Forms::SubsOrOther { base: form!(Ql, 2), subs: &[sub!(\"A\", IdxDrop, ",
    ["3", "2"],
    ")] }.check();"
);
refused!(
    base_refuses_an_open_sub_row,
    "E0080",
    "const _: () = Forms::SubsOrOther { base: form!(Ql, ",
    ["2", "-2"],
    "), subs: &[sub!(\"A\", IdxDrop, -2)] }.check();"
);
refused!(
    subs_with_a_base,
    "E0559",
    "const _: Forms = Forms::Subs { ",
    ["base: form!(Ql, -2), ", ""],
    "subs: &[sub!(\"A\", IdxDrop, 2)] };"
);

refused!(
    row_flag_not_internal,
    "E0080",
    "const _: () = check_rows(&[row!(InfQl, \"T.A\", ",
    ["WRITE", "INTERNAL"],
    ", Forms::Plain(form!(Ql, -2)))]);"
);
refused!(
    row_forms_unchecked,
    "E0080",
    "const _: () = check_rows(&[row!(InfQl, \"T.A\", NONE, Forms::Subs { subs: &[",
    ["", "sub!(\"A\", IdxDrop, 2)"],
    "] })]);"
);
refused!(
    sub_id_in_two_rows,
    "E0080",
    "const _: () = check_rows(&[row!(InfQl, \"T.A\", NONE, Forms::Plain(form!(Ql, -2))),
    row!(InfIdx, \"T.B\", NONE, Forms::Plain(form!(",
    ["Ql", "IdxList"],
    ", -2)))]);"
);
refused!(
    sub_id_in_two_sub_rows,
    "E0080",
    "const _: () = check_rows(&[row!(InfQl, \"T.A\", NONE, Forms::Subs { subs: &[
    sub!(\"A\", IdxDrop, 2), sub!(\"B\", ",
    ["IdxDrop", "IdxList"],
    ", 2)] })]);"
);
refused!(
    sub_id_in_a_base_and_its_sub_row,
    "E0080",
    "const _: () = check_rows(&[row!(InfQl, \"T.A\", NONE, Forms::SubsOrOther {
    base: form!(Ql, -2), subs: &[sub!(\"A\", ",
    ["Ql", "IdxDrop"],
    ", 2)] })]);"
);
refused!(
    row_name_empty,
    "E0080",
    "const _: () = check_rows(&[row!(InfQl, \"",
    ["", "T"],
    "\", NONE, Forms::Plain(form!(Ql, -2)))]);"
);
refused!(
    row_name_over_bound,
    "E0080",
    "const _: () = check_rows(&[row!(InfQl, \"AAAAAAAAAAAAAAAA",
    ["A", ""],
    "\", NONE, Forms::Plain(form!(Ql, -2)))]);"
);
refused!(
    row_name_a_legacy_command,
    "E0080",
    "const _: () = check_rows(&[row!(InfQl, \"",
    ["GET", "GOT"],
    "\", NONE, Forms::Plain(form!(Ql, -2)))]);"
);
refused!(
    row_name_a_legacy_command_in_lower_case,
    "E0080",
    "const _: () = check_rows(&[row!(InfQl, \"",
    ["json.debug", "json.debut"],
    "\", NONE, Forms::Plain(form!(Ql, -2)))]);"
);
refused!(
    row_name_twice,
    "E0080",
    "const _: () = check_rows(&[row!(InfQl, \"",
    ["t.b", "t.c"],
    "\", NONE, Forms::Plain(form!(Ql, -2))),
    row!(InfIdx, \"T.A\", NONE, Forms::Plain(form!(IdxDrop, -2))),
    row!(InfIdx, \"T.B\", NONE, Forms::Plain(form!(IdxList, -2)))]);"
);

refused!(
    a_table_id_where_an_old_lane_takes_a_command_id,
    "E0308",
    "fn old_lane(_: CommandId) {}\nold_lane(",
    ["TableId::InfQl", "CommandId::Get"],
    ");"
);
refused!(
    a_table_row_where_an_old_lane_takes_a_legacy_row,
    "E0308",
    "static ROW: CommandRow = row!(InfQl, \"INF.QL\", NONE, Forms::Plain(form!(Ql, -2)));
let _ = inf_wire::arity_ok(",
    ["&ROW", "&inf_wire::COMMANDS[0]"],
    ", 2);"
);
refused!(
    a_form_cast_to_a_number,
    "E0605",
    "let _: usize = ",
    ["SubId::Ql as usize", "core::mem::size_of::<SubId>()"],
    ";"
);
refused!(
    a_table_command_cast_to_a_number,
    "E0605",
    "let _: u8 = ",
    ["TableId::InfQl as u8", "u8::from(TableId::InfQl == TableId::InfIdx)"],
    ";"
);
refused!(
    a_table_name_found_past_resolve_name,
    "E0624",
    "let _ = ",
    ["inf_wire::TABLE.find(b\"T.A\")", "inf_wire::resolve_name(&inf_wire::TABLE, b\"T.A\")"],
    ";"
);
refused!(
    a_ninety_second_legacy_row,
    "E0080",
    "const META: CommandMeta = CommandMeta { id: CommandId::Get, name: \"GET\", arity: 2,
    flags: CmdFlags::NONE, keys: KeySpec::ONE, value: ValueSpec::None,
    reads: ReadSpec::None, reply: ReplyClass::Value };
    const _: () = check_legacy_rows(&[META; ",
    ["92", "91"],
    "]);"
);

// The reply column has no default, in either registry (ADR-0143 A1.2).
refused!(
    a_legacy_row_without_its_reply,
    "E0063",
    "const _: CommandMeta = CommandMeta { id: CommandId::Get, name: \"GET\", arity: 2,
    flags: CmdFlags::NONE, keys: KeySpec::ONE, value: ValueSpec::None, reads: ReadSpec::None",
    ["", ", reply: ReplyClass::Value"],
    " };"
);
refused!(
    a_form_without_its_reply,
    "E0063",
    "const _: Form = Form { sub: SubId::Ql, arity: -2, flags: CmdFlags::NONE, fan: Fan::Local,
    unavailable: WhenUnavailable::Refused, subscriber: InSubscriberMode::Refused",
    ["", ", reply: ReplyClass::Page"],
    " };"
);

refused!(
    index_of_an_uneven_bucket_count,
    "E0080",
    "const _: inf_wire::RowIndex<",
    ["3", "4"],
    "> = inf_wire::RowIndex::build(&[]);"
);
refused!(
    index_of_one_bucket,
    "E0080",
    "const _: inf_wire::RowIndex<",
    ["1", "2"],
    "> = inf_wire::RowIndex::build(&[]);"
);
refused!(
    index_of_two_names_in_one_bucket,
    "E0080",
    "const _: inf_wire::RowIndex<16> = inf_wire::RowIndex::build(&[
    row!(InfQl, \"",
    ["T.B", "T.A"],
    "\", NONE, Forms::Plain(form!(Ql, -2))),
    row!(InfIdx, \"T.B\", NONE, Forms::Plain(form!(IdxList, -2)))]);"
);
refused!(
    an_index_of_a_row_its_check_refuses,
    "E0080",
    "const _: inf_wire::RowIndex<16> = inf_wire::RowIndex::build(&[row!(InfIdx, \"T.A\", NONE,
    Forms::Subs { subs: &[sub!(\"",
    ["create", "CREATE"],
    "\", IdxCreate, 3)] })]);"
);
