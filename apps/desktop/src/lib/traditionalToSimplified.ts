import OpenCC from "opencc-js/t2cn";

type Converter = (text: string) => string;

let converter: Converter | null = null;

/** 单例懒初始化 OpenCC 繁体→简体转换器。 */
function getConverter(): Converter {
  if (!converter) {
    converter = OpenCC.Converter({ from: "t", to: "cn" }) as Converter;
  }
  return converter;
}

/** 匹配 ASS 样式覆盖标签 `{...}` 与 HTML 样式标签 `<...>`（分隔符保留在切分结果中）。 */
const STYLE_TAG_PATTERN = /(\{[^{}]*\}|<[^<>]*>)/g;

/** 含平假名 / 片假名 / 半角片假名的行视为日文原文，整行保留避免汉字被误转。 */
const JAPANESE_KANA_PATTERN =
  /[\u3040-\u309f\u30a0-\u30ff\u31f0-\u31ff\uff66-\uff9f]/;

/**
 * 将字幕文本中的繁体中文转为大陆规范简体。
 * 按行保护日文原文；转换时跳过 ASS / HTML 样式标签，保留换行、空格、标点与外语原文。
 */
export function convertTextToSimplified(text: string): string {
  if (!text) return text;
  const convert = getConverter();
  return text
    .split("\n")
    .map((line) => {
      const body = line.replace(STYLE_TAG_PATTERN, "");
      if (JAPANESE_KANA_PATTERN.test(body)) return line;
      return line
        .split(STYLE_TAG_PATTERN)
        .map((segment, index) => {
          // split 带捕获组时，奇数位是标签本身，原样保留。
          if (index % 2 === 1) return segment;
          return convert(segment);
        })
        .join("");
    })
    .join("\n");
}

/** 批量转换字幕条目，仅替换文本确实发生变化的条目并统计条数。 */
export function convertCuesToSimplified<T extends { text: string }>(
  cues: T[],
): { cues: T[]; changedCount: number } {
  let changedCount = 0;
  const next = cues.map((cue) => {
    const text = convertTextToSimplified(cue.text);
    if (text === cue.text) return cue;
    changedCount += 1;
    return { ...cue, text };
  });
  return {
    cues: changedCount > 0 ? next : cues,
    changedCount,
  };
}
