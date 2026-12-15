import { describe, expect, it } from "vitest";

import {
  convertCuesToSimplified,
  convertTextToSimplified,
} from "./traditionalToSimplified";

describe("traditionalToSimplified", () => {
  it("将常见繁体与异体字转为大陆规范简体", () => {
    expect(convertTextToSimplified("遠在首爾")).toBe("远在首尔");
    expect(convertTextToSimplified("美麗動人")).toBe("美丽动人");
    expect(convertTextToSimplified("韓國女性富豪")).toBe("韩国女性富豪");
    expect(convertTextToSimplified("我們惠娜大小姐誕生")).toBe("我们惠娜大小姐诞生");
    expect(convertTextToSimplified("麼裡裏爲為")).toBe("么里里为为");
  });

  it("跳过 ASS 与 HTML 样式标签，只转换字幕正文", () => {
    expect(convertTextToSimplified("{\\an8}<i>我們</i>")).toBe("{\\an8}<i>我们</i>");
    expect(convertTextToSimplified("{\\pos(10,20)}美麗\n動人")).toBe(
      "{\\pos(10,20)}美丽\n动人",
    );
  });

  it("保留韩文、英文与日文原文及标点空格", () => {
    const text = "首爾 Seoul 서울! 日本語のテスト";
    // 该行正文含假名，按行保护视为日文原文整行保留。
    expect(convertTextToSimplified(text)).toBe("首爾 Seoul 서울! 日本語のテスト");
    expect(convertTextToSimplified("首爾 Seoul 서울!")).toBe("首尔 Seoul 서울!");
  });

  it("按行保护日文：含假名的行内汉字与样式标签原样保留", () => {
    expect(convertTextToSimplified("東京 大學の學生")).toBe("東京 大學の學生");
    expect(convertTextToSimplified("東<i>京へ</i>")).toBe("東<i>京へ</i>");
    expect(convertTextToSimplified("ﾃｽﾄ 漢字")).toBe("ﾃｽﾄ 漢字");
  });

  it("多行双语字幕只转换不含假名的中文行", () => {
    const text = "我們韓國女性富豪\n日本語のテスト 東京大學";
    expect(convertTextToSimplified(text)).toBe(
      "我们韩国女性富豪\n日本語のテスト 東京大學",
    );
    expect(convertTextToSimplified("{\\an8}美麗\n東<i>京へ</i>")).toBe(
      "{\\an8}美丽\n東<i>京へ</i>",
    );
  });

  it("纯简体文本保持不变且幂等", () => {
    const cues = [
      { index: 1, text: "我们已经是简体字幕" },
      { index: 2, text: "{\\an8}<i>Hello 世界</i>" },
    ];
    expect(convertTextToSimplified("我们已经是简体字幕")).toBe("我们已经是简体字幕");
    const result = convertCuesToSimplified(cues);
    expect(result.changedCount).toBe(0);
    expect(result.cues).toBe(cues);
  });

  it("批量转换只更新发生变化的条目并统计数量", () => {
    const cues = [
      { index: 1, text: "{\\an8}<i>我們</i>" },
      { index: 2, text: "Hello world" },
      { index: 3, text: "韓國女性富豪" },
    ];
    const result = convertCuesToSimplified(cues);
    expect(result.changedCount).toBe(2);
    expect(result.cues.map((cue) => cue.text)).toEqual([
      "{\\an8}<i>我们</i>",
      "Hello world",
      "韩国女性富豪",
    ]);
    expect(result.cues[1]).toBe(cues[1]);
    expect(cues[0].text).toBe("{\\an8}<i>我們</i>");
  });
});
