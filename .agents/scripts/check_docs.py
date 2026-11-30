#!/usr/bin/env python3
"""DocAsCode 自动化文档门禁脚本.

检查项:
1. 篇幅预算: 校验架构目录层与组件 README.md 是否超出 manifest.json 行数上限.
2. 相对路径与死链: 拦截 file:// 等本地绝对路径, 校验 Markdown 相对路径链接是否存在.
3. 契约与测试配对: 校验 src/*/specs/ 下每份 <contract>.md 是否存在对应的 <contract>-test.md 并互链.
4. 历史决策格式: 校验 .agents/adr/ (及可选 .agents/tests/adr/) 下无 INDEX.md, 文件名符合序号格式且包含必填章节.
5. 标题与图表规范: 校验 Markdown 标题无括号英文翻译后缀, 且单张 Mermaid 图不超过容量上限.
6. 外部技能越界路径: 拦截 docs/adr, docs/agents, GLOSSARY-MAP.md, CODING_STANDARDS.md 等违背目录约定的产物.

用法:
  uv run python .agents/scripts/check_docs.py          # 运行全部文档门禁检查
  uv run python .agents/scripts/check_docs.py --list   # 查看受控文档当前行数与预算占用
"""

from __future__ import annotations

import argparse
import glob
import json
import re
import sys
from pathlib import Path
from urllib.parse import unquote

LINK_RE = re.compile(r"\[[^\]]*\]\(([^)]+)\)")
SCHEME_RE = re.compile(r"^[a-zA-Z][a-zA-Z0-9+.-]*:")
# 匹配包含中文的 Markdown 标题末尾跟了纯英文括号 (如: ## 1. 最终决策 (Decision))
HEADING_EN_PAREN_RE = re.compile(r"^#{1,6}\s+.*[\u4e00-\u9fff].*\([A-Za-z][A-Za-z0-9\s_/-]*\)\s*$")
# 全角中文标点 (保留 「」 和 《》)
CN_PUNCT_RE = re.compile(r"[，。；：？！、（）【】“”‘’]")
DEFAULT_FORBIDDEN_PATHS: dict[str, str] = {
    "docs/adr": "ADR 统一归属 .agents/adr/ (黑盒归属 .agents/tests/adr/)",
    "docs/agents": "Agent 门禁与工具配置统一归属 .agents/",
    "GLOSSARY-MAP.md": "术语统一维护于仓根 GLOSSARY.md (黑盒增量见 .agents/tests/GLOSSARY.md)",
    "CODING_STANDARDS.md": "开发与评审规范统一收敛于 AGENTS.md 或确定性门禁脚本",
}


def strip_fenced_code_blocks(text: str) -> list[tuple[int, str]]:
    """剥离 Markdown 围栏代码块 (``` 或 ~~~), 返回保留行的 (行号, 内容) 列表."""
    kept: list[tuple[int, str]] = []
    in_fence = False
    fence_marker = ""
    for idx, line in enumerate(text.splitlines(), start=1):
        stripped = line.lstrip()
        if stripped.startswith("```") or stripped.startswith("~~~"):
            marker = stripped[:3]
            if not in_fence:
                in_fence = True
                fence_marker = marker
            elif stripped.startswith(fence_marker):
                in_fence = False
            continue
        if not in_fence:
            kept.append((idx, line))
    return kept


def check_budgets(root: Path, manifest: dict) -> tuple[list[str], list[str]]:
    """检查受控文档的行数预算."""
    budgets: dict[str, int] = manifest.get("budgets", {})
    errors: list[str] = []
    rows: list[str] = []

    for pattern, ceiling in budgets.items():
        if "*" in pattern or "?" in pattern:
            matched = sorted(Path(p) for p in glob.glob(str(root / pattern)))
        else:
            target = root / pattern
            if not target.exists():
                rows.append(f"MISS  {'—':>6} / {ceiling:<6} {pattern}")
                errors.append(f"预算文件缺失: {pattern} (若已重命名或删除, 请同步更新 .agents/manifest.json)")
                continue
            matched = [target]

        for path in matched:
            rel = path.relative_to(root).as_posix()
            lines = len(path.read_text(encoding="utf-8").splitlines())
            status = "OK  " if lines <= ceiling else "OVER"
            rows.append(f"{status}  {lines:>6} / {ceiling:<6} {rel}")
            if lines > ceiling:
                errors.append(
                    f"篇幅超标: {rel} 当前 {lines} 行, 超过上限 {ceiling} 行 (请将细节下沉至组件 specs/ 或 .agents/adr/)"
                )
    return errors, rows


def check_links_and_style(root: Path, manifest: dict) -> list[str]:
    """检查全仓 Markdown 的相对路径链接有效性, 标题括号英文限制与 Mermaid 图表容量."""
    errors: list[str] = []
    max_nodes: int = manifest.get("diagram_max_nodes", 15)
    # 单张 Mermaid 代码块有效内容行数上限约为 max_nodes * 1.5 (兼容 sequenceDiagram participant 声明)
    max_mermaid_lines = int(max_nodes * 1.5)

    ignore_dirs = set(manifest.get("ignore_dirs", []))
    skip_dirs = {".git", "node_modules", "target", ".venv"}
    md_files = sorted(
        p
        for p in root.rglob("*.md")
        if not (skip_dirs & set(p.relative_to(root).parts))
        and not (ignore_dirs & set(p.relative_to(root).parts))
    )

    for md_file in md_files:
        rel_file = md_file.relative_to(root).as_posix()
        text = md_file.read_text(encoding="utf-8")

        # 1. 检查 Mermaid 图表容量上限
        in_mermaid = False
        mermaid_start_line = 0
        mermaid_content_lines = 0
        for idx, raw_line in enumerate(text.splitlines(), start=1):
            stripped = raw_line.strip()
            if not in_mermaid and stripped.startswith("```mermaid"):
                in_mermaid = True
                mermaid_start_line = idx
                mermaid_content_lines = 0
                continue
            if in_mermaid:
                if stripped.startswith("```"):
                    if mermaid_content_lines > max_mermaid_lines:
                        errors.append(
                            f"图表规模过大: {rel_file}:{mermaid_start_line} 的 Mermaid 图共 {mermaid_content_lines} 行有效语句, "
                            f"超出上限 {max_mermaid_lines} 行 (对应最多 {max_nodes} 个节点, 请拆分或下沉细节)"
                        )
                    in_mermaid = False
                elif (
                    stripped
                    and not stripped.startswith("%%")
                    and not stripped.startswith(("flowchart", "sequenceDiagram", "stateDiagram", "graph", "direction", "classDef ", "class ", "style ", "linkStyle ", "subgraph ", "xychart-beta"))
                    and stripped != "end"
                ):
                    mermaid_content_lines += 1

        # 2. 检查非代码块正文中的标题规范与相对链接
        for line_no, line in strip_fenced_code_blocks(text):
            cleaned_line = re.sub(r"`[^`]*`", "", line)
            if HEADING_EN_PAREN_RE.match(cleaned_line.strip()):
                errors.append(f"标题包含多余括号英文: {rel_file}:{line_no} -> `{line.strip()}` (请移除括号内的英文翻译)")

            for match in LINK_RE.finditer(cleaned_line):
                raw_url = match.group(1).strip()
                if not raw_url or raw_url.startswith("#"):
                    continue
                if raw_url.startswith("file://") or raw_url.startswith("/Users/") or raw_url.startswith("/home/"):
                    errors.append(f"禁止绝对路径: {rel_file}:{line_no} -> {raw_url} (请改用相对路径)")
                    continue
                if raw_url.startswith("//") or raw_url.startswith("/") or SCHEME_RE.match(raw_url):
                    continue

                path_part = unquote(raw_url.split("#", 1)[0].split("?", 1)[0]).strip()
                if not path_part:
                    continue
                if "<" in path_part and ">" in path_part:
                    continue

                resolved = (md_file.parent / path_part).resolve()
                if not resolved.exists():
                    errors.append(f"失效相对链接: {rel_file}:{line_no} -> {raw_url} (目标不存在)")
    return errors


def check_component_pairs(root: Path, manifest: dict) -> list[str]:
    """检查每个组件 specs/ 下的 <contract>.md 是否配对 <contract>-test.md 并互链."""
    cfg = manifest.get("component_specs", {})
    if not cfg.get("require_test_pair", True):
        return []

    spec_glob = cfg.get("glob", "src/*/specs")
    require_link = cfg.get("require_test_link", True)
    errors: list[str] = []
    for spec_dir_str in sorted(glob.glob(str(root / spec_glob))):
        spec_dir = Path(spec_dir_str)
        if not spec_dir.is_dir():
            continue
        md_files = {p.name for p in spec_dir.glob("*.md")}
        for name in sorted(md_files):
            if name == "README.md" or name.endswith("-test.md"):
                continue
            stem = name[:-3]
            expected_test = f"{stem}-test.md"
            rel_dir = spec_dir.relative_to(root).as_posix()
            if expected_test not in md_files:
                errors.append(f"缺少配对测试契约: {rel_dir}/{name} 缺少对应的 {rel_dir}/{expected_test}")
            elif require_link:
                prose = "\n".join(line for _, line in strip_fenced_code_blocks((spec_dir / name).read_text(encoding="utf-8")))
                if not re.search(rf"\]\((?:\./)?{re.escape(expected_test)}(?:#[^)]*)?\)", prose):
                    errors.append(f"契约文档缺少测试回链: {rel_dir}/{name} 未链接至配对的 {expected_test}")
    return errors


def parse_frontmatter(text: str) -> dict[str, str] | None:
    """解析文档顶部的轻量 YAML Frontmatter, 未找到返回 None."""
    lines = text.splitlines()
    if not lines or lines[0].strip() != "---":
        return None
    meta: dict[str, str] = {}
    for line in lines[1:]:
        stripped = line.strip()
        if stripped == "---":
            return meta
        if not stripped or stripped.startswith("#") or ":" not in stripped:
            continue
        key, val = stripped.split(":", 1)
        val = re.sub(r"\s+#.*$", "", val).strip().strip("\"'")
        meta[key.strip()] = val
    return None


def _adr_prefixes(manifest: dict) -> tuple[str, ...]:
    """返回配置的主 ADR 与可选黑盒测试 ADR 目录前缀元组."""
    cfg = manifest.get("adr", {})
    raw_dirs = [cfg.get("dir", ".agents/adr"), cfg.get("test_dir", ".agents/tests/adr")]
    return tuple(dict.fromkeys(f"{d.strip('/')}/" for d in raw_dirs if d and d.strip("/")))


def _check_adr_dir(root: Path, adr_dir: Path, cfg: dict) -> list[str]:
    """检查单个 ADR 目录下的命名规范, 元数据状态与必填章节结构."""
    pattern = re.compile(cfg.get("filename_pattern", r"^[0-9]{4}-[a-z0-9-]+\.md$"))
    allowed_statuses = set(cfg.get("allowed_statuses", ["Proposed", "Accepted", "Superseded", "Deprecated"]))
    required_headings: list[str] = cfg.get("required_headings", [])
    errors: list[str] = []

    for p in sorted(adr_dir.iterdir()):
        if p.name.startswith("."):
            continue
        rel = p.relative_to(root).as_posix()
        if p.name.upper() == "INDEX.MD":
            errors.append(f"禁止中心化索引: {rel} (ADR 目录下严禁维护 INDEX.md)")
            continue
        if p.is_file() and p.suffix == ".md":
            if not pattern.match(p.name):
                errors.append(f"ADR 命名不规范: {rel} (应匹配 {pattern.pattern}, 如 0001-topic.md)")
            raw = p.read_text(encoding="utf-8")
            meta = parse_frontmatter(raw)
            if meta is None:
                errors.append(f"ADR 缺少顶部 Frontmatter 元数据: {rel}")
            else:
                status = meta.get("status", "")
                if status not in allowed_statuses:
                    errors.append(f"ADR 状态无效: {rel} (`{status}`, 允许: {', '.join(sorted(allowed_statuses))})")
                if status == "Superseded" and not meta.get("superseded_by"):
                    errors.append(f"ADR 缺少 superseded_by: {rel} (Superseded 状态必须在元数据标注替代编号)")
                if status == "Deprecated" and not meta.get("reason"):
                    errors.append(f"ADR 缺少 reason: {rel} (Deprecated 状态必须在元数据简注废弃原因)")
            prose_lines = [line.strip() for _, line in strip_fenced_code_blocks(raw)]
            headings = [line for line in prose_lines if line.startswith("## ")]
            for req in required_headings:
                if req not in headings:
                    errors.append(f"ADR 缺少必填章节: {rel} 缺少 `{req}`")
    return errors


def check_adrs(root: Path, manifest: dict) -> list[str]:
    """检查主 ADR 目录与可选黑盒 ADR 目录的命名规范, 元数据状态与必填章节."""
    cfg = manifest.get("adr", {})
    raw_dirs = [cfg.get("dir", ".agents/adr"), cfg.get("test_dir", ".agents/tests/adr")]
    errors: list[str] = []
    for rel_dir in dict.fromkeys(d.strip("/") for d in raw_dirs if d and d.strip("/")):
        adr_dir = root / rel_dir
        if adr_dir.is_dir():
            errors.extend(_check_adr_dir(root, adr_dir, cfg))
    return errors


def check_test_doc_structure(root: Path, manifest: dict) -> list[str]:
    """校验 src/*/specs/*-test.md 必须包含运行命令代码块与场景清单表格."""
    cfg = manifest.get("component_specs", {})
    if not cfg.get("check_test_doc_structure", True):
        return []
    spec_glob = cfg.get("glob", "src/*/specs")
    cmd_re = re.compile(r"^```(?:sh|bash|shell)\s*$", re.MULTILINE)
    table_re = re.compile(r"^\|[\s:]*-{3,}", re.MULTILINE)
    errors: list[str] = []
    for spec_dir_str in sorted(glob.glob(str(root / spec_glob))):
        spec_dir = Path(spec_dir_str)
        if not spec_dir.is_dir():
            continue
        for test_doc in sorted(spec_dir.glob("*-test.md")):
            text = test_doc.read_text(encoding="utf-8")
            rel = test_doc.relative_to(root).as_posix()
            if not cmd_re.search(text):
                errors.append(f"测试文档缺少运行命令代码块 (```sh): {rel}")
            if not table_re.search(text):
                errors.append(f"测试文档缺少场景清单表格: {rel}")
    return errors


def _parse_glossary(glossary_path: Path) -> tuple[set[str], list[tuple[str, str]]]:
    """从 GLOSSARY.md 四列表格提取 (标准术语集合, [(标准术语, 禁用同义词)])."""
    terms: set[str] = set()
    pairs: list[tuple[str, str]] = []
    for line in glossary_path.read_text(encoding="utf-8").splitlines():
        if not (line.startswith("| `") and line.count("|") >= 5):
            continue
        cols = [c.strip() for c in line.strip("|").split("|")]
        if len(cols) != 4 or cols[3] == "禁用同义词":
            continue
        term = cols[0].strip("`")
        terms.add(term)
        for alias in re.findall(r"`([^`]+)`", cols[3]):
            pairs.append((term, alias))
    return terms, pairs


def _scan_forbidden_in_files(root: Path, md_files: list[Path], pairs: list[tuple[str, str]]) -> list[str]:
    """在指定 Markdown 文件列表正文中扫描禁用反引号同义词."""
    errors: list[str] = []
    for md_file in md_files:
        rel = md_file.relative_to(root).as_posix()
        prose = strip_fenced_code_blocks(md_file.read_text(encoding="utf-8"))
        for term, alias in pairs:
            pat = re.compile(rf"`{re.escape(alias)}`")
            for line_no, line in prose:
                if pat.search(line):
                    errors.append(f"使用了禁用同义词 `{alias}` (应改用 `{term}`): {rel}:{line_no}")
    return errors


def check_glossary_synonyms(root: Path, manifest: dict) -> list[str]:
    """校验仓根与可选黑盒 GLOSSARY.md 禁用同义词及双词典重名冲突."""
    cfg = manifest.get("glossary", {})
    if not cfg.get("check_forbidden_synonyms", True):
        return []
    glossary_path = root / cfg.get("file", "GLOSSARY.md")
    if not glossary_path.is_file():
        return []
    root_terms, root_pairs = _parse_glossary(glossary_path)
    ignore_dirs = set(manifest.get("ignore_dirs", []))
    skip_dirs = {".git", "node_modules", "target", ".venv"}
    adr_prefixes = _adr_prefixes(manifest)
    md_files = sorted(
        p for p in root.rglob("*.md")
        if p != glossary_path
        and not (skip_dirs & set(p.relative_to(root).parts))
        and not (ignore_dirs & set(p.relative_to(root).parts))
        and not p.relative_to(root).as_posix().startswith(adr_prefixes)
    )
    errors = _scan_forbidden_in_files(root, md_files, root_pairs) if root_pairs else []
    test_rel = cfg.get("test_file", ".agents/tests/GLOSSARY.md")
    test_path = root / test_rel
    if test_path.is_file():
        test_terms, test_pairs = _parse_glossary(test_path)
        for dup in sorted(root_terms & test_terms):
            errors.append(f"黑盒术语表重定义冲突: {test_rel} 不得重复定义仓根 GLOSSARY.md 已有术语 `{dup}`")
        if test_pairs:
            test_mds = sorted(
                p for p in test_path.parent.rglob("*.md")
                if p != test_path
                and not (skip_dirs & set(p.relative_to(root).parts))
                and not p.relative_to(root).as_posix().startswith(adr_prefixes)
            )
            errors.extend(_scan_forbidden_in_files(root, test_mds, test_pairs))
    return errors


def check_architecture_adr_list(root: Path, manifest: dict) -> list[str]:
    """禁止在 ARCHITECTURE.md 或 .agents/tests/README.md 中逐条枚举 ADR 列表."""
    cfg = manifest.get("architecture", {})
    if not cfg.get("forbid_adr_list", True):
        return []
    targets = [cfg.get("file", "ARCHITECTURE.md"), ".agents/tests/README.md"]
    adr_link_re = re.compile(r"\]\([^)]*(?:\.agents/(?:tests/)?|\./|\.\./)adr/[0-9]{4}-[^)]+\.md\)")
    errors: list[str] = []
    for rel_path in dict.fromkeys(targets):
        target = root / rel_path
        if not target.is_file():
            continue
        for line_no, line in strip_fenced_code_blocks(target.read_text(encoding="utf-8")):
            if adr_link_re.search(line):
                errors.append(f"禁止在 {rel_path}:{line_no} 枚举 ADR 链接 (由看板自动聚合)")
    return errors


def check_cn_punctuation(root: Path, manifest: dict) -> list[str]:
    """校验受控 Markdown 正文不得出现全角中文标点 (保留 「」 和 《》)."""
    if not manifest.get("style", {}).get("forbid_cn_punctuation", True):
        return []
    ignore_dirs = set(manifest.get("ignore_dirs", []))
    skip_dirs = {".git", "node_modules", "target", ".venv"}
    adr_prefixes = _adr_prefixes(manifest)
    md_files = sorted(
        p for p in root.rglob("*.md")
        if not (skip_dirs & set(p.relative_to(root).parts))
        and not (ignore_dirs & set(p.relative_to(root).parts))
        and not p.relative_to(root).as_posix().startswith(adr_prefixes)
    )
    errors: list[str] = []
    for md_file in md_files:
        rel = md_file.relative_to(root).as_posix()
        for line_no, line in strip_fenced_code_blocks(md_file.read_text(encoding="utf-8")):
            cleaned = re.sub(r"`[^`]*`", "", line)
            found = "".join(dict.fromkeys(CN_PUNCT_RE.findall(cleaned)))
            if found:
                errors.append(f"禁止全角中文标点 ({found}): {rel}:{line_no} (请改用英文标点, 仅「」与《》允许使用)")
    return errors


def check_forbidden_paths(root: Path, manifest: dict) -> list[str]:
    """拦截违背 DocAsCode 目录约定的外部技能越界产物."""
    raw_paths = manifest.get("forbidden_paths", list(DEFAULT_FORBIDDEN_PATHS.keys()))
    if not raw_paths:
        return []
    errors: list[str] = []
    for raw in raw_paths:
        rel = str(raw).strip().strip("/")
        if not rel:
            continue
        if (root / rel).exists():
            hint = DEFAULT_FORBIDDEN_PATHS.get(rel, "请遵守 DocAsCode 目录约定")
            errors.append(f"禁止外部技能越界路径: {rel} ({hint})")
    return errors


def run_all_checks(root: Path, manifest: dict) -> tuple[list[str], list[str]]:
    """执行全部文档门禁检查, 返回 (错误列表, 预算明细行)."""
    budget_errors, budget_rows = check_budgets(root, manifest)
    all_errors = [
        *budget_errors,
        *check_links_and_style(root, manifest),
        *check_component_pairs(root, manifest),
        *check_test_doc_structure(root, manifest),
        *check_adrs(root, manifest),
        *check_glossary_synonyms(root, manifest),
        *check_architecture_adr_list(root, manifest),
        *check_cn_punctuation(root, manifest),
        *check_forbidden_paths(root, manifest),
    ]
    return all_errors, budget_rows


def main() -> int:
    parser = argparse.ArgumentParser(description="DocAsCode 自动化文档门禁")
    parser.add_argument("--root", type=Path, default=None, help="指定检查的仓库根目录")
    parser.add_argument("--list", action="store_true", help="仅列出受控文档的行数预算使用情况")
    args = parser.parse_args()

    script_path = Path(__file__).resolve()
    root = args.root.resolve() if args.root else script_path.parents[2]
    manifest_path = root / ".agents" / "manifest.json"

    if not manifest_path.exists():
        print(f"check_docs: 未找到配置文件 {manifest_path}", file=sys.stderr)
        return 1

    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    all_errors, budget_rows = run_all_checks(root, manifest)

    if args.list:
        print("\n".join(budget_rows))
        return 0

    if all_errors:
        print("check_docs: 文档门禁检查未通过:\n", file=sys.stderr)
        for err in all_errors:
            print(f"  - {err}", file=sys.stderr)
        return 1

    print(f"check_docs: 全部文档门禁检查通过 ({len(budget_rows)} 个受控预算文件均在上限内).")
    return 0


if __name__ == "__main__":
    sys.exit(main())
