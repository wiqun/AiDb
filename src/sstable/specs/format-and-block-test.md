# sstable: 格式与块级存储 测试说明

本文件对应 [format-and-block.md](./format-and-block.md), 说明 `Footer`, 5B Trailer, 按层压缩, 前缀压缩 `DataBlock`, 块内 Hash Index 与元数据块编解码的白盒测试场景.

## 1. 测试代码位置与运行命令

- **代码位置**: `src/sstable/{format,block,filter,properties}.rs` 底部 `#[cfg(test)] mod tests`.
- **按需执行命令**:

```sh
cargo test sstable::
```

## 2. 测试场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| `[W] `Footer` 编解码与损坏拦截` | 有效 `metaindex_handle` / `index_handle` 编码, 或篡改载荷, 校验码, Magic 字节及截断长度 `< 48` | 正常输入精确还原 48B; 任意篡改或截断均返回 `Error::Corruption` |
| `[W] 5B Trailer 先验校验与按层压缩` | `None`, `Lz4`, `Snappy` 压缩往返; 篡改压缩载荷中间字节 (`verify_checksums = true/false`) | `verify_checksums = true` 在解压前即返回 `Error::Corruption`; `false` 时跳过 CRC 校验 |
| `[W] `Bytes` 块帧零拷贝解码与 CRC 校验` | 构造 `None` 与 `Lz4` 块帧调用 `decode_raw_block_owned`, 篡改帧首字节再次校验 | `None` 解码载荷指针复用输入 `Bytes` 且内容一致; `Lz4` 正确解压; 篡改帧返回 `Error::Corruption` |
| `[W] 压缩不可缩回退与 `zstd` 门控` | 对高熵随机字节启用 `Lz4`/`Snappy`; 未启用与启用 `zstd` feature 校验 `CompressionType::Zstd` | 膨胀时自动回退存储为 `None`; 未启用 `zstd` 返回 `InvalidArgument`, 启用后正常往返 |
| `[W] Zstd 块编解码上下文复用与未知 content size 回退` | 启用 `zstd` 后对多种尺寸载荷连续压缩与解压; 构造关闭 content size 的流式 Zstd 帧调用解压; 传入非法 Zstd 载荷 | 多次复用压缩/解压上下文结果与原文一致; 未知 content size 帧经兼容路径正确解压; 非法帧返回 `Error::Corruption` |
| `[W] `DataBlock` 前缀压缩与双向定位` | 多组共享前缀 `InternalKey`, 分别以 `restart_interval = 4` 与 `16` 构建并正反遍历 | `seek_to_first`, `seek_to_last`, `seek`, `next`, `prev` 与原数据集严格一致 |
| `[W] 块内 Hash Index 多版本与碰撞回退` | 同 `user_key` 多版本跨多 restart, 超 `253` restarts 大块, 以及碰撞桶样本 | 多版本精准命中目标序列; 超 `253` restarts 自动禁用; 碰撞桶自动回退 restarts 二分查找 |
| `[W] `IndexBlock` 分隔键与 Bloom 过滤` | 相邻 `InternalKey` 生成最短分隔键; 插入 `10,000` 个随机键验证 Bloom 过滤 | 满足 `last_key <= sep < next_first_key`; 已插入键零假阴性, 未插入键假阳性率 `< 2%` |
| `[W] `SstProperties` 与 `RangeTombstone` 往返` | 编码并解码包含多条 `RangeTombstone` 与完整统计字段的元数据块 | 所有指标字段与范围墓碑端点/序列号无损还原 |
