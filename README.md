# AiDb

纯同步, 零运行时耦合的 Rust 嵌入式 LSM-Tree 存储引擎, 专为持久化键值存储与上层分布式数据库内核构建.

## 核心特性

- **纯同步内核, 零异步运行时依赖**: 全部读写, 原子写批, 范围删除, 合并写与双向扫描均同步执行; 后台 `Flush` 与 `Compaction` 运行在独立可控的 OS 线程池.
- **无大锁读与流水线写**: 读路径基于不可变 `SuperVersion` / `Snapshot` 视图与 `BlockCache` / `SstReaderCache` 分级缓存; 写路径通过纯 Safe Rust `WriteThread` 组提交与四维 `WriteStall` 平滑背压降低 `WAL` 刷盘放大.
- **多实例与列族隔离**: 零全局可变单例, 支持同进程多独立 `DB` 实例与动态 `ColumnFamily`, 按工作负载独立配置与隔离资源配额.
- **完整扩展与运维原语**: 原生支持 `MergeOperator`, `CompactionFilter`, `CompactionRemovalListener`, 目录级 `Checkpoint`, 外部静态表离线导入与按层压缩 (内置 `Lz4`/`Snappy`, 可选 `zstd` feature), `WAL`/`SSTable` 块级校验与 `Manifest` 原子持久化.

## 明确不做什么

- 不内置网络监听, RPC 服务端或 Redis RESP 协议解析.
- 不内置 Raft 共识, `Slot` 分片, 集群成员管理或分布式事务协调.
- 不绑定 `tokio` 等异步运行时, 异步调度边界由上层调用方自行决定.
- 不为历史旧落盘格式保留兼容层或离线迁移工具.

## 快速开始

### 环境依赖

- Rust >= 1.100 (最新稳定版)
- Python >= 3.12 与 `uv` >= 0.13 (用于文档门禁与工程看板脚本)

### 构建与测试

```sh
cargo build --release
cargo test --lib --all-features
```

## 架构目录导航

- 仓级工程红线与常用命令: [AGENTS.md](./AGENTS.md)
- 领域术语词典: [GLOSSARY.md](./GLOSSARY.md)
- 系统架构与组件目录: [ARCHITECTURE.md](./ARCHITECTURE.md)
- 装配顺序与验收标准: [ROADMAP.md](./ROADMAP.md)
- 外部黑盒与基准测试: [.agents/tests/README.md](./.agents/tests/README.md)
