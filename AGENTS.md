# AGENTS.md

开发或修改 `AiDb` 前, 必读 [README.md](./README.md), [ARCHITECTURE.md](./ARCHITECTURE.md), [GLOSSARY.md](./GLOSSARY.md) 与 [ROADMAP.md](./ROADMAP.md).

## 1. 常用命令

```sh
bash .githooks/install-hooks.sh                      # 首次初始化, core.hooksPath 指向 .githooks
uv run python .agents/scripts/check_docs.py                # 运行 DocAsCode 文档门禁
uv run python .agents/scripts/check_docs.py --list         # 查看受控文档行数预算
uv run python .agents/ui/build_board.py --out board.html   # 生成工程看板
cargo build                                                # 编译库与目标产物
cargo test <component>::                                   # 白盒: 组件白盒测试
cargo test --lib --all-features                            # 白盒: 全量测试 (含可选 zstd 压缩)
cargo test --test functional                               # 黑盒: 常规功能集成测试
cargo test --test resilience                               # 黑盒: 容错稳定性集成测试
cargo build --release --example db_bench                   # 黑盒: 编译原生 db_bench 执行器
cargo fmt --check && cargo clippy --all-targets --all-features -- -D warnings
```

外部黑盒与性能基准执行方式见 [.agents/tests/README.md](./.agents/tests/README.md).

## 2. 架构与运行时红线

- **纯同步嵌入式边界**: 严格遵守 [ARCHITECTURE.md](./ARCHITECTURE.md) 的无环 DAG 依赖与 `#![forbid(unsafe_code)]`, 不引入 `tokio` 等异步运行时, 不内置网络, RESP, Raft, `Slot` 或集群状态机.
- **后台线程隔离**: `Flush` 与 `Compaction` 运行在显式可控的独立后台线程池, 不阻塞前台读写线程.
- **多实例友好**: 所有缓存, 线程池与指标均按 `DB` 实例或可注入配置管理 (无全局可变单例), 支持同进程多实例与多 `ColumnFamily` 隔离.

## 3. 代码, 性能与可靠性约束

- **数据完整性优先**: `WAL` 与 `SSTable` 均须具备块级校验, 崩溃恢复允许截断末尾未写完残帧, 损坏块必须显式报错, `Manifest` 更新须原子持久化.
- **热路径零无谓拷贝与零 I/O 持锁**: 键值传递优先使用切片或引用计数缓冲 (`bytes::Bytes`), 读, 迭代与 `Compaction` 热路径避免无谓 `clone()`, 不持有全局锁执行磁盘 I/O.
- **资源有界与显式背压**: `MemTable` 数量, `BlockCache` 容量, `Compaction` 并发度与 `WriteStall` 须配置明确上限与背压策略, 避免无界队列.
- **类型化错误与依赖克制**: 非测试代码零 `unwrap`/`expect`/`panic!` (由 Clippy `deny` 强制拦截), 所有 I/O, 损坏与超限错误通过类型化 `Error` 返回, 严控第三方 crate 数量.

## 4. 文档门禁与协作底线

- **事实与因果分离**: 架构目录与 `src/*/specs/` 仅描述当前空间事实, 决策取舍记录于 `.agents/adr/`, 仅组件 `README.md` 可按需链接 ADR.
- **文档自动化门禁**: 契约配对, 预算, 术语 ([GLOSSARY.md](./GLOSSARY.md)), 英文标点与图表规范均由 `check_docs.py` (配置见 [.agents/manifest.json](./.agents/manifest.json)) 与 Git Hooks 自动校验.
- **测试边界**: 白盒测试收敛在各组件 `src/<component>/` (`#[cfg(test)]`), 黑盒功能与容错位于 `.agents/tests/` (作为根仓 `[[test]]` 集成测试), 性能基准由 `bench/db_bench/` + `.agents/tests/benchmark/` Python 编排器驱动, 回归用例就地并入对应盒子并标 `[Regression]`.
- **同步与提交**: 修改 `src/` 同步核查契约与 `GLOSSARY.md`; Commit 首行 `<type>(<scope>): <中文描述>` (本地免绑 Issue, 禁止 AI `Co-Authored-By`, `commit-msg` 自动拦截), 核心 PR 正文须绑定 Issue.
- **外部技能适配**: 术语沿用仓根 `GLOSSARY.md` 4 列表格, ADR 写入 `.agents/adr/`, 复盘门禁落盘 `.agents/scripts/`, `.githooks/` 或 `AGENTS.md`, `code-review` 的 Spec 源指向 `src/<component>/specs/`.
