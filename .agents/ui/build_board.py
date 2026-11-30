#!/usr/bin/env python3
"""DocAsCode 单文件工程看板生成器.

扫描项目架构目录层, 组件契约层, ADR 历史决策与分层测试说明, 并复用 check_docs.py
执行实时门禁校验, 最终将数据内联注入 board_template.html 生成自包含的单文件 HTML.

用法:
  uv run python .agents/ui/build_board.py --out board.html
  python3 .agents/ui/build_board.py --root example --out /tmp/board.html
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

SCRIPT_DIR = Path(__file__).resolve().parent
SCRIPTS_DIR = SCRIPT_DIR.parent / "scripts"
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

from check_docs import (  # noqa: E402
    parse_frontmatter,
    run_all_checks,
)


def read_text(path: Path) -> str:
    """安全读取文本文件, 不存在则返回空字符串."""
    return path.read_text(encoding="utf-8") if path.is_file() else ""


def extract_h1(md: str, fallback: str) -> str:
    """提取 Markdown 文档的首个一级标题."""
    for line in md.splitlines():
        if line.startswith("# "):
            return line[2:].strip()
    return fallback


def extract_summary(md: str) -> str:
    """提取正文首段非空非标题摘要."""
    for line in md.splitlines():
        s = line.strip()
        if not s or s.startswith("#") or s.startswith("<!--"):
            continue
        return s
    return ""


def extract_commands(md: str) -> list[str]:
    """从 ```sh / ```bash 代码块中提取可执行命令行."""
    cmds: list[str] = []
    in_sh = False
    for raw in md.splitlines():
        s = raw.strip()
        if not in_sh and s in ("```sh", "```bash", "```shell"):
            in_sh = True
            continue
        if in_sh:
            if s.startswith("```"):
                in_sh = False
            elif s and not s.startswith("#"):
                cmds.append(s.split("#", 1)[0].strip())
    return cmds


def parse_gate(root: Path, manifest: dict) -> dict:
    """复用 check_docs.py 的统一门禁检查并汇总预算与异常."""
    errors, budget_rows = run_all_checks(root, manifest)
    budgets = []
    for row in budget_rows:
        parts = row.split()
        if len(parts) >= 5 and "/" in parts[2]:
            lines_s, ceil_s = parts[1], parts[3]
            budgets.append({
                "path": parts[4],
                "lines": int(lines_s) if lines_s.isdigit() else 0,
                "ceiling": int(ceil_s) if ceil_s.isdigit() else 0,
                "over": parts[0] != "OK",
            })
    return {"passed": len(errors) == 0, "errors": errors, "budgets": budgets}


def parse_component_types(arch_md: str) -> dict[str, str]:
    """从 ARCHITECTURE.md 的组件目录表动态解析组件类型."""
    types: dict[str, str] = {}
    for line in arch_md.splitlines():
        if not line.strip().startswith("|"):
            continue
        cols = [c.strip().strip("`") for c in line.strip().strip("|").split("|")]
        if len(cols) >= 3 and cols[0] and cols[1] and not cols[0].startswith(("组件", ":")):
            types[cols[0]] = cols[1]
    return types


def collect_components(root: Path, arch_md: str) -> list[dict]:
    """扫描 src/* 收集组件契约与配对测试."""
    comp_types = parse_component_types(arch_md)
    src_dir = root / "src"
    if not src_dir.is_dir():
        return []
    components: list[dict] = []
    for comp_dir in sorted(p for p in src_dir.iterdir() if p.is_dir() and not p.name.startswith(".")):
        readme = read_text(comp_dir / "README.md")
        specs_dir = comp_dir / "specs"
        specs: list[dict] = []
        pair_ok = True
        if specs_dir.is_dir():
            for sp in sorted(specs_dir.glob("*.md")):
                if sp.name == "README.md" or sp.name.endswith("-test.md"):
                    continue
                test_file = specs_dir / f"{sp.stem}-test.md"
                if not test_file.is_file():
                    pair_ok = False
                specs.append({
                    "name": sp.stem,
                    "contract": read_text(sp),
                    "test": read_text(test_file),
                })
        components.append({
            "name": comp_dir.name,
            "type": comp_types.get(comp_dir.name, "组件"),
            "path": f"src/{comp_dir.name}/",
            "summary": extract_summary(readme),
            "readme": readme,
            "specs": specs,
            "pair_ok": pair_ok,
        })
    return components


def extract_section(md: str, heading: str) -> str:
    """提取指定二级标题下的正文内容."""
    pat = re.compile(rf"^{re.escape(heading)}\s*\n([\s\S]*?)(?=^## |\Z)", re.MULTILINE)
    m = pat.search(md)
    return m.group(1).strip() if m else ""


def _collect_adrs_in_dir(adr_dir: Path, scope: str) -> list[dict]:
    """扫描单个 ADR 目录并收集历史决策与否决方案."""
    adrs: list[dict] = []
    for p in sorted(adr_dir.glob("*.md")):
        if p.name.upper() == "INDEX.MD":
            continue
        raw = read_text(p)
        meta = parse_frontmatter(raw) or {}
        h1 = extract_h1(raw, p.stem)
        adr_id_raw, title = (h1.split(":", 1) + [""])[:2]
        adr_id = adr_id_raw.strip()
        if scope == "tests" and not adr_id.startswith("TEST-"):
            adr_id = f"TEST-{adr_id}"
        status_m = re.search(r"-\s*\*\*状态\*\*:\s*(.+)", raw)
        comp_m = re.search(r"-\s*\*\*关联组件\*\*:\s*(.+)", raw)
        fm_comps = meta.get("components", "").strip("[] ")
        if fm_comps:
            comps = [c.strip().strip("`\"'") for c in fm_comps.split(",") if c.strip()]
        elif comp_m:
            comps = [c.strip().strip("`") for c in comp_m.group(1).split(",") if c.strip()]
        else:
            comps = []
        status = meta.get("status") or (status_m.group(1).strip() if status_m else "Accepted")
        adrs.append({
            "id": adr_id,
            "scope": scope,
            "title": (title or adr_id_raw).strip(),
            "status": status,
            "components": comps,
            "problem": extract_section(raw, "## 1. 问题与背景"),
            "alternatives": extract_section(raw, "## 3. 否决的备选方案"),
            "raw": raw,
        })
    return adrs


def collect_adrs(root: Path, manifest: dict | None = None) -> list[dict]:
    """扫描主 ADR 目录与可选黑盒测试 ADR 目录."""
    cfg = (manifest or {}).get("adr", {})
    main_rel = cfg.get("dir", ".agents/adr").strip("/")
    test_rel = cfg.get("test_dir", ".agents/tests/adr").strip("/")
    adrs: list[dict] = []
    if main_rel and (root / main_rel).is_dir():
        adrs.extend(_collect_adrs_in_dir(root / main_rel, "main"))
    if test_rel and test_rel != main_rel and (root / test_rel).is_dir():
        adrs.extend(_collect_adrs_in_dir(root / test_rel, "tests"))
    return adrs


def collect_tests(root: Path, components: list[dict]) -> list[dict]:
    """按四盒递进阶梯汇总全仓测试套件."""
    suites: list[dict] = []
    for comp in components:
        for sp in comp["specs"]:
            if sp["test"]:
                suites.append({
                    "tier": "组件白盒",
                    "title": f"{comp['name']} / {sp['name']} 组件白盒",
                    "path": f"src/{comp['name']}/specs/{sp['name']}-test.md",
                    "commands": extract_commands(sp["test"]),
                    "has_regression": "[Regression]" in sp["test"],
                    "raw": sp["test"],
                })
    candidates = [
        ("常规功能黑盒", [".agents/tests/functional/README.md", ".agents/tests/functional/standard/README.md"], "常规功能黑盒测试"),
        ("容错稳定性黑盒", [".agents/tests/resilience/README.md", ".agents/tests/functional/destructive/README.md"], "容错与稳定性黑盒测试"),
        ("性能基准", [".agents/tests/benchmark/README.md"], "性能基准测试"),
    ]
    for tier, rel_paths, default_title in candidates:
        for rel_path in rel_paths:
            raw = read_text(root / rel_path)
            if raw:
                suites.append({
                    "tier": tier,
                    "title": extract_h1(raw, default_title),
                    "path": rel_path,
                    "commands": extract_commands(raw),
                    "has_regression": "[Regression]" in raw,
                    "raw": raw,
                })
                break
    return suites


def check_output_safety(out_path: Path, force: bool) -> None:
    """防止误覆盖非 DocAsCode 看板的已有 HTML 文件."""
    if out_path.exists() and not force:
        existing = read_text(out_path)
        if 'name="generator" content="docascode-board"' not in existing:
            raise SystemExit(f"错误: 目标文件已存在且非看板产物 ({out_path}), 如需覆盖请传入 --force.")


def main() -> int:
    parser = argparse.ArgumentParser(description="生成 DocAsCode 单文件工程看板")
    parser.add_argument("--root", type=Path, default=None, help="项目根目录")
    parser.add_argument("--out", type=Path, default=None, help="输出 HTML 路径 (默认 <root>/board.html)")
    parser.add_argument("--title", type=str, default=None, help="看板标题 (默认读取 README.md 一级标题)")
    parser.add_argument("--theme", choices=["claude", "apple"], default="claude", help="默认界面风格 (claude 或 apple)")
    parser.add_argument("--force", action="store_true", help="强制覆盖已存在的非看板 HTML 文件")
    args = parser.parse_args()

    root = args.root.resolve() if args.root else SCRIPT_DIR.parents[1]
    out_path = args.out.resolve() if args.out else root / "board.html"
    check_output_safety(out_path, args.force)

    manifest_path = root / ".agents" / "manifest.json"
    manifest = json.loads(read_text(manifest_path)) if manifest_path.is_file() else {}
    readme_md = read_text(root / "README.md")
    arch_md = read_text(root / "ARCHITECTURE.md")

    components = collect_components(root, arch_md)
    data = {
        "project": args.title or extract_h1(readme_md, root.name),
        "defaultTheme": args.theme,
        "gate": parse_gate(root, manifest),
        "overview": {
            "architecture": arch_md,
            "roadmap": read_text(root / "ROADMAP.md"),
            "glossary": read_text(root / "GLOSSARY.md"),
        },
        "components": components,
        "adrs": collect_adrs(root, manifest),
        "tests": collect_tests(root, components),
    }

    template = read_text(SCRIPT_DIR / "board_template.html")
    template = template.replace('<html lang="zh-CN" data-theme="claude">', f'<html lang="zh-CN" data-theme="{args.theme}">', 1)
    json_safe = json.dumps(data, ensure_ascii=False).replace("</", "<\\/")
    rendered = template.replace("window.__DOCASCODE_DATA__ = null;", f"window.__DOCASCODE_DATA__ = {json_safe};", 1)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(rendered, encoding="utf-8")
    print(f"build_board: 已生成工程看板 -> {out_path} (组件 {len(components)} 个, ADR {len(data['adrs'])} 篇)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
