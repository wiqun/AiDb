#![forbid(unsafe_code)]
//! 第 3 级同机同参数性能基准对比套件 (`AiDb` vs `RocksDB`).

mod metrics;
mod scenarios_business;
mod scenarios_generic;

use aidb_blackbox_tests::adapter::AiDbAdapter;
#[cfg(feature = "rocksdb-backend")]
use aidb_blackbox_tests::adapter::RocksDbAdapter;
use aidb_blackbox_tests::contract::{ContractCompression, KvEngine};
use tempfile::TempDir;

use metrics::{BenchResult, matches_scenario, select_median_round};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SuiteMode {
    Generic,
    Business,
    All,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum BenchProfile {
    Quick,
    Dev,
    Full,
}

impl BenchProfile {
    pub fn label(self) -> &'static str {
        match self {
            Self::Quick => "quick",
            Self::Dev => "dev",
            Self::Full => "full",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CompressionMode {
    Lz4,
    None,
    Both,
}

#[derive(Clone, Copy)]
pub struct BenchRunCfg {
    pub profile: BenchProfile,
    pub compression: ContractCompression,
    pub comp_tag: &'static str,
    pub show_comp_note: bool,
}

struct BenchFilter {
    suite: SuiteMode,
    scenario: Option<String>,
    engine: String,
    profile: BenchProfile,
    compression: CompressionMode,
    rounds: usize,
}

fn parse_suite(s: &str) -> SuiteMode {
    match s.to_ascii_lowercase().as_str() {
        "generic" => SuiteMode::Generic,
        "business" => SuiteMode::Business,
        _ => SuiteMode::All,
    }
}

fn parse_profile(s: &str) -> BenchProfile {
    match s.to_ascii_lowercase().as_str() {
        "quick" => BenchProfile::Quick,
        "full" => BenchProfile::Full,
        _ => BenchProfile::Dev,
    }
}

fn parse_compression(s: &str) -> CompressionMode {
    match s.to_ascii_lowercase().as_str() {
        "none" => CompressionMode::None,
        "both" => CompressionMode::Both,
        _ => CompressionMode::Lz4,
    }
}

fn parse_args() -> BenchFilter {
    let mut suite = SuiteMode::All;
    let mut scenario = None;
    let mut engine = "all".to_string();
    let mut profile = if std::env::var("AIDB_BENCH_QUICK")
        .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    {
        BenchProfile::Quick
    } else {
        BenchProfile::Dev
    };
    let mut compression = CompressionMode::Lz4;
    let mut rounds_arg: Option<usize> = None;
    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--suite" if i + 1 < args.len() => {
                suite = parse_suite(&args[i + 1]);
                i += 2;
            }
            "--scenario" if i + 1 < args.len() => {
                scenario = Some(args[i + 1].to_ascii_lowercase());
                i += 2;
            }
            "--engine" if i + 1 < args.len() => {
                engine = args[i + 1].to_ascii_lowercase();
                i += 2;
            }
            "--profile" if i + 1 < args.len() => {
                profile = parse_profile(&args[i + 1]);
                i += 2;
            }
            "--compression" if i + 1 < args.len() => {
                compression = parse_compression(&args[i + 1]);
                i += 2;
            }
            "--rounds" if i + 1 < args.len() => {
                rounds_arg = args[i + 1].parse::<usize>().ok().map(|n| n.max(1));
                i += 2;
            }
            "--quick" => {
                profile = BenchProfile::Quick;
                i += 1;
            }
            _ => i += 1,
        }
    }
    let rounds = rounds_arg.unwrap_or(if profile == BenchProfile::Full { 3 } else { 1 });
    BenchFilter {
        suite,
        scenario,
        engine,
        profile,
        compression,
        rounds,
    }
}

fn want_group(filter: &BenchFilter, group_id: &str, subs: &[&str], is_generic: bool) -> bool {
    if let Some(target) = &filter.scenario {
        let pat = target.trim().to_ascii_lowercase().replace('-', "_");
        return pat == group_id || subs.iter().any(|id| matches_scenario(Some(&pat), id));
    }
    match filter.suite {
        SuiteMode::Generic => is_generic,
        SuiteMode::Business => !is_generic,
        SuiteMode::All => true,
    }
}

type BenchCase = (
    &'static str,
    &'static [&'static str],
    bool,
    fn(&BenchRunCfg, Option<&str>) -> Vec<BenchResult>,
);

fn run_for_engine<E: KvEngine>(
    filter: &BenchFilter,
    run_cfg: &BenchRunCfg,
    print_notes: bool,
) -> Vec<BenchResult> {
    if print_notes {
        let tmp = TempDir::new().expect("tempdir");
        let probe = E::open(
            tmp.path(),
            &scenarios_generic::bench_cfg(run_cfg.compression),
        )
        .expect("probe");
        println!("* {}", probe.active_config_notes());
    }
    let mut out = Vec::new();
    let cases: [BenchCase; 10] = [
        (
            "write",
            &[
                "write_seq",
                "write_rand",
                "write_batch_nosync",
                "write_batch_sync",
            ],
            true,
            scenarios_generic::run_write_bench::<E>,
        ),
        (
            "read",
            &["read_hot_1pct", "read_cold", "read_miss_bloom"],
            true,
            scenarios_generic::run_read_bench::<E>,
        ),
        (
            "read_while_writing",
            &["read_while_writing"],
            true,
            scenarios_generic::run_read_while_writing::<E>,
        ),
        (
            "overwrite_steady",
            &["overwrite_steady"],
            true,
            scenarios_generic::run_overwrite_steady::<E>,
        ),
        (
            "ycsb_a_mixed",
            &["ycsb_a_mixed"],
            true,
            scenarios_generic::run_ycsb_a_mixed::<E>,
        ),
        (
            "ycsb_e_seekrandom",
            &["ycsb_e_seekrandom"],
            true,
            scenarios_generic::run_ycsb_e_seekrandom::<E>,
        ),
        (
            "scan_hotget",
            &["scan_hotget"],
            false,
            scenarios_business::run_scan_hotget::<E>,
        ),
        (
            "tombstone",
            &["tombstone_natural", "tombstone_compacted"],
            false,
            scenarios_business::run_tombstone_scan::<E>,
        ),
        (
            "hot_counter",
            &["hot_counter_merge", "hot_counter_rmw"],
            false,
            scenarios_business::run_hot_counter_merge::<E>,
        ),
        (
            "bulk",
            &["bulk_ingest_sst", "bulk_writebatch"],
            false,
            scenarios_business::run_bulk_ingest::<E>,
        ),
    ];
    let scenario_opt = filter.scenario.as_deref();
    for (group_id, subs, is_generic, runner) in cases {
        if want_group(filter, group_id, subs, is_generic) {
            eprintln!(
                "[bench] {} [{}] -> {group_id}",
                E::ENGINE_NAME,
                run_cfg.comp_tag
            );
            out.extend(runner(run_cfg, scenario_opt));
        }
    }
    out
}

fn run_one_round(
    filter: &BenchFilter,
    round_idx: usize,
    run_cfg: &BenchRunCfg,
    print_notes: bool,
) -> Vec<BenchResult> {
    let mut round_rows = Vec::new();
    let aidb_first = round_idx.is_multiple_of(2);
    let run_aidb = filter.engine == "all" || filter.engine == "aidb";
    #[cfg(feature = "rocksdb-backend")]
    let run_rdb = filter.engine == "all" || filter.engine == "rocksdb";
    if aidb_first {
        if run_aidb {
            round_rows.extend(run_for_engine::<AiDbAdapter>(filter, run_cfg, print_notes));
        }
        #[cfg(feature = "rocksdb-backend")]
        if run_rdb {
            round_rows.extend(run_for_engine::<RocksDbAdapter>(
                filter,
                run_cfg,
                print_notes,
            ));
        }
    } else {
        #[cfg(feature = "rocksdb-backend")]
        if run_rdb {
            round_rows.extend(run_for_engine::<RocksDbAdapter>(filter, run_cfg, false));
        }
        if run_aidb {
            round_rows.extend(run_for_engine::<AiDbAdapter>(filter, run_cfg, false));
        }
    }
    round_rows
}

fn main() {
    let filter = parse_args();
    let comp_cfgs: Vec<(ContractCompression, &'static str)> = match filter.compression {
        CompressionMode::Lz4 => vec![(ContractCompression::Lz4, "lz4")],
        CompressionMode::None => vec![(ContractCompression::None, "none")],
        CompressionMode::Both => vec![
            (ContractCompression::Lz4, "lz4"),
            (ContractCompression::None, "none"),
        ],
    };
    let show_comp_note = comp_cfgs.len() > 1;
    println!(
        "=== AiDb vs RocksDB Benchmark Suite (profile={}, rounds={}) ===",
        filter.profile.label(),
        filter.rounds
    );
    let mut rounds_data: Vec<Vec<BenchResult>> = Vec::with_capacity(filter.rounds);
    for round_idx in 0..filter.rounds {
        eprintln!("[bench] === Round {}/{} ===", round_idx + 1, filter.rounds);
        let mut round_rows = Vec::new();
        for (c_idx, &(compression, comp_tag)) in comp_cfgs.iter().enumerate() {
            let run_cfg = BenchRunCfg {
                profile: filter.profile,
                compression,
                comp_tag,
                show_comp_note,
            };
            round_rows.extend(run_one_round(
                &filter,
                round_idx,
                &run_cfg,
                round_idx == 0 && c_idx == 0,
            ));
        }
        rounds_data.push(round_rows);
    }
    let final_rows = select_median_round(&rounds_data);
    println!(
        "\n| 场景 | 引擎 | QPS | MB/s | P50 (us) | P99 (us) | P999 (us) | Max (us) | Total Hit | Data Hit | WA | SA | 备注 |"
    );
    println!(
        "| :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :--- |"
    );
    for row in &final_rows {
        row.print_row();
    }
}
