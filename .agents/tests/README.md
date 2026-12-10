# 外部黑盒测试总览

本目录存放与 `AiDb` 内部源码实现彻底解耦的外部黑盒验收套件. `functional/` 与 `resilience/` 作为根仓 `[[test]]` 集成测试仅通过 `aidb::*` 公开 API 驱动; `benchmark/` 提供纯 Python 六阶段性能编排器, 驱动 `bench/db_bench/` (`[[example]]`) 或外部对标 `db_bench`. 黑盒测试均在开发环境按需手动触发, 不进入 GitHub CI.

- **领域术语与决策**: 统一维护于仓根 [GLOSSARY.md](../../GLOSSARY.md) 与 `.agents/adr/`.

## 1. 层级递进与按需执行路由

| 递进层级 | 测试分类 | 所在目录 | 适用场景与触发时机 | 执行命令 |
| :--- | :--- | :--- | :--- | :--- |
| **第 1 级** | 常规功能黑盒 | [functional/](./functional/README.md) | 正常工况正确性, 在线安全执行 (`16` 项 `[FC]` + `2` 项 `[FB]`) | `cargo test --test functional` |
| **第 2 级** | 容错稳定性黑盒 | [resilience/](./resilience/README.md) | 故障与极限工况 (`5` 项 `[RF]` + `1` 项 `[RS]`), 须独占隔离环境 | `cargo test --test resilience` |
| **第 3 级** | 性能基准测试 | [benchmark/](./benchmark/README.md) | 通用标准 (`[PG]`) 与业务专项 (`[PB]`), 六阶段可插拔流水线 | `uv run --project .agents/tests/benchmark python .agents/tests/benchmark/cli.py run --profile smoke` |

## 2. 隔离与清理总则

- **临时目录隔离**: 功能与容错用例全部运行在 `tempfile::TempDir` 隔离目录内, 结束自动回收.
- **性能报告**: 默认输出至 `.gitignore` 忽略目录 `.agents/tests/benchmark/reports/<timestamp>-<label>.md` 与 `reports/raw/<timestamp>-<label>.json`.
- **回归归属**: 严禁新建 `regression/` 目录, 历史缺陷复现用例就地并入对应盒子并标注 `[Regression]`.
