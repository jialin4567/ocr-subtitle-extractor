use crate::error::{OcrError, Result};
use crate::types::{Encoding, ExportMode, Segment, SubtitleAlignment, OCR_FAILED_MARKER};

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

/// 相邻同文本且间隔 < 300ms 的合并（时间轴后处理统一收口）。
pub fn merge_adjacent(segments: &mut Vec<Segment>) {
    if segments.len() < 2 {
        return;
    }
    let mut merged: Vec<Segment> = Vec::with_capacity(segments.len());
    for seg in segments.drain(..) {
        if let Some(last) = merged.last_mut() {
            let gap = seg.start_ms.saturating_sub(last.end_ms);
            // 失败占位不参与任何合并，避免不同失败段被错误合并。
            if !last.is_failure()
                && !seg.is_failure()
                && same_text(last, &seg)
                && gap < MERGE_GAP_MS
            {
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

/// 渲染带位置标签的 SRT 文本；正文中的合法 `\n` 换行原样保留。
pub fn render_srt_aligned(entries: &[AlignedSegment], mode: ExportMode) -> String {
    let mut out = String::new();
    let mut index = 0usize;
    for entry in entries {
        let Some(body) = compose_body(&entry.segment, mode) else {
            continue;
        };
        index += 1;
        let body = collapse_blank_lines(&body.replace("\r\n", "\n"));
        out.push_str(&format!(
            "{index}\n{} --> {}\n{}\n\n",
            format_timestamp(entry.segment.start_ms),
            format_timestamp(entry.segment.end_ms),
            apply_alignment(&body, entry.alignment)
        ));
    }
    out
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
}
