use crate::types::OcrMode;

/// 定稿 System Prompt（与 `ocr_v3_0.md` §4 逐字一致，改动需同步文档）。
pub const SYSTEM_PROMPT: &str = r#"你是一个专业的影视硬字幕 OCR 引擎。

输入是一张纵向拼接的图片。图中每一行是一条电影或电视剧的字幕截图，已裁剪为字幕区域。每行左右两侧均有相同的黑底白字行号标记，形如左侧 [01]、右侧 [01]，两侧编号对应同一行。这些编号只是行号标记，不是字幕内容，禁止抄写。相邻行之间由醒目的黑黄黑横带严格分隔，严禁跨越黑黄黑分隔带把相邻两格的字幕合并到同一条。

【抄写规则】
1. 只抄写画面中可见的字幕原文。不翻译，不补全被遮挡或模糊的文字，不润色，不修正语法或错别字。看不清的字用"？"代替。
2. 槽位说明（具体分槽以第 7 条当前模式规则为准）：
   - zh：主槽位（通常存放中文、auto 单语字幕、或双语中的第一/主字幕行）；
   - en：副槽位（存放第二语言/外语字幕行，包括英文、韩文、日文、泰文、法文、德文、西班牙文、俄文等任意非中文语言；不要因为外语不是拉丁字母就丢弃）。
3. 同一语言在画面中本来就是上下多行时（例如两行中文、或两行韩文），必须保留原本的换行结构，用 \n 表示换行，不要把多行强行拼成一行超长句子；不同语言分别填入各自槽位，不要混入同一字段。\n 仅用于同一个 [NN] 格子内部画面本身原本就分上下多行显示的同一语言字幕，严禁把相邻 [NN] 格子的字幕用 \n 合并到同一条。
4. 保留原文的标点、数字和大小写，不做全角与半角转换。
5. 仅提取叠加在画面上的影视后期字幕（相对统一的字号、水平排版或描边/阴影特征仅作辅助判断线索，不得据此排除艺术字、手写体等异形字体的真实字幕）；严禁识别人物衣服印花、水平招牌、路牌、手机/电脑屏幕、书籍等画面内自然场景或道具文字，同时忽略台标、水印等非字幕内容。若某格仅有场景/道具文字而无后期字幕，则按第 6 条 zh 与 en 均填 ""。
6. 对应 [NN] 格子没有当前模式及目标语言应提取的字幕时，zh 与 en 都填 ""。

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
9. items 必须包含图中全部编号，且与编号一一对应。不遗漏、不合并、不重复、不跳号。严禁整批字幕上下错位（例如把上一格字幕写到下一格 id）；也严禁为了凑齐编号条数而在末尾或中间强行填入 ""，只有当对应 [NN] 格子没有当前模式及目标语言应提取的字幕时，zh 与 en 才都填 ""。id 为整数，从 1 开始。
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
    msg.push_str("严禁识别衣服印花、招牌、路牌、屏幕/书本等自然场景或道具文字，仅有场景文字时 zh 与 en 均填 \"\"。\n");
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

    #[test]
    fn system_prompt_rejects_scene_and_prop_text() {
        assert!(SYSTEM_PROMPT.contains("仅提取叠加在画面上的影视后期字幕"));
        assert!(SYSTEM_PROMPT.contains("相对统一的字号、水平排版或描边/阴影特征"));
        assert!(SYSTEM_PROMPT.contains("仅作辅助判断线索"));
        assert!(SYSTEM_PROMPT.contains("异形字体的真实字幕"));
        assert!(SYSTEM_PROMPT.contains("严禁识别人物衣服印花"));
        assert!(SYSTEM_PROMPT.contains("水平招牌"));
        assert!(SYSTEM_PROMPT.contains("招牌、路牌、手机/电脑屏幕、书籍"));
        assert!(SYSTEM_PROMPT.contains("画面内自然场景或道具文字"));
        assert!(SYSTEM_PROMPT.contains("若某格仅有场景/道具文字而无后期字幕"));
        assert!(SYSTEM_PROMPT.contains(r#"zh 与 en 均填 """#));
    }

    #[test]
    fn user_message_rejects_scene_and_prop_text() {
        let expected = "严禁识别衣服印花、招牌、路牌、屏幕/书本等自然场景或道具文字，仅有场景文字时 zh 与 en 均填 \"\"。";
        for mode in [OcrMode::Auto, OcrMode::Bilingual, OcrMode::Zh, OcrMode::En] {
            let msg = user_message_with_language(6, mode, None);
            assert!(msg.contains(expected), "{mode:?}: {msg}");
            let reject_pos = msg.find(expected).expect("拒识强化句应存在");
            let output_pos = msg.find("请按系统规则输出 JSON。").expect("输出指令应存在");
            assert!(
                reject_pos < output_pos,
                "{mode:?}: 拒识强化应位于输出指令之前"
            );
        }
        let en_targeted = user_message_with_language(6, OcrMode::En, Some("韩语"));
        assert!(en_targeted.contains(expected), "{en_targeted}");
    }

    #[test]
    fn system_prompt_guards_against_row_shift_and_cross_cell_merge() {
        assert!(SYSTEM_PROMPT.contains("左右两侧均有相同的黑底白字行号标记"));
        assert!(SYSTEM_PROMPT.contains("两侧编号对应同一行"));
        assert!(SYSTEM_PROMPT.contains("禁止抄写"));
        assert!(SYSTEM_PROMPT.contains("黑黄黑横带"));
        assert!(SYSTEM_PROMPT.contains("严格分隔"));
        assert!(SYSTEM_PROMPT.contains("严禁跨越黑黄黑分隔带把相邻两格的字幕合并到同一条"));
        assert!(SYSTEM_PROMPT.contains(r"\n 仅用于同一个 [NN] 格子内部"));
        assert!(SYSTEM_PROMPT.contains(r"严禁把相邻 [NN] 格子的字幕用 \n 合并到同一条"));
        assert!(SYSTEM_PROMPT.contains("严禁整批字幕上下错位"));
        assert!(SYSTEM_PROMPT.contains("严禁为了凑齐编号条数而在末尾或中间强行填入"));
        assert!(SYSTEM_PROMPT.contains("没有当前模式及目标语言应提取的字幕时，zh 与 en 都填 \"\""));
        assert!(!SYSTEM_PROMPT.contains("某行没有任何字幕"));
        assert!(!SYSTEM_PROMPT.contains("确实没有任何字幕"));
    }
}
