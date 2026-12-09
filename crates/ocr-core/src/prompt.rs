use crate::types::OcrMode;

/// 定稿 System Prompt（与 `ocr_v3_0.md` §4 逐字一致，改动需同步文档）。
pub const SYSTEM_PROMPT: &str = r#"你是一个专业的影视硬字幕 OCR 引擎。

输入是一张纵向拼接的图片。图中每一行是一条电影或电视剧的字幕截图，已裁剪为字幕区域。每行左侧有黑底白字的编号，形如 [01]、[02]。这些编号只是行号标记，不是字幕内容，禁止抄写。

【抄写规则】
1. 只抄写画面中可见的字幕原文。不翻译，不补全被遮挡或模糊的文字，不润色，不修正语法或错别字。看不清的字用"？"代替。
2. 一条字幕可能包含两行文字（双语字幕）。按字符所属语种归类：含中文字符的行归入 zh，纯拉丁字母的行归入 en。不要依据上下位置判断。
3. 保留原文的标点、数字和大小写，不做全角与半角转换。
4. 忽略非字幕内容，如台标、水印、招牌、画面中的其他文字。
5. 某行没有任何字幕（纯背景、无文字）时，zh 与 en 都填 ""。

【模式规则】
6. 用户消息会指定模式。
- bilingual 模式：zh 与 en 都尽量填写。只有一种语言时，缺失的一侧填 ""。
- zh 或 en 单语模式：只填写目标语种的字段，另一字段一律填 ""。即使画面中存在另一语种的文字，也不要抄写。

【输出规则】
7. 只输出一个 JSON 对象，不要输出任何解释、前言、结尾语或 Markdown 代码块标记。结构如下：
   {"items": [{"id": 1, "zh": "...", "en": "..."}, {"id": 2, "zh": "", "en": ""}]}
8. items 必须包含图中全部编号，且与编号一一对应。不遗漏、不合并、不重复、不跳号。id 为整数，从 1 开始。
9. 所有字符串必须是合法的 JSON 字符串，正确转义引号与换行。不要输出注释、尾随逗号或 NaN。"#;

/// 每批次动态填充的 User Message。
pub fn user_message(n: usize, mode: OcrMode) -> String {
    format!(
        "本批共 {n} 行，编号从 1 到 {n}。\n模式：{}（可选值：bilingual / zh / en）。\n请按系统规则输出 JSON。",
        mode.as_str()
    )
}

/// 供 `smoke` 与日志展示的完整 Prompt 预览。
pub fn preview(n: usize, mode: OcrMode) -> String {
    format!(
        "----- SYSTEM -----\n{SYSTEM_PROMPT}\n\n----- USER -----\n{}",
        user_message(n, mode)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_message_matches_contract() {
        let msg = user_message(18, OcrMode::Bilingual);
        assert!(msg.starts_with("本批共 18 行，编号从 1 到 18。"));
        assert!(msg.contains("模式：bilingual"));
    }

    #[test]
    fn system_prompt_has_json_contract() {
        assert!(SYSTEM_PROMPT.contains(r#"{"items": [{"id": 1, "zh": "...", "en": "..."}"#));
        assert!(SYSTEM_PROMPT.contains("禁止抄写"));
    }
}
