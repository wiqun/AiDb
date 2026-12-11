"""六阶段可插拔流水线: Preflight -> Seed -> Warmup[fixed|steady] -> Measure -> Report -> Cleanup."""

from __future__ import annotations

import os
import platform
import shutil
import subprocess
import tempfile
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Protocol

from runner.adapter import DbBenchAdapter


class BenchExecutor(Protocol):
    def run(
        self,
        *,
        benchmarks: list[str],
        db_dir: Path,
        params: dict[str, Any],
        use_existing_db: bool,
    ) -> dict[str, Any]: ...


@dataclass(frozen=True)
class ScenarioSpec:
    id: str
    display_name: str
    benchmarks: list[str]
    seed_benchmarks: list[str] = field(default_factory=list)
    warmup_benchmarks: list[str] = field(default_factory=list)
    warmup_mode: str = "fixed"  # none | fixed | steady
    warmup_window_s: int = 2
    max_warmup_s: int = 12
    params: dict[str, Any] = field(default_factory=dict)
    seed_params: dict[str, Any] = field(default_factory=dict)


def is_steady_converged(samples: list[float], window: int = 3, threshold: float = 0.05) -> bool:
    """判定最近 `window` 个子窗 QPS 相对极差是否收敛到 `threshold` 以内."""
    if len(samples) < window:
        return False
    tail = samples[-window:]
    mean = sum(tail) / len(tail)
    if mean <= 0.0:
        return False
    return (max(tail) - min(tail)) / mean <= threshold


def _dir_size_bytes(path: Path) -> int:
    if not path.is_dir():
        return 0
    total = 0
    for p in path.rglob("*"):
        if p.is_file():
            try:
                total += p.stat().st_size
            except OSError:
                pass
    return total


class SubprocessExecutor:
    def __init__(self, adapter: DbBenchAdapter) -> None:
        self._adapter = adapter

    @property
    def engine(self) -> str:
        return self._adapter.engine

    def run(
        self,
        *,
        benchmarks: list[str],
        db_dir: Path,
        params: dict[str, Any],
        use_existing_db: bool,
    ) -> dict[str, Any]:
        with tempfile.TemporaryDirectory() as tmp:
            json_path = Path(tmp) / "db_bench.json" if self._adapter.engine == "aidb" else None
            cmd = self._adapter.build_command(
                benchmarks=benchmarks,
                db_dir=db_dir,
                params=params,
                use_existing_db=use_existing_db,
                report_json=json_path,
            )
            proc = subprocess.run(cmd, capture_output=True, text=True, check=False)
            if proc.returncode != 0:
                raise RuntimeError(
                    f"db_bench failed ({proc.returncode}): {proc.stderr.strip() or proc.stdout[-300:]}"
                )
            output = f"{proc.stdout}\n{proc.stderr}" if proc.stderr else proc.stdout
            return self._adapter.parse_output(output, json_path)


class BenchPipeline:
    def __init__(self, executor: BenchExecutor, db_dir: Path, cleanup: str = "auto") -> None:
        self._exec = executor
        self._db_dir = db_dir
        self._cleanup = cleanup

    def _run_warmup(self, spec: ScenarioSpec, skip_warmup: bool) -> dict[str, Any]:
        if skip_warmup or spec.warmup_mode == "none":
            return {"mode": "none", "windows": 0, "converged": True}
        warm_bms = spec.warmup_benchmarks or spec.benchmarks
        warm_params = {**spec.params, "duration": spec.warmup_window_s}
        if spec.warmup_mode == "fixed":
            self._exec.run(
                benchmarks=warm_bms,
                db_dir=self._db_dir,
                params=warm_params,
                use_existing_db=True,
            )
            return {"mode": "fixed", "windows": 1, "converged": True}

        max_windows = max(3, spec.max_warmup_s // max(1, spec.warmup_window_s))
        qps_samples: list[float] = []
        for _ in range(max_windows):
            out = self._exec.run(
                benchmarks=warm_bms,
                db_dir=self._db_dir,
                params=warm_params,
                use_existing_db=True,
            )
            qps = sum(w.get("ops_per_sec", 0.0) for w in out.get("workloads", []))
            qps_samples.append(qps)
            if is_steady_converged(qps_samples):
                return {"mode": "steady", "windows": len(qps_samples), "converged": True}
        return {"mode": "steady", "windows": len(qps_samples), "converged": False}

    def preflight(self, *, skip_seed: bool) -> dict[str, Any]:
        """阶段 1: 环境与目录前置检查, 采集基础环境摘要."""
        if skip_seed and (not self._db_dir.is_dir() or not any(self._db_dir.iterdir())):
            raise RuntimeError(f"preflight failed: --skip-seed requires non-empty db_dir ({self._db_dir})")
        probe_dir = self._db_dir if self._db_dir.exists() else self._db_dir.parent
        probe_dir.mkdir(parents=True, exist_ok=True)
        disk_free_gb = round(shutil.disk_usage(probe_dir).free / (1024**3), 2)
        return {
            "os": f"{platform.system()} {platform.release()}",
            "arch": platform.machine(),
            "cpu_count": os.cpu_count() or 1,
            "disk_free_gb": disk_free_gb,
        }

    def run_scenarios(
        self,
        specs: list[ScenarioSpec],
        *,
        skip_seed: bool = False,
        skip_warmup: bool = False,
    ) -> dict[str, Any]:
        env_info = self.preflight(skip_seed=skip_seed)
        results: list[dict[str, Any]] = []
        notes: list[str] = []
        try:
            for spec in specs:
                self._db_dir.mkdir(parents=True, exist_ok=True)
                use_existing = skip_seed
                if not skip_seed and spec.seed_benchmarks:
                    seed_base = {k: v for k, v in spec.params.items() if k != "duration"}
                    self._exec.run(
                        benchmarks=spec.seed_benchmarks,
                        db_dir=self._db_dir,
                        params={**seed_base, **spec.seed_params},
                        use_existing_db=False,
                    )
                    use_existing = True
                if not skip_warmup and spec.warmup_mode == "in_process":
                    warm_bms = spec.warmup_benchmarks or ["readtocache"]
                    warmup_info = {"mode": "in_process", "windows": len(warm_bms), "converged": True}
                    mid = ["resetstats"] if getattr(self._exec, "engine", "aidb") == "rocksdb" else []
                    measured = self._exec.run(
                        benchmarks=[*warm_bms, *mid, *spec.benchmarks],
                        db_dir=self._db_dir,
                        params=spec.params,
                        use_existing_db=use_existing or bool(spec.seed_benchmarks),
                    )
                    all_w = measured.get("workloads", [])
                    target_names = set(spec.benchmarks)
                    filtered = [w for w in all_w if w.get("name") in target_names][-len(spec.benchmarks) :]
                    workloads = filtered or all_w[-len(spec.benchmarks) :]
                else:
                    warmup_info = self._run_warmup(spec, skip_warmup)
                    measured = self._exec.run(
                        benchmarks=spec.benchmarks,
                        db_dir=self._db_dir,
                        params=spec.params,
                        use_existing_db=use_existing or bool(spec.seed_benchmarks),
                    )
                    workloads = measured.get("workloads", [])

                disk_bytes = _dir_size_bytes(self._db_dir)
                num = int(spec.params.get("num", 0))
                key_size = int(spec.params.get("key_size", 16))
                value_size = int(spec.params.get("value_size", 100))
                logical_dataset_bytes = num * (key_size + value_size)
                if logical_dataset_bytes > 0 and disk_bytes > 0:
                    sa = disk_bytes / logical_dataset_bytes
                    for w in workloads:
                        if w.get("space_amplification") is None:
                            w["space_amplification"] = sa
                stats_snap = dict(measured.get("stats_snapshot", {}))
                if disk_bytes > 0 and "disk_bytes" not in stats_snap:
                    stats_snap["disk_bytes"] = disk_bytes

                if measured.get("alignment_notes") and not notes:
                    notes = list(measured["alignment_notes"])
                results.append({
                    "id": spec.id,
                    "display_name": spec.display_name,
                    "warmup": warmup_info,
                    "workloads": workloads,
                    "stats_snapshot": stats_snap,
                })
        finally:
            if self._cleanup == "auto" and self._db_dir.exists():
                shutil.rmtree(self._db_dir, ignore_errors=True)
        return {"environment": env_info, "alignment_notes": notes, "scenarios": results}
