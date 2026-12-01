## 1. 动机与关联 Issue

<!-- PR 标题必须遵循 <type>: <描述> 格式. 其中 feat / fix / refactor / perf 必须关联 Issue (如 Closes #123 或 Refs #123); docs / test / chore / style / ci 可填: 无 -->
Closes #

一句话说明本次变更要解决的具体问题或目标.

## 2. 变更摘要

- **契约与文档变更**: <!-- 说明更新了哪些组件的 README.md 或 specs/contract.md, 无则写 无 -->
- **历史决策记录**: <!-- 若涉及方案取舍, 链接到 .agents/adr/xxxx.md, 无则写 无 -->
- **代码与行为变更**: <!-- 简述核心实现改动或外部可观察行为变化 -->

## 3. 按需测试与验证证据

*(遵循按需与递进测试原则, 仅列出本次实际执行的测试命令与结果)*

- [ ] **文档门禁**: `uv run python .agents/scripts/check_docs.py`
- [ ] **靶向测试**: `<实际执行的组件白盒或黑盒测试命令>`

<details>
<summary>点击展开测试输出或性能对比证据</summary>

```text
<在此粘贴关键测试通过输出或基准对比数据>
```

</details>
