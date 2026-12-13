import { describe, expect, it } from "vitest";

import type { ApiSettings, RunSettings } from "../ipc/types";
import {
  firstMissingApiField,
  formatExtraBody,
  parseExtraBody,
  TARGET_LANGUAGES,
  targetLanguageLabel,
  validateApi,
  validateReviewSettings,
  validateRun,
} from "./settings";

const run: RunSettings = {
  fps: 2,
  dedup_mode: "iou",
  iou_threshold: 0.8,
  mad_threshold: 0.02,
  stitch_width: 1280,
  batch_size: 18,
  mode: "bilingual",
};

const api: ApiSettings = {
  base_url: "https://example.com/v1",
  api_key: "sk-test",
  model: "vlm",
  concurrency: 4,
  timeout_secs: 120,
  json_object: true,
  disable_thinking: true,
};

describe("设置即时校验", () => {
  it("默认值合法", () => {
    expect(validateRun(run)).toEqual({});
    expect(validateApi(api)).toEqual({});
    expect(firstMissingApiField(api)).toBeUndefined();
  });

  it("范围外参数给出字段级错误", () => {
    expect(validateRun({ ...run, fps: 9 }).fps).toMatch(/1~5/);
    expect(validateRun({ ...run, batch_size: 31 }).batch_size).toMatch(/4~30/);
    expect(validateRun({ ...run, batch_size: 3 }).batch_size).toMatch(/4~30/);
    expect(validateRun({ ...run, iou_threshold: 0.2 }).iou_threshold).toMatch(/0.50/);
    expect(validateRun({ ...run, mad_threshold: 0.5 }).mad_threshold).toMatch(/0.000/);
    expect(validateApi({ ...api, base_url: "ftp://x" }).base_url).toMatch(/http/);
    expect(validateApi({ ...api, concurrency: 33 }).concurrency).toMatch(/1~32/);
    expect(validateApi({ ...api, concurrency: 0 }).concurrency).toMatch(/1~32/);
  });

  it("放宽后的上下限边界值合法", () => {
    expect(validateRun({ ...run, batch_size: 4 })).toEqual({});
    expect(validateRun({ ...run, batch_size: 30 })).toEqual({});
    expect(validateApi({ ...api, concurrency: 1 })).toEqual({});
    expect(validateApi({ ...api, concurrency: 32 })).toEqual({});
  });

  it("AI 审阅并发与每批条数默认值、边界校验正确", () => {
    expect(validateReviewSettings({ review_concurrency: 6, review_batch_size: 20 })).toEqual({});
    expect(validateReviewSettings({ review_concurrency: 1, review_batch_size: 5 })).toEqual({});
    expect(validateReviewSettings({ review_concurrency: 32, review_batch_size: 200 })).toEqual({});
    expect(
      validateReviewSettings({ review_concurrency: 0, review_batch_size: 4 }).review_concurrency,
    ).toMatch(/1~32/);
    expect(
      validateReviewSettings({ review_concurrency: 0, review_batch_size: 4 }).review_batch_size,
    ).toMatch(/5~200/);
    expect(
      validateReviewSettings({ review_concurrency: 33, review_batch_size: 201 }),
    ).toEqual({
      review_concurrency: expect.stringMatching(/1~32/),
      review_batch_size: expect.stringMatching(/5~200/),
    });
  });

  it("缺失字段按 Base URL → 模型 → Key 的顺序返回", () => {
    expect(firstMissingApiField({ ...api, base_url: "" })).toBe("base_url");
    expect(firstMissingApiField({ ...api, model: " " })).toBe("model");
    expect(firstMissingApiField({ ...api, api_key: "" })).toBe("api_key");
  });

  it("extra_body 留空置 undefined，合法对象原样解析", () => {
    expect(parseExtraBody("   ")).toEqual({});
    expect(parseExtraBody('{"enable_thinking": false}')).toEqual({
      value: { enable_thinking: false },
    });
    expect(parseExtraBody('{"top_p": 0.8, "extra": {"a": 1}}').value).toEqual({
      top_p: 0.8,
      extra: { a: 1 },
    });
  });

  it("extra_body 非对象或语法错误给出清晰提示", () => {
    expect(parseExtraBody("{oops").error).toMatch(/JSON 解析失败/);
    expect(parseExtraBody("[1, 2]").error).toMatch(/必须是 JSON 对象/);
    expect(parseExtraBody("null").error).toMatch(/必须是 JSON 对象/);
    expect(parseExtraBody('"text"').error).toMatch(/必须是 JSON 对象/);
  });

  it("extra_body 回填为空或格式化 JSON", () => {
    expect(formatExtraBody(undefined)).toBe("");
    expect(formatExtraBody({})).toBe("");
    expect(formatExtraBody({ enable_thinking: false })).toBe(
      '{\n  "enable_thinking": false\n}',
    );
  });

  it("目标语种提供 9 种语言，空值表示自动外文", () => {
    expect(TARGET_LANGUAGES.map((item) => item.value)).toEqual([
      "英语",
      "日语",
      "韩语",
      "法语",
      "德语",
      "西班牙语",
      "意大利语",
      "俄语",
      "泰语",
    ]);
    expect(targetLanguageLabel(undefined)).toBe("自动外文（不限）");
    expect(targetLanguageLabel("   ")).toBe("自动外文（不限）");
    expect(targetLanguageLabel("韩语")).toBe("韩语");
    expect(targetLanguageLabel("自定义语言")).toBe("自定义语言");
  });
});
