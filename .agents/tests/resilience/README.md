# 容错与稳定性黑盒测试

本目录存放**需要并发故障注入, 强杀子进程, 篡改磁盘介质或高强度随机状态机模拟**的第 2 级容错与稳定性黑盒测试 (`[RF]` 物理故障注入 + `[RS]` 随机并发模拟). 必须在[常规功能测试](../functional/README.md)通过后于独占隔离环境执行.

## 1. 前置安全与环境检查

- **隔离环境确认**: 所有测试均在独立 `tempfile::TempDir` 内运行, 严禁指向生产或共享目录;
- **辅助工作进程**: `sigkill_recovery` 自动拉起独立工作子进程并发送真实 `SIGKILL`.

## 2. 环境变量与执行命令

```sh
cargo test --manifest-path .agents/tests/Cargo.toml --test resilience
AIDB_ORACLE_SEED=0xA1DB20261126 AIDB_ORACLE_OPS=1500 \
  cargo test --manifest-path .agents/tests/Cargo.toml --test resilience -- concurrent_oracle
```

## 3. 容错与稳定性测试场景清单 (`5` `[RF]` + `1` `[RS]`)

| 场景名称 | 被测引擎功能 | 对应应用场景 | 故障注入与规模 | 恢复与预期结果 |
| :--- | :--- | :--- | :--- | :--- |
| `[RS] 多线程并发随机状态机一致校验` `[Regression]` | 多线程并发读写, 刷盘, 压实与迭代器在途视图一致性 | 高并发读写与后台压实交织的生产负载 | `4` 线程并发随机读写/删除/范围删/Flush/压实 (`4 x 800` 步, 可调 `SEED`/`OPS`) | 双引擎全量操作与 `BTreeMap` 模型 100% 一致, 无乱序或过期文件异常 |
| `[RF] 多轮子进程 SIGKILL 强杀恢复` | 进程异常强杀后 `WAL` 持久化保障, `WriteBatch` 原子性与目录锁恢复 | 宿主机断电或进程 `kill -9` 后自动拉起 | `3` 轮子进程真实 `SIGKILL` (穿插并发 `sync=false` `WriteBatch` 与 `sync=true` 回执) | 重开立即获独占 `LOCK`, 100% 已回执写入存活, `WriteBatch` 双键全有或全无, WAL 尾部自动自愈 |
| `[RF] SST 数据块篡改校验拦截` | `SSTable` 块级 `CRC32C` 先验校验与损坏拦截 | 磁盘静默坏道或介质位翻转故障检测 | `300` 条 `512B` 刷盘后在 SST `1/4` 偏移处翻转字节 | 禁缓存校验点查与全表扫描必返 `Corruption`, 绝不返回脏数据 |
| `[RF] WAL 中间帧篡改严格中止` | `WAL` 物理帧中间损坏检测与严格中止策略 | 历史日志中部发生局部介质损坏 | 写入 `> 40 KiB` 跨帧载荷并在中部偏移翻转字节 | 重开立即返回 `Corruption`, 严厉拦截非尾部损坏日志 |
| `[RF] WAL 尾部半写截断自愈` | `WAL` 物理尾部半写截断自动自愈 | 崩溃瞬间最后一条日志未写完的 torn write | 写入 `20` 条 `sync=true` 后在活跃 WAL 末尾追加 `7B` 垃圾 | 重开自动截断尾部残帧自愈, 前序 `20` 条已提交数据 100% 存活 |
| `[RF] CURRENT 文件损坏启动拦截` | `Manifest` `CURRENT` 指针文件损坏检测 | 元数据指针文件被破坏时防止静默打开空库 | 写入刷盘关闭后将 `CURRENT` 覆写为非法字符串 | 双引擎重开必返回错误, 绝不静默初始化空库 |
