# AGENTS.md

开发或修改 `AiDb` 前, 必读 [README.md](./README.md), [ARCHITECTURE.md](./ARCHITECTURE.md), [GLOSSARY.md](./GLOSSARY.md) 与 [ROADMAP.md](./ROADMAP.md).

## 1. 常用命令

```sh
bash .agents/scripts/install-hooks.sh                      # 首次初始化挂载本地 Git Hooks
uv run python .agents/scripts/check_docs.py                # 运行 DocAsCode 文档门禁
uv run python .agents/scripts/check_docs.py --list         # 查看受控文档行数预算
uv run python .agents/ui/build_board.py --out board.html   # 生成工程看板
cargo build                                                # 编译库与目标产物
cargo test <component>::                                   # 白盒: 单元与组件内测试
cargo test --test <suite>                                  # 白盒: 跨组件集成测试
cargo fmt --check && cargo clippy --all-targets --all-features -- -D warnings
```

外部黑盒与性能基准执行方式见 [.agents/tests/README.md](./.agents/tests/README.md).

## 2. 架构与运行时红线

- **纯同步嵌入式边界**: 严禁引入 `tokio` 或其他异步运行时, 严禁在 `AiDb` 内引入网络层, RESP 协议, Raft 共识, `Slot` 分片或集群状态机.
- **后台线程隔离**: `Flush` 与 `Compaction` 必须运行在显式可控的独立后台线程池, 严禁阻塞前台读写请求线程.
- **多实例友好**: 严禁使用全局可变单例; 所有缓存, 线程池与指标必须按 `DB` 实例或可注入配置管理, 支持同进程多实例与多 `ColumnFamily` 资源隔离.
- **无环依赖与零历史包袱**: 严格遵循 [ARCHITECTURE.md](./ARCHITECTURE.md) 的自上而下 DAG 依赖; 内部落盘格式 (`SSTable`, `WAL`, `Manifest`) 与 API 直接面向长期最优演进, 命名不带历史版本号后缀.

## 3. 代码, 性能与可靠性约束

- **数据完整性优先**: `WAL` 与 `SSTable` 必须具备块级 Checksum; 崩溃恢复允许截断末尾未写完的 torn record, 但严禁静默吞掉损坏块或返回脏数据; `Manifest` 更新必须原子持久化.
- **热路径零无谓拷贝与零 I/O 持锁**: Key/Value 传递优先使用切片或引用计数缓冲 (`bytes::Bytes` 等零拷贝视图), 严禁在读, 迭代与 Compaction 热路径做无谓 `clone()`; 严禁持有全局锁执行磁盘 I/O.
- **资源有界与显式背压**: `MemTable` 数量, `BlockCache` 容量, 后台 Compaction 并发度与 Write Stall 必须配置明确上限与背压策略, 严禁无界队列.
- **库代码零 Panic 与最小依赖**: `src/` 非测试代码严禁 `unwrap()`, `expect()` 与 `panic!()`, 所有 I/O, 损坏与超限错误通过类型化 `Error` 显式向上返回; 严控第三方 crate 数量, 不引入重型运行时依赖.

## 4. 文档门禁与协作底线

- **事实与因果分离**: 架构目录与 `src/*/specs/` 只写当前生效的空间事实, 设计决策与取舍记录于 `.agents/adr/`; 篇幅预算, 链接, 契约测试配对与 ADR 格式由 `check_docs.py` 与 Git Hooks 自动校验 (配置见 [.agents/manifest.json](./.agents/manifest.json)).
- **测试与提交**: 白盒遵循 Rust 惯例 (`#[cfg(test)]` + `tests/`), 黑盒位于 [.agents/tests/](./.agents/tests/README.md) 严禁耦合 `src/`, 回归用例就地并入并标注 `[Regression]`; 修改 `src/` 同步核查契约与 `GLOSSARY.md`; Commit 遵循 `<type>(<scope>): <中文描述>`, 严禁 AI `Co-Authored-By`.

## 5. 外部只读参考

- 技术对照与历史源码见 `../reference/` (**只读**), 阅读 `../reference/aidb-origin/` 时以 `src/` 实际代码为准, 不轻信旧文档.
- 上层业务负载特征见 `../business/` (**只读**), 仅用于评估存储热点与隔离需求, 不向本仓引入业务语义.
