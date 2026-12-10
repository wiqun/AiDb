"""切片 1 TDD 测试: DbBenchAdapter CLI 组装与 AiDb JSON / RocksDB stdout 双解析."""

from __future__ import annotations

import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from runner.adapter import DbBenchAdapter  # noqa: E402


ROCKSDB_SAMPLE_STDOUT = """\
RocksDB:    version 11.14.0
fillseq      :       4.250 micros/op 235294 ops/sec;   26.0 MB/s
Microseconds per op:
Count: 100000 Average: 4.2500  StdDev: 1.50
Min: 1.0000  Median: 3.8000  Max: 120.0000
Percentiles: P50: 3.80 P75: 4.90 P99: 11.20 P99.9: 28.50 P100: 120.00
------------------------------------------------
readrandom   :       8.100 micros/op 123456 ops/sec;   13.7 MB/s (100000 of 100000 found)
STATISTICS:
rocksdb.block.cache.hit COUNT : 80000
rocksdb.block.cache.miss COUNT : 20000
rocksdb.bytes.written COUNT : 15000000
"""


ROCKSDB_V9_STDOUT = """\
RocksDB:    version 11.14.0
fillseq      :       4.250 micros/op 235294 ops/sec 0.425 seconds 100000 operations;   61.2 MB/s
Microseconds per write:
Count: 100000 Average: 4.2500  StdDev: 1.50
Min: 1.0000  Median: 3.8000  Max: 120.0000
Percentiles: P50: 3.80 P75: 4.90 P99: 11.20 P99.9: 28.50 P99.99: 85.00
------------------------------------------------
readwhilewriting :   8.100 micros/op 123456 ops/sec 5.000 seconds 617280 operations; (617280 of 617280 found)
Microseconds per read:
Count: 617280 Average: 8.1000  StdDev: 2.10
Min: 1.0000  Median: 7.5000  Max: 350.0000
Percentiles: P50: 7.50 P75: 9.10 P99: 22.00 P99.9: 45.00 P99.99: 110.00
Microseconds per write:
Count: 50000 Average: 19.0000  StdDev: 3.00
Min: 5.0000  Median: 18.0000  Max: 999.0000
Percentiles: P50: 18.00 P75: 22.00 P99: 88.00 P99.9: 190.00 P99.99: 500.00
STATISTICS:
rocksdb.block.cache.hit COUNT : 80000
rocksdb.block.cache.miss COUNT : 20000
rocksdb.bytes.written COUNT : 10000000
rocksdb.wal.bytes COUNT : 10000000
rocksdb.flush.write.bytes COUNT : 5000000
rocksdb.compact.write.bytes COUNT : 2000000
"""


class TestDbBenchAdapter(unittest.TestCase):
    def test_build_aidb_command_includes_report_json(self) -> None:
        adapter = DbBenchAdapter(engine="aidb", binary=Path("/tmp/db_bench"))
        cmd = adapter.build_command(
            benchmarks=["fillseq", "readrandom"],
            db_dir=Path("/tmp/db"),
            params={"num": 10000, "threads": 4, "bloom_bits": 10},
            use_existing_db=True,
            report_json=Path("/tmp/out.json"),
        )
        self.assertIn("--benchmarks=fillseq,readrandom", cmd)
        self.assertIn("--use_existing_db=true", cmd)
        self.assertIn("--report_json=/tmp/out.json", cmd)
        self.assertIn("--bloom_bits=10", cmd)

    def test_parse_aidb_json_report(self) -> None:
        adapter = DbBenchAdapter(engine="aidb", binary=Path("/tmp/db_bench"))
        sample = {
            "engine": "aidb",
            "alignment_notes": ["bloom_bits=10 -> bloom_false_positive_rate=0.00820"],
            "workloads": [
                {
                    "name": "readrandom",
                    "ops": 5000,
                    "elapsed_secs": 0.5,
                    "micros_per_op": 100.0,
                    "ops_per_sec": 10000.0,
                    "mb_per_sec": 1.1,
                    "avg_us": 100.0,
                    "p50_us": 90.0,
                    "p95_us": 150.0,
                    "p99_us": 210.0,
                    "p999_us": 400.0,
                    "max_us": 800.0,
                    "write_amplification": None,
                    "space_amplification": 1.12,
                    "cache_hit_rate": 0.85,
                    "note": "threads=4",
                }
            ],
            "stats_snapshot": {"wal_written_bytes": 0, "disk_bytes": 1024},
        }
        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / "r.json"
            p.write_text(json.dumps(sample), encoding="utf-8")
            parsed = adapter.parse_output("", report_json=p)
        self.assertEqual(parsed["workloads"][0]["ops_per_sec"], 10000.0)
        self.assertEqual(parsed["workloads"][0]["p99_us"], 210.0)

    def test_parse_rocksdb_stdout_and_stats(self) -> None:
        adapter = DbBenchAdapter(engine="rocksdb", binary=Path("/tmp/rocksdb_db_bench"))
        parsed = adapter.parse_output(ROCKSDB_SAMPLE_STDOUT, report_json=None)
        w = {item["name"]: item for item in parsed["workloads"]}
        self.assertAlmostEqual(w["fillseq"]["ops_per_sec"], 235294.0)
        self.assertAlmostEqual(w["fillseq"]["p75_us"], 4.90)
        self.assertAlmostEqual(w["fillseq"]["p99_us"], 11.20)
        self.assertAlmostEqual(w["fillseq"]["p999_us"], 28.50)
        self.assertAlmostEqual(w["readrandom"]["ops_per_sec"], 123456.0)
        self.assertAlmostEqual(w["readrandom"]["cache_hit_rate"], 0.8)

    def test_parse_rocksdb_v9_format_without_mbs_and_with_wa(self) -> None:
        adapter = DbBenchAdapter(engine="rocksdb", binary=Path("/tmp/rocksdb_db_bench"))
        parsed = adapter.parse_output(ROCKSDB_V9_STDOUT, report_json=None)
        w = {item["name"]: item for item in parsed["workloads"]}
        self.assertAlmostEqual(w["fillseq"]["mb_per_sec"], 61.2)
        self.assertAlmostEqual(w["fillseq"]["max_us"], 120.0)
        self.assertAlmostEqual(w["fillseq"]["write_amplification"], 1.7)
        self.assertIsNone(w["readwhilewriting"]["mb_per_sec"])
        # 第二个直方图不应覆盖主读直方图
        self.assertAlmostEqual(w["readwhilewriting"]["p50_us"], 7.5)
        self.assertAlmostEqual(w["readwhilewriting"]["p99_us"], 22.0)
        self.assertAlmostEqual(w["readwhilewriting"]["max_us"], 350.0)
        self.assertNotIn("write_amplification", w["readwhilewriting"])
        self.assertTrue(any("11.14.0" in n for n in parsed["alignment_notes"]))


if __name__ == "__main__":
    unittest.main()
