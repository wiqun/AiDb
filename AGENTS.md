# AGENTS.md

开发或修改 `AiDb` 前, 必读 [README.md](./README.md), [ARCHITECTURE.md](./ARCHITECTURE.md), [GLOSSARY.md](./GLOSSARY.md) 与 [ROADMAP.md](./ROADMAP.md).

## 1. 常用命令

```sh
bash .agents/scripts/install-hooks.sh                      # 首次初始化挂载本地 Git Hooks
uv run python .agents/scripts/check_docs.py                # 运行 DocAsCode 文档门禁
uv run python .agents/scripts/check_docs.py --list         # 查看受控文档行数预算
uv run python .agents/ui/build_board.py --out board.html   # 生成工程看板
cargo build                                                # 编译库与目标产物
cargo test <component>::                                   # 白盒: 组件白盒测试
cargo test --lib --all-features                            # 白盒: 全量测试 (含可选 zstd 压缩)
cargo fmt --check && cargo clippy --all-targets --all-features -- -D warnings
```

外部黑盒与性能基准执行方式见 [.agents/tests/README.md](./.agents/tests/README.md).

## 2. 架构与运行时红线

- **纯同步嵌入式边界**: 严格遵守 [ARCHITECTURE.md](./ARCHITECTURE.md) 的无环 DAG 依赖与 `#![forbid(unsafe_code)]`; 严禁引入 `tokio` 或其他异步运行时, 严禁在 `AiDb` 内引入网络层, RESP 协议, Raft 共识, `Slot` 分片或集群状态机.
- **后台线程隔离**: `Flush` 与 `Compaction` 必须运行在显式可控的独立后台线程池, 严禁阻塞前台读写请求线程.
- **多实例友好**: 严禁使用全局可变单例; 所有缓存, 线程池与指标必须按 `DB` 实例或可注入配置管理, 支持同进程多实例与多 `ColumnFamily` 资源隔离.

## 3. 代码, 性能与可靠性约束

- **数据完整性优先**: `WAL` 与 `SSTable` 必须具备块级校验; 崩溃恢复允许截断末尾未写完残帧, 但严禁静默吞掉损坏块或返回脏数据; `Manifest` 更新必须原子持久化.
- **热路径零无谓拷贝与零 I/O 持锁**: 键值传递优先使用切片或引用计数缓冲 (`bytes::Bytes` 等零拷贝视图), 严禁在读, 迭代与 `Compaction` 热路径做无谓 `clone()`; 严禁持有全局锁执行磁盘 I/O.
- **资源有界与显式背压**: `MemTable` 数量, `BlockCache` 容量, 后台 `Compaction` 并发度与 `WriteStall` 必须配置明确上限与背压策略, 严禁无界队列.
- **库代码零 Panic 与最小依赖**: `src/` 非测试代码严禁 `unwrap()`, `expect()` 与 `panic!()`, 所有 I/O, 损坏与超限错误通过类型化 `Error` 显式向上返回; 严控第三方 crate 数量, 不引入重型运行时依赖.

## 4. 文档门禁与协作底线

- **事实与因果分离**: 架构目录与 `src/*/specs/` 仅描述当前空间事实, 严禁历史比较残句; 决策取舍记录于 `.agents/adr/` (纯黑盒测试决策维护于 `.agents/tests/adr/`), 仅组件 `README.md` 可按需关联 ADR, 严禁在 `ARCHITECTURE.md` 或 `.agents/tests/README.md` 手工枚举 ADR 链接.
- **契约与术语门禁**: `specs/<contract>.md` 禁写私有字段名, 局部辅助函数名与非契约内部容器选型; `*-test.md` 须含运行命令与场景表 (禁硬编码测试函数名); 严格使用 [GLOSSARY.md](./GLOSSARY.md) 术语 (黑盒增量补充见 [.agents/tests/GLOSSARY.md](./.agents/tests/GLOSSARY.md)) 与英文标点 (由 `check_docs.py` 自动校验, 配置见 [.agents/manifest.json](./.agents/manifest.json)).
- **测试与提交**: 白盒统一收敛在各组件 `src/<component>/` (`#[cfg(test)]`), 黑盒位于 `.agents/tests/` 严禁耦合 `src/`, 回归用例就地并入并标 `[Regression]`; 修改 `src/` 同步核查契约与 `GLOSSARY.md`; Commit 首行 `<type>(<scope>): <中文描述>` (`(<scope>)` 可选, 本地免绑 Issue, 严禁 AI `Co-Authored-By`), 核心变更 PR 正文须绑定 Issue.
- **外部技能适配**: 使用外部技能协作时, 术语沿用仓根 `GLOSSARY.md` 4 列表格, ADR 统一写入 `.agents/adr/` (黑盒写入 `.agents/tests/adr/`), 复盘门禁落盘 `.agents/scripts/` 或 `AGENTS.md`, `code-review` 的 Spec 源指向 `src/<component>/specs/`, 严禁新建 `docs/adr/`, `docs/agents/`, `GLOSSARY-MAP.md` 或 `CODING_STANDARDS.md`.
