use std::fmt;

/// 统一错误类型，并约定 CLI 退出码（文档未强制，此处固化以便脚本化）。
///
/// | 退出码 | 含义 |
/// | :--- | :--- |
/// | 0 | 成功 |
/// | 2 | 参数 / 配置错误 |
/// | 3 | 缺少外部依赖（ffmpeg / ffprobe） |
/// | 4 | 视频探针 / 抽帧失败 |
/// | 5 | API 请求失败 |
/// | 6 | 模型返回解析失败 |
/// | 7 | 任务目录 / 断点续跑失败 |
/// | 8 | 本地 IO 错误 |
/// | 9 | 尚未实现的占位路径 |
#[derive(Debug, thiserror::Error)]
pub enum OcrError {
    #[error("参数或配置错误：{0}")]
    Config(String),

    #[error("缺少外部依赖：{0}")]
    MissingDependency(String),

    #[error("视频处理失败：{0}")]
    Media(String),

    #[error("API 请求失败：{0}")]
    Api(String),

    #[error("模型返回解析失败：{0}")]
    Parse(String),

    #[error("任务存储失败：{0}")]
    Store(String),

    #[error("本地 IO 错误：{0}")]
    Io(#[from] std::io::Error),

    #[error("尚未实现（下一步落地）：{0}")]
    NotImplemented(&'static str),

    #[error("任务已取消")]
    Cancelled,
}

impl OcrError {
    pub fn exit_code(&self) -> i32 {
        match self {
            OcrError::Config(_) => 2,
            OcrError::MissingDependency(_) => 3,
            OcrError::Media(_) => 4,
            OcrError::Api(_) => 5,
            OcrError::Parse(_) => 6,
            OcrError::Store(_) => 7,
            OcrError::Io(_) => 8,
            OcrError::NotImplemented(_) => 9,
            OcrError::Cancelled => 10,
        }
    }

    pub fn config(msg: impl fmt::Display) -> Self {
        OcrError::Config(msg.to_string())
    }
}

pub type Result<T> = std::result::Result<T, OcrError>;
