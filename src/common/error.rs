//! 全仓统一类型化错误与结果别名.

/// `AiDb` 统一错误枚举.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// 底层文件系统或 I/O 操作失败.
    #[error("I/O 错误: {0}")]
    Io(#[from] std::io::Error),

    /// 数据或元数据校验失败, 格式损坏或魔数非法.
    #[error("数据损坏: {0}")]
    Corruption(String),

    /// 目录锁被占用或 `no_slowdown` 模式下触发写停顿背压.
    #[error("资源繁忙: {0}")]
    Busy(String),

    /// 目标文件, 目录或记录不存在.
    #[error("未找到")]
    NotFound,

    /// 调用方传入非法参数或配置校验失败.
    #[error("参数错误: {0}")]
    InvalidArgument(String),

    /// 引擎或对象处于非法运行状态.
    #[error("非法状态: {0}")]
    InvalidState(String),

    /// 访问已删除或正在清理的 `ColumnFamily`.
    #[error("列族已删除: cf_id={0}")]
    ColumnFamilyDropped(u32),

    /// 后台 Flush 或 Compaction 遭遇不可恢复错误后进入只读降级态.
    #[error("后台故障: {0}")]
    BackgroundError(String),
}

/// `AiDb` 统一结果类型.
pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    /// 克隆错误语义, 保留 `Io` 变体的 `ErrorKind` 与描述文本.
    pub fn clone_error(&self) -> Self {
        match self {
            Self::Io(io_err) => Self::Io(std::io::Error::new(io_err.kind(), io_err.to_string())),
            Self::Corruption(msg) => Self::Corruption(msg.clone()),
            Self::Busy(msg) => Self::Busy(msg.clone()),
            Self::NotFound => Self::NotFound,
            Self::InvalidArgument(msg) => Self::InvalidArgument(msg.clone()),
            Self::InvalidState(msg) => Self::InvalidState(msg.clone()),
            Self::ColumnFamilyDropped(cf) => Self::ColumnFamilyDropped(*cf),
            Self::BackgroundError(msg) => Self::BackgroundError(msg.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_from_io_and_display() {
        let io_err = std::io::Error::new(std::io::ErrorKind::NotFound, "missing file");
        let err: Error = io_err.into();
        assert!(matches!(err, Error::Io(_)));
        assert!(err.to_string().contains("missing file"));
    }

    #[test]
    fn all_error_variants_display_context() {
        assert_eq!(Error::NotFound.to_string(), "未找到");
        assert!(
            Error::Corruption("bad crc".into())
                .to_string()
                .contains("bad crc")
        );
        assert!(Error::Busy("locked".into()).to_string().contains("locked"));
        assert!(
            Error::InvalidArgument("bad opt".into())
                .to_string()
                .contains("bad opt")
        );
        assert!(
            Error::InvalidState("seq overflow".into())
                .to_string()
                .contains("seq overflow")
        );
        assert!(Error::ColumnFamilyDropped(7).to_string().contains("7"));
        assert!(
            Error::BackgroundError("disk full".into())
                .to_string()
                .contains("disk full")
        );
    }

    #[test]
    fn clone_error_preserves_all_variants() {
        let cases = [
            Error::Io(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "eacces",
            )),
            Error::Corruption("bad crc".into()),
            Error::Busy("stalled".into()),
            Error::NotFound,
            Error::InvalidArgument("bad".into()),
            Error::InvalidState("closed".into()),
            Error::ColumnFamilyDropped(42),
            Error::BackgroundError("io err".into()),
        ];
        for err in cases {
            let cloned = err.clone_error();
            assert_eq!(cloned.to_string(), err.to_string());
            if let (Error::Io(orig), Error::Io(dup)) = (&err, &cloned) {
                assert_eq!(orig.kind(), dup.kind());
            }
        }
    }
}
