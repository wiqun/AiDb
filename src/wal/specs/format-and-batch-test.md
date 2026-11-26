# wal: 批级逻辑载荷与编码格式 测试说明

本文件对应 [format-and-batch.md](./format-and-batch.md), 说明 `BatchRecord` 编解码与边界校验的单元测试场景.

## 1. 测试代码位置与运行命令

- **代码位置**: `src/wal/record.rs` 底部 `#[cfg(test)] mod tests`.
- **按需执行命令**:

```sh
cargo test wal::
```

## 2. 测试场景清单

| 类别 / 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| **[单元测试] 四种操作多 CF 混合往返** | 构造包含 `Put`, `Delete`, `Merge`, `DeleteRange` 跨多个 `cf_id` 的 `BatchRecord` | `encode` -> `decode` 全部字段精确一致, `last_seq()` 精确 |
| **[单元测试] 零拷贝 `encode_batch_refs` 等价性** | 使用相同操作分别调用 `BatchRecord::encode_into` 与 `encode_batch_refs` | 生成字节序列逐字节完全相等 |
| **[单元测试] 超大键值 (`> 65535 B`) 往返** | 构造键长 `70,000 B` 与值长 `100,000 B` 的 `BatchRecord` | 往返解码完整无截断, 验证已消除 `u16` 限制 |
| **[单元测试] 空批与序列号边界拦截** | `ops = []`, `first_seq = 0`, `first_seq + op_count - 1 >= SEQUENCE_LIMIT` | 编码分别返回 `InvalidArgument` / `InvalidState`; 构造对应损坏字节解码返回 `Corruption` |
| **[单元测试] 非法标签, 截断载荷与尾部残留** | 注入非法 `op_tag = 99`, 截断载荷末尾字节, 或在合法批末尾追加 1 字节垃圾 | 解码一律返回 `Err(Error::Corruption(_))` |
