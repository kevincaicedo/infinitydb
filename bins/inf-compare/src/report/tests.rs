use super::*;

fn env() -> Env {
    Env {
        kernel: "test".into(),
        cores: 1,
        governor: "unknown".into(),
        epp: "unknown".into(),
        git_sha: "test".into(),
        git_dirty: true,
        memtier_version: "test".into(),
        redisbench_version: "test".into(),
        envcheck: None,
        tier: "DEV-TIER".into(),
        binding: false,
        reasons: vec![],
    }
}

fn params() -> Params {
    Params {
        placement: None,
        stamp_secs: 0,
        replicates: 3,
        mode: "host + attach".into(),
        generators: "memtier".into(),
        duration: 1,
        threads: 1,
        clients: 1,
        data_size: 16,
        keyspace: 10,
        pipelines: vec![1],
        fill_secs: 1,
        rb_requests: 10,
        crosscheck_pct: 25.0,
        maxmemory_mb: None,
        rate: None,
        data_root: None,
        device_stat: None,
        redis_no_auto_rewrite: false,
        node: None,
    }
}

#[test]
fn durability_is_reported_per_engine_and_attached_servers_are_unverified() {
    let (env, params) = (env(), params());
    let engines = [
        EngineConfig {
            artifact: "fixture".into(),
            label: "redis",
            version: "test".into(),
            mode: "host",
            durability: Some(Durability::Everysec),
            launch_cmd: "redis-server --appendonly yes --appendfsync everysec".into(),
            peak_rss_mib: None,
        },
        EngineConfig {
            artifact: "fixture".into(),
            label: "dragonfly",
            version: "test".into(),
            mode: "attach",
            durability: None,
            launch_cmd: "attached".into(),
            peak_rss_mib: None,
        },
    ];
    let report = render(&env, &params, &engines, &[], &[]);
    assert!(report.contains("| Engine | Mode | Version | Durability |"), "{report}");
    assert!(report.contains("| redis | host | test | everysec |"), "{report}");
    assert!(report.contains("| dragonfly | attach | test | unverified (attached) |"), "{report}");
    assert!(!report.contains("durability=everysec"), "{report}");
    assert!(!report.contains("infinitydb ran"), "{report}");
    assert!(report.contains("CPU isolation unverified"), "{report}");
    assert!(!report.contains("process tree was allowed the same"), "{report}");
}

fn cell(workload: &'static str, surface: Surface, ops_per_sec: f64) -> Cell {
    Cell {
        replicate: 1,
        ordinal: 1,
        engine: "infinitydb",
        workload,
        surface,
        pipeline: 16,
        memtier: Some(memtier::Metrics {
            ops_per_sec,
            avg_ms: 1.0,
            p50_ms: 1.0,
            p99_ms: 1.0,
            p999_ms: 1.0,
            max_ms: None,
            offered_ops_per_sec: None,
            reply_bytes: Some(1_080.0),
        }),
        redisbench: None,
        rss_mib: None,
        server_cpu_pct: None,
        device_mib_written: None,
        persistence_delta: None,
    }
}

/// The head names the node's file (ADR-0254 D5), and no node when none ran.
#[test]
fn the_head_names_the_node() {
    let of = |node: Option<&str>| {
        render(&env(), &Params { node: node.map(str::to_owned), ..params() }, &[], &[], &[])
    };
    assert!(of(Some("the file")).contains("| InfinityDB node | the file |"));
    assert!(!of(None).contains("InfinityDB node"));
}

/// A `ql` lane is headed as absolute context, and no table of a comparison
/// holds it: every line that names it stands under that head.
#[test]
fn a_query_lane_is_absolute_context_and_enters_no_comparison() {
    const HEAD: &str = "## Absolute context — no competitor exists for `INF.QL`";
    let render = |cells: &[Cell]| render(&env(), &params(), &[], cells, &[]);
    let report = render(&[
        cell("ql-point", Surface::Query, 100.0),
        cell("set", Surface::Strings, 50.0),
        cell("json-get", Surface::Json, 60.0),
    ]);
    let (compared, context) = report.split_once(HEAD).expect("the head");
    let context = context.split("\n## ").next().expect("the section");
    assert!(!compared.contains("ql-point"), "{compared}");
    for lane in ["| set |", "| json-get |"] {
        assert!(compared.contains(lane) && !context.contains(lane), "{lane}: {report}");
    }
    assert!(context.contains("InfinityDB alone"), "{context}");
    assert!(context.contains("| ql-point | 16 | 1 | 1 | 1080 |"), "{context}");
    assert!(context.contains("| ql-point | 16 | memtier | ops/s | 1 | 100.000 |"), "{context}");
    assert!(context.contains("| ql-point | 16 | 1 | 1 | 100 | closed loop |"), "{context}");
    assert_eq!(report.matches("| ql-point |").count(), context.matches("| ql-point |").count());

    let alone = render(&[cell("ql-range", Surface::Query, 100.0)]);
    assert!(alone.contains(HEAD) && !alone.contains("## Replicate summaries"), "{alone}");
    let without = render(&[cell("set", Surface::Strings, 50.0)]);
    assert!(!without.contains("Absolute context"), "{without}");
    assert!(without.contains("## Replicate summaries"), "{without}");
}

/// A leg offered a rate says what share of it memtier reached, and that it
/// fell short under nine tenths.
#[test]
fn a_leg_under_nine_tenths_of_its_offered_rate_is_flagged() {
    let read = |offered| {
        let mut leg = cell("set", Surface::Strings, 90.0);
        leg.memtier.as_mut().expect("a sample").offered_ops_per_sec = Some(offered);
        render(&env(), &params(), &[], &[leg], &[])
    };
    assert!(read(100).contains("| 90 | 0.90 |"));
    assert!(read(101).contains("| 90 | 0.89 \u{26a0} generator short |"));
    assert!(read(0).contains("| 90 | 90.00 |"), "no rate to divide by");
}
