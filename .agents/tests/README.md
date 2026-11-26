# 外部黑盒测试总览

本目录存放与 `AiDb` 内部源码实现彻底解耦的外部黑盒递进验收与性能基准套件. 测试代码通过 [src/contract/](./src/contract/mod.rs) 定义的**引擎无关用户存储契约**驱动, 同一套 `Core` 用例与性能基准直接对打 `AiDb` 与 `RocksDB` 黄金标尺.

## 1. 架构与层级递进

```mermaid
flowchart LR
    S["1. 常规功能黑盒<br>functional/standard/"] --> D["2. 破坏性测试<br>functional/destructive/"]
    D --> B["3. 性能基准对比<br>benchmark/"]
    C["用户契约层<br>src/contract/"] --> S
    C --> D
    C --> B
```

| 递进层级 | 测试分类 | 所在目录 | 适用场景与触发时机 | 执行命令 |
| :--- | :--- | :--- | :--- | :--- |
| **第 1 级** | 常规功能黑盒 | [functional/standard/](./functional/standard/README.md) | 在线安全执行, 验证多 CF, 快照, 迭代, 压实回调与双引擎等价性 | `cargo test --manifest-path .agents/tests/Cargo.toml --test standard` |
| **第 2 级** | 破坏性功能黑盒 | [functional/destructive/](./functional/destructive/README.md) | 并发 Oracle, 子进程 `SIGKILL` 强杀恢复与 SST/WAL 坏块注入 | `cargo test --manifest-path .agents/tests/Cargo.toml --test destructive` |
| **第 3 级** | 性能基准对比 | [benchmark/](./benchmark/README.md) | 6 大核心业务负载 `AiDb` vs `RocksDB` 同机同参数对比 | `cargo bench --manifest-path .agents/tests/Cargo.toml` |

## 2. 前置环境检查与预热总则

1. **前置环境检查**:
   - 安装 `libclang-dev` (`apt-get install -y libclang-dev`) 以编译 `rocksdb` crate (`--no-default-features` 可跳过 `RocksDB` 仅测 `AiDb`);
   - 破坏性测试必须运行在 `tempfile::TempDir` 隔离临时目录内, 严禁指向生产目录.
2. **数据预热与清理**:
   - 各用例与基准均内置隔离临时目录初始化与预热逻辑, 用例结束自动清理, 无跨用例状态残留.

## 3. 回归归属与跨分区问题流转

- **回归归属**: 严禁新建 `regression/` 目录, 历史缺陷复现用例就地并入对应层级套件并标注 `[Regression]` (待修复项暂以 `#[ignore = "BUG-0X"]` 隔离, 修复后移除 `#[ignore]` 纳入常规回归).
- **问题与建议流转**: 实测发现的引擎缺陷 (`BUG-01`..`BUG-03`), 性能瓶颈调优建议, 黑盒契约术语与设计决策统一归档于工作区 `issues/aidb/` 目录流转至开发分区, 不在黑盒测试仓内滞留过程台账.
