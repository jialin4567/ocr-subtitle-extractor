use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::{OcrError, Result};
use crate::types::{
    Encoding, ExportMode, Segment, SubtitleAlignment, SubtitleWrap, OCR_FAILED_MARKER,
};

/// 导出前合并阈值：相邻文本一致且间隔 < 300ms。
pub const MERGE_GAP_MS: u64 = 300;
/// PGS 模式导出兜底合并阈值：仅合并间隔 <= 50ms 且文本完全相同的相邻字幕。
pub const PGS_MERGE_GAP_MS: u64 = 50;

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

/// 比较用归一化：忽略空白与中英文标点，兼容“完全一致或仅差极个别标点”。
fn normalize_for_compare(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_whitespace() && !is_punctuation(*c))
        .collect()
}

fn is_punctuation(c: char) -> bool {
    matches!(
        c,
        '，' | '。'
            | '！'
            | '？'
            | '、'
            | '；'
            | '：'
            | '“'
            | '”'
            | '‘'
            | '’'
            | '（'
            | '）'
            | '《'
            | '》'
            | '…'
            | '—'
            | '·'
            | ','
            | '.'
            | '!'
            | '?'
            | ';'
            | ':'
            | '"'
            | '\''
            | '('
            | ')'
            | '-'
            | '~'
    )
}

/// 按导出模式投影：单语模式先丢弃对应侧为空的条目，再做合并。
/// `[OCR_FAILED]` 占位在任意模式下都保留。
pub fn project_for_export(segments: &[Segment], mode: ExportMode) -> Vec<Segment> {
    segments
        .iter()
        .filter_map(|seg| {
            if seg.is_failure() {
                return Some(seg.clone());
            }
            match mode {
                ExportMode::Zh => (!clean(&seg.zh).is_empty()).then(|| Segment {
                    en: String::new(),
                    ..seg.clone()
                }),
                ExportMode::En => (!clean(&seg.en).is_empty()).then(|| Segment {
                    zh: String::new(),
                    ..seg.clone()
                }),
                ExportMode::Bilingual => Some(seg.clone()),
            }
        })
        .collect()
}

fn same_text(a: &Segment, b: &Segment) -> bool {
    let zh_a = normalize_for_compare(&a.zh);
    let zh_b = normalize_for_compare(&b.zh);
    let en_a = normalize_for_compare(&a.en);
    let en_b = normalize_for_compare(&b.en);
    let has_text = !(zh_a.is_empty() && en_a.is_empty());
    zh_a == zh_b && en_a == en_b && has_text
}

fn exact_same_text(a: &Segment, b: &Segment) -> bool {
    let zh_a = clean(&a.zh);
    let zh_b = clean(&b.zh);
    let en_a = clean(&a.en);
    let en_b = clean(&b.en);
    let has_text = !(zh_a.is_empty() && en_a.is_empty());
    zh_a == zh_b && en_a == en_b && has_text
}

fn merge_adjacent_inner(segments: &mut Vec<Segment>, max_gap_inclusive: u64, exact_only: bool) {
    if segments.len() < 2 {
        return;
    }
    let mut merged: Vec<Segment> = Vec::with_capacity(segments.len());
    for seg in segments.drain(..) {
        if let Some(last) = merged.last_mut() {
            let gap = seg.start_ms.saturating_sub(last.end_ms);
            let is_same = if exact_only {
                exact_same_text(last, &seg)
            } else {
                same_text(last, &seg)
            };
            // 失败占位不参与任何合并，避免不同失败段被错误合并。
            if !last.is_failure() && !seg.is_failure() && is_same && gap <= max_gap_inclusive {
                last.end_ms = last.end_ms.max(seg.end_ms);
                continue;
            }
        }
        merged.push(seg);
    }
    *segments = merged;
}

/// 相邻同文本且间隔 < 300ms 的合并（时间轴后处理统一收口）。
pub fn merge_adjacent(segments: &mut Vec<Segment>) {
    merge_adjacent_inner(segments, MERGE_GAP_MS.saturating_sub(1), false);
}

/// PGS 模式兜底合并：仅合并间隔 <= 50ms 且文本完全相同的相邻字幕，保留真实间隔重复台词。
pub fn merge_adjacent_pgs(segments: &mut Vec<Segment>) {
    merge_adjacent_inner(segments, PGS_MERGE_GAP_MS, true);
}

/// 对同一字幕轨道的已合并段落依次执行精细时间轴收口：
/// 1) 已知视频总时长（video_duration_ms > 0）时：丢弃 start_ms >= video_duration_ms 的片外段，
///    并将 end_ms 截断到 video_duration_ms（保证 start_ms <= end_ms <= video_duration_ms）。
/// 2) 过滤非失败占位且持续时长 end_ms - start_ms < min_duration_ms 的瞬时闪现段
///    （保留 `[OCR_FAILED]` 失败占位以便用户感知接口报错，但仍确保其 start_ms <= end_ms <= video_duration_ms）。
/// 3) 当 min_gap_ms > 0 时，按 (start_ms, end_ms) 稳定排序后从后往前扫描：
///    对当前段与已保留的下一段，若 prev.end_ms > next.start_ms.saturating_sub(min_gap_ms)，
///    将 prev.end_ms 退让至该安全结束上限，同时严防倒挂：不低于 prev.start_ms，
///    绝不产生 end_ms < start_ms。
/// 4) 按退让后的最终时长过滤普通短段；被丢弃的当前段不得参与裁剪更前一段，
///    保留 `[OCR_FAILED]` 占位的最短时长豁免。
///
/// 注意：min_gap_ms 退让仅应由调用方按单轨道执行，避免上下双语多轨道互相裁剪。
pub fn apply_timeline_rules(
    segments: Vec<Segment>,
    min_duration_ms: u64,
    min_gap_ms: u64,
    video_duration_ms: u64,
) -> Vec<Segment> {
    let mut candidates: Vec<Segment> = Vec::with_capacity(segments.len());
    for mut seg in segments {
        if seg.start_ms > seg.end_ms {
            continue;
        }
        if video_duration_ms > 0 {
            if seg.start_ms >= video_duration_ms {
                continue;
            }
            seg.end_ms = seg.end_ms.min(video_duration_ms);
        }
        if seg.start_ms > seg.end_ms {
            continue;
        }
        candidates.push(seg);
    }
    if min_gap_ms > 0 {
        candidates.sort_by_key(|seg| (seg.start_ms, seg.end_ms));
    }
    let mut kept_rev: Vec<Segment> = Vec::with_capacity(candidates.len());
    let mut next_start_ms: Option<u64> = None;
    for mut seg in candidates.into_iter().rev() {
        if min_gap_ms > 0 {
            if let Some(next_start) = next_start_ms {
                let max_end = next_start.saturating_sub(min_gap_ms);
                if seg.end_ms > max_end {
                    seg.end_ms = max_end.max(seg.start_ms);
                }
            }
        }
        if !seg.is_failure()
            && min_duration_ms > 0
            && seg.end_ms.saturating_sub(seg.start_ms) < min_duration_ms
        {
            continue;
        }
        next_start_ms = Some(seg.start_ms);
        kept_rev.push(seg);
    }
    kept_rev.reverse();
    kept_rev
}

/// 依据导出模式组装单条字幕正文（双语：中文在上、英文在下；空侧不留空行）。
fn compose_body(seg: &Segment, mode: ExportMode) -> Option<String> {
    // 任意导出模式下失败占位都保留时间轴与标记。
    if seg.is_failure() {
        return Some(OCR_FAILED_MARKER.to_string());
    }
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

/// 带位置标签的字幕条目：同一条文本在导出时使用指定九宫格位置。
#[derive(Debug, Clone, PartialEq)]
pub struct AlignedSegment {
    pub segment: Segment,
    pub alignment: SubtitleAlignment,
}

impl AlignedSegment {
    pub fn new(segment: Segment, alignment: SubtitleAlignment) -> Self {
        Self { segment, alignment }
    }
}

impl From<Segment> for AlignedSegment {
    fn from(segment: Segment) -> Self {
        Self {
            segment,
            alignment: SubtitleAlignment::default(),
        }
    }
}

/// 为一组字幕统一附加位置标签。
pub fn with_alignment(segments: Vec<Segment>, alignment: SubtitleAlignment) -> Vec<AlignedSegment> {
    segments
        .into_iter()
        .map(|segment| AlignedSegment::new(segment, alignment))
        .collect()
}

/// 按行给字幕正文套首尾包装；必须在 [`with_alignment`] 之前调用，
/// 保证最终输出形如 `{\an8}(文本)` 而不是 `({\an8}...)`。
pub fn apply_wrap(segments: Vec<Segment>, wrap: &SubtitleWrap) -> Vec<Segment> {
    if wrap.is_empty() {
        return segments;
    }
    segments
        .into_iter()
        .map(|mut segment| {
            segment.zh = wrap.apply(&segment.zh);
            segment.en = wrap.apply(&segment.en);
            segment
        })
        .collect()
}

/// 将多组字幕按 `(start_ms, end_ms)` 合并排序；稳定排序保证同一时间的先后顺序。
pub fn sort_aligned(entries: &mut [AlignedSegment]) {
    entries.sort_by_key(|e| (e.segment.start_ms, e.segment.end_ms));
}

/// 给正文追加位置标签；空文本不追加。
fn apply_alignment(body: &str, alignment: SubtitleAlignment) -> String {
    match alignment.as_srt_tag() {
        Some(tag) if !body.is_empty() => format!("{tag}{body}"),
        _ => body.to_string(),
    }
}

/// 渲染 SRT 文本；全空条目跳过、序号连续。
pub fn render_srt(segments: &[Segment], mode: ExportMode) -> String {
    let entries: Vec<AlignedSegment> = segments.iter().cloned().map(AlignedSegment::from).collect();
    render_srt_aligned(&entries, mode)
}

/// 统计实际会导出的 SRT 字幕段数（不依赖渲染文本中的 `" --> "` 匹配）。
pub fn count_exported_segments(entries: &[AlignedSegment], mode: ExportMode) -> usize {
    entries
        .iter()
        .filter(|entry| compose_body(&entry.segment, mode).is_some())
        .count()
}

/// 渲染带位置标签的 SRT 文本并返回 `(SRT 文本, 实际导出段数)`；正文中的合法 `\n` 换行原样保留。
pub fn render_srt_aligned_with_count(
    entries: &[AlignedSegment],
    mode: ExportMode,
) -> (String, usize) {
    let mut out = String::new();
    let mut index = 0usize;
    for entry in entries {
        let Some(body) = compose_body(&entry.segment, mode) else {
            continue;
        };
        index += 1;
        let normalized = body.replace("\r\n", "\n").replace('\r', "\n");
        let body = collapse_blank_lines(&normalized);
        out.push_str(&format!(
            "{index}\n{} --> {}\n{}\n\n",
            format_timestamp(entry.segment.start_ms),
            format_timestamp(entry.segment.end_ms),
            apply_alignment(&body, entry.alignment)
        ));
    }
    (out, index)
}

/// 渲染带位置标签的 SRT 文本；正文中的合法 `\n` 换行原样保留。
pub fn render_srt_aligned(entries: &[AlignedSegment], mode: ExportMode) -> String {
    render_srt_aligned_with_count(entries, mode).0
}

/// 移除正文内的空行，避免提前终止 SRT 块（块间空行仍由渲染统一添加）。
fn collapse_blank_lines(text: &str) -> String {
    text.split('\n')
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n")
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
    let entries: Vec<AlignedSegment> = segments.iter().cloned().map(AlignedSegment::from).collect();
    write_srt_aligned(path, &entries, mode, encoding)
}

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 基于完整原文件名生成同目录唯一临时路径（`<orig_name>.tmp.<pid>.<seq>`），避免不同扩展名碰撞。
fn temp_path_for(path: &Path) -> PathBuf {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let mut tmp_name = path
        .file_name()
        .filter(|name| !name.is_empty())
        .map(std::ffi::OsStr::to_os_string)
        .unwrap_or_else(|| OsString::from("output.srt"));
    tmp_name.push(format!(".tmp.{pid}.{seq}"));
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    }
}

/// 写入带位置标签的 SRT 文件（原子替换）。
pub fn write_srt_aligned(
    path: &std::path::Path,
    entries: &[AlignedSegment],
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
    let text = render_srt_aligned(entries, mode);
    let bytes = encode_text(&text, encoding);
    let tmp = temp_path_for(path);
    let write_res: std::io::Result<()> = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.into());
    }
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.into());
    }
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
        let seg = Segment {
            start_ms: 1000,
            end_ms: 2000,
            zh: "你好".into(),
            en: "Hello".into(),
        };
        assert_eq!(
            compose_body(&seg, ExportMode::Bilingual).unwrap(),
            "你好\nHello"
        );
        assert_eq!(
            compose_body(
                &Segment {
                    start_ms: 0,
                    end_ms: 1,
                    zh: String::new(),
                    en: "Hi".into()
                },
                ExportMode::Zh
            ),
            None
        );
    }

    #[test]
    fn merge_closes_small_gaps_only() {
        let mut segs = vec![
            Segment {
                start_ms: 0,
                end_ms: 1000,
                zh: "你好".into(),
                en: String::new(),
            },
            Segment {
                start_ms: 1200,
                end_ms: 1500,
                zh: "你好".into(),
                en: String::new(),
            },
            Segment {
                start_ms: 5000,
                end_ms: 6000,
                zh: "再见".into(),
                en: String::new(),
            },
        ];
        merge_adjacent(&mut segs);
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].end_ms, 1500);
    }

    #[test]
    fn punctuation_only_difference_merges_but_boundary_does_not() {
        let mut segs = vec![
            Segment {
                start_ms: 0,
                end_ms: 1000,
                zh: "你好，世界".into(),
                en: String::new(),
            },
            Segment {
                start_ms: 1299,
                end_ms: 1500,
                zh: "你好世界".into(),
                en: String::new(),
            },
            Segment {
                start_ms: 1800,
                end_ms: 1900,
                zh: "你好世界！".into(),
                en: String::new(),
            },
        ];
        merge_adjacent(&mut segs);
        // 第一条与第二条（间隔 299ms、仅标点差异）合并；第三条间隔 300ms 不合并
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].end_ms, 1500);
        assert_eq!(segs[1].start_ms, 1800);
    }

    #[test]
    fn bilingual_drops_missing_side_without_blank_line() {
        let segs = vec![
            Segment {
                start_ms: 0,
                end_ms: 500,
                zh: "中文".into(),
                en: String::new(),
            },
            Segment {
                start_ms: 600,
                end_ms: 900,
                zh: String::new(),
                en: "English".into(),
            },
        ];
        let text = render_srt(&segs, ExportMode::Bilingual);
        assert!(
            text.contains("1\n00:00:00,000 --> 00:00:00,500\n中文\n\n"),
            "{text}"
        );
        assert!(
            text.contains("2\n00:00:00,600 --> 00:00:00,900\nEnglish\n\n"),
            "{text}"
        );
        assert!(!text.contains("中文\n\nEnglish"));
    }

    #[test]
    fn bilingual_mode_exports_auto_results_from_either_slot() {
        // auto 模式单语结果可能落在 zh 或 en；Bilingual（全部/原样）必须都完整输出。
        let segs = vec![
            Segment {
                start_ms: 0,
                end_ms: 500,
                zh: "中文字幕".into(),
                en: String::new(),
            },
            Segment {
                start_ms: 600,
                end_ms: 900,
                zh: String::new(),
                en: "안녕하세요".into(),
            },
        ];
        let text = render_srt(&segs, ExportMode::Bilingual);
        assert!(text.contains("中文字幕"), "{text}");
        assert!(text.contains("안녕하세요"), "{text}");
        assert_eq!(text.matches(" --> ").count(), 2, "{text}");
    }

    #[test]
    fn failure_marker_survives_every_export_mode() {
        let segs = vec![Segment {
            start_ms: 100,
            end_ms: 400,
            zh: OCR_FAILED_MARKER.into(),
            en: String::new(),
        }];
        for mode in [ExportMode::Zh, ExportMode::En, ExportMode::Bilingual] {
            let text = render_srt(&segs, mode);
            assert!(
                text.contains(OCR_FAILED_MARKER),
                "模式 {mode:?} 丢失失败占位：{text}"
            );
            assert_eq!(text.matches(" --> ").count(), 1);
        }
    }

    #[test]
    fn single_language_projection_happens_before_merge() {
        let segs = vec![
            Segment {
                start_ms: 0,
                end_ms: 1000,
                zh: "中文".into(),
                en: String::new(),
            },
            Segment {
                start_ms: 1100,
                end_ms: 1500,
                zh: "中文".into(),
                en: String::new(),
            },
        ];
        // 英文模式先投影为空，不得导出任何字幕。
        let projected = project_for_export(&segs, ExportMode::En);
        assert!(projected.is_empty());
        // 中文模式投影后再合并。
        let mut projected = project_for_export(&segs, ExportMode::Zh);
        merge_adjacent(&mut projected);
        assert_eq!(projected.len(), 1);
        assert_eq!(projected[0].end_ms, 1500);
    }

    #[test]
    fn body_blank_lines_are_collapsed() {
        let segs = vec![Segment {
            start_ms: 0,
            end_ms: 500,
            zh: "第一行\n\n\n第二行".into(),
            en: String::new(),
        }];
        let text = render_srt(&segs, ExportMode::Zh);
        assert!(text.contains("第一行\n第二行"), "{text}");
        assert!(!text.contains("第一行\n\n第二行"), "{text}");
    }

    #[test]
    fn encoding_serde_roundtrip_and_aliases() {
        let s = serde_json::to_string(&Encoding::Utf8Bom).unwrap();
        assert_eq!(s, "\"utf8bom\"");
        assert_eq!(
            serde_json::from_str::<Encoding>("\"utf8_bom\"").unwrap(),
            Encoding::Utf8Bom
        );
        assert_eq!(
            serde_json::from_str::<Encoding>("\"utf-8-bom\"").unwrap(),
            Encoding::Utf8Bom
        );
        assert_eq!(
            serde_json::from_str::<Encoding>("\"utf8\"").unwrap(),
            Encoding::Utf8
        );
        assert_eq!("utf8bom".parse::<Encoding>().unwrap(), Encoding::Utf8Bom);
        assert_eq!("utf-8-bom".parse::<Encoding>().unwrap(), Encoding::Utf8Bom);
    }

    #[test]
    fn multiline_text_keeps_newlines_in_srt() {
        let segs = vec![Segment {
            start_ms: 0,
            end_ms: 900,
            zh: "第一行\n第二行".into(),
            en: "Line one\nLine two".into(),
        }];
        let text = render_srt(&segs, ExportMode::Bilingual);
        // 同一语言的多行必须保留换行，不能被压成一行。
        assert!(
            text.contains("第一行\n第二行\nLine one\nLine two"),
            "多行换行丢失：{text}"
        );
        assert!(!text.contains("第一行 第二行"), "{text}");
    }

    #[test]
    fn wrap_is_applied_before_alignment_tag() {
        let segs = vec![Segment {
            start_ms: 0,
            end_ms: 500,
            zh: "20代女性，被发现死在方背洞自宅".into(),
            en: String::new(),
        }];
        let wrapped = apply_wrap(segs, &SubtitleWrap::new("(", ")"));
        let entries = with_alignment(wrapped, SubtitleAlignment::An8);
        let text = render_srt_aligned(&entries, ExportMode::Zh);
        // 铁律：位置标签在最前，包装紧随其后。
        assert!(
            text.contains("\n{\\an8}(20代女性，被发现死在方背洞自宅)\n"),
            "{text}"
        );
        assert!(!text.contains("({\\an8}"), "{text}");
    }

    #[test]
    fn wrap_handles_bilingual_multiline_without_double_wrapping() {
        let segs = vec![
            Segment {
                start_ms: 0,
                end_ms: 500,
                zh: "第一行\n第二行".into(),
                en: "Line one".into(),
            },
            Segment {
                start_ms: 600,
                end_ms: 900,
                zh: "(已有括号)".into(),
                en: String::new(),
            },
            Segment {
                start_ms: 1000,
                end_ms: 1200,
                zh: OCR_FAILED_MARKER.into(),
                en: String::new(),
            },
        ];
        let wrapped = apply_wrap(segs, &SubtitleWrap::new("(", ")"));
        let text = render_srt_aligned(
            &with_alignment(wrapped, SubtitleAlignment::An2),
            ExportMode::Bilingual,
        );
        assert!(text.contains("(第一行)\n(第二行)\n(Line one)"), "{text}");
        assert!(text.contains("\n(已有括号)\n"), "{text}");
        assert!(!text.contains("((已有括号))"), "{text}");
        assert!(text.contains(OCR_FAILED_MARKER), "{text}");
        assert!(!text.contains("([OCR_FAILED])"), "{text}");
    }

    #[test]
    fn wrapping_does_not_change_merge_decisions() {
        let segs = vec![
            Segment {
                start_ms: 0,
                end_ms: 1000,
                zh: "你好".into(),
                en: String::new(),
            },
            Segment {
                start_ms: 1100,
                end_ms: 1500,
                zh: "你好".into(),
                en: String::new(),
            },
        ];
        let mut projected = project_for_export(&segs, ExportMode::Zh);
        merge_adjacent(&mut projected);
        assert_eq!(projected.len(), 1);
        let wrapped = apply_wrap(projected, &SubtitleWrap::new("【", "】"));
        assert_eq!(wrapped.len(), 1);
        assert_eq!(wrapped[0].zh, "【你好】");
    }

    #[test]
    fn alignment_tag_is_applied_only_when_non_default() {
        let body = AlignedSegment::new(
            Segment {
                start_ms: 0,
                end_ms: 500,
                zh: "副框字幕".into(),
                en: String::new(),
            },
            SubtitleAlignment::An8,
        );
        let text = render_srt_aligned(&[body], ExportMode::Zh);
        assert!(text.contains("\n{\\an8}副框字幕\n"), "{text}");

        let clean = AlignedSegment::new(
            Segment {
                start_ms: 0,
                end_ms: 500,
                zh: "主框字幕".into(),
                en: String::new(),
            },
            SubtitleAlignment::An2,
        );
        let text = render_srt_aligned(&[clean], ExportMode::Zh);
        assert!(text.contains("\n主框字幕\n"), "{text}");
        assert!(!text.contains("{\\an"), "An2 不应输出位置标签：{text}");
    }

    #[test]
    fn multiple_groups_merge_sort_and_renumber() {
        let mut entries = vec![
            AlignedSegment::new(
                Segment {
                    start_ms: 3000,
                    end_ms: 4000,
                    zh: "主框后".into(),
                    en: String::new(),
                },
                SubtitleAlignment::An2,
            ),
            AlignedSegment::new(
                Segment {
                    start_ms: 1000,
                    end_ms: 2000,
                    zh: "副框前".into(),
                    en: String::new(),
                },
                SubtitleAlignment::An8,
            ),
            AlignedSegment::new(
                Segment {
                    start_ms: 1000,
                    end_ms: 1500,
                    zh: "主框前".into(),
                    en: String::new(),
                },
                SubtitleAlignment::An2,
            ),
        ];
        sort_aligned(&mut entries);
        assert_eq!(entries[0].segment.start_ms, 1000);
        assert_eq!(entries[0].segment.end_ms, 1500);
        assert_eq!(entries[2].segment.start_ms, 3000);

        let text = render_srt_aligned(&entries, ExportMode::Zh);
        let indices: Vec<&str> = text
            .lines()
            .filter(|l| l.chars().all(|c| c.is_ascii_digit()) && !l.is_empty())
            .collect();
        assert_eq!(indices, vec!["1", "2", "3"], "{text}");
        assert!(
            text.contains("1\n00:00:01,000 --> 00:00:01,500\n主框前"),
            "{text}"
        );
        assert!(
            text.contains("2\n00:00:01,000 --> 00:00:02,000\n{\\an8}副框前"),
            "{text}"
        );
        assert!(
            text.contains("3\n00:00:03,000 --> 00:00:04,000\n主框后"),
            "{text}"
        );
    }

    #[test]
    fn bom_and_index_are_correct() {
        let segs = vec![
            Segment {
                start_ms: 0,
                end_ms: 500,
                zh: "a".into(),
                en: String::new(),
            },
            Segment {
                start_ms: 600,
                end_ms: 900,
                zh: String::new(),
                en: String::new(),
            },
        ];
        let text = render_srt(&segs, ExportMode::Zh);
        assert!(text.starts_with("1\n00:00:00,000 --> 00:00:00,500\na\n"));
        assert_eq!(
            &encode_text("x", Encoding::Utf8Bom)[..3],
            &[0xEF, 0xBB, 0xBF]
        );
    }

    #[test]
    fn pgs_merge_only_closes_small_gaps_with_exact_text() {
        let mut segs = vec![
            // gap = 50ms 且文本完全相同 -> 合并。
            Segment {
                start_ms: 0,
                end_ms: 1000,
                zh: "同一句".into(),
                en: "Same line".into(),
            },
            Segment {
                start_ms: 1050,
                end_ms: 2000,
                zh: "同一句".into(),
                en: "Same line".into(),
            },
            // gap = 51ms -> 超过 PGS_MERGE_GAP_MS(50)，保留。
            Segment {
                start_ms: 2051,
                end_ms: 3000,
                zh: "同一句".into(),
                en: "Same line".into(),
            },
            // gap = 1460ms -> 真实间隔重复台词，保留。
            Segment {
                start_ms: 4460,
                end_ms: 5200,
                zh: "同一句".into(),
                en: "Same line".into(),
            },
            // gap = 10ms 但仅差标点 -> 严格要求文本完全相同，不合并。
            Segment {
                start_ms: 5210,
                end_ms: 6000,
                zh: "同一句！".into(),
                en: "Same line".into(),
            },
            // 失败占位即使 gap=0ms 也不合并。
            Segment {
                start_ms: 6000,
                end_ms: 6500,
                zh: OCR_FAILED_MARKER.into(),
                en: String::new(),
            },
            Segment {
                start_ms: 6500,
                end_ms: 7000,
                zh: OCR_FAILED_MARKER.into(),
                en: String::new(),
            },
        ];
        merge_adjacent_pgs(&mut segs);
        assert_eq!(segs.len(), 6);
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (0, 2000));
        assert_eq!((segs[1].start_ms, segs[1].end_ms), (2051, 3000));
        assert_eq!((segs[2].start_ms, segs[2].end_ms), (4460, 5200));
        assert_eq!((segs[3].start_ms, segs[3].end_ms), (5210, 6000));
        assert_eq!((segs[4].start_ms, segs[4].end_ms), (6000, 6500));
        assert_eq!((segs[5].start_ms, segs[5].end_ms), (6500, 7000));
    }

    #[test]
    fn lone_cr_is_normalized_to_lf_and_blank_lines_collapsed() {
        let segs = vec![Segment {
            start_ms: 0,
            end_ms: 1000,
            zh: "第一行\r\r\n第二行\r第三行".into(),
            en: String::new(),
        }];
        let text = render_srt(&segs, ExportMode::Zh);
        assert!(
            text.contains("1\n00:00:00,000 --> 00:00:01,000\n第一行\n第二行\n第三行\n\n"),
            "{text:?}"
        );
        assert!(!text.contains('\r'), "{text:?}");
    }

    #[test]
    fn temp_path_uses_full_filename_and_unique_sequence() {
        let dir = std::path::Path::new("/tmp/srt-test-dir");
        let a_txt = dir.join("a.txt");
        let a_srt = dir.join("a.srt");
        let tmp1 = temp_path_for(&a_txt);
        let tmp2 = temp_path_for(&a_srt);
        let tmp3 = temp_path_for(&a_srt);
        assert_ne!(tmp1, tmp2);
        assert_ne!(tmp2, tmp3);
        let n1 = tmp1.file_name().unwrap().to_string_lossy();
        let n2 = tmp2.file_name().unwrap().to_string_lossy();
        assert!(n1.starts_with("a.txt.tmp."), "{n1}");
        assert!(n2.starts_with("a.srt.tmp."), "{n2}");
    }

    #[test]
    fn write_srt_aligned_writes_distinct_extensions_without_temp_residue() {
        let dir = std::env::temp_dir().join(format!("ocr-srt-atomic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let entries = vec![AlignedSegment::from(Segment {
            start_ms: 0,
            end_ms: 500,
            zh: "文本 --> 箭头".into(),
            en: String::new(),
        })];
        let p1 = dir.join("a.txt");
        let p2 = dir.join("a.srt");
        write_srt_aligned(&p1, &entries, ExportMode::Zh, Encoding::Utf8).unwrap();
        write_srt_aligned(&p2, &entries, ExportMode::Zh, Encoding::Utf8).unwrap();
        assert_eq!(count_exported_segments(&entries, ExportMode::Zh), 1);
        let files: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(files.len(), 2, "不应残留临时文件：{files:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn seg(start_ms: u64, end_ms: u64, zh: &str) -> Segment {
        Segment {
            start_ms,
            end_ms,
            zh: zh.into(),
            en: String::new(),
        }
    }

    #[test]
    fn timeline_rules_trim_adjacent_same_track_gap() {
        let out = apply_timeline_rules(vec![seg(1000, 2000, "A"), seg(2000, 3000, "B")], 0, 1, 0);
        assert_eq!(out, vec![seg(1000, 1999, "A"), seg(2000, 3000, "B")]);
    }

    #[test]
    fn timeline_rules_overlap_never_inverts_times() {
        let out = apply_timeline_rules(vec![seg(1000, 1500, "A"), seg(1000, 2000, "B")], 0, 1, 0);
        assert_eq!(out, vec![seg(1000, 1000, "A"), seg(1000, 2000, "B")]);
        assert!(out.iter().all(|s| s.start_ms <= s.end_ms));

        // 输入乱序时先按 (start_ms, end_ms) 稳定排序再执行退让。
        let out = apply_timeline_rules(vec![seg(2000, 3000, "B"), seg(1000, 2000, "A")], 0, 1, 0);
        assert_eq!(out, vec![seg(1000, 1999, "A"), seg(2000, 3000, "B")]);
    }

    #[test]
    fn timeline_rules_drop_shrunk_segments_below_min_duration() {
        // A 原本恰好 100ms，退让 1ms 后仅 99ms，应整体丢弃，只保留 B。
        let out = apply_timeline_rules(vec![seg(1000, 1100, "A"), seg(1100, 1300, "B")], 100, 1, 0);
        assert_eq!(out, vec![seg(1100, 1300, "B")]);
    }

    #[test]
    fn timeline_rules_discarded_next_does_not_trim_previous() {
        // B 与 C 退让后仅剩 99ms 应被丢弃，A 只能按 C 的起点退让到 1199，不得被 B 裁到 1099。
        let out = apply_timeline_rules(
            vec![
                seg(1200, 1500, "C"),
                seg(1000, 1230, "A"),
                seg(1100, 1350, "B"),
            ],
            100,
            1,
            0,
        );
        assert_eq!(out, vec![seg(1000, 1199, "A"), seg(1200, 1500, "C")]);
    }

    #[test]
    fn timeline_rules_filter_short_segments_but_keep_failure_marker() {
        let out = apply_timeline_rules(
            vec![
                seg(0, 80, "闪现"),
                seg(100, 200, "边界"),
                seg(300, 340, OCR_FAILED_MARKER),
            ],
            100,
            0,
            0,
        );
        assert_eq!(out.len(), 2);
        assert_eq!((out[0].start_ms, out[0].end_ms), (100, 200));
        assert_eq!(out[1].zh, OCR_FAILED_MARKER);
        assert_eq!((out[1].start_ms, out[1].end_ms), (300, 340));
    }

    #[test]
    fn timeline_rules_clip_to_video_duration_and_guard_overflow() {
        let out = apply_timeline_rules(
            vec![
                seg(100, 200, "保留"),
                seg(2500, 3000, "截断"),
                seg(5000, 5500, "片外"),
            ],
            0,
            0,
            2600,
        );
        assert_eq!(out.len(), 2);
        assert_eq!((out[0].start_ms, out[0].end_ms), (100, 200));
        assert_eq!((out[1].start_ms, out[1].end_ms), (2500, 2600));

        // 片外失败占位同样丢弃；片内失败占位保留并截断到视频总时长。
        let out = apply_timeline_rules(
            vec![
                seg(2600, 2700, OCR_FAILED_MARKER),
                seg(2500, 2900, OCR_FAILED_MARKER),
            ],
            100,
            0,
            2600,
        );
        assert_eq!(out.len(), 1);
        assert_eq!((out[0].start_ms, out[0].end_ms), (2500, 2600));

        // u64::MAX 饱和运算不溢出。
        let out = apply_timeline_rules(
            vec![
                seg(0, u64::MAX, "极大"),
                seg(u64::MAX - 5, u64::MAX, "尾段"),
            ],
            0,
            10,
            0,
        );
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].end_ms, u64::MAX - 15);
        assert!(out.iter().all(|s| s.start_ms <= s.end_ms));

        // 下一段起点为 u64::MAX 时，饱和加法不得漏判间隔不足。
        let out = apply_timeline_rules(
            vec![
                seg(u64::MAX - 10, u64::MAX - 1, "A"),
                seg(u64::MAX, u64::MAX, "B"),
            ],
            0,
            2,
            0,
        );
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].end_ms, u64::MAX - 2);
        assert_eq!((out[1].start_ms, out[1].end_ms), (u64::MAX, u64::MAX));

        // min_gap_ms == 0 时完全不退让。
        let input = vec![seg(1000, 2000, "A"), seg(2000, 3000, "B")];
        let out = apply_timeline_rules(input.clone(), 0, 0, 0);
        assert_eq!(out, input);
    }
}
