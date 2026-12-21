//! JSONPath filter build fuzz (ADR-0246 D3, L9): arbitrary path text never
//! panics the filter path's compile or its VMs' build. A text the path
//! cache's compile reads as a filter path builds each filter into its
//! predicate program, or refuses it with a typed `FilterBuildError` (a
//! predicate bound): the builder's arms the parse excludes (an operand
//! count outside 2..=64, a legacy `@` path, a non-finite number, `IN`,
//! `BETWEEN`) are a release `unreachable!`, so a parse that admitted one
//! would panic here. The build is deterministic (L7), and each program it
//! makes decodes at the `from_bytes` trust boundary to its own bytes.

#![no_main]

use inf_doc::path::{CompiledPath, PATH_BYTES_CEILING, compile_filtered};
use inf_query::filter::VmFilters;
use inf_query::predicate::PredicateProgram;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(CompiledPath::Filtered(path)) = compile_filtered(data, PATH_BYTES_CEILING) else {
        return;
    };
    let count = path.filters().len();
    let built = VmFilters::compile(&path);
    match (&built, &VmFilters::compile(&path)) {
        (Ok(first), Ok(again)) => {
            for k in 0..count {
                let one = first.program(k).expect("a VM a filter");
                let two = again.program(k).expect("a VM a filter");
                assert_eq!(one.as_bytes(), two.as_bytes(), "the build is deterministic");
            }
            assert!(first.program(count).is_none(), "no VM past the path's filters");
        }
        (Err(first), Err(again)) => assert_eq!(first, again, "the refusal is deterministic"),
        (first, again) => panic!("one path built two ways: {first:?} / {again:?}"),
    }
    let Ok(filters) = built else { return };
    for k in 0..count {
        let program = filters.program(k).expect("a VM a filter");
        let decoded = PredicateProgram::from_bytes(program.as_bytes())
            .unwrap_or_else(|error| panic!("filter {k}'s program refused: {error:?}"));
        assert_eq!(decoded.as_bytes(), program.as_bytes(), "a built program decodes to itself");
    }
});
