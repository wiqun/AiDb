# wal: 日志管理, 轮转回收与流式崩溃恢复 测试说明

本文件对应 [manager-and-recovery.md](./manager-and-recovery.md), 说明 `WALManager` 与 `WalRecoveryIter` 的组件白盒测试及 `FaultFs` 故障注入恢复场景.

## 1. 测试代码位置与运行命令

- **代码位置**: `src/wal/manager.rs` 与 `src/wal/recovery.rs` 底部 `#[cfg(test)] mod tests`.
- **按需执行命令**:

```sh
cargo test wal::
```

## 2. 测试场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| `[W] 文件命名扫描与升序排列` | 目录中混放 `wal_000010.log`, `wal_000002.log`, `000001.sst`, `CURRENT` | `scan_wal_files` 仅返回合法 `wal_*.log` 且按 `file_number` 严格升序 |
| `[W] 写入, 优雅轮转与多 CF 回收` | 连续追加至触发 `needs_rotate` 与 `exceeds_total_wal_limit`, 执行 `rotate` 后调用 `purge_obsolete` | 旧文件精确截断并归档, `purge_obsolete` 仅删 `< min_log_number` 的归档文件, 活跃 WAL 不被删除 |
| `[W] `rotate_with_sync(false)` 跳过 `fsync`` | `FaultFs` 注入 `FailOnSync`, 分别调用 `rotate_with_sync(..., false)` 与 `rotate(...)` | `sync_old = false` 成功轮转不触发 `sync_all()`, `rotate` 触发 `Error::Io` |
| `[W] `take_obsolete` 零 I/O 摘除归档元数据` | 轮转后调用 `take_obsolete(2)` | 仅更新 `archived_wals()` 与 `total_wal_bytes()`, 物理文件与活跃 WAL 均不被删除 |
| `[W] `sync` 与 `close` 补刷非同步归档 WAL` | 连续 `rotate_with_sync(..., false)` 后分别验证 `take_obsolete` 跳过 + `FailOnSync` 保留重试, 以及 `close()` 后崩溃回放 | 已淘汰归档文件不被重复刷盘; 剩余未同步归档文件 `sync()`/`close()` 补刷后经崩溃回放全部完整恢复 |
| `[W] 多文件流式回放与 `min_log_number` 过滤` | 跨越 3 个 `WAL` 文件写入多批记录, 指定 `min_log_number` 打开 `WalRecoveryIter` | 跳过旧文件并按写入顺序流式产出剩余全部 `RecoveredBatch`, `RecoveryReport` 统计精确 |
| `[W] `FaultFs` 末文件 torn write 与零尾自愈` | 利用 `FaultFs::FailAfterBytes { partial_write: true }` 制造末文件残损及预分配零尾, 随后恢复并继续追加 | `WalRecoveryIter` 自动截断自愈并记录 `truncated_tail`, 随后 `WALManager` 打开新文件可正常写入与再次恢复 |
| `[W] 非末文件截断与中间坏块硬拦截` | 1) 在非最后一个 `WAL` 文件尾部截断; 2) 在任意 `WAL` 中间偏移注入 `InjectReadCorruption` | 两类场景均立即返回 `Err(Error::Corruption(_))`, 绝不静默跳过 |
| `[W] `FaultFs` 断电回滚恢复` | 开启 `DropUnsyncedOnCrash`, 第一批 `sync=true`, 第二批 `sync=false`, 触发 `simulate_crash()` 后恢复 | 已 `sync` 批完整恢复, 未 `sync` 批安全丢失且不触发损坏错误 |
| `[W] `WalMetricsHandle` 无锁观测存活占用` | 打开含历史 `WAL` 的目录, 获取 `metrics_handle()` 后依次追加, 轮转, `take_obsolete` 与 `purge_obsolete` | `total_wal_bytes()` 与 `wal_file_count()` 在每步后与磁盘存活 `WAL` 字节和文件数严格一致 |
| `[W] 预零预分配与后台备文件轮转` | 以 `preallocate_size = 128 KiB` 打开 `WALManager`, 追加触发轮转后写入并关闭, 检查文件长度与恢复 | 活跃 WAL 长度为预分配值, 轮转后旧文件截断至实际写入字节, 新文件长度保持预分配值, 无 `.wal_spare_*.tmp` 残留, 恢复两文件全部批次 |
