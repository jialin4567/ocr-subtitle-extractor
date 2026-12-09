use crate::error::{OcrError, Result};
use crate::types::{Encoding, ExportMode, Segment};

/// 导出前合并阈值：相邻文本一致且间隔 < 300ms。
pub const MERGE_GAP_MS: u64 = 300;

/// SRT 时间戳：`HH:MM:SS,mmm`。
pub fn format_timestamp(ms: u64) -> String {
    let h = ms / 3_600_000;
    let m = (ms % 3_600_000) / 60_000;
    let s = (ms % 60_000) / 1000;
    let milli = ms % 1000;
    format!("{h:02}:{m:02}:{s:02},{milli:03}")
}

/// 文本归一化：去首尾空白；纯空白视为空串。
fn clean(s: &str) -> &str {
    s.trim()
}

/// 相邻同文本（忽略极个别标点差异 → 这里先做严格相等）且间隔 < 300ms 的合并。
pub fn merge_adjacent(segments: &mut Vec<Segment>) {
    if segments.len() < 2 {
        return;
    }
    let mut merged: Vec<Segment> = Vec::with_capacity(segments.len());
    for seg in segments.drain(..) {
        if let Some(last) = merged.last_mut() {
            let same_text = clean(&last.zh) == clean(&seg.zh) && clean(&last.en) == clean(&seg.en);
            let gap = seg.start_ms.saturating_sub(last.end_ms);
            if same_text && gap < MERGE_GAP_MS {
                last.end_ms = last.end_ms.max(seg.end_ms);
                continue;
            }
        }
        merged.push(seg);
    }
    *segments = merged;
}

/// 依据导出模式组装单条字幕正文（双语：中文在上、英文在下；空侧不留空行）。
fn compose_body(seg: &Segment, mode: ExportMode) -> Option<String> {
    let zh = clean(&seg.zh);
    let en = clean(&seg.en);
    match mode {
        ExportMode::Zh => (!zh.is_empty()).then(|| zh.to_string()),
        ExportMode::En => (!en.is_empty()).then(|| en.to_string()),
        ExportMode::Bilingual => match (zh.is_empty(), en.is_empty()) {
            (true, true) => None,
            (false, true) => Some(zh.to_string()),
            (true, false) => Some(en.to_string()),
            (false, false) => Some(format!("{zh}\n{en}")),
        },
    }
}

/// 渲染 SRT 文本；全空条目跳过、序号连续。
pub fn render_srt(segments: &[Segment], mode: ExportMode) -> String {
    let mut out = String::new();
    let mut index = 0usize;
    for seg in segments {
        let Some(body) = compose_body(seg, mode) else {
            continue;
        };
        index += 1;
        out.push_str(&format!(
            "{index}\n{} --> {}\n{}\n\n",
            format_timestamp(seg.start_ms),
            format_timestamp(seg.end_ms),
            body.replace("\r\n", "\n")
        ));
    }
    out
}

/// 编码落盘字节：UTF-8 或 UTF-8 with BOM。
pub fn encode_text(text: &str, encoding: Encoding) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(text.len() + 3);
    if encoding == Encoding::Utf8Bom {
        bytes.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
    }
    bytes.extend_from_slice(text.as_bytes());
    bytes
}

/// 写入 SRT 文件（原子替换）。
pub fn write_srt(
    path: &std::path::Path,
    segments: &[Segment],
    mode: ExportMode,
    encoding: Encoding,
) -> Result<()> {
    if path.as_os_str().is_empty() {
        return Err(OcrError::Config("输出路径为空".into()));
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let text = render_srt(segments, mode);
    let bytes = encode_text(&text, encoding);
    let tmp = path.with_extension("srt.tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_are_srt_formatted() {
        assert_eq!(format_timestamp(0), "00:00:00,000");
        assert_eq!(format_timestamp(3_723_456), "01:02:03,456");
    }

    #[test]
    fn bilingual_body_puts_zh_first() {
        let seg = Segment { start_ms: 1000, end_ms: 2000, zh: "你好".into(), en: "Hello".into() };
        assert_eq!(compose_body(&seg, ExportMode::Bilingual).unwrap(), "你好\nHello");
        assert_eq!(compose_body(&Segment { start_ms: 0, end_ms: 1, zh: String::new(), en: "Hi".into() }, ExportMode::Zh), None);
    }

    #[test]
    fn merge_closes_small_gaps_only() {
        let mut segs = vec![
            Segment { start_ms: 0, end_ms: 1000, zh: "你好".into(), en: String::new() },
            Segment { start_ms: 1200, end_ms: 1500, zh: "你好".into(), en: String::new() },
            Segment { start_ms: 5000, end_ms: 6000, zh: "再见".into(), en: String::new() },
        ];
        merge_adjacent(&mut segs);
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].end_ms, 1500);
    }

    #[test]
    fn bom_and_index_are_correct() {
        let segs = vec![
            Segment { start_ms: 0, end_ms: 500, zh: "a".into(), en: String::new() },
            Segment { start_ms: 600, end_ms: 900, zh: String::new(), en: String::new() },
        ];
        let text = render_srt(&segs, ExportMode::Zh);
        assert!(text.starts_with("1\n00:00:00,000 --> 00:00:00,500\na\n"));
        assert_eq!(&encode_text("x", Encoding::Utf8Bom)[..3], &[0xEF, 0xBB, 0xBF]);
    }
}
