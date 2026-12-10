"""CLI 入口: run | compare | list."""

from __future__ import annotations

import argparse
import shutil
import tempfile
import tomllib
from datetime import datetime, timezone
from pathlib import Path

from runner.adapter import DbBenchAdapter
from runner.pipeline import BenchPipeline, ScenarioSpec, SubprocessExecutor
from runner.report import compare_reports, write_reports

BENCH_DIR = Path(__file__).resolve().parents[1]
REPO_ROOT = BENCH_DIR.parents[2]
DEFAULT_AIDB_BIN = REPO_ROOT / "target" / "release" / "examples" / "db_bench"


def _load_profile(name: str) -> list[ScenarioSpec]:
    path = BENCH_DIR / "profiles" / f"{name}.toml"
    if not path.is_file():
        raise SystemExit(f"profile not found: {path}")
    raw = tomllib.loads(path.read_text(encoding="utf-8"))
    out: list[ScenarioSpec] = []
    for item in raw.get("scenarios", []):
        out.append(
            ScenarioSpec(
                id=item["id"],
                display_name=item["display_name"],
                benchmarks=list(item["benchmarks"]),
                seed_benchmarks=list(item.get("seed_benchmarks", [])),
                warmup_benchmarks=list(item.get("warmup_benchmarks", [])),
                warmup_mode=item.get("warmup_mode", "fixed"),
                warmup_window_s=int(item.get("warmup_window_s", 2)),
                max_warmup_s=int(item.get("max_warmup_s", 12)),
                params=dict(item.get("params", {})),
                seed_params=dict(item.get("seed_params", {})),
            )
        )
    return out


def _resolve_binary(engine: str, explicit: str | None) -> Path:
    if explicit:
        return Path(explicit).resolve()
    if engine == "aidb":
        if not DEFAULT_AIDB_BIN.is_file():
            raise SystemExit(f"missing {DEFAULT_AIDB_BIN}; run: cargo build --release --example db_bench")
        return DEFAULT_AIDB_BIN
    found = shutil.which("db_bench")
    if not found:
        raise SystemExit("missing rocksdb db_bench binary; pass --engine-bin")
    return Path(found)


def _cmd_run(args: argparse.Namespace) -> int:
    specs = _load_profile(args.profile)
    if args.scenario:
        wanted = {s.strip() for s in args.scenario.split(",") if s.strip()}
        specs = [s for s in specs if s.id in wanted]
        if not specs:
            raise SystemExit(f"no matching scenario in {args.profile}: {args.scenario}")

    binary = _resolve_binary(args.engine, args.engine_bin)
    adapter = DbBenchAdapter(engine=args.engine, binary=binary)
    executor = SubprocessExecutor(adapter)

    tmp_ctx = tempfile.TemporaryDirectory(prefix="aidb_bench_") if not args.db_dir else None
    db_dir = Path(args.db_dir) if args.db_dir else Path(tmp_ctx.name) / "db"
    cleanup = args.cleanup if args.db_dir else "auto"

    try:
        pipe = BenchPipeline(executor=executor, db_dir=db_dir, cleanup=cleanup)
        result = pipe.run_scenarios(specs, skip_seed=args.skip_seed, skip_warmup=args.skip_warmup)
    finally:
        if tmp_ctx is not None:
            tmp_ctx.cleanup()

    ts = datetime.now(timezone.utc).strftime("%Y%m%d-%H%M%S")
    label = args.label or f"{args.engine}-{args.profile}"
    payload = {"engine": args.engine, "profile": args.profile, "label": label, "timestamp": ts, **result}
    md_path, json_path = write_reports(BENCH_DIR / "reports", ts, label, payload)
    print(f"[REPORT] {md_path}")
    print(f"[RAW]    {json_path}")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="AiDb 六阶段黑盒性能编排器")
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_run = sub.add_parser("run", help="执行性能基准测试")
    p_run.add_argument("--profile", default="smoke", choices=["smoke", "generic", "business"])
    p_run.add_argument("--scenario", default=None, help="逗号分隔场景 ID 过滤")
    p_run.add_argument("--engine", default="aidb", choices=["aidb", "rocksdb"])
    p_run.add_argument("--engine-bin", default=None, help="db_bench 可执行文件或包装脚本路径")
    p_run.add_argument("--db-dir", default=None, help="指定 DB 目录 (不传则使用临时目录)")
    p_run.add_argument("--skip-seed", action="store_true")
    p_run.add_argument("--skip-warmup", action="store_true")
    p_run.add_argument("--cleanup", default="auto", choices=["auto", "none"])
    p_run.add_argument("--label", default=None)

    p_cmp = sub.add_parser("compare", help="对比多份 raw JSON 报告")
    p_cmp.add_argument("files", nargs="+", type=Path)

    p_list = sub.add_parser("list", help="列出指定 profile 的全部场景")
    p_list.add_argument("--profile", default="generic", choices=["smoke", "generic", "business"])

    args = parser.parse_args(argv)
    if args.cmd == "run":
        return _cmd_run(args)
    if args.cmd == "compare":
        print(compare_reports(args.files))
        return 0
    for sc in _load_profile(args.profile):
        print(f"{sc.id:<24} {sc.display_name} ({','.join(sc.benchmarks)})")
    return 0
