"""DbBenchAdapter Seam: 统一封装 AiDb db_bench (JSON) 与 RocksDB db_bench (stdout)."""

from __future__ import annotations

import json
import re
from dataclasses import dataclass
from pathlib import Path
from typing import Any

_BENCH_LINE_RE = re.compile(
    r"^\s*([a-zA-Z0-9_]+)\s*:\s*([\d.]+)\s+micros/op\s+([\d.]+)\s+ops/sec"
    r"(?:\s+[\d.]+\s+seconds\s+\d+\s+operations)?\s*;(?:\s*([\d.]+)\s+MB/s)?"
)
_MIN_MAX_RE = re.compile(r"Min:\s*([\d.]+)\s+Median:\s*([\d.]+)\s+Max:\s*([\d.]+)")
_PCT_LINE_RE = re.compile(
    r"Percentiles:\s*P50:\s*([\d.]+)\s+P75:\s*([\d.]+)\s+P99:\s*([\d.]+)\s+P99\.9:\s*([\d.]+)\s+P(99\.99|100):\s*([\d.]+)"
)
_STAT_COUNT_RE = re.compile(r"^([a-zA-Z0-9_.]+)\s+COUNT\s*:\s*(\d+)")
_VERSION_RE = re.compile(r"^\s*RocksDB:\s+version\s+([\d.]+)")
_WRITE_WORKLOADS = frozenset({"fillseq", "fillrandom", "fillbatch", "overwrite", "readrandomwriterandom"})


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


def _apply_rocksdb_stats(workloads: list[dict[str, Any]], stats: dict[str, int]) -> None:
    hits = stats.get("rocksdb.block.cache.hit", 0)
    misses = stats.get("rocksdb.block.cache.miss", 0)
    hit_rate = hits / (hits + misses) if hits + misses > 0 else None

    bytes_written = stats.get("rocksdb.bytes.written", 0)
    total_written = (
        stats.get("rocksdb.wal.bytes", 0)
        + stats.get("rocksdb.flush.write.bytes", 0)
        + stats.get("rocksdb.compact.write.bytes", 0)
    )
    wa = total_written / bytes_written if bytes_written > 0 else None

    for item in workloads:
        if hit_rate is not None:
            item["cache_hit_rate"] = hit_rate
        if wa is not None and item["name"] in _WRITE_WORKLOADS:
            item["write_amplification"] = wa


def _parse_rocksdb_stdout(stdout: str, engine: str) -> dict[str, Any]:
    workloads: list[dict[str, Any]] = []
    stats: dict[str, int] = {}
    notes: list[str] = []
    last: dict[str, Any] | None = None

    for line in stdout.splitlines():
        if mv := _VERSION_RE.match(line):
            notes.append(
                f"RocksDB v{mv.group(1)} (default cache_type=hyper_clock_cache, format_version=7; cache_hit_rate is process-cumulative)"
            )
        elif m := _BENCH_LINE_RE.match(line):
            last = {
                "name": m.group(1),
                "micros_per_op": float(m.group(2)),
                "ops_per_sec": float(m.group(3)),
                "mb_per_sec": float(m.group(4)) if m.group(4) is not None else None,
                "p50_us": None,
                "p75_us": None,
                "p99_us": None,
                "p999_us": None,
                "max_us": None,
                "cache_hit_rate": None,
            }
            workloads.append(last)
        elif last is not None and last["p50_us"] is None:
            if mm := _MIN_MAX_RE.search(line):
                last["max_us"] = float(mm.group(3))
            elif mp := _PCT_LINE_RE.search(line):
                last["p50_us"] = float(mp.group(1))
                last["p75_us"] = float(mp.group(2))
                last["p99_us"] = float(mp.group(3))
                last["p999_us"] = float(mp.group(4))
                if mp.group(5) == "100" and last["max_us"] is None:
                    last["max_us"] = float(mp.group(6))
        if ms := _STAT_COUNT_RE.match(line.strip()):
            stats[ms.group(1)] = int(ms.group(2))

    _apply_rocksdb_stats(workloads, stats)
    return {
        "engine": engine,
        "alignment_notes": notes,
        "workloads": workloads,
        "stats_snapshot": stats,
    }
