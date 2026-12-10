"""切片 2 TDD 测试: 六阶段流水线 (Preflight -> Seed -> Warmup -> Measure -> Report -> Cleanup)."""

from __future__ import annotations

import sys
import tempfile
import unittest
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from runner.pipeline import BenchPipeline, ScenarioSpec, is_steady_converged  # noqa: E402


class FakeExecutor:
    def __init__(self, qps_seq: list[float], fail_on: str | None = None) -> None:
        self.calls: list[tuple[str, list[str], bool]] = []
        self._qps_seq = list(qps_seq)
        self._fail_on = fail_on

    def run(
        self,
        *,
        benchmarks: list[str],
        db_dir: Path,
        params: dict[str, Any],
        use_existing_db: bool,
    ) -> dict[str, Any]:
        self.calls.append((benchmarks[0], benchmarks, use_existing_db))
        if self._fail_on and benchmarks[0] == self._fail_on:
            raise RuntimeError("boom")
        qps = self._qps_seq.pop(0) if self._qps_seq else 10_000.0
        return {
            "engine": "aidb",
            "alignment_notes": [],
            "workloads": [
                {
                    "name": benchmarks[0],
                    "ops": 1000,
                    "ops_per_sec": qps,
                    "micros_per_op": 1_000_000.0 / qps,
                    "mb_per_sec": 1.0,
                    "p50_us": 50.0,
                    "p99_us": 100.0,
                    "p999_us": 200.0,
                }
            ],
            "stats_snapshot": {},
        }


class TestPipeline(unittest.TestCase):
    def test_steady_convergence_window(self) -> None:
        self.assertFalse(is_steady_converged([1000.0, 1010.0], window=3, threshold=0.05))
        self.assertFalse(is_steady_converged([1000.0, 1200.0, 1000.0], window=3, threshold=0.05))
        self.assertTrue(is_steady_converged([900.0, 1000.0, 1020.0, 1010.0], window=3, threshold=0.05))

    def test_six_stage_skip_seed_and_cleanup_on_error(self) -> None:
        spec = ScenarioSpec(
            id="readrandom",
            display_name="[PG] 随机读",
            benchmarks=["readrandom"],
            seed_benchmarks=["fillrandom"],
            warmup_mode="steady",
            warmup_window_s=1,
            max_warmup_s=5,
            params={"num": 1000},
        )
        with tempfile.TemporaryDirectory() as tmp:
            db_dir = Path(tmp) / "db"
            # 0. Preflight: skip_seed=True 时若 db_dir 不存在应清晰报错
            ex_pre = FakeExecutor([])
            pipe_pre = BenchPipeline(executor=ex_pre, db_dir=db_dir, cleanup="auto")
            with self.assertRaises(RuntimeError):
                pipe_pre.preflight(skip_seed=True)

            # 1. 正常跑通 (skip_seed=True 配合已有底库, steady 3 窗收敛)
            db_dir.mkdir(parents=True, exist_ok=True)
            (db_dir / "CURRENT").write_text("MANIFEST-000001\n", encoding="utf-8")
            ex = FakeExecutor([1000.0, 1010.0, 1005.0, 1008.0])
            pipe = BenchPipeline(executor=ex, db_dir=db_dir, cleanup="auto")
            res = pipe.run_scenarios([spec], skip_seed=True, skip_warmup=False)
            self.assertIn("cpu_count", res["environment"])
            self.assertEqual(len(res["scenarios"]), 1)
            self.assertTrue(res["scenarios"][0]["warmup"]["converged"])
            self.assertFalse(db_dir.exists())

            # 2. 异常时 try/finally 依然清理临时目录
            ex_err = FakeExecutor([1000.0], fail_on="fillrandom")
            pipe_err = BenchPipeline(executor=ex_err, db_dir=db_dir, cleanup="auto")
            with self.assertRaises(RuntimeError):
                pipe_err.run_scenarios([spec], skip_seed=False, skip_warmup=True)
            self.assertFalse(db_dir.exists())


if __name__ == "__main__":
    unittest.main()
