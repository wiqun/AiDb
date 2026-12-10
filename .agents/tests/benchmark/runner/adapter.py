"""DbBenchAdapter Seam: 统一封装 AiDb db_bench (JSON) 与 RocksDB db_bench (stdout)."""

from __future__ import annotations

import json
import re
from dataclasses import dataclass
from pathlib import Path
from typing import Any

_BENCH_LINE_RE = re.compile(
    r"^\s*([a-zA-Z0-9_]+)\s*:\s*([\d.]+)\s+micros/op\s+([\d.]+)\s+ops/sec;\s*([\d.]+)\s+MB/s"
)
_PCT_LINE_RE = re.compile(
    r"Percentiles:\s*P50:\s*([\d.]+)\s+P75:\s*([\d.]+)\s+P99:\s*([\d.]+)\s+P99\.9:\s*([\d.]+)\s+P100:\s*([\d.]+)"
)
_STAT_COUNT_RE = re.compile(r"^([a-zA-Z0-9_.]+)\s+COUNT\s*:\s*(\d+)")


@dataclass(frozen=True)
class DbBenchAdapter:
    """统一封装 `aidb` 与外部 `rocksdb` `db_bench` 可执行接口."""

    engine: str
    binary: Path

    def build_command(
        self,
        *,
        benchmarks: list[str],
        db_dir: Path,
        params: dict[str, Any],
        use_existing_db: bool,
        report_json: Path | None = None,
    ) -> list[str]:
        cmd = [
            str(self.binary),
            f"--benchmarks={','.join(benchmarks)}",
            f"--db={db_dir}",
            f"--use_existing_db={'true' if use_existing_db else 'false'}",
            "--histogram=true",
            "--statistics=true",
        ]
        for key, val in sorted(params.items()):
            if isinstance(val, bool):
                cmd.append(f"--{key}={'true' if val else 'false'}")
            elif val is not None:
                cmd.append(f"--{key}={val}")
        if self.engine == "aidb" and report_json is not None:
            cmd.append(f"--report_json={report_json}")
        return cmd

    def parse_output(self, stdout: str, report_json: Path | None) -> dict[str, Any]:
        if self.engine == "aidb" and report_json is not None and report_json.is_file():
            return json.loads(report_json.read_text(encoding="utf-8"))
        return _parse_rocksdb_stdout(stdout, self.engine)


def _parse_rocksdb_stdout(stdout: str, engine: str) -> dict[str, Any]:
    workloads: list[dict[str, Any]] = []
    stats: dict[str, int] = {}
    last: dict[str, Any] | None = None

    for line in stdout.splitlines():
        if m := _BENCH_LINE_RE.match(line):
            last = {
                "name": m.group(1),
                "micros_per_op": float(m.group(2)),
                "ops_per_sec": float(m.group(3)),
                "mb_per_sec": float(m.group(4)),
                "p50_us": None,
                "p75_us": None,
                "p99_us": None,
                "p999_us": None,
                "max_us": None,
                "cache_hit_rate": None,
            }
            workloads.append(last)
        elif last is not None and (mp := _PCT_LINE_RE.search(line)):
            last["p50_us"] = float(mp.group(1))
            last["p75_us"] = float(mp.group(2))
            last["p99_us"] = float(mp.group(3))
            last["p999_us"] = float(mp.group(4))
            last["max_us"] = float(mp.group(5))
        elif ms := _STAT_COUNT_RE.match(line.strip()):
            stats[ms.group(1)] = int(ms.group(2))

    hits = stats.get("rocksdb.block.cache.hit", 0)
    misses = stats.get("rocksdb.block.cache.miss", 0)
    if hits + misses > 0:
        hit_rate = hits / (hits + misses)
        for item in workloads:
            item["cache_hit_rate"] = hit_rate

    return {
        "engine": engine,
        "alignment_notes": [],
        "workloads": workloads,
        "stats_snapshot": stats,
    }
