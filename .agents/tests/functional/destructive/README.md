# 功能黑盒测试: 破坏性与并发一致性

本目录存放**需要并发故障注入, 强杀子进程或篡改磁盘介质**的第 2 级破坏性黑盒测试. 必须在[常规功能测试](../standard/README.md)通过后执行.

## 1. 前置安全与环境检查

- **隔离环境确认**: 所有测试均在独立 `tempfile::TempDir` 内运行, 严禁指向生产或共享目录;
- **辅助工作进程**: `DEST-KILL-01` 通过 `env!("CARGO_BIN_EXE_sigkill_worker")` 自动拉起同包编译的 `sigkill_worker` 二进制并发送真实 `SIGKILL`.

## 2. 环境变量与执行命令

```sh
cargo test --manifest-path .agents/tests/Cargo.toml --test destructive
AIDB_ORACLE_SEED=0xA1DB20261126 AIDB_ORACLE_OPS=1500 \
  cargo test --manifest-path .agents/tests/Cargo.toml --test destructive -- oracle
```

## 3. 破坏性测试场景清单

| 用例标识 | 破坏 / 故障注入方式 | 前置预热与规模 | 恢复动作与预期验收结果 |
| :--- | :--- | :--- | :--- |
| **`DEST-ORACLE-01`** `[Regression]` | 4 线程并发随机操作状态机压测 (`BUG-03` 回归) | 默认固定种子 `0xA1DB_2026_1126`, 4x800 步 | `AiDb` 与 `RocksDB` 均通过, 全量随机操作与内存模型 100% 一致 |
| **`DEST-KILL-01`** | 3 轮父子进程真实 `SIGKILL` | 持续写入 `sync=true` 落盘回执 + 4x 非同步写 | 重开立即获 `LOCK`, 100% 已回执写入存活, WAL 尾部自愈 |
| **`DEST-CORRUPT-01`** | 翻转 SST 数据块中间字节 | 写入 300 条并 `flush` 生成 SST | 禁缓存校验读/扫必返 `Corruption`, 绝不返回脏数据 |
| **`DEST-CORRUPT-02`** | 翻转 WAL 中间帧字节 | 写入 `> 40 KiB` 跨帧载荷 (`sync=true`) | 重开立即返回 `Corruption`, 阻止加载损坏日志 |
| **`DEST-CORRUPT-03`** | WAL 末尾追加 7B 半写垃圾 | 写入 20 条 `sync=true` 数据保留 WAL | 重开自动截断尾部自愈, 前序 20 条数据 100% 存活 |
