# AiDb

纯同步, 零运行时耦合的 Rust 嵌入式 LSM-Tree 存储引擎, 专为持久化键值存储与上层分布式数据库内核构建.

## 核心设计立场

- **纯同步内核, 零 `tokio` 依赖**: 公开 API (`get`, `put`, `write_batch`, `scan`) 全部同步执行, 避免 `async` 染色与微秒级缓存命中的调度开销; 后台 `Flush` 与 `Compaction` 运行在独立可控的 OS 线程池.
- **读无大锁, 写有流水线**: 读路径基于不可变视图 (`SuperVersion` / `Snapshot`) 最小化锁竞争; 写路径通过 Group Commit 与批写聚合降低 `WAL` 刷盘放大.
- **多实例与列族隔离**: 不使用全局可变单例, 支持同进程运行多个独立 `DB` 实例或多个 `ColumnFamily`, 使业务数据, 元数据与上层共识日志按工作负载隔离 `BlockCache` 与刷盘策略.
- **完整性优先, 零历史包袱**: `WAL` 与 `SSTable` 块级强 Checksum, `Manifest` 原子持久化; 从零设计落盘格式与 Rust API, 不兼容旧版本格式, 命名不带历史版本号后缀.

## 架构分层

```mermaid
flowchart LR
    API["DB / ColumnFamily / WriteBatch / Snapshot"] --> WAL["WAL 顺序写"]
    API --> MEM["MemTable 内存表"]
    MEM --> COMP["后台 Flush 与 Compaction 线程池"]
    COMP --> SST["SSTable 不可变分层文件"]
    COMP --> MAN["Manifest 原子版本元数据"]
```

## 明确不做什么

- 不内置网络监听, RPC 服务端或 Redis RESP 协议解析.
- 不内置 Raft 共识, `Slot` 分片, 集群成员管理或分布式事务协调.
- 不绑定 `tokio` 等异步运行时, 异步调度边界由上层调用方自行决定.
- 不为历史旧落盘格式保留兼容层或离线迁移工具.

## 快速开始

### 环境依赖

- Rust >= 1.100 (最新稳定版)
- Python >= 3.15 与 `uv` >= 0.13 (用于文档门禁与工程看板脚本)

### 构建与测试

```sh
cargo build --release
cargo test
```

## 文档导航

- 仓级工程红线与常用命令: [AGENTS.md](./AGENTS.md)
- 领域术语词典: [GLOSSARY.md](./GLOSSARY.md)
- 系统架构与组件目录: [ARCHITECTURE.md](./ARCHITECTURE.md)
- 装配顺序与验收标准: [ROADMAP.md](./ROADMAP.md)
- 外部黑盒与基准测试: [.agents/tests/README.md](./.agents/tests/README.md)
