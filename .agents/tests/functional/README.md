# 常规功能黑盒测试

本目录存放**正常工况下在线安全, 可重复执行**的第 1 级常规功能黑盒测试, 包含 `Core` 双后端同码契约 (`[FC]`, `AiDb` 与 `RocksDB`) 及面向业务的 `Extension` 专属功能契约 (`[FB]`, 仅 `AiDb`).

## 1. 前置环境检查与数据预热

- **环境检查**: 若启用默认 `rocksdb-backend`, 需本机具备 `libclang` (Linux 为 `libclang-dev`, macOS 可使用 CommandLineTools); 所有用例使用独立 `TempDir` 隔离.
- **数据预热**: 采用 `EngineConfig::for_testing()` (`write_buffer_size = 64 KiB`, `block_size = 512 B`), 写入 `200~600` 条记录触发真实 Flush, 多 L0 与 L1+ Compaction.

## 2. 按模块靶向执行命令

```sh
cargo test --manifest-path .agents/tests/Cargo.toml --test functional
cargo test --manifest-path .agents/tests/Cargo.toml --test functional -- aidb
cargo test --manifest-path .agents/tests/Cargo.toml --test functional -- rocksdb
cargo test --manifest-path .agents/tests/Cargo.toml --test functional -- merge_across_levels
```

## 3. 常规功能测试场景清单 (`16` `[FC]` + `2` `[FB]`)

| 场景名称 | 被测引擎功能 | 对应应用场景 | 验证要点与预期结果 |
| :--- | :--- | :--- | :--- |
| `[FC] 多列族隔离, 压实与删除` | `ColumnFamily` 多列族隔离, 压实, 快照与删 CF 后拦截 | 多租户或元数据与业务数据物理隔离存储 | 各 CF 同键互不干扰; 删除 `"default"` 或重开漏传活跃 CF 报错; 删 CF 前快照仍可读, 对已删 CF 读写报错 |
| `[FC] 跨列族原子写批与重启一致` | 跨列族原子 `WriteBatch` 写入与崩溃重开持久化 | 业务数据与二级索引跨列族原子提交 | 同批覆盖/点删/范围删原子生效, 重启恢复后各 CF 状态一致 |
| `[FC] 目录锁, 打开标志与二进制安全` | 目录独占 `LOCK`, 打开标志, `disable_wal` 与二进制安全 | 防止多进程误开同目录及二进制协议字节存储 | 二次打开返 `Locked`; `\0`, 空值与 `64 KiB` 键值往返无损; `disable_wal` 刷盘重开持久化 |
| `[FC] 跨全层点查接口一致性` | `get_pinned`, `multi_get`, `key_exists` 跨全层点查 | 高频单键点查, 批量读取与存在性判定 | `MemTable`, `L0`, `L1+` 三类接口返回值与存在性 100% 一致 |
| `[FC] 多历史快照跨压实隔离` | 多历史 `Snapshot` 跨覆盖写与物理压实隔离 | 在线一致性备份与长耗时事务/只读查询 | 旧快照始终读取创建时刻视图, 不受后续写入与压实清理影响 |
| `[FC] 双向迭代器与范围边界裁剪` | 双向 `Iterator` 定位转向与 `[lower, upper)` 边界裁剪 | 有序列表翻页, 逆序扫描与前缀范围查询 | 正反向 `seek`/`seek_for_prev` 与边界裁剪同内存模型完全一致 |
| `[FC] 跨层范围删除与新写穿透` | `DeleteRange` 跨层范围删除墓碑与新写穿透 | 批量清理过期时间段或整段历史数据 | 区间内旧值对点查/迭代不可见, 区间外与更新回写键值正常可读 |
| `[FC] 合并算子跨层与多快照折叠` | `MergeOperator` 跨内存表/SST 与多快照边界折叠 | 计数器盲写累加与列表增量追加 | 按写入序从旧到新精确合并, 各历史快照仍可见对应时刻累计值 |
| `[FC] 基础压实过滤器清理冷键` | 基础 `CompactionFilter` 在压实期过滤指定键值 | 按键前缀或过期属性在后台压实静默清理冷数据 | 命中过滤前缀的记录被移除且不可再读, 未命中记录保持完整 |
| `[FC] 压实过滤键重开防复活` `[Regression]` | `CompactionFilter` 移除键在重开 WAL 重放后防复活 | 后台压实清理过期数据后发生实例重启 | 双引擎均通过; 重启重放 WAL 后已被过滤删除的键绝不复活 |
| `[FC] 后台刷盘并发关闭无死锁` `[Regression]` | 后台 `Flush` 进行中并发关闭 `DB` 实例退出安全性 | 业务高负载写入触发刷盘时进程优雅停机 | 写入触发后台 `Flush` 后立即关闭实例, 超时内正常退出无死锁 |
| `[FC] 目录级硬链接快照隔离` | `Checkpoint` 硬链接目录级快照创建与隔离 | 在线热备份或只读副本分发 | 原库继续写入/删除后, 已生成快照仍完整保留创建时刻数据 |
| `[FC] 外部静态表导入与新写覆盖` | `SstFileWriter` 离线生成与 `ingest_external_file` 导入 | 离线批量灌库与主库在线写入共存 | 导入文件 `global_seqno` 覆盖旧值, 后续新写可继续覆盖导入键 |
| `[FC] 写停顿快速失败背压` | `WriteOptions::no_slowdown` 写停顿快速失败背压 | 延迟敏感型异步调度器防止工作线程阻塞 | 触及写入停顿上限时立即返回 `Busy` 而不阻塞当前线程 |
| `[FC] 多实例共享缓存与键空间隔离` | 同进程多 `DB` 共享 `SharedResources` 缓存配额 | 单进程挂载多实例共享 `BlockCache` 预算 | 两实例共享缓存正常命中, 同时键空间与数据完全隔离零串味 |
| `[FC] 多压缩算法落盘重开无损` | `Lz4` 与 `Snappy` 压缩落盘及重开解压校验 | 不同压缩配置下的持久化读写兼容性 | `Lz4`/`Snappy` 写入刷盘重开后读取字节 100% 一致 |
| `[FB] 压实点查过滤与移除事件监听` | `filter_with_reader` 点查过滤与 `CompactionRemovalListener` | Redis Hash/ZSet 过期与孤儿 Subkey 清理及事件通知 | 过期/孤儿 Subkey 被压实清除, 监听器精准回调被删最新键数量 |
| `[FB] 合并累加归零自动逻辑删除` | `MergeOutput::Delete` 累加归零自动转逻辑删除 | 库存/配额盲写扣减至零自动删键释放空间 | 累加归零后点查为 `None`, `key_exists` 为 `false`, 压实后移除 |
