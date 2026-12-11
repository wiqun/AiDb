"""校验基准 profile 参数对齐与写规模下限, 防止口径漂移."""

from __future__ import annotations

import pathlib
import tomllib
import unittest

PROFILES_DIR = pathlib.Path(__file__).resolve().parents[1] / "profiles"
REQUIRED_ALIGNED_KEYS = (
    "compression_type",
    "cache_size",
    "max_write_buffer_number",
    "max_background_jobs",
    "level_compaction_dynamic_level_bytes",
)


def _load_profile(name: str) -> list[dict]:
    path = PROFILES_DIR / name
    return tomllib.loads(path.read_text(encoding="utf-8"))["scenarios"]


class TestProfilesParity(unittest.TestCase):
    def test_smoke_and_generic_pin_required_alignment_params(self) -> None:
        for fname in ("smoke.toml", "generic.toml"):
            for sc in _load_profile(fname):
                params = sc["params"]
                for key in REQUIRED_ALIGNED_KEYS:
                    self.assertIn(
                        key,
                        params,
                        f"{fname} scenario '{sc['id']}' missing aligned param '{key}'",
                    )

    def test_generic_write_scenarios_exceed_write_buffer_size(self) -> None:
        scenarios = {sc["id"]: sc["params"] for sc in _load_profile("generic.toml")}
        for sid in ("fillseq", "fillrandom"):
            p = scenarios[sid]
            logical_bytes = p["num"] * (16 + p["value_size"])
            wbuf = p["write_buffer_size"]
            self.assertGreater(
                logical_bytes,
                wbuf,
                f"generic.toml '{sid}' logical_bytes ({logical_bytes}) must exceed write_buffer_size ({wbuf})",
            )


if __name__ == "__main__":
    unittest.main()
