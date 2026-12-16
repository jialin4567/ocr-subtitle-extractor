//! 字幕读写与多格式导出（SRT / ASS / VTT）。
//!
//! 所有解析/渲染均为纯函数，便于单元测试；文件 IO 由 [`crate::proof`] 负责。

use std::path::Path;

use crate::dto::{SubtitleCueDto, SubtitleFormat};

/// UTF-8 BOM 字符（读入后可能出现在首行）。
pub const BOM_CHAR: char = '\u{feff}';

/// 统一换行：CRLF / CR → LF。
pub fn normalize_newlines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// SRT 时间戳：`HH:MM:SS,mmm`。
pub fn format_srt_timestamp(ms: u64) -> String {
    let h = ms / 3_600_000;
    let m = (ms % 3_600_000) / 60_000;
    let s = (ms % 60_000) / 1000;
    let milli = ms % 1000;
    format!("{h:02}:{m:02}:{s:02},{milli:03}")
}

/// ASS 时间戳：`H:MM:SS.cc`（小时不补零，厘秒取毫秒前两位）。
pub fn format_ass_timestamp(ms: u64) -> String {
    let h = ms / 3_600_000;
    let m = (ms % 3_600_000) / 60_000;
    let s = (ms % 60_000) / 1000;
    let cs = (ms % 1000) / 10;
    format!("{h}:{m:02}:{s:02}.{cs:02}")
}

/// VTT 时间戳：`HH:MM:SS.mmm`。
pub fn format_vtt_timestamp(ms: u64) -> String {
    let h = ms / 3_600_000;
    let m = (ms % 3_600_000) / 60_000;
    let s = (ms % 60_000) / 1000;
    let milli = ms % 1000;
    format!("{h:02}:{m:02}:{s:02}.{milli:03}")
}

/// 解析 `[H:]MM:SS[,.]mmm`；容错 1~3 位小数与 `,` / `.` 分隔。
pub fn parse_timestamp_ms(raw: &str) -> Option<u64> {
    let raw = raw.trim();
    let (clock, fraction) = match raw.rsplit_once([',', '.']) {
        Some((clock, fraction)) => (clock, Some(fraction)),
        None => (raw, None),
    };
    let parts: Vec<&str> = clock.split(':').collect();
    let (hours, minutes, seconds) = match parts.as_slice() {
        [h, m, s] => (
            h.parse::<u64>().ok()?,
            m.parse::<u64>().ok()?,
            s.parse::<u64>().ok()?,
        ),
        [m, s] => (0, m.parse::<u64>().ok()?, s.parse::<u64>().ok()?),
        [s] => (0, 0, s.parse::<u64>().ok()?),
        _ => return None,
    };
    let millis = match fraction {
        Some(f) if !f.is_empty() => {
            let digits: String = f.chars().take(3).collect();
            let mut value = digits.parse::<u64>().ok()?;
            for _ in digits.len()..3 {
                value *= 10;
            }
            value
        }
        _ => 0,
    };
    Some(hours * 3_600_000 + minutes * 60_000 + seconds * 1000 + millis)
}

fn parse_timing_line(line: &str) -> Option<(u64, u64)> {
    let (start_raw, rest) = line.split_once("-->")?;
    let start = parse_timestamp_ms(start_raw)?;
    // VTT/部分 SRT 在结束时间后带 cue settings，取第一个空白分隔的 token。
    let end_token = rest.split_whitespace().next()?;
    let end = parse_timestamp_ms(end_token)?;
    Some((start, end))
}

/// 标准 SRT 解析：容错 UTF-8 BOM、CRLF、缺失序号以及多行文本。
pub fn parse_srt(text: &str) -> Vec<SubtitleCueDto> {
    let normalized = normalize_newlines(text.trim_start_matches(BOM_CHAR));
    let lines: Vec<&str> = normalized.split('\n').collect();
    let mut cues = Vec::new();
    let mut cursor = 0usize;

    while cursor < lines.len() {
        // 跳过块之间的空行。
        if lines[cursor].trim().is_empty() {
            cursor += 1;
            continue;
        }
        let mut block: Vec<&str> = Vec::new();
        while cursor < lines.len() && !lines[cursor].trim().is_empty() {
            block.push(lines[cursor]);
            cursor += 1;
        }

        let Some(timing_pos) = block.iter().position(|line| line.contains("-->")) else {
            continue;
        };
        let Some((start_ms, end_ms)) = parse_timing_line(block[timing_pos]) else {
            continue;
        };
        let parsed_index = block
            .get(..timing_pos)
            .and_then(|head| head.last())
            .and_then(|line| line.trim().parse::<usize>().ok())
            .filter(|index| *index > 0);
        let text = block[(timing_pos + 1).min(block.len())..].join("\n");

        cues.push(SubtitleCueDto {
            index: parsed_index.unwrap_or(cues.len() + 1),
            start_ms,
            end_ms,
            text,
        });
    }
    cues
}

/// 解析 ASS / SSA 字幕的 `[Events]` `Dialogue:` 行；将 `\N` / `\n` 还原为换行并保留 `{\anN}`。
pub fn parse_ass(text: &str) -> Vec<SubtitleCueDto> {
    let normalized = normalize_newlines(text.trim_start_matches(BOM_CHAR));
    let mut in_events = false;
    let mut format_fields: Option<Vec<String>> = None;
    let mut cues = Vec::new();

    for raw_line in normalized.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with(';') || line.starts_with("!:") {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_events = line.eq_ignore_ascii_case("[Events]");
            continue;
        }
        if !in_events {
            continue;
        }
        if let Some(rest) = line
            .strip_prefix("Format:")
            .or_else(|| line.strip_prefix("format:"))
        {
            format_fields = Some(
                rest.split(',')
                    .map(|col| col.trim().to_ascii_lowercase())
                    .collect(),
            );
            continue;
        }
        let Some(rest) = line
            .strip_prefix("Dialogue:")
            .or_else(|| line.strip_prefix("dialogue:"))
        else {
            continue;
        };
        let (field_count, start_idx, end_idx, text_idx) = match &format_fields {
            Some(cols) if !cols.is_empty() => {
                let start_idx = cols.iter().position(|c| c == "start").unwrap_or(1);
                let end_idx = cols.iter().position(|c| c == "end").unwrap_or(2);
                let text_idx = cols
                    .iter()
                    .position(|c| c == "text")
                    .unwrap_or(cols.len() - 1);
                (cols.len(), start_idx, end_idx, text_idx)
            }
            _ => (10, 1, 2, 9),
        };
        let parts: Vec<&str> = rest.trim_start().splitn(field_count, ',').collect();
        if parts.len() <= text_idx.max(start_idx).max(end_idx) {
            continue;
        }
        let Some(start_ms) = parse_timestamp_ms(parts[start_idx]) else {
            continue;
        };
        let Some(end_ms) = parse_timestamp_ms(parts[end_idx]) else {
            continue;
        };
        let text = parts[text_idx].replace("\\N", "\n").replace("\\n", "\n");
        cues.push(SubtitleCueDto {
            index: cues.len() + 1,
            start_ms,
            end_ms,
            text,
        });
    }
    cues
}

/// 按扩展名与内容自动识别 SRT / VTT / ASS 并解析。
pub fn parse_subtitle(text: &str, path: Option<&Path>) -> Vec<SubtitleCueDto> {
    let is_ass_ext = path
        .and_then(|p| p.extension())
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("ass") || ext.eq_ignore_ascii_case("ssa"));
    let stripped = text.trim_start_matches(BOM_CHAR);
    let looks_like_ass = stripped.contains("[Events]") && stripped.contains("Dialogue:");
    if is_ass_ext || looks_like_ass {
        parse_ass(text)
    } else {
        parse_srt(text)
    }
}

fn cue_text(cue: &SubtitleCueDto) -> String {
    normalize_newlines(&cue.text)
        .trim_end_matches('\n')
        .to_string()
}

fn is_blank(cue: &SubtitleCueDto) -> bool {
    cue.text.trim().is_empty()
}

/// 渲染标准 SRT；序号连续、空文本条目跳过。
pub fn render_srt(cues: &[SubtitleCueDto]) -> String {
    let mut out = String::new();
    let mut index = 0usize;
    for cue in cues {
        if is_blank(cue) {
            continue;
        }
        index += 1;
        out.push_str(&format!(
            "{index}\n{} --> {}\n{}\n\n",
            format_srt_timestamp(cue.start_ms),
            format_srt_timestamp(cue.end_ms),
            cue_text(cue),
        ));
    }
    out
}

/// ASS 头部：1920x1080 清晰中文字幕样式（白字、黑边、底部居中）。
pub const ASS_HEADER: &str = "[Script Info]
; Script generated by OCR Hardsub
Title: OCR Hardsub Subtitle
ScriptType: v4.00+
WrapStyle: 0
ScaledBorderAndShadow: yes
YCbCr Matrix: TV.601
PlayResX: 1920
PlayResY: 1080

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Microsoft YaHei,60,&H00FFFFFF,&H000000FF,&H00000000,&H64000000,0,0,0,0,100,100,0,0,1,3,1,2,40,40,40,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text

";

/// 判断从 `{` 之后开始的片段是否为合法 ASS 覆写标签（以 `\` 开头并在同行闭合 `}`，不含嵌套 `{`）。
fn ass_override_tag_end(rest: &str) -> Option<usize> {
    if !rest.starts_with('\\') {
        return None;
    }
    for (idx, ch) in rest.char_indices() {
        match ch {
            '}' => return Some(idx),
            '{' | '\n' | '\r' => return None,
            _ => {}
        }
    }
    None
}

/// 转义 ASS 正文中的普通 `{` / `}` 为全角 `｛` / `｝`，同时保留合法 `{\...}` 覆写标签与 `\N` 换行。
fn escape_ass_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    while cursor < text.len() {
        let rest = &text[cursor..];
        let ch = rest.chars().next().unwrap();
        match ch {
            '{' => {
                let after = &rest[1..];
                if let Some(rel_end) = ass_override_tag_end(after) {
                    let tag_len = 1 + rel_end + 1;
                    out.push_str(&rest[..tag_len]);
                    cursor += tag_len;
                } else {
                    out.push('｛');
                    cursor += 1;
                }
            }
            '}' => {
                out.push('｝');
                cursor += 1;
            }
            '\n' => {
                out.push_str("\\N");
                cursor += 1;
            }
            _ => {
                out.push(ch);
                cursor += ch.len_utf8();
            }
        }
    }
    out
}

/// 渲染 ASS：`\n` 转 `\N`，转义正文普通 `{`/`}` 避免被解析为样式标签，原样保留 `{\anN}` 等覆写标签。
pub fn render_ass(cues: &[SubtitleCueDto]) -> String {
    let mut out = String::from(ASS_HEADER);
    for cue in cues {
        if is_blank(cue) {
            continue;
        }
        let text = escape_ass_text(&cue_text(cue));
        out.push_str(&format!(
            "Dialogue: 0,{},{},Default,,0,0,0,,{}\n",
            format_ass_timestamp(cue.start_ms),
            format_ass_timestamp(cue.end_ms),
            text,
        ));
    }
    out
}

/// 转义 VTT 正文中的 `&` / `<` / `>`（先转义 `&` 避免二次转义）。
fn escape_vtt_text(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// 渲染 VTT；保留多行文本并转义 HTML/Cue 特殊字符。
pub fn render_vtt(cues: &[SubtitleCueDto]) -> String {
    let mut out = String::from("WEBVTT\n\n");
    for cue in cues {
        if is_blank(cue) {
            continue;
        }
        out.push_str(&format!(
            "{} --> {}\n{}\n\n",
            format_vtt_timestamp(cue.start_ms),
            format_vtt_timestamp(cue.end_ms),
            escape_vtt_text(&cue_text(cue)),
        ));
    }
    out
}

/// 按目标格式渲染。
pub fn render(cues: &[SubtitleCueDto], format: SubtitleFormat) -> String {
    match format {
        SubtitleFormat::Srt => render_srt(cues),
        SubtitleFormat::Ass => render_ass(cues),
        SubtitleFormat::Vtt => render_vtt(cues),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cue(index: usize, start_ms: u64, end_ms: u64, text: &str) -> SubtitleCueDto {
        SubtitleCueDto {
            index,
            start_ms,
            end_ms,
            text: text.into(),
        }
    }

    #[test]
    fn parses_bom_crlf_multiline_and_missing_index() {
        let raw = "\u{feff}1\r\n00:00:01,250 --> 00:00:03,500\r\n第一行\r\n第二行\r\n\r\n\
                   00:00:04.000 --> 00:00:05.100\r\nNo index\r\n";
        let cues = parse_srt(raw);
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].start_ms, 1_250);
        assert_eq!(cues[0].end_ms, 3_500);
        assert_eq!(cues[0].text, "第一行\n第二行");
        assert_eq!(cues[1].index, 2);
        assert_eq!(cues[1].start_ms, 4_000);
        assert_eq!(cues[1].text, "No index");
    }

    #[test]
    fn parses_vtt_like_timing_with_settings_and_short_clock() {
        assert_eq!(parse_timestamp_ms("01:02,5"), Some(62_500));
        let cues = parse_srt("WEBVTT\n\n00:01.500 --> 00:02.000 align:middle\nHello\n");
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].start_ms, 1_500);
        assert_eq!(cues[0].end_ms, 2_000);
    }

    #[test]
    fn srt_roundtrip_renumbers_and_preserves_an_tag() {
        let cues = vec![
            cue(7, 1_000, 2_000, "{\\an8}你好\nHello"),
            cue(9, 2_500, 3_000, "第二句"),
        ];
        let rendered = render_srt(&cues);
        assert!(rendered.starts_with("1\n00:00:01,000 --> 00:00:02,000\n{\\an8}你好\nHello\n\n2\n"));
        assert!(rendered.contains("00:00:02,500 --> 00:00:03,000\n第二句\n\n"));
        let parsed = parse_srt(&rendered);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].text, "{\\an8}你好\nHello");
        assert_eq!(parsed[1].text, "第二句");
    }

    #[test]
    fn ass_export_uses_header_newline_escape_and_centiseconds() {
        let cues = vec![cue(1, 3_723_456, 3_724_999, "上\n下")];
        let ass = render_ass(&cues);
        assert!(ass.starts_with("[Script Info]\n"));
        assert!(ass.contains("PlayResX: 1920"));
        assert!(ass.contains("PlayResY: 1080"));
        assert!(ass.contains("[V4+ Styles]"));
        assert!(ass.contains("[Events]"));
        assert!(ass.contains("Dialogue: 0,1:02:03.45,1:02:04.99,Default,,0,0,0,,上\\N下"));
        assert_eq!(format_ass_timestamp(0), "0:00:00.00");
    }

    #[test]
    fn vtt_export_has_header_dot_timestamps_and_multiline() {
        let cues = vec![cue(1, 61_000, 62_500, "line1\nline2")];
        let vtt = render_vtt(&cues);
        assert!(vtt.starts_with("WEBVTT\n\n"));
        assert!(vtt.contains("00:01:01.000 --> 00:01:02.500\nline1\nline2\n\n"));
    }

    #[test]
    fn blank_cues_are_skipped_on_export() {
        let cues = vec![cue(1, 0, 1_000, "  "), cue(2, 1_000, 2_000, "ok")];
        let srt = render_srt(&cues);
        assert!(!srt.starts_with("1\n  "));
        assert!(srt.starts_with("1\n00:00:01,000"));
        assert_eq!(parse_srt(&srt).len(), 1);
    }

    #[test]
    fn ass_and_vtt_roundtrip_via_parse_subtitle() {
        let cues = vec![
            cue(1, 3_723_450, 3_724_990, "{\\an8}上, 句\n下句"),
            cue(2, 5_000, 6_500, "Second"),
        ];
        let ass = render_ass(&cues);
        let parsed_ass = parse_subtitle(&ass, Some(Path::new("out.ass")));
        assert_eq!(parsed_ass.len(), 2);
        assert_eq!(parsed_ass[0].start_ms, 3_723_450);
        assert_eq!(parsed_ass[0].end_ms, 3_724_990);
        assert_eq!(parsed_ass[0].text, "{\\an8}上, 句\n下句");
        assert_eq!(parsed_ass[1].text, "Second");

        let vtt = render_vtt(&cues);
        let parsed_vtt = parse_subtitle(&vtt, Some(Path::new("out.vtt")));
        assert_eq!(parsed_vtt, cues);
    }

    #[test]
    fn ass_escapes_plain_braces_while_preserving_override_tags_and_newlines() {
        let cues = vec![cue(1, 0, 1_500, "{\\an8}Hello {note}\nLine {2")];
        let ass = render_ass(&cues);
        assert!(
            ass.contains("Dialogue: 0,0:00:00.00,0:00:01.50,Default,,0,0,0,,{\\an8}Hello ｛note｝\\NLine ｛2\n"),
            "{ass}"
        );
        assert!(!ass.contains("{note}"));
    }

    #[test]
    fn vtt_escapes_ampersand_and_angle_brackets_in_order() {
        let cues = vec![cue(1, 0, 1_000, "a < b & c > d")];
        let vtt = render_vtt(&cues);
        assert!(
            vtt.contains("00:00:00.000 --> 00:00:01.000\na &lt; b &amp; c &gt; d\n\n"),
            "{vtt}"
        );
    }
}
