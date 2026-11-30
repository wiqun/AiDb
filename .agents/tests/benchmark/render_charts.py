#!/usr/bin/env python3
"""从性能基准 Markdown 报告的原始明细表自动生成 SVG 横向柱状图."""

from __future__ import annotations

import argparse
import html
import math
import re
from dataclasses import dataclass
from pathlib import Path

FONT_STACK = "-apple-system, BlinkMacSystemFont, 'PingFang SC', 'Segoe UI', Roboto, sans-serif"
CARD_W = 860
LABEL_X = 220
PLOT_X = 236
PLOT_W = 524
P99_TARGET_KEYS = (
    "read_hot_1pct",
    "read_cold",
    "read_while_writing",
    "ycsb_a_mixed",
    "ycsb_e_seekrandom",
    "scan_hotget",
)


@dataclass
class BenchRow:
    """单行基准明细解析结果."""

    label: str
    engine: str
    qps: float | None
    mb_s: float | None
    p99: float | None
    wa: float | None
    sa: float | None
    comp: str
    key: str


def _parse_num(cell: str) -> float | None:
    """将带千分位或单位后缀的单元格解析为浮点数."""
    cleaned = cell.strip().strip("`").replace(",", "")
    if not cleaned or cleaned in ("—", "-", "N/A"):
        return None
    cleaned = cleaned.rstrip("xX%")
    try:
        return float(cleaned)
    except ValueError:
        return None


def _clean_label(raw: str) -> str:
    """去掉场景前缀标签 `[PG]` / `[PB]` 并去除反引号."""
    text = raw.strip().strip("`")
    return re.sub(r"^\[[A-Z]+\]\s*", "", text)


def _extract_key(remark: str) -> str:
    """从备注列提取首个反引号包裹的场景标识."""
    m = re.search(r"`([a-z0-9_]+)`", remark)
    return m.group(1) if m else ""


def parse_sections(text: str) -> dict[str, list[BenchRow]]:
    """解析 5.1, 5.2, 5.3 节的 Markdown 表格."""
    sections: dict[str, list[BenchRow]] = {"5.1": [], "5.2": [], "5.3": []}
    cur: str | None = None
    for line in text.splitlines():
        s = line.strip()
        if s.startswith("### 5.1"):
            cur = "5.1"
        elif s.startswith("### 5.2"):
            cur = "5.2"
        elif s.startswith("### 5.3"):
            cur = "5.3"
        elif s.startswith("## ") and not s.startswith("### 5."):
            cur = None
        elif cur and s.startswith("|"):
            row = _parse_table_line(s, cur)
            if row is not None:
                sections[cur].append(row)
    return sections


def _parse_table_line(line: str, sec: str) -> BenchRow | None:
    """解析单行 Markdown 表格记录, 跳过表头与分隔行."""
    cols = [c.strip() for c in line.strip("|").split("|")]
    if len(cols) < 8 or cols[0].startswith("场景") or cols[0].startswith(":---"):
        return None
    label = _clean_label(cols[0])
    engine = cols[1].strip("`")
    if sec == "5.3":
        return BenchRow(
            label=label,
            engine=engine,
            qps=_parse_num(cols[3]),
            mb_s=None,
            p99=_parse_num(cols[5]),
            wa=_parse_num(cols[6]),
            sa=_parse_num(cols[7]),
            comp=cols[2].strip("`"),
            key="",
        )
    if len(cols) < 13:
        return None
    return BenchRow(
        label=label,
        engine=engine,
        qps=_parse_num(cols[2]),
        mb_s=_parse_num(cols[3]),
        p99=_parse_num(cols[5]),
        wa=_parse_num(cols[10]),
        sa=_parse_num(cols[11]),
        comp="",
        key=_extract_key(cols[12]),
    )


def _pair_rows(rows: list[BenchRow]) -> list[tuple[BenchRow, BenchRow]]:
    """按场景顺序配对 `AiDb` 与 `RocksDB` 行."""
    order: list[str] = []
    by_label: dict[str, dict[str, BenchRow]] = {}
    for r in rows:
        if r.label not in by_label:
            order.append(r.label)
            by_label[r.label] = {}
        by_label[r.label][r.engine] = r
    paired: list[tuple[BenchRow, BenchRow]] = []
    for lbl in order:
        pair = by_label[lbl]
        if "AiDb" in pair and "RocksDB" in pair:
            paired.append((pair["AiDb"], pair["RocksDB"]))
    return paired


def _nice_axis_max(val: float) -> tuple[float, list[float]]:
    """计算整洁的横轴上限与 5 个刻度点."""
    raw = max(val * 1.12, 0.5)
    step_base = 10 ** math.floor(math.log10(raw / 4.0))
    for mul in (1.0, 2.0, 2.5, 5.0, 10.0):
        step = step_base * mul
        top = math.ceil(raw / step) * step
        if top / step <= 6:
            ticks = [round(step * i, 4) for i in range(int(round(top / step)) + 1)]
            return top, ticks
    return raw, [0.0, round(raw / 2, 2), round(raw, 2)]


def _ratio_color(ratio: float) -> str:
    """按倍率返回语义配色."""
    if ratio >= 1.05:
        return "#2563EB"
    if ratio >= 0.90:
        return "#64748B"
    return "#F97316"


def _svg_header(title: str, subtitle: str, legend: list[tuple[str, str, bool]], h: int) -> list[str]:
    """生成白色圆角卡片头部, 标题与独立图例行."""
    out = [
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{CARD_W}" height="{h}" viewBox="0 0 {CARD_W} {h}">',
        f'  <rect x="1" y="1" width="{CARD_W - 2}" height="{h - 2}" rx="12" fill="#FFFFFF" stroke="#CBD5E1" stroke-width="1"/>',
        f'  <text x="24" y="34" font-family="{FONT_STACK}" font-size="16" font-weight="700" fill="#0F172A">{html.escape(title)}</text>',
        f'  <text x="24" y="54" font-family="{FONT_STACK}" font-size="12" fill="#64748B">{html.escape(subtitle)}</text>',
    ]
    lx = 24
    for text, color, is_line in legend:
        if is_line:
            out.append(f'  <line x1="{lx}" y1="73" x2="{lx + 16}" y2="73" stroke="{color}" stroke-width="2" stroke-dasharray="4,3"/>')
        else:
            out.append(f'  <rect x="{lx}" y="67" width="12" height="12" rx="3" fill="{color}"/>')
        tx = lx + (22 if is_line else 18)
        out.append(f'  <text x="{tx}" y="77" font-family="{FONT_STACK}" font-size="12" fill="#334155">{html.escape(text)}</text>')
        lx = tx + len(text) * 10 + 22
    return out


def _svg_grid(ticks: list[float], x_max: float, top_y: int, bot_y: int, unit: str) -> list[str]:
    """绘制纵向网格虚线与底部刻度标签."""
    out: list[str] = []
    for t in ticks:
        x = PLOT_X + (t / x_max) * PLOT_W
        out.append(f'  <line x1="{x:.1f}" y1="{top_y}" x2="{x:.1f}" y2="{bot_y}" stroke="#E2E8F0" stroke-width="1" stroke-dasharray="3,3"/>')
        lbl = f"{t:g}{unit}"
        out.append(f'  <text x="{x:.1f}" y="{bot_y + 18}" text-anchor="middle" font-family="{FONT_STACK}" font-size="11" fill="#64748B">{html.escape(lbl)}</text>')
    return out


def render_ratio_svg(title: str, subtitle: str, items: list[tuple[str, float]]) -> str:
    """渲染相对倍率横向柱状图."""
    row_h = 34
    top_y = 98
    bot_y = top_y + len(items) * row_h
    h = bot_y + 38
    x_max, ticks = _nice_axis_max(max([v for _, v in items] + [1.0]))
    legend = [
        ("领先 (>=1.05x)", "#2563EB", False),
        ("持平 (0.90~1.05x)", "#64748B", False),
        ("落后 (<0.90x)", "#F97316", False),
        ("RocksDB 1.0x 基线", "#DC2626", True),
    ]
    out = _svg_header(title, subtitle, legend, h)
    out.extend(_svg_grid(ticks, x_max, top_y, bot_y, "x"))
    ref_x = PLOT_X + (1.0 / x_max) * PLOT_W
    out.append(f'  <line x1="{ref_x:.1f}" y1="{top_y - 4}" x2="{ref_x:.1f}" y2="{bot_y}" stroke="#DC2626" stroke-width="1.5" stroke-dasharray="5,4"/>')
    for idx, (label, ratio) in enumerate(items):
        cy = top_y + idx * row_h
        bar_w = max(2.0, (ratio / x_max) * PLOT_W)
        color = _ratio_color(ratio)
        out.append(f'  <text x="{LABEL_X}" y="{cy + 21}" text-anchor="end" font-family="{FONT_STACK}" font-size="12.5" fill="#1E293B">{html.escape(label)}</text>')
        out.append(f'  <rect x="{PLOT_X}" y="{cy + 6}" width="{bar_w:.1f}" height="20" rx="5" fill="{color}"/>')
        out.append(f'  <text x="{PLOT_X + bar_w + 8:.1f}" y="{cy + 21}" font-family="{FONT_STACK}" font-size="12" font-weight="700" fill="{color}">{ratio:.2f}x</text>')
    out.append("</svg>")
    return "\n".join(out) + "\n"


def render_grouped_svg(
    title: str,
    subtitle: str,
    legend: list[tuple[str, str]],
    groups: list[tuple[str, float, float]],
    unit: str,
) -> str:
    """渲染双系列横向分组柱状图."""
    grp_h = 48
    top_y = 98
    bot_y = top_y + len(groups) * grp_h
    h = bot_y + 38
    max_val = max(max(a, b) for _, a, b in groups)
    x_max, ticks = _nice_axis_max(max_val)
    leg_items = [(n, c, False) for n, c in legend]
    out = _svg_header(title, subtitle, leg_items, h)
    out.extend(_svg_grid(ticks, x_max, top_y, bot_y, unit))
    c1, c2 = legend[0][1], legend[1][1]
    fmt = "{:.2f}" if unit == "x" else "{:.1f}"
    suffix = "x" if unit == "x" else f" {unit}"
    for idx, (label, v1, v2) in enumerate(groups):
        gy = top_y + idx * grp_h
        w1 = max(2.0, (v1 / x_max) * PLOT_W)
        w2 = max(2.0, (v2 / x_max) * PLOT_W)
        out.append(f'  <text x="{LABEL_X}" y="{gy + 27}" text-anchor="end" font-family="{FONT_STACK}" font-size="12.5" fill="#1E293B">{html.escape(label)}</text>')
        out.append(f'  <rect x="{PLOT_X}" y="{gy + 5}" width="{w1:.1f}" height="15" rx="4" fill="{c1}"/>')
        out.append(f'  <text x="{PLOT_X + w1 + 8:.1f}" y="{gy + 17}" font-family="{FONT_STACK}" font-size="11.5" font-weight="700" fill="{c1}">{fmt.format(v1)}{suffix}</text>')
        out.append(f'  <rect x="{PLOT_X}" y="{gy + 24}" width="{w2:.1f}" height="15" rx="4" fill="{c2}"/>')
        out.append(f'  <text x="{PLOT_X + w2 + 8:.1f}" y="{gy + 36}" font-family="{FONT_STACK}" font-size="11.5" font-weight="600" fill="#475569">{fmt.format(v2)}{suffix}</text>')
    out.append("</svg>")
    return "\n".join(out) + "\n"


def _build_ratios(pairs: list[tuple[BenchRow, BenchRow]], skip_sync_caveat: bool) -> list[tuple[str, float]]:
    """计算每组 `AiDb / RocksDB` 吞吐倍率."""
    items: list[tuple[str, float]] = []
    for aidb, rdb in pairs:
        if skip_sync_caveat and aidb.key == "write_batch_sync":
            continue
        if aidb.key.startswith("bulk_") and aidb.mb_s and rdb.mb_s:
            items.append((aidb.label, aidb.mb_s / rdb.mb_s))
        elif aidb.qps and rdb.qps:
            items.append((aidb.label, aidb.qps / rdb.qps))
    return items


def _is_macos_report(text: str) -> bool:
    """仅根据报告头部环境字段判定是否为 macOS 环境."""
    for line in text.splitlines()[:25]:
        if "**测试环境**" in line or "**系统**" in line:
            low = line.lower()
            if "macos" in low or "darwin" in low:
                return True
    return False


def generate_for_report(report_path: Path) -> list[Path]:
    """解析单份报告并在同级 `charts/` 目录生成 4 张 SVG."""
    text = report_path.read_text(encoding="utf-8")
    secs = parse_sections(text)
    chart_dir = report_path.parent / "charts"
    chart_dir.mkdir(parents=True, exist_ok=True)
    stem = report_path.stem
    written: list[Path] = []
    is_macos = _is_macos_report(text)

    gen_items = _build_ratios(_pair_rows(secs["5.1"]), is_macos)
    if gen_items:
        sub = "基于 AiDb / RocksDB 吞吐倍率 (强同步写因 macOS F_FULLFSYNC 原语差异未入图)" if is_macos else "基于 AiDb / RocksDB 吞吐倍率 (>1.0 领先)"
        p = chart_dir / f"{stem}-generic.svg"
        p.write_text(render_ratio_svg("通用标准基准相对 RocksDB 吞吐倍率", sub, gen_items), encoding="utf-8")
        written.append(p)

    biz_items = _build_ratios(_pair_rows(secs["5.2"]), False)
    if biz_items:
        p = chart_dir / f"{stem}-business.svg"
        p.write_text(render_ratio_svg("业务专项基准相对 RocksDB 吞吐倍率", "基于 AiDb / RocksDB 吞吐倍率 (>1.0 领先)", biz_items), encoding="utf-8")
        written.append(p)

    p99_groups = [
        (a.label, a.p99, r.p99)
        for a, r in _pair_rows(secs["5.1"] + secs["5.2"])
        if a.key in P99_TARGET_KEYS and a.p99 is not None and r.p99 is not None
    ]
    if p99_groups:
        p = chart_dir / f"{stem}-p99.svg"
        p.write_text(render_grouped_svg("核心并发与混合负载 P99 尾延迟对比", "单位: us (数值越低代表尾延迟隔离性越优)", [("AiDb", "#2563EB"), ("RocksDB", "#94A3B8")], p99_groups, "us"), encoding="utf-8")
        written.append(p)

    comp_svg = _build_compression_svg(secs["5.3"])
    if comp_svg:
        p = chart_dir / f"{stem}-compression.svg"
        p.write_text(comp_svg, encoding="utf-8")
        written.append(p)
    return written


def _build_compression_svg(rows: list[BenchRow]) -> str | None:
    """从 5.3 节提取 `4x 稳态随机覆写压实` 压缩对照 WA/SA 柱图."""
    lookup = {(r.engine, r.comp): r for r in rows if "覆写" in r.label}
    needed = [("AiDb", "lz4"), ("AiDb", "none"), ("RocksDB", "lz4"), ("RocksDB", "none")]
    if not all(k in lookup for k in needed):
        return None
    a_lz4, a_no = lookup[("AiDb", "lz4")], lookup[("AiDb", "none")]
    r_lz4, r_no = lookup[("RocksDB", "lz4")], lookup[("RocksDB", "none")]
    if None in (a_lz4.wa, a_no.wa, r_lz4.wa, r_no.wa, a_lz4.sa, a_no.sa, r_lz4.sa, r_no.sa):
        return None
    groups = [
        ("AiDb 写放大 (WA)", float(a_lz4.wa), float(a_no.wa)),
        ("RocksDB 写放大 (WA)", float(r_lz4.wa), float(r_no.wa)),
        ("AiDb 空间放大 (SA)", float(a_lz4.sa), float(a_no.sa)),
        ("RocksDB 空间放大 (SA)", float(r_lz4.sa), float(r_no.sa)),
    ]
    return render_grouped_svg("4x 稳态覆写 Lz4 压缩收益对比", "放大系数对比 (--profile dev, 越低越优)", [("Lz4 压缩", "#10B981"), ("无压缩 (none)", "#F59E0B")], groups, "x")


def main() -> None:
    """命令行入口."""
    parser = argparse.ArgumentParser(description="根据基准报告 Markdown 明细表生成 SVG 图表")
    parser.add_argument("reports", nargs="+", type=Path, help="基准报告 Markdown 文件路径")
    args = parser.parse_args()
    for path in args.reports:
        generated = generate_for_report(path)
        for svg in generated:
            print(f"generated: {svg}")


if __name__ == "__main__":
    main()
