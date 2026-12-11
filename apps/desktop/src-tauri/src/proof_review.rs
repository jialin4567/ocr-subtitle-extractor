//! AI 审阅的纯逻辑：Prompt 构造、批次规划、模型 JSON 解析。
//!
//! 网络请求、事件推送与取消由 [`crate::proof`] 负责。

use std::ops::Range;

use serde::Deserialize;

use crate::dto::{ReviewCategory, ReviewSuggestionDto, SubtitleCueDto};

/// 审阅 System Prompt：只返回确有问题的条目，严格 JSON。
pub const REVIEW_SYSTEM_PROMPT: &str = r#"你是一个专业的字幕校对引擎。

用户会给出一批带 cue_index 编号的字幕条目。请逐条校对，只指出确实存在的错误，不要做风格润色，也不要改写没有问题的条目。

【检查范围】
- spelling：拼写错误、错别字；
- grammar：语法错误；
- punctuation：标点缺失、误用或中英文标点混用；
- casing：大小写错误；
- other：其他明确错误（例如数字、专有名词不一致）。

【硬性规则】
1. 只输出一个 JSON 对象，不要输出 Markdown 代码块、解释或任何多余文字。
2. 结构严格为：
   {"suggestions": [{"cue_index": 1, "category": "spelling", "after": "修正后的整条字幕", "reason": "简短原因"}]}
3. category 只能是 spelling / grammar / punctuation / casing / other 之一。
4. cue_index 必须使用用户给出的原始编号；没有问题的条目不要出现在结果里；全部正确时返回 {"suggestions": []}。
5. after 填该条字幕修正后的完整文本，只改动有问题的地方。
6. 必须原样保留原文的换行符 \n（JSON 字符串中写为 \n）和 {\anN} 位置标签，不得删除、移动或改写标签。
7. 不要新增、删除或合并字幕条目。"#;

/// 构造本批次的 User Prompt；字幕以 JSON 数组传入，避免转义歧义。
pub fn build_user_prompt(cues: &[SubtitleCueDto], language: Option<&str>) -> String {
    let items: Vec<serde_json::Value> = cues
        .iter()
        .enumerate()
        .map(|(position, cue)| {
            serde_json::json!({
                "cue_index": if cue.index > 0 { cue.index } else { position + 1 },
                "text": cue.text,
            })
        })
        .collect();
    let payload = serde_json::to_string(&items).unwrap_or_else(|_| "[]".into());
    let mut prompt = format!("本批共 {} 条字幕，请校对并返回 JSON。", cues.len());
    if let Some(language) = language.map(str::trim).filter(|value| !value.is_empty()) {
        prompt.push_str(&format!("\n目标语言：{language}。"));
    }
    prompt.push_str("\n字幕数据：\n");
    prompt.push_str(&payload);
    prompt
}

#[derive(Debug, Deserialize)]
struct ReviewEnvelope {
    #[serde(default)]
    suggestions: Vec<RawSuggestion>,
}

#[derive(Debug, Deserialize)]
struct RawSuggestion {
    cue_index: usize,
    #[serde(default)]
    category: Option<ReviewCategory>,
    #[serde(default)]
    after: String,
    #[serde(default)]
    reason: Option<String>,
}

/// 截取首个 `{` 到最后一个 `}`，容忍模型附加前后说明文字。
fn extract_json_object(raw: &str) -> Option<&str> {
    let trimmed = ocr_core::vlm::strip_code_fence(raw);
    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    (end > start).then(|| &trimmed[start..=end])
}

/// 解析模型返回的审阅 JSON，并补齐 `before` / `id`。
///
/// 未知 `cue_index`（不在本批范围内）的条目会被丢弃，避免把越界建议写回前端。
pub fn parse_review_response(
    raw: &str,
    cues: &[SubtitleCueDto],
    review_id: &str,
    batch_index: usize,
) -> Result<Vec<ReviewSuggestionDto>, String> {
    let json = extract_json_object(raw).ok_or_else(|| "模型输出中没有 JSON 对象".to_string())?;
    let envelope: ReviewEnvelope =
        serde_json::from_str(json).map_err(|err| format!("审阅 JSON 解析失败：{err}"))?;

    let mut by_index: std::collections::HashMap<usize, (usize, &str)> =
        std::collections::HashMap::new();
    for (position, cue) in cues.iter().enumerate() {
        let key = if cue.index > 0 {
            cue.index
        } else {
            position + 1
        };
        by_index.insert(key, (key, cue.text.as_str()));
    }

    let mut out = Vec::new();
    for (position, suggestion) in envelope.suggestions.into_iter().enumerate() {
        let matched = by_index
            .get(&suggestion.cue_index)
            .copied()
            // 模型偶尔会返回批次内相对编号，作为兜底，同时写回真实的 cue.index。
            .or_else(|| {
                if suggestion.cue_index >= 1 && suggestion.cue_index <= cues.len() {
                    let cue = &cues[suggestion.cue_index - 1];
                    let real_index = if cue.index > 0 {
                        cue.index
                    } else {
                        suggestion.cue_index
                    };
                    Some((real_index, cue.text.as_str()))
                } else {
                    None
                }
            });
        let Some((cue_index, before)) = matched else {
            continue;
        };
        let reason = suggestion
            .reason
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        out.push(ReviewSuggestionDto {
            id: format!("{review_id}-{batch_index}-{position}"),
            cue_index,
            category: suggestion.category.unwrap_or(ReviewCategory::Other),
            before: before.to_string(),
            after: suggestion.after,
            reason,
        });
    }
    Ok(out)
}

/// 批次规划：缺省返回全部 0-based 批次；传入时排序去重并校验范围。
pub fn plan_batch_indices(
    total_batches: usize,
    requested: Option<&[usize]>,
) -> Result<Vec<usize>, String> {
    let Some(requested) = requested else {
        return Ok((0..total_batches).collect());
    };
    let mut indices = requested.to_vec();
    indices.sort_unstable();
    indices.dedup();
    if let Some(invalid) = indices.iter().find(|index| **index >= total_batches) {
        return Err(format!(
            "批次索引 {invalid} 越界（共 {total_batches} 批，索引从 0 开始）"
        ));
    }
    Ok(indices)
}

/// 某批次在完整字幕数组中的下标范围。
pub fn batch_range(batch_index: usize, batch_size: usize, cue_count: usize) -> Range<usize> {
    let batch_size = batch_size.max(1);
    let start = (batch_index * batch_size).min(cue_count);
    let end = (start + batch_size).min(cue_count);
    start..end
}

/// 总批次数；空字幕返回 0。
pub fn total_batches(cue_count: usize, batch_size: usize) -> usize {
    if cue_count == 0 {
        0
    } else {
        cue_count.div_ceil(batch_size.max(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cue(index: usize, text: &str) -> SubtitleCueDto {
        SubtitleCueDto {
            index,
            start_ms: 0,
            end_ms: 1_000,
            text: text.into(),
        }
    }

    #[test]
    fn prompt_contains_strict_contract_and_original_indices() {
        let cues = vec![cue(21, "第一行\n第二行"), cue(22, "{\\an8}Hello")];
        let prompt = build_user_prompt(&cues, Some("English"));
        assert!(prompt.contains("\"cue_index\":21"));
        assert!(prompt.contains("\"cue_index\":22"));
        assert!(prompt.contains("目标语言：English"));
        assert!(REVIEW_SYSTEM_PROMPT.contains("\"suggestions\""));
        assert!(REVIEW_SYSTEM_PROMPT.contains("spelling / grammar / punctuation / casing / other"));
        assert!(REVIEW_SYSTEM_PROMPT.contains("\\n"));
        assert!(REVIEW_SYSTEM_PROMPT.contains("{\\anN}"));
    }

    #[test]
    fn parses_fenced_json_and_resolves_before_text() {
        let cues = vec![cue(21, "I has a apple."), cue(22, "第二行")];
        let raw = r#"```json
{"suggestions":[{"cue_index":21,"category":"grammar","after":"I have an apple.","reason":"主谓一致"}]}
```"#;
        let suggestions = parse_review_response(raw, &cues, "review-1", 3).unwrap();
        assert_eq!(suggestions.len(), 1);
        assert_eq!(suggestions[0].id, "review-1-3-0");
        assert_eq!(suggestions[0].cue_index, 21);
        assert_eq!(suggestions[0].category, ReviewCategory::Grammar);
        assert_eq!(suggestions[0].before, "I has a apple.");
        assert_eq!(suggestions[0].after, "I have an apple.");
        assert_eq!(suggestions[0].reason.as_deref(), Some("主谓一致"));
    }

    #[test]
    fn category_aliases_and_unknown_values_are_tolerated() {
        let cues = vec![cue(1, "teh")];
        let raw = r#"{"suggestions":[
            {"cue_index":1,"category":"Typo","after":"the","reason":"拼写"},
            {"cue_index":1,"category":"weird","after":"the"}
        ]}"#;
        let suggestions = parse_review_response(raw, &cues, "r", 0).unwrap();
        assert_eq!(suggestions[0].category, ReviewCategory::Spelling);
        assert_eq!(suggestions[1].category, ReviewCategory::Other);
        assert!(suggestions[1].reason.is_none());
    }

    #[test]
    fn unknown_cue_index_is_dropped_and_relative_index_maps_to_real_cue_index() {
        let cues = vec![cue(41, "first"), cue(42, "second")];
        let raw = r#"{"suggestions":[
            {"cue_index":999,"category":"other","after":"x"},
            {"cue_index":2,"category":"other","after":"second!"}
        ]}"#;
        let suggestions = parse_review_response(raw, &cues, "r", 2).unwrap();
        assert_eq!(suggestions.len(), 1);
        assert_eq!(suggestions[0].cue_index, 42);
        assert_eq!(suggestions[0].before, "second");
    }

    #[test]
    fn malformed_or_missing_json_returns_error() {
        let cues = vec![cue(1, "hi")];
        assert!(parse_review_response("not json", &cues, "r", 0).is_err());
        assert!(parse_review_response("{bad}", &cues, "r", 0).is_err());
        let empty = parse_review_response("{\"suggestions\":[]}", &cues, "r", 0).unwrap();
        assert!(empty.is_empty());
    }

    #[test]
    fn batch_planning_sorts_dedups_and_validates() {
        assert_eq!(plan_batch_indices(3, None).unwrap(), vec![0, 1, 2]);
        assert_eq!(plan_batch_indices(5, Some(&[3, 1, 3])).unwrap(), vec![1, 3]);
        assert!(plan_batch_indices(3, Some(&[3])).is_err());
        assert!(plan_batch_indices(0, Some(&[0])).is_err());
        assert_eq!(total_batches(0, 20), 0);
        assert_eq!(total_batches(41, 20), 3);
        assert_eq!(batch_range(2, 20, 41), 40..41);
        assert_eq!(batch_range(9, 20, 41), 41..41);
    }
}
