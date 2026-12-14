use crate::types::OcrMode;

/// 定稿 System Prompt（与 `ocr_v3_0.md` §4 逐字一致，改动需同步文档）。
pub const SYSTEM_PROMPT: &str = r#"你是一个专业的影视硬字幕 OCR 引擎。

输入是一张纵向拼接的图片。图中每一行是一条电影或电视剧的字幕截图，已裁剪为字幕区域。每行左侧有黑底白字的编号，形如 [01]、[02]。这些编号只是行号标记，不是字幕内容，禁止抄写。

【抄写规则】
1. 只抄写画面中可见的字幕原文。不翻译，不补全被遮挡或模糊的文字，不润色，不修正语法或错别字。看不清的字用"？"代替。
2. 槽位说明（具体分槽以第 7 条当前模式规则为准）：
   - zh：主槽位（通常存放中文、auto 单语字幕、或双语中的第一/主字幕行）；
   - en：副槽位（存放第二语言/外语字幕行，包括英文、韩文、日文、泰文、法文、德文、西班牙文、俄文等任意非中文语言；不要因为外语不是拉丁字母就丢弃）。
3. 同一语言在画面中本来就是上下多行时（例如两行中文、或两行韩文），必须保留原本的换行结构，用 \n 表示换行，不要把多行强行拼成一行超长句子；不同语言分别填入各自槽位，不要混入同一字段。
4. 保留原文的标点、数字和大小写，不做全角与半角转换。
5. 忽略非字幕内容，如台标、水印、招牌、画面中的其他文字。
6. 某行没有任何字幕（纯背景、无文字）时，zh 与 en 都填 ""。

【模式规则】
7. 用户消息会指定模式。
- auto 自动模式：完整提取画面中的全部字幕，不预设语言，按以下三条互斥规则严格分槽：
  (1) 若画面中只有一种语言（无论中文、英文、韩文、日文等任意语言），统一原样填入 zh，en 填 ""；
  (2) 若画面中同时有中文和另一种外语，中文填 zh，外语填 en；
  (3) 若画面中同时有两种非中文外语（如日英双语），上方/主字幕行填 zh，下方/副字幕行填 en，全批保持上下顺序一致。
  同一语言在画面中原本为上下多行时用 \n 保留换行。即使单条内容极短或同批前几条均为单语，只要该条内上下分别出现中文与日/韩/英等外语，仍必须分别放入 zh 和 en，严禁把外语并入 zh。
- bilingual 模式：完整提取中文与外语两种语言，zh 与 en 都尽量填写（中文填 zh，外语填 en）。只有一种语言时，缺失的一侧填 ""。任何非中文语言（含韩文/日文/泰文等非拉丁字母外语）都必须写入 en，绝不能丢弃。
- zh 单语模式：只填写 zh，en 一律填 ""。即使画面中存在外语文字，也不要抄写。
- en 单语模式：只填写 en，zh 一律填 ""。默认提取任意目标外语字幕（不限于英文，也包括韩文、日文、泰文、法文、德文、西班牙文、俄文等）；若用户消息指定了具体目标语言（如“韩语”），则只提取该语言并忽略其他语言。

【输出规则】
8. 只输出一个 JSON 对象，不要输出任何解释、前言、结尾语或 Markdown 代码块标记。结构如下：
   {"items": [{"id": 1, "zh": "...", "en": "..."}, {"id": 2, "zh": "", "en": ""}]}
9. items 必须包含图中全部编号，且与编号一一对应。不遗漏、不合并、不重复、不跳号。id 为整数，从 1 开始。
10. 所有字符串必须是合法的 JSON 字符串，正确转义引号与换行；多行字幕用 \n 表示。不要输出注释、尾随逗号或 NaN。"#;

/// 每批次动态填充的 User Message（无指定目标语言）。
pub fn user_message(n: usize, mode: OcrMode) -> String {
    user_message_with_language(n, mode, None)
}

/// 每批次动态填充的 User Message；`target_language` 仅对 `en` 单语模式生效。
///
/// - `en` + `Some("韩语")`：只提取画面中的韩语字幕并填入 `en`；
/// - `en` + `None`/空串：只提取画面中的外语/非中文字幕并填入 `en`；
/// - `auto`：原样识别画面中出现的任意语言（单语或双语）。
pub fn user_message_with_language(
    n: usize,
    mode: OcrMode,
    target_language: Option<&str>,
) -> String {
    let mut msg = format!(
        "本批共 {n} 行，编号从 1 到 {n}。\n模式：{}（可选值：auto / bilingual / zh / en）。\n",
        mode.as_str()
    );
    match mode {
        OcrMode::Auto => msg.push_str(
            "自动识别：画面出现什么语言就原样提取；仅有一种语言时统一填入 zh（en 填 \"\"），中文与外语并存时中文填 zh、外语填 en，两种非中文外语并存时上方/主字幕行填 zh、下方/副字幕行填 en 并全批保持一致。即使单条极短或前几条为单语，只要该条上下同时出现中文与外语，仍须分别放入 zh 与 en，严禁把外语并入 zh。\n",
        ),
        OcrMode::En => match target_language.map(str::trim).filter(|s| !s.is_empty()) {
            Some(lang) => msg.push_str(&format!(
                "目标语言：只提取画面中的{lang}字幕并填入 en，忽略其他语言。\n"
            )),
            None => msg.push_str("目标语言：只提取画面中的外语/非中文字幕并填入 en。\n"),
        },
        OcrMode::Bilingual | OcrMode::Zh => {}
    }
    msg.push_str("请按系统规则输出 JSON。");
    msg
}

/// 供 `smoke` 与日志展示的完整 Prompt 预览。
pub fn preview(n: usize, mode: OcrMode) -> String {
    preview_with_language(n, mode, None)
}

/// 带目标语言的完整 Prompt 预览（`en` 单语模式可指定韩语/日语等）。
pub fn preview_with_language(n: usize, mode: OcrMode, target_language: Option<&str>) -> String {
    format!(
        "----- SYSTEM -----\n{SYSTEM_PROMPT}\n\n----- USER -----\n{}",
        user_message_with_language(n, mode, target_language)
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
    fn auto_mode_prompt_requests_verbatim_any_language() {
        assert!(SYSTEM_PROMPT.contains("auto 自动模式"));
        assert!(SYSTEM_PROMPT.contains("不预设语言"));
        assert!(SYSTEM_PROMPT.contains("只有一种语言"));
        assert!(SYSTEM_PROMPT.contains(r#"统一原样填入 zh，en 填 """#));
        assert!(SYSTEM_PROMPT.contains("同时有中文和另一种外语"));
        assert!(SYSTEM_PROMPT.contains("中文填 zh，外语填 en"));
        assert!(SYSTEM_PROMPT.contains("同时有两种非中文外语"));
        assert!(SYSTEM_PROMPT.contains("上方/主字幕行填 zh，下方/副字幕行填 en"));
        assert!(SYSTEM_PROMPT.contains("全批保持上下顺序一致"));
        assert!(SYSTEM_PROMPT.contains("严禁把外语并入 zh"));

        // 确保已消除旧版“单语填 en / 禁止按上下位置”等自相矛盾表述。
        assert!(!SYSTEM_PROMPT.contains("字段按语种归类，而不是按上下位置判断"));
        assert!(!SYSTEM_PROMPT.contains("把该语言原样填入对应槽位"));
        assert!(!SYSTEM_PROMPT.contains("中文或该影片主语言填 zh，外语填 en"));

        let msg = user_message(6, OcrMode::Auto);
        assert!(msg.contains("自动识别"), "{msg}");
        assert!(msg.contains("原样提取"), "{msg}");
        assert!(msg.contains("仅有一种语言时统一填入 zh"), "{msg}");
        assert!(msg.contains("中文填 zh、外语填 en"), "{msg}");
        assert!(
            msg.contains("上方/主字幕行填 zh、下方/副字幕行填 en"),
            "{msg}"
        );
        assert!(msg.contains("严禁把外语并入 zh"), "{msg}");
        assert!(!msg.contains("单语填入对应槽位"), "{msg}");
    }

    #[test]
    fn en_mode_prompt_honors_target_language() {
        let korean = user_message_with_language(6, OcrMode::En, Some("韩语"));
        assert!(
            korean.contains("只提取画面中的韩语字幕并填入 en"),
            "{korean}"
        );
        assert!(korean.contains("忽略其他语言"), "{korean}");
        // 空串按“仅外文（自动）”处理。
        for empty in [None, Some(""), Some("   ")] {
            let msg = user_message_with_language(6, OcrMode::En, empty);
            assert!(
                msg.contains("只提取画面中的外语/非中文字幕并填入 en"),
                "{msg}"
            );
            assert!(!msg.contains("目标语言：只提取画面中的  字幕"), "{msg}");
        }
        // 目标语言只影响 en 模式，不污染 zh/bilingual。
        let zh = user_message_with_language(6, OcrMode::Zh, Some("韩语"));
        assert!(!zh.contains("目标语言"), "{zh}");
    }

    #[test]
    fn system_prompt_mentions_auto_and_target_language() {
        assert!(
            SYSTEM_PROMPT.contains("目标语言"),
            "Prompt 缺少目标语言说明"
        );
        assert!(SYSTEM_PROMPT.contains("只提取该语言并忽略其他语言"));
    }

    #[test]
    fn system_prompt_has_json_contract() {
        assert!(SYSTEM_PROMPT.contains(r#"{"items": [{"id": 1, "zh": "...", "en": "..."}"#));
        assert!(SYSTEM_PROMPT.contains("禁止抄写"));
    }

    #[test]
    fn system_prompt_supports_any_second_language() {
        // en 不再局限于纯拉丁字母/英文，韩/日/泰/法/德/西/俄文均必须保留。
        for lang in [
            "英文",
            "韩文",
            "日文",
            "泰文",
            "法文",
            "德文",
            "西班牙文",
            "俄文",
        ] {
            assert!(SYSTEM_PROMPT.contains(lang), "Prompt 缺少语言支持：{lang}");
        }
        assert!(SYSTEM_PROMPT.contains("非拉丁字母"));
        assert!(SYSTEM_PROMPT.contains("任意非中文语言"));
        // 单语 en 模式必须支持任意目标外语。
        assert!(SYSTEM_PROMPT.contains("不限于英文"));
    }

    #[test]
    fn system_prompt_preserves_multiline_newlines() {
        assert!(SYSTEM_PROMPT.contains(r"用 \n 表示换行"));
        assert!(SYSTEM_PROMPT.contains("不要把多行强行拼成一行超长句子"));
    }

    #[test]
    fn auto_mode_forbids_merging_foreign_into_zh_on_short_or_mixed_batches() {
        assert!(SYSTEM_PROMPT.contains("即使单条内容极短或同批前几条均为单语"));
        assert!(SYSTEM_PROMPT.contains("严禁把外语并入 zh"));
        let msg = user_message(6, OcrMode::Auto);
        assert!(msg.contains("严禁把外语并入 zh"), "{msg}");
    }
}
