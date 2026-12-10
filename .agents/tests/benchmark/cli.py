#!/usr/bin/env python3
"""AiDb 黑盒性能编排器命令行入口."""

from __future__ import annotations

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from runner.cli import main  # noqa: E402

if __name__ == "__main__":
    raise SystemExit(main())
