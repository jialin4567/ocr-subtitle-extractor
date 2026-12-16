//! 多语言词典管理与纯 Rust 拼写检查。
//!
//! 不依赖任何本地 C/C++ 系统库：`.dic` 解析、分词、编辑距离与候选排序全部为纯 Rust。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::dto::SpellcheckIssueDto;
use crate::proof_subtitle::BOM_CHAR;
use crate::state::is_portable_install;

/// 内置词典元数据（参考 Subtitle Edit 常用 Hunspell 词典）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuiltinDictionary {
    pub code: &'static str,
    pub name: &'static str,
    /// wooorm/dictionaries 仓库中的目录名。
    pub remote_dir: &'static str,
}

/// 内置词典列表；下载地址固定指向公开稳定的 GitHub raw 源。
pub const BUILTIN_DICTIONARIES: &[BuiltinDictionary] = &[
    BuiltinDictionary {
        code: "en_US",
        name: "英语（美国）",
        remote_dir: "en",
    },
    BuiltinDictionary {
        code: "en_GB",
        name: "英语（英国）",
        remote_dir: "en-GB",
    },
    BuiltinDictionary {
        code: "fr_FR",
        name: "法语",
        remote_dir: "fr",
    },
    BuiltinDictionary {
        code: "de_DE",
        name: "德语",
        remote_dir: "de",
    },
    BuiltinDictionary {
        code: "es_ES",
        name: "西班牙语",
        remote_dir: "es",
    },
    BuiltinDictionary {
        code: "it_IT",
        name: "意大利语",
        remote_dir: "it",
    },
    BuiltinDictionary {
        code: "pt_BR",
        name: "葡萄牙语（巴西）",
        remote_dir: "pt",
    },
    BuiltinDictionary {
        code: "ru_RU",
        name: "俄语",
        remote_dir: "ru",
    },
    BuiltinDictionary {
        code: "ko_KR",
        name: "韩语",
        remote_dir: "ko",
    },
];

/// 按语言代码查找内置词典（大小写不敏感）。
pub fn builtin_dictionary(code: &str) -> Option<&'static BuiltinDictionary> {
    BUILTIN_DICTIONARIES
        .iter()
        .find(|spec| spec.code.eq_ignore_ascii_case(code.trim()))
}

/// 词典单文件安全大小上限（20 MiB），防止异常响应导致 OOM。
pub const MAX_DICTIONARY_BYTES: usize = 20 * 1024 * 1024;

/// 词典下载地址。
pub fn download_url(spec: &BuiltinDictionary) -> String {
    format!(
        "https://raw.githubusercontent.com/wooorm/dictionaries/main/dictionaries/{}/index.dic",
        spec.remote_dir
    )
}

/// 词典安装目录：便携模式 `<exe_dir>/data/dictionaries`，否则应用数据目录下的 `dictionaries/`。
pub fn resolve_dictionary_dir(
    exe_dir: &Path,
    default_data_dir: &Path,
    allow_portable: bool,
) -> PathBuf {
    if allow_portable && is_portable_install(exe_dir) {
        exe_dir.join("data").join("dictionaries")
    } else {
        default_data_dir.join("dictionaries")
    }
}

/// `.dic` 首行声明的词数（Hunspell 格式）；首行非数字时返回 `None`。
pub fn declared_word_count(text: &str) -> Option<usize> {
    text.lines()
        .find(|line| !line.trim().is_empty())
        .map(|line| line.trim().trim_start_matches(BOM_CHAR))
        .and_then(|line| line.parse::<usize>().ok())
}

/// 解析后的词典：大小写不敏感查找表 + 首字母/长度桶。
#[derive(Debug, Clone, Default)]
pub struct DictionaryData {
    words: HashSet<String>,
    buckets: HashMap<(char, usize), Vec<String>>,
}

impl DictionaryData {
    /// 解析 `.dic`：跳过首行词数，按 `/` 取词干，忽略空行/注释。
    pub fn from_dic_bytes(bytes: &[u8]) -> Result<Self, &'static str> {
        if bytes.is_empty() {
            return Err("下载到的词典为空文件");
        }
        let text = std::str::from_utf8(bytes).map_err(|_| "下载到的词典不是 UTF-8 文本")?;
        let data = Self::from_dic_text(text);
        if data.word_count() == 0 {
            return Err("下载到的词典内容为空或格式无效");
        }
        Ok(data)
    }

    /// 解析 `.dic`：跳过首行词数，按 `/` 取词干，忽略空行/注释。
    pub fn from_dic_text(text: &str) -> Self {
        let mut data = Self::default();
        let mut first_content = true;
        for raw in text.lines() {
            let line = raw.trim_start_matches(BOM_CHAR).trim();
            if line.is_empty() {
                continue;
            }
            if first_content {
                first_content = false;
                if line.chars().all(|c| c.is_ascii_digit()) {
                    continue;
                }
            }
            if line.starts_with('#') {
                continue;
            }
            let stem = line.split('/').next().unwrap_or("").trim();
            if stem.is_empty() {
                continue;
            }
            data.insert(stem);
        }
        data
    }

    fn insert(&mut self, word: &str) {
        let lower = word.to_lowercase();
        if lower.is_empty() || !self.words.insert(lower.clone()) {
            return;
        }
        if let Some(first) = lower.chars().next() {
            let len = lower.chars().count();
            self.buckets.entry((first, len)).or_default().push(lower);
        }
    }

    pub fn word_count(&self) -> usize {
        self.words.len()
    }

    pub fn contains(&self, word: &str) -> bool {
        self.words.contains(&word.to_lowercase())
    }

    /// 返回最多 `limit` 个编辑距离 ≤ 2 的候选词（先按首字母+长度桶剪枝）。
    pub fn suggest(&self, word: &str, limit: usize) -> Vec<String> {
        let lower = word.to_lowercase();
        let Some(first) = lower.chars().next() else {
            return Vec::new();
        };
        let len = lower.chars().count();
        let min_len = len.saturating_sub(2);
        let max_len = len + 2;
        let mut candidates: Vec<(usize, String)> = Vec::new();
        for candidate_len in min_len..=max_len {
            let Some(bucket) = self.buckets.get(&(first, candidate_len)) else {
                continue;
            };
            for candidate in bucket {
                if candidate == &lower {
                    continue;
                }
                if let Some(distance) = bounded_levenshtein(&lower, candidate, 2) {
                    candidates.push((distance, restore_case(word, candidate)));
                }
            }
        }
        candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        candidates.dedup_by(|a, b| a.1 == b.1);
        candidates
            .into_iter()
            .take(limit)
            .map(|(_, candidate)| candidate)
            .collect()
    }
}

/// 尽量保留输入词的大小写风格（首字母大写 / 全大写）。
fn restore_case(input: &str, candidate: &str) -> String {
    let has_upper = input.chars().any(char::is_uppercase);
    if !has_upper {
        return candidate.to_string();
    }
    let all_upper = !input.chars().any(char::is_lowercase);
    if all_upper {
        return candidate.to_uppercase();
    }
    let mut chars = candidate.chars();
    match chars.next() {
        Some(first) => {
            let mut out: String = first.to_uppercase().collect();
            out.push_str(chars.as_str());
            out
        }
        None => String::new(),
    }
}

/// 有界 Levenshtein：长度差或行最小值超过阈值时提前返回 `None`。
pub fn bounded_levenshtein(a: &str, b: &str, max_distance: usize) -> Option<usize> {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.len().abs_diff(b.len()) > max_distance {
        return None;
    }
    // 剪掉公共前缀/后缀，显著加快同词根比较。
    let mut start = 0usize;
    while start < a.len() && start < b.len() && a[start] == b[start] {
        start += 1;
    }
    let mut a_end = a.len();
    let mut b_end = b.len();
    while a_end > start && b_end > start && a[a_end - 1] == b[b_end - 1] {
        a_end -= 1;
        b_end -= 1;
    }
    let a = &a[start..a_end];
    let b = &b[start..b_end];
    if a.len().abs_diff(b.len()) > max_distance {
        return None;
    }
    if a.is_empty() {
        return (b.len() <= max_distance).then_some(b.len());
    }
    if b.is_empty() {
        return (a.len() <= max_distance).then_some(a.len());
    }

    let mut previous: Vec<usize> = (0..=b.len()).collect();
    let mut current = vec![0usize; b.len() + 1];
    for (i, a_char) in a.iter().enumerate() {
        current[0] = i + 1;
        let mut row_min = current[0];
        for (j, b_char) in b.iter().enumerate() {
            let cost = usize::from(a_char != b_char);
            current[j + 1] = (previous[j + 1] + 1)
                .min(current[j] + 1)
                .min(previous[j] + cost);
            row_min = row_min.min(current[j + 1]);
        }
        if row_min > max_distance {
            return None;
        }
        std::mem::swap(&mut previous, &mut current);
    }
    let distance = previous[b.len()];
    (distance <= max_distance).then_some(distance)
}

fn is_cjk_han(c: char) -> bool {
    matches!(
        c as u32,
        0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x20000..=0x2FA1F
    )
}

fn is_word_char(c: char) -> bool {
    c.is_alphabetic() && !is_cjk_han(c)
}

fn has_closing_tag_on_line(rest: &str, open: char, close: char) -> bool {
    for ch in rest.chars() {
        if ch == '\n' || ch == '\r' {
            return false;
        }
        if ch == open {
            return false;
        }
        if ch == close {
            return true;
        }
    }
    false
}

/// 提取待检查单词及其字符偏移（`end_char` 不含）。
///
/// 跳过同行闭合的 `{...}` / `<...>` 标签、反斜杠转义、数字与纯 CJK 汉字块；保留韩文/西里尔/拉丁词。
pub fn extract_words(text: &str) -> Vec<(String, usize, usize)> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut start_char = 0usize;
    let mut char_index = 0usize;
    let mut skip_until: Option<char> = None;
    let mut iter = text.char_indices().peekable();

    let flush =
        |current: &mut String, start_char: usize, tokens: &mut Vec<(String, usize, usize)>| {
            if current.is_empty() {
                return;
            }
            let end_char = start_char + current.chars().count();
            tokens.push((std::mem::take(current), start_char, end_char));
        };

    while let Some((byte_idx, ch)) = iter.next() {
        let current_index = char_index;
        char_index += 1;

        if let Some(close) = skip_until {
            if ch == close {
                skip_until = None;
            }
            continue;
        }
        match ch {
            '{' | '<' => {
                flush(&mut current, start_char, &mut tokens);
                let close = if ch == '{' { '}' } else { '>' };
                if has_closing_tag_on_line(&text[byte_idx + ch.len_utf8()..], ch, close) {
                    skip_until = Some(close);
                }
            }
            '\\' => {
                flush(&mut current, start_char, &mut tokens);
                // ASS 转义（如 `\N`）整体跳过。
                if iter.next().is_some() {
                    char_index += 1;
                }
            }
            '\'' | '’' if !current.is_empty() => {
                let next_is_word = iter.peek().is_some_and(|(_, next)| is_word_char(*next));
                if next_is_word {
                    current.push(ch);
                } else {
                    flush(&mut current, start_char, &mut tokens);
                }
            }
            _ if is_word_char(ch) => {
                if current.is_empty() {
                    start_char = current_index;
                }
                current.push(ch);
            }
            _ => {
                flush(&mut current, start_char, &mut tokens);
            }
        }
    }
    flush(&mut current, start_char, &mut tokens);
    tokens
}

/// 读取 `ignored_words.txt`（每行一词，大小写不敏感）。
pub fn load_ignored_words(path: &Path) -> HashSet<String> {
    let mut set = HashSet::new();
    let Ok(text) = std::fs::read_to_string(path) else {
        return set;
    };
    for line in text.lines() {
        let word = line.trim().trim_start_matches(BOM_CHAR);
        if word.is_empty() || word.starts_with('#') {
            continue;
        }
        set.insert(word.to_lowercase());
    }
    set
}

/// 追加一个忽略词；已存在（大小写不敏感）时返回 `Ok(false)`。
pub fn append_ignored_word(path: &Path, word: &str) -> std::io::Result<bool> {
    let word = word.trim();
    if word.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "忽略词不能为空",
        ));
    }
    if word.chars().any(char::is_whitespace) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "忽略词不能包含空白字符",
        ));
    }
    let existing = load_ignored_words(path);
    if existing.contains(&word.to_lowercase()) {
        return Ok(false);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let needs_newline = std::fs::read(path)
        .ok()
        .and_then(|bytes| bytes.last().copied())
        .is_some_and(|last| last != b'\n');
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    use std::io::Write;
    if needs_newline {
        file.write_all(b"\n")?;
    }
    file.write_all(word.as_bytes())?;
    file.write_all(b"\n")?;
    Ok(true)
}

/// 对一条字幕做拼写检查。
pub fn spellcheck_text(
    cue_index: usize,
    text: &str,
    dictionary: &DictionaryData,
    ignored: &HashSet<String>,
) -> Vec<SpellcheckIssueDto> {
    let mut issues = Vec::new();
    for (word, start_char, end_char) in extract_words(text) {
        let lower = word.to_lowercase();
        if lower.is_empty() || dictionary.contains(&lower) || ignored.contains(&lower) {
            continue;
        }
        let suggestions = dictionary.suggest(&word, 5);
        issues.push(SpellcheckIssueDto {
            cue_index,
            word,
            start_char,
            end_char,
            suggestions,
        });
    }
    issues
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ocr-proof-dict-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_dictionary() -> DictionaryData {
        DictionaryData::from_dic_text("5\nhello\nworld/S\nHELLO\nnaïve\n안녕하세요\n")
    }

    #[test]
    fn dic_parser_skips_count_and_flags_and_is_case_insensitive() {
        let dict = sample_dictionary();
        assert_eq!(dict.word_count(), 4);
        assert!(dict.contains("hello"));
        assert!(dict.contains("HeLLo"));
        assert!(dict.contains("world"));
        assert!(dict.contains("NAÏVE"));
        assert!(dict.contains("안녕하세요"));
        assert!(!dict.contains("hellos"));
    }

    #[test]
    fn declared_word_count_reads_first_number() {
        assert_eq!(declared_word_count("\u{feff}123\nword\n"), Some(123));
        assert_eq!(declared_word_count("hello\n"), None);
        assert_eq!(declared_word_count("  \n7\n"), Some(7));
    }

    #[test]
    fn levenshtein_is_bounded_and_handles_prefix_suffix() {
        assert_eq!(bounded_levenshtein("hello", "hello", 2), Some(0));
        assert_eq!(bounded_levenshtein("helo", "hello", 2), Some(1));
        assert_eq!(bounded_levenshtein("hxllo", "hello", 2), Some(1));
        assert_eq!(bounded_levenshtein("hello", "world", 2), None);
        assert_eq!(bounded_levenshtein("kitten", "sitting", 2), None);
        assert_eq!(bounded_levenshtein("", "ab", 2), Some(2));
    }

    #[test]
    fn suggestions_follow_length_and_first_letter_buckets() {
        let dict = sample_dictionary();
        assert_eq!(dict.suggest("helo", 5), vec!["hello".to_string()]);
        assert_eq!(dict.suggest("wrold", 5), vec!["world".to_string()]);
        // 首字母桶剪枝：完全不同首字母不返回候选。
        assert!(dict.suggest("xello", 5).is_empty());
        // 长度差 > 2 直接剪枝。
        assert!(dict.suggest("helloworld", 5).is_empty());
        assert!(dict.suggest("Helo", 5)[0].starts_with('H'));
    }

    #[test]
    fn word_extraction_skips_tags_numbers_and_cjk() {
        let words = extract_words("{\\an8}你好 hello 123 world!\n<i>안녕</i> naïve");
        let collected: Vec<&str> = words.iter().map(|(w, _, _)| w.as_str()).collect();
        assert_eq!(collected, vec!["hello", "world", "안녕", "naïve"]);
        // 字符偏移指向原文中的位置（`{\an8}` = 6 个字符）。
        let (_, start, end) = &words[0];
        assert_eq!((*start, *end), (9, 14));
    }

    #[test]
    fn word_extraction_does_not_get_stuck_on_unclosed_openers() {
        let words = extract_words("a < b word");
        let collected: Vec<&str> = words.iter().map(|(w, _, _)| w.as_str()).collect();
        assert_eq!(collected, vec!["a", "b", "word"]);

        let words = extract_words("price { 100 typo");
        let collected: Vec<&str> = words.iter().map(|(w, _, _)| w.as_str()).collect();
        assert_eq!(collected, vec!["price", "typo"]);

        // 换行后出现闭合符不应吞掉上一行与本行之间的文本；同种开符提前出现时同样视为普通分隔符。
        let words = extract_words("a < b\n<i>hello</i>");
        let collected: Vec<&str> = words.iter().map(|(w, _, _)| w.as_str()).collect();
        assert_eq!(collected, vec!["a", "b", "hello"]);

        let words = extract_words("{\\an8}a < b <i>hello</i> and { c {\\i1}world{\\i0}");
        let collected: Vec<&str> = words.iter().map(|(w, _, _)| w.as_str()).collect();
        assert_eq!(collected, vec!["a", "b", "hello", "and", "c", "world"]);
    }

    #[test]
    fn dic_bytes_validation_rejects_empty_invalid_utf8_and_empty_words() {
        assert!(DictionaryData::from_dic_bytes(b"").is_err());
        assert!(DictionaryData::from_dic_bytes(&[0xFF, 0xFE]).is_err());
        assert!(DictionaryData::from_dic_bytes(b"10\n# comment\n").is_err());
        let ok = DictionaryData::from_dic_bytes(b"1\nhello\n").unwrap();
        assert!(ok.contains("hello"));
    }

    #[test]
    fn spellcheck_reports_offsets_and_ignored_words() {
        let dict = sample_dictionary();
        let mut ignored = HashSet::new();
        ignored.insert("teh".to_string());
        let issues = spellcheck_text(3, "Helo world zzz", &dict, &ignored);
        assert_eq!(issues.len(), 2);
        assert_eq!(issues[0].cue_index, 3);
        assert_eq!(issues[0].word, "Helo");
        assert_eq!((issues[0].start_char, issues[0].end_char), (0, 4));
        assert_eq!(issues[0].suggestions[0], "Hello");
        assert_eq!(issues[1].word, "zzz");
        assert!(issues[1].suggestions.is_empty());

        let issues = spellcheck_text(1, "teh", &dict, &ignored);
        assert!(issues.is_empty());
    }

    #[test]
    fn ignored_words_append_is_idempotent() {
        let dir = temp_dir("ignored");
        let path = dir.join("ignored_words.txt");
        assert!(append_ignored_word(&path, "Foo").unwrap());
        assert!(!append_ignored_word(&path, "foo").unwrap());
        assert!(append_ignored_word(&path, "bar").unwrap());
        let set = load_ignored_words(&path);
        assert!(set.contains("foo"));
        assert!(set.contains("bar"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "Foo\nbar\n");
        assert!(append_ignored_word(&path, "  ").is_err());
        assert!(append_ignored_word(&path, "two words").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dictionary_dir_prefers_portable_when_enabled() {
        let root = temp_dir("portable");
        let exe = root.join("app");
        let data = root.join("appdata");
        std::fs::create_dir_all(&exe).unwrap();
        std::fs::write(exe.join(crate::state::PORTABLE_MARKER), b"").unwrap();
        assert_eq!(
            resolve_dictionary_dir(&exe, &data, true),
            exe.join("data").join("dictionaries")
        );
        assert_eq!(
            resolve_dictionary_dir(&exe, &data, false),
            data.join("dictionaries")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn builtin_catalog_has_required_languages_and_urls() {
        for code in [
            "en_US", "en_GB", "fr_FR", "de_DE", "es_ES", "it_IT", "pt_BR", "ru_RU", "ko_KR",
        ] {
            let spec = builtin_dictionary(code).unwrap_or_else(|| panic!("缺少 {code}"));
            assert!(download_url(spec).ends_with("/index.dic"));
        }
        assert_eq!(
            download_url(builtin_dictionary("en_GB").unwrap()),
            "https://raw.githubusercontent.com/wooorm/dictionaries/main/dictionaries/en-GB/index.dic"
        );
    }
}
