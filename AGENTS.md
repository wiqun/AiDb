# AGENTS.md

进入本仓必读 [ARCHITECTURE.md](./ARCHITECTURE.md) 与 [GLOSSARY.md](./GLOSSARY.md).

按任务按需读取:
- **改模块源码时**: 先读 `src/<component>/README.md` -> 对应 `specs/<contract>.md` 与 `*-test.md`.
- **黑盒测试, 性能基准与 RocksDB 对标时**: 读 [.agents/tests/README.md](./.agents/tests/README.md), 对照源码在 `../reference/rocksdb/`.
- **从零重构或里程碑验收时**: 读 [ROADMAP.md](./ROADMAP.md) 与 [README.md](./README.md).

## 1. 常用命令

```sh
uv run python .agents/scripts/check_docs.py                         # 运行 DocAsCode 文档门禁
uv run --project .agents/tests/benchmark python -m unittest discover -s .agents/tests/benchmark/tests
cargo test --lib                                                    # 白盒: 单元测试 (含 <component>:: 过滤)
cargo test --lib --all-features                                     # 白盒: 全特性单元测试 (含 zstd)
cargo test --test functional && cargo test --test resilience        # 黑盒: 功能与容错集成测试
cargo build --release --example db_bench                            # 黑盒: 编译原生 db_bench
cargo fmt --check
cargo clippy --all-targets -- -D warnings && cargo clippy --all-targets --all-features -- -D warnings
```

首次初始化 hooks 运行 `bash .githooks/install-hooks.sh`, 工程看板通过 `uv run python .agents/ui/build_board.py --out board.html` 生成, 压测编排见 [.agents/tests/README.md](./.agents/tests/README.md).

## 2. 架构与运行时红线

- **纯同步嵌入式边界**: 严格遵守 [ARCHITECTURE.md](./ARCHITECTURE.md) 的无环 DAG 依赖与 `#![forbid(unsafe_code)]`, 禁止 `tokio` 异步运行时, 网络, RESP, Raft 或集群状态机.
- **实例级显式注入**: 所有缓存, 后台线程池与指标按 `DB` 实例或可注入配置管理 (无全局可变单例), 支持同进程多实例与多 `ColumnFamily` 隔离, 后台 `Flush` / `Compaction` 不阻塞前台读写.
- **数据完整性与有界背压**: `WAL` 与 `SSTable` 必须具备块级校验 (允许截断恢复末尾残帧, 损坏块必须显式报错), `Manifest` 原子持久化; `MemTable` 数量, `BlockCache` 容量, `Compaction` 并发度与 `WriteStall` 须设置明确上限.
- **热路径零 I/O 持锁与类型化错误**: 非测试代码零 `unwrap`/`expect`/`panic!`, 禁止持有全局锁执行磁盘 I/O, 键值传递优先采用切片或 `bytes::Bytes`.

## 3. 文档门禁与完成自检

- **事实与因果分离**: 根文档与 `src/*/specs/` 只写当前事实, 决策取舍写 `.agents/adr/`, 仅组件 `README.md` 与 `benchmark/README.md` 可链接具体 ADR, 校验规则由 [.agents/manifest.json](./.agents/manifest.json) 定义.
- **测试边界**: 白盒测试位于 `src/<component>/`, 黑盒测试位于 `.agents/tests/` (`[[test]]`), 基准位于 `bench/db_bench/` + `.agents/tests/benchmark/`, 回归用例标 `[Regression]`.
- **Commit 规范**: `<type>(<scope>): <中文描述>` (禁止 AI `Co-Authored-By`, `commit-msg` 自动拦截), 核心 PR 正文须绑定 Issue.
- **交付前检查清单**:
  1. 新增或拆分的测试文件及 `[Regression]` 用例已同步至 `src/<component>/specs/*-test.md`.
  2. 重大架构/性能权衡及证伪的负向实验已记录在 `.agents/adr/`.
  3. 最终修改后重跑受影响测试以及默认 / `--all-features` 双矩阵 `cargo clippy --all-targets -- -D warnings`.
  4. `src/` 与 `bench/` 下所有 `.rs` 文件均 `<= 800` 行.
- **外部技能适配**: 术语沿用 [GLOSSARY.md](./GLOSSARY.md) 4 列表格, ADR 写入 `.agents/adr/`, 复盘门禁落盘 `.agents/scripts/`, `.githooks/` 或 `AGENTS.md`, `code-review` 的 Spec 源指向 `src/<component>/specs/`.
