"""切片 3 TDD 测试: 报告落盘路径与多份 JSON 横向对比."""

from __future__ import annotations

import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from runner.report import compare_reports, write_reports  # noqa: E402


class TestReport(unittest.TestCase):
    def test_write_reports_exact_paths_and_compare(self) -> None:
        payload_a = {
            "engine": "aidb",
            "profile": "smoke",
            "label": "a",
            "timestamp": "20261210-150000",
            "alignment_notes": ["buffered I/O only"],
            "scenarios": [
                {
                    "id": "fillseq",
                    "display_name": "[PG] 顺序写",
                    "warmup": {"mode": "none", "windows": 0, "converged": True},
                    "workloads": [
                        {
                            "name": "fillseq",
                            "ops_per_sec": 200000.0,
                            "mb_per_sec": 22.0,
                            "p50_us": 4.0,
                            "p99_us": 12.0,
                            "p999_us": 30.0,
                            "write_amplification": 1.1,
                            "space_amplification": 1.05,
                        }
                    ],
                }
            ],
        }
        payload_b = {
            **payload_a,
            "engine": "rocksdb",
            "label": "b",
            "scenarios": [
                {
                    **payload_a["scenarios"][0],
                    "workloads": [
                        {
                            **payload_a["scenarios"][0]["workloads"][0],
                            "ops_per_sec": 100000.0,
                            "p99_us": 24.0,
                        }
                    ],
                }
            ],
        }
        with tempfile.TemporaryDirectory() as tmp:
            reports_dir = Path(tmp) / "reports"
            md_path, json_path = write_reports(reports_dir, "20261210-150000", "a", payload_a)
            self.assertEqual(md_path, reports_dir / "20261210-150000-a.md")
            self.assertEqual(json_path, reports_dir / "raw" / "20261210-150000-a.json")
            self.assertTrue(md_path.is_file())
            self.assertTrue(json_path.is_file())

            ja = Path(tmp) / "a.json"
            jb = Path(tmp) / "b.json"
            ja.write_text(json.dumps(payload_a), encoding="utf-8")
            jb.write_text(json.dumps(payload_b), encoding="utf-8")
            cmp_md = compare_reports([ja, jb])
            self.assertIn("2.00x", cmp_md)
            self.assertIn("fillseq", cmp_md)


if __name__ == "__main__":
    unittest.main()
