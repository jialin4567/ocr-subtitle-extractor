use std::path::{Path, PathBuf};
use std::process::Command;

use crate::config::ApiConfig;
use crate::error::{OcrError, Result};
use crate::prompt;
use crate::types::{OcrMode, OcrResponse, Roi};

/// 请求体构造：仅拼装 JSON，不发网络请求（本阶段用于 `smoke` 排雷）。
pub fn build_chat_request(api: &ApiConfig, n: usize, mode: OcrMode) -> serde_json::Value {
    let mut body = serde_json::json!({
        "model": api.model,
        "temperature": 0,
        "stream": false,
        "messages": [
            {"role": "system", "content": prompt::SYSTEM_PROMPT},
            {"role": "user", "content": prompt::user_message(n, mode)},
        ],
    });
    if api.json_object {
        body["response_format"] = serde_json::json!({"type": "json_object"});
    }
    body
}

/// 剥离模型可能附带的 ```json 代码块包裹。
pub fn strip_code_fence(raw: &str) -> &str {
    let t = raw.trim();
    let t = t.strip_prefix("```json").or_else(|| t.strip_prefix("```")).unwrap_or(t);
    let t = t.trim_start_matches([' ', '\n', '\r']);
    t.strip_suffix("```").unwrap_or(t).trim()
}

/// 解析并校验一批模型输出；失败交由上层触发有界二分拆图。
pub fn parse_ocr_response(raw: &str, expected_n: usize) -> Result<OcrResponse> {
    let body = strip_code_fence(raw);
    let resp: OcrResponse = serde_json::from_str(body)
        .map_err(|e| OcrError::Parse(format!("JSON 解析失败：{e}")))?;
    resp.validate_ids(expected_n)?;
    Ok(resp)
}

/// 等待下一步实现的网络客户端占位；阶段 1 骨架仅保证类型与 URL 契约稳定。
#[derive(Debug, Clone)]
pub struct VlmClient {
    pub api: ApiConfig,
}

impl VlmClient {
    pub fn new(api: ApiConfig) -> Self {
        Self { api }
    }

    pub fn endpoint(&self) -> String {
        self.api.chat_completions_url()
    }

    pub async fn recognize_batch(&self, _batch: &[PathBuf], _mode: OcrMode) -> Result<OcrResponse> {
        // 下一步：reqwest + 信号量并发 + Retry-After / 指数退避 + 二分拆图。
        Err(OcrError::NotImplemented("vlm::recognize_batch（HTTP 调用与退避）"))
    }
}

/// 记录当前裁剪参数，供后续拼图/裁剪保持一致。
#[derive(Debug, Clone, Copy)]
pub struct CropRect {
    pub roi: Roi,
}

impl CropRect {
    pub fn from_roi(roi: Roi) -> Self {
        Self { roi }
    }
}

/// 便捷检查：本地图片文件存在且非空（smoke 前置校验）。
pub fn check_image(path: &Path) -> Result<u64> {
    let meta = std::fs::metadata(path).map_err(|e| {
        OcrError::Config(format!("拼图文件不可读 {}：{e}", path.display()))
    })?;
    if !meta.is_file() || meta.len() == 0 {
        return Err(OcrError::Config(format!(
            "拼图文件为空或不是普通文件：{}",
            path.display()
        )));
    }
    Ok(meta.len())
}

/// 可选：本地 ffmpeg 版本行（不依赖 ffmpeg 模块，避免循环）。
pub fn ffmpeg_banner(bin: &Path) -> Option<String> {
    let out = Command::new(bin).arg("-version").output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines().next().map(str::trim).map(ToString::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fence_is_stripped() {
        let raw = "```json\n{\"items\":[]}\n```";
        assert_eq!(strip_code_fence(raw), "{\"items\":[]}");
    }

    #[test]
    fn request_has_two_messages_and_model() {
        let api = ApiConfig {
            model: "m".into(),
            ..Default::default()
        };
        let v = build_chat_request(&api, 3, OcrMode::Zh);
        assert_eq!(v["messages"].as_array().unwrap().len(), 2);
        assert_eq!(v["response_format"]["type"], "json_object");
    }
}
