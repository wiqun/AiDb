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
    def __init__(self, qps_seq: list[float], fail_on: str | None = None, engine: str = "aidb") -> None:
        self.engine = engine
        self.calls: list[tuple[str, list[str], bool]] = []
        self.params_log: list[dict[str, Any]] = []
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
        self.params_log.append(dict(params))
        if self._fail_on and benchmarks[0] == self._fail_on:
            raise RuntimeError("boom")
        qps = self._qps_seq.pop(0) if self._qps_seq else 10_000.0
        return {
            "engine": "aidb",
            "alignment_notes": [],
            "workloads": [
                {
                    "name": bm,
                    "ops": 1000,
                    "ops_per_sec": qps,
                    "micros_per_op": 1_000_000.0 / qps,
                    "mb_per_sec": 1.0,
                    "p50_us": 50.0,
                    "p99_us": 100.0,
                    "p999_us": 200.0,
                }
                for bm in benchmarks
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

    def test_seed_excludes_duration_and_merges_seed_params(self) -> None:
        spec = ScenarioSpec(
            id="readwhilewriting",
            display_name="[PG] 边写边读",
            benchmarks=["readwhilewriting"],
            seed_benchmarks=["fillseq", "flush"],
            warmup_mode="none",
            params={"num": 1000, "duration": 5, "threads": 4},
            seed_params={"threads": 1},
        )
        with tempfile.TemporaryDirectory() as tmp:
            ex = FakeExecutor([1000.0, 2000.0])
            pipe = BenchPipeline(executor=ex, db_dir=Path(tmp) / "db", cleanup="auto")
            pipe.run_scenarios([spec], skip_seed=False, skip_warmup=True)
        self.assertEqual(len(ex.params_log), 2)
        self.assertNotIn("duration", ex.params_log[0])
        self.assertEqual(ex.params_log[0]["threads"], 1)
        self.assertEqual(ex.params_log[1]["duration"], 5)
        self.assertEqual(ex.params_log[1]["threads"], 4)

    def test_in_process_warmup_runs_single_process_and_filters_target(self) -> None:
        spec = ScenarioSpec(
            id="readrandom",
            display_name="[PG] 随机读",
            benchmarks=["readrandom"],
            seed_benchmarks=["fillseq", "flush"],
            warmup_mode="in_process",
            warmup_benchmarks=["readtocache"],
            params={"num": 1000, "reads": 1000, "threads": 4},
            seed_params={"threads": 1},
        )
        with tempfile.TemporaryDirectory() as tmp:
            ex = FakeExecutor([50000.0, 200000.0])
            pipe = BenchPipeline(executor=ex, db_dir=Path(tmp) / "db", cleanup="auto")
            res = pipe.run_scenarios([spec], skip_seed=False, skip_warmup=False)
        self.assertEqual(len(ex.calls), 2)
        self.assertEqual(ex.calls[1][1], ["readtocache", "readrandom"])
        sc = res["scenarios"][0]
        self.assertEqual(sc["warmup"]["mode"], "in_process")
        self.assertEqual([w["name"] for w in sc["workloads"]], ["readrandom"])

    def test_in_process_warmup_does_not_insert_resetstats_for_rocksdb(self) -> None:
        spec = ScenarioSpec(
            id="readrandom",
            display_name="[PG] 随机读",
            benchmarks=["readrandom"],
            seed_benchmarks=["fillseq", "flush"],
            warmup_mode="in_process",
            warmup_benchmarks=["readtocache"],
            params={"num": 1000, "reads": 1000, "threads": 4},
            seed_params={"threads": 1},
        )
        with tempfile.TemporaryDirectory() as tmp:
            ex = FakeExecutor([50000.0, 200000.0], engine="rocksdb")
            pipe = BenchPipeline(executor=ex, db_dir=Path(tmp) / "db", cleanup="auto")
            res = pipe.run_scenarios([spec], skip_seed=False, skip_warmup=False)
        self.assertEqual(ex.calls[1][1], ["readtocache", "readrandom"])
        sc = res["scenarios"][0]
        self.assertEqual([w["name"] for w in sc["workloads"]], ["readrandom"])

    def test_computes_space_amplification_after_close_for_all_engines(self) -> None:
        spec = ScenarioSpec(
            id="fillseq",
            display_name="[PG] 顺序写",
            benchmarks=["fillseq"],
            warmup_mode="none",
            params={"num": 10, "key_size": 16, "value_size": 84},  # logical = 1000 bytes
        )
        with tempfile.TemporaryDirectory() as tmp:
            db_dir = Path(tmp) / "db"
            db_dir.mkdir(parents=True, exist_ok=True)
            (db_dir / "000001.sst").write_bytes(b"x" * 1500)
            for eng in ("aidb", "rocksdb"):
                ex = FakeExecutor([10000.0], engine=eng)
                pipe = BenchPipeline(executor=ex, db_dir=db_dir, cleanup="none")
                res = pipe.run_scenarios([spec], skip_seed=False, skip_warmup=True)
                sc = res["scenarios"][0]
                self.assertAlmostEqual(sc["workloads"][0]["space_amplification"], 1.5)
                self.assertEqual(sc["stats_snapshot"]["disk_bytes"], 1500)


if __name__ == "__main__":
    unittest.main()
