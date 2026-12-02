# 外部黑盒测试总览

本目录存放与 `AiDb` 内部源码实现彻底解耦的外部黑盒递进验收与性能基准套件. 测试代码通过 [src/contract/](./src/contract/mod.rs) 定义的**引擎无关用户存储契约**驱动, 同一套 `Core` 用例与性能基准直接对打 `AiDb` 与 `RocksDB` 黄金标尺.

- **黑盒术语**: [GLOSSARY.md](./GLOSSARY.md) (仓根 [GLOSSARY.md](../../GLOSSARY.md) 的单向增量补充).

## 1. 层级递进与按需执行路由

| 递进层级 | 测试分类 | 所在目录 | 适用场景与触发时机 | 执行命令 |
| :--- | :--- | :--- | :--- | :--- |
| **第 1 级** | 常规功能黑盒 | [functional/](./functional/README.md) | 正常工况正确性, 在线安全执行 (`16` 项 `[FC]` + `2` 项 `[FB]`) | `cargo test --manifest-path .agents/tests/Cargo.toml --test functional` |
| **第 2 级** | 容错稳定性黑盒 | [resilience/](./resilience/README.md) | 故障与极限工况 (`5` 项 `[RF]` + `1` 项 `[RS]`), 须独占隔离环境 | `cargo test --manifest-path .agents/tests/Cargo.toml --test resilience` |
| **第 3 级** | 性能基准对比 | [benchmark/](./benchmark/README.md) | `11` 项通用标准 (`[PG]`) + `7` 项业务专项 (`[PB]`) 同机对比 | `cargo bench --manifest-path .agents/tests/Cargo.toml --bench suite -- --profile dev` |

## 2. 前置环境检查与预热总则

1. **前置环境检查**:
   - 需本机具备 `libclang` (Linux 安装 `libclang-dev`; macOS 使用 CommandLineTools 时须传入 `LIBCLANG_PATH=/Library/Developer/CommandLineTools/usr/lib DYLD_FALLBACK_LIBRARY_PATH=/Library/Developer/CommandLineTools/usr/lib`, 或传 `--no-default-features` 跳过 `RocksDB` 仅测 `AiDb`);
   - 容错与稳定性测试必须运行在 `tempfile::TempDir` 隔离临时目录内, 严禁指向生产目录.
2. **数据预热与清理**:
   - 各用例与基准均内置隔离临时目录初始化与预热逻辑, 用例结束自动清理, 无跨用例状态残留.

## 3. 回归归属与决策沉淀

- **回归归属**: 严禁新建 `regression/` 目录, 历史缺陷复现用例就地并入对应盒子并标注 `[Regression]` (待修复项暂以 `#[ignore]` 隔离, 修复后移除 `#[ignore]` 纳入常规回归).
- **问题流转与决策沉淀**: 黑盒验收发现的引擎缺陷与性能瓶颈通过仓库 Issue 或项目既定协作流程流转; 黑盒专属术语与测试决策分别沉淀至本目录 [GLOSSARY.md](./GLOSSARY.md) 与 `adr/`, 引擎术语与架构决策沉淀至仓根 [GLOSSARY.md](../../GLOSSARY.md) 与 `.agents/adr/`.
