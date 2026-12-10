"""Markdown 报告渲染, Raw JSON 落盘与多份结果对比 (`compare`)."""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any


def _fmt_num(val: float | None, fmt: str = "{:.1f}") -> str:
    return "-" if val is None else fmt.format(val)


def render_markdown(payload: dict[str, Any]) -> str:
    lines = [
        f"# {payload['engine']} 性能基准报告 (`{payload['label']}`)",
        "",
        f"- **Profile**: `{payload.get('profile', 'custom')}`",
        f"- **时间戳**: `{payload['timestamp']}`",
    ]
    env = payload.get("environment") or {}
    if env:
        lines.append(
            f"- **环境**: `{env.get('os', '-')}` (`{env.get('arch', '-')}`, "
            f"`{env.get('cpu_count', '-')}C`, 可用磁盘 `{env.get('disk_free_gb', '-')} GiB`)"
        )
    notes = payload.get("alignment_notes") or []
    if notes:
        lines.append("- **口径与差异披露**: " + "; ".join(notes))
    lines.extend([
        "",
        "| 场景 | Workload | OPS/s | MB/s | P50 (us) | P99 (us) | P99.9 (us) | WA | SA | 预热 |",
        "| :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :--- |",
    ])
    for sc in payload.get("scenarios", []):
        warm = sc.get("warmup", {})
        warm_s = f"{warm.get('mode', 'none')}({warm.get('windows', 0)},{'ok' if warm.get('converged', True) else 'timeout'})"
        for w in sc.get("workloads", []):
            lines.append(
                f"| {sc['display_name']} | `{w['name']}` | {_fmt_num(w.get('ops_per_sec'), '{:,.0f}')} | "
                f"{_fmt_num(w.get('mb_per_sec'))} | {_fmt_num(w.get('p50_us'))} | {_fmt_num(w.get('p99_us'))} | "
                f"{_fmt_num(w.get('p999_us'))} | {_fmt_num(w.get('write_amplification'), '{:.2f}x')} | "
                f"{_fmt_num(w.get('space_amplification'), '{:.2f}x')} | {warm_s} |"
            )
    lines.append("")
    return "\n".join(lines)


def write_reports(reports_dir: Path, timestamp: str, label: str, payload: dict[str, Any]) -> tuple[Path, Path]:
    reports_dir.mkdir(parents=True, exist_ok=True)
    raw_dir = reports_dir / "raw"
    raw_dir.mkdir(parents=True, exist_ok=True)
    stem = f"{timestamp}-{label}"
    md_path = reports_dir / f"{stem}.md"
    json_path = raw_dir / f"{stem}.json"
    json_path.write_text(json.dumps(payload, indent=2, ensure_ascii=False), encoding="utf-8")
    md_path.write_text(render_markdown(payload), encoding="utf-8")
    return md_path, json_path


def compare_reports(paths: list[Path]) -> str:
    if len(paths) < 2:
        raise ValueError("compare 至少需要 2 份 raw JSON 文件")
    docs = [json.loads(p.read_text(encoding="utf-8")) for p in paths]
    headers = [f"{d.get('engine', '?')}:{d.get('label', p.stem)}" for d, p in zip(docs, paths, strict=True)]

    def _index_ops(doc: dict[str, Any]) -> dict[str, dict[str, Any]]:
        out: dict[str, dict[str, Any]] = {}
        for sc in doc.get("scenarios", []):
            for w in sc.get("workloads", []):
                out[f"{sc['id']}:{w['name']}"] = w
        return out

    maps = [_index_ops(d) for d in docs]
    all_keys = list(dict.fromkeys(k for m in maps for k in m))
    base_map = maps[0]

    lines = [
        f"# 横向性能对比 ({' vs '.join(headers)})",
        "",
        "| 场景:Workload | " + " | ".join(f"{h} OPS/s (P99 us)" for h in headers) + " | 相对基准 (`[0]/[1]`) |",
        "| :--- | " + " | ".join("---:" for _ in headers) + " | ---: |",
    ]
    for key in all_keys:
        cells = []
        for m in maps:
            w = m.get(key)
            if not w:
                cells.append("-")
            else:
                cells.append(f"{_fmt_num(w.get('ops_per_sec'), '{:,.0f}')} ({_fmt_num(w.get('p99_us'))})")
        a = base_map.get(key, {}).get("ops_per_sec")
        b = maps[1].get(key, {}).get("ops_per_sec")
        ratio = f"{a / b:.2f}x" if (a and b and b > 0) else "-"
        lines.append(f"| `{key}` | " + " | ".join(cells) + f" | {ratio} |")
    lines.append("")
    return "\n".join(lines)
