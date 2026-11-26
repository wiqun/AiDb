# 功能黑盒测试: 常规功能测试

本目录存放**可在线安全重复执行**的第 1 级常规功能黑盒测试, 包含 `Core` 双后端同码契约 (`AiDb` 与 `RocksDB`) 及 `Extension` 宿主扩展契约 (`AiDb`).

## 1. 前置环境检查与数据预热

- **环境检查**: 若启用默认 `rocksdb-backend`, 确认已安装 `libclang-dev`; 所有用例使用独立 `TempDir` 隔离.
- **数据预热**: 采用 `EngineConfig::for_testing()` (`write_buffer_size = 64 KiB`, `block_size = 512 B`), 写入 `200~600` 条记录触发真实 Flush, 多 L0 与 L1+ Compaction.

## 2. 按模块靶向执行命令

```sh
cargo test --manifest-path .agents/tests/Cargo.toml --test standard
cargo test --manifest-path .agents/tests/Cargo.toml --test standard -- aidb
cargo test --manifest-path .agents/tests/Cargo.toml --test standard -- rocksdb
cargo test --manifest-path .agents/tests/Cargo.toml --test standard -- std_merge_01
```

## 3. 测试套件与场景清单

| 用例标识 | 所属层 | 测试场景描述 | 预期外部观测结果 |
| :--- | :--- | :--- | :--- |
| **`STD-CF-01`** | `Core` | 多 CF 创建, 隔离, 压实, 删除与漏传重开校验 | 跨 CF 同键隔离; 删 `"default"` 或漏传 CF 均报错 |
| **`STD-CF-02`** | `Core` | 跨 CF 原子 `WriteBatch` 与重启一致性 | 同批内覆盖/删除/范围删精确生效并持久化 |
| **`STD-CF-03`** | `Core` | 目录独占 `LOCK`, 打开标志与二进制安全 | 并发打开返 `Locked`; `\0`/空值/`64 KiB` 无损 |
| **`STD-CF-04`** | `Core` | `get_pinned`, `multi_get`, `key_exists` 跨层点查 | MemTable/L0/L1+ 点查结果 100% 精确 |
| **`STD-SNAP-01`** | `Core` | 多 `Snapshot` 跨 Flush 与 `compact_range` 隔离 | 旧快照可见历史值且不被压实破坏 |
| **`STD-ITER-01`** | `Core` | 双向 `Iterator` 与 `[lower, upper)` 裁剪 | 正反向遍历与 `seek`/`seek_for_prev` 与模型一致 |
| **`STD-DR-01`** | `Core` | `DeleteRange` 跨层遮蔽旧版本, 不遮蔽新写 | 遮蔽区间内旧键, 新回写键正常可见 |
| **`STD-MERGE-01`** | `Core` | `MergeOperator` 跨层与快照边界折叠 | `I64AddMerge` 与 `DelimitedAppendMerge` 正确折叠 |
| **`STD-FILTER-01`** | `Core` | 基础 `CompactionFilter` 压实过滤 (当次会话) | 指定前缀条目被物理移除 |
| **`STD-FILTER-02`** `[Regression]` | `Core` | `CompactionFilter` 移除键重启持久化 (`BUG-02` 回归) | `AiDb` 与 `RocksDB` 均通过; 重启后已过滤键不复活 |
| **`BUG-01`** `[Regression]` | `AiDb` | 后台 Flush 期间 `drop(db)` 优雅退出 (`BUG-01` 回归) | `Drop for DB` 释放互斥锁后再等待后台线程退出, 无死锁 |
| **`STD-CKPT-01`** | `Core` | `Checkpoint` 目录级快照独立打开 | 原库后续修改不影响已生成的快照 |
| **`STD-INGEST-01`** | `Core` | `SstFileWriter` + `ingest_external_file` 顺序语义 | `global_seqno` 覆盖旧值, 后续写覆盖导入键 |
| **`STD-STALL-01`** | `Core` | `WriteOptions::no_slowdown` 写停顿背压 | 触及 L0/写缓冲上限时返回 `Busy` 不阻塞 |
| **`STD-RES-01`** | `Core` | 多实例共享 `SharedResources` 隔离 | 共享 `BlockCache` 命中且两库数据零串味 |
| **`EXT-FILTER-01`** | `Extension` | `filter_with_reader` 孤儿 Subkey 清理 | 压实期点查父 Header 清理过期与孤儿 Subkey |
| **`EXT-LISTENER-01`** | `Extension` | `CompactionRemovalListener` 后置回调 | 精准回调被过滤器丢弃的最新 `Put` 键 |
| **`EXT-MERGE-DEL-01`** | `Extension` | `MergeOutput::Delete` 归零转逻辑删除 | 累加归零键读出 `None` 并在压实期移除 |
