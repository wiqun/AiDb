#![forbid(unsafe_code)]
//! 第 3 级同机同参数性能基准对比套件 (`AiDb` vs `RocksDB`).

mod metrics;
mod scenarios_adv;
mod scenarios_rw;

use aidb_blackbox_tests::adapter::AiDbAdapter;
#[cfg(feature = "rocksdb-backend")]
use aidb_blackbox_tests::adapter::RocksDbAdapter;
use aidb_blackbox_tests::contract::KvEngine;
use tempfile::TempDir;

use metrics::BenchResult;

struct BenchFilter {
    scenario: Option<u8>,
    engine: String,
    quick: bool,
}

fn parse_args() -> BenchFilter {
    let mut scenario = None;
    let mut engine = "all".to_string();
    let mut quick = std::env::var("AIDB_BENCH_QUICK")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);

    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--scenario" if i + 1 < args.len() => {
                scenario = args[i + 1].parse::<u8>().ok();
                i += 2;
            }
            "--engine" if i + 1 < args.len() => {
                engine = args[i + 1].to_ascii_lowercase();
                i += 2;
            }
            "--quick" => {
                quick = true;
                i += 1;
            }
            _ => i += 1,
        }
    }
    BenchFilter {
        scenario,
        engine,
        quick,
    }
}

fn run_for_engine<E: KvEngine>(filter: &BenchFilter) -> Vec<BenchResult> {
    let tmp = TempDir::new().expect("tempdir");
    let probe = E::open(tmp.path(), &scenarios_rw::bench_cfg()).expect("probe");
    println!("* {}", probe.active_config_notes());
    drop(probe);

    let mut out = Vec::new();
    let want = |id: u8| filter.scenario.is_none() || filter.scenario == Some(id);
    if want(1) {
        eprintln!("[bench] {} -> S1", E::ENGINE_NAME);
        out.extend(scenarios_rw::run_scenario_1::<E>(filter.quick));
    }
    if want(2) {
        eprintln!("[bench] {} -> S2", E::ENGINE_NAME);
        out.extend(scenarios_rw::run_scenario_2::<E>(filter.quick));
    }
    if want(3) {
        eprintln!("[bench] {} -> S3", E::ENGINE_NAME);
        out.extend(scenarios_rw::run_scenario_3::<E>(filter.quick));
    }
    if want(4) {
        eprintln!("[bench] {} -> S4", E::ENGINE_NAME);
        out.extend(scenarios_adv::run_scenario_4::<E>(filter.quick));
    }
    if want(5) {
        eprintln!("[bench] {} -> S5", E::ENGINE_NAME);
        out.extend(scenarios_adv::run_scenario_5::<E>(filter.quick));
    }
    if want(6) {
        eprintln!("[bench] {} -> S6", E::ENGINE_NAME);
        out.extend(scenarios_adv::run_scenario_6::<E>(filter.quick));
    }
    out
}

fn main() {
    let filter = parse_args();
    println!(
        "=== AiDb vs RocksDB Benchmark Suite (quick={}) ===",
        filter.quick
    );
    let mut all = Vec::new();
    if filter.engine == "all" || filter.engine == "aidb" {
        all.extend(run_for_engine::<AiDbAdapter>(&filter));
    }
    #[cfg(feature = "rocksdb-backend")]
    if filter.engine == "all" || filter.engine == "rocksdb" {
        all.extend(run_for_engine::<RocksDbAdapter>(&filter));
    }

    println!();
    println!(
        "| 场景 | 引擎 | QPS | MB/s | P50 (us) | P99 (us) | P999 (us) | Max (us) | Total Hit | Data Hit | 备注 |"
    );
    println!("| :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :--- |");
    for row in &all {
        row.print_row();
    }
}
