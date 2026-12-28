import { describe, expect, it } from "vitest";

import type {
  ApiSettings,
  EnqueueTasksRequest,
  PreviewOcrFrameRequest,
  RunSettings,
  RunSettingsInput,
  SubtitleRegionInput,
} from "../ipc/types";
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
  pixel_diff_thresh: 25,
  min_duration_ms: 100,
  end_time_mode: "next_frame",
  min_gap_ms: 1,
  anchor_expand_x: 0.1,
  anchor_expand_y: 0,
  vad: {
    enabled: true,
    threshold: 0.35,
    hysteresis: 0.12,
    min_speech_ms: 64,
    min_silence_ms: 100,
    pad_ms: 100,
  },
  pre_ocr_filter: {
    mode: "observe",
    box_visual_gate: "off",
    weak_speech_prob_thresh: 0.1,
    audio_window_margin_ms: 150,
    min_speech_coverage: 0.02,
    strong_det_conf: 0.6,
    neg_det_conf_max: 0.42,
    neg_max_prob_max: 0.5,
    max_neg_valid_det_frames: 1,
    neg_horizontal_coverage_max: 0.15,
  },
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
    expect(validateRun({ ...run, fps: 11 }).fps).toMatch(/1~10/);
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
    expect(validateRun({ ...run, fps: 1 })).toEqual({});
    expect(validateRun({ ...run, fps: 10 })).toEqual({});
    expect(validateApi({ ...api, concurrency: 1 })).toEqual({});
    expect(validateApi({ ...api, concurrency: 32 })).toEqual({});
  });

  it("Phase 3 新字段边界值合法", () => {
    expect(
      validateRun({
        ...run,
        pixel_diff_thresh: 0,
        min_duration_ms: 0,
        end_time_mode: "last_frame",
        min_gap_ms: 0,
        anchor_expand_x: 0,
        anchor_expand_y: 5,
        vad: {
          enabled: true,
          threshold: 0.05,
          hysteresis: 0,
          min_speech_ms: 0,
          min_silence_ms: 60000,
          pad_ms: 10000,
        },
      }),
    ).toEqual({});
    expect(
      validateRun({
        ...run,
        pixel_diff_thresh: 255,
        min_duration_ms: 10000,
        end_time_mode: "next_frame",
        min_gap_ms: 5000,
        anchor_expand_x: 5,
        anchor_expand_y: 0,
        vad: {
          enabled: false,
          threshold: 1,
          hysteresis: 1,
          min_speech_ms: 60000,
          min_silence_ms: 0,
          pad_ms: 0,
        },
      }),
    ).toEqual({});
  });

  it("Phase 3 新字段非法值被拦截", () => {
    expect(validateRun({ ...run, fps: 11 }).fps).toBeTruthy();
    expect(validateRun({ ...run, pixel_diff_thresh: 256 }).pixel_diff_thresh).toBeTruthy();
    expect(validateRun({ ...run, pixel_diff_thresh: 25.5 }).pixel_diff_thresh).toBeTruthy();
    expect(validateRun({ ...run, min_duration_ms: 10001 }).min_duration_ms).toBeTruthy();
    expect(validateRun({ ...run, min_gap_ms: 5001 }).min_gap_ms).toBeTruthy();
    expect(
      validateRun({ ...run, end_time_mode: "invalid" as RunSettings["end_time_mode"] })
        .end_time_mode,
    ).toBeTruthy();
    expect(validateRun({ ...run, anchor_expand_x: -0.1 }).anchor_expand_x).toBeTruthy();
    expect(validateRun({ ...run, anchor_expand_x: 5.01 }).anchor_expand_x).toBeTruthy();
    expect(validateRun({ ...run, anchor_expand_y: -0.1 }).anchor_expand_y).toBeTruthy();
    expect(validateRun({ ...run, anchor_expand_y: Number.NaN }).anchor_expand_y).toBeTruthy();
  });

  it("VAD 参数无论是否启用均做合法性校验", () => {
    const withVad = (vad: Partial<RunSettings["vad"]>) =>
      validateRun({ ...run, vad: { ...run.vad, ...vad } }).vad;

    expect(withVad({ enabled: false, threshold: 0.04 })).toMatch(/0\.05/);
    expect(withVad({ enabled: false, threshold: 1.01 })).toBeTruthy();
    expect(withVad({ hysteresis: -0.01 })).toBeTruthy();
    expect(withVad({ hysteresis: 1.01 })).toBeTruthy();
    expect(withVad({ min_speech_ms: 60001 })).toBeTruthy();
    expect(withVad({ min_speech_ms: -1 })).toBeTruthy();
    expect(withVad({ min_silence_ms: 60001 })).toBeTruthy();
    expect(withVad({ min_silence_ms: 1.5 })).toBeTruthy();
    expect(withVad({ pad_ms: 10001 })).toBeTruthy();
    expect(withVad({ pad_ms: Number.NaN })).toBeTruthy();
  });

  it("OCR 前置过滤参数合法边界值通过校验", () => {
    const withFilter = (pre_ocr_filter: Partial<RunSettings["pre_ocr_filter"]>) =>
      validateRun({ ...run, pre_ocr_filter: { ...run.pre_ocr_filter, ...pre_ocr_filter } });

    for (const mode of ["off", "observe", "enforce"] as const) {
      expect(withFilter({ mode })).toEqual({});
    }
    for (const box_visual_gate of ["off", "conservative", "balanced", "strict"] as const) {
      expect(withFilter({ box_visual_gate })).toEqual({});
    }
    expect(
      withFilter({
        weak_speech_prob_thresh: 0,
        min_speech_coverage: 1,
        strong_det_conf: 0,
        neg_det_conf_max: 0,
        neg_max_prob_max: 1,
        neg_horizontal_coverage_max: 0,
        audio_window_margin_ms: 0,
        max_neg_valid_det_frames: 0,
      }),
    ).toEqual({});
    expect(
      withFilter({
        weak_speech_prob_thresh: 1,
        min_speech_coverage: 0,
        strong_det_conf: 1,
        neg_det_conf_max: 1,
        neg_max_prob_max: 0,
        neg_horizontal_coverage_max: 1,
        audio_window_margin_ms: 5000,
        max_neg_valid_det_frames: 100,
      }),
    ).toEqual({});
    expect(withFilter({ max_neg_valid_det_frames: 4294967295 })).toEqual({});
    // 相等等值合法（f32 精度下负证据上限不得大于强证据阈值）。
    expect(withFilter({ strong_det_conf: 0.5, neg_det_conf_max: 0.5 })).toEqual({});
  });

  it("OCR 前置过滤参数非法值均被拦截", () => {
    const filterError = (pre_ocr_filter: Partial<RunSettings["pre_ocr_filter"]>) =>
      validateRun({ ...run, pre_ocr_filter: { ...run.pre_ocr_filter, ...pre_ocr_filter } })
        .pre_ocr_filter;

    expect(
      validateRun({
        ...run,
        pre_ocr_filter: undefined as unknown as RunSettings["pre_ocr_filter"],
      }).pre_ocr_filter,
    ).toBeTruthy();
    expect(filterError({ mode: "invalid" as RunSettings["pre_ocr_filter"]["mode"] })).toMatch(
      /off \/ observe \/ enforce/,
    );
    expect(
      filterError({
        box_visual_gate: "invalid" as RunSettings["pre_ocr_filter"]["box_visual_gate"],
      }),
    ).toMatch(/off \/ conservative \/ balanced \/ strict/);

    const unitFields = [
      "weak_speech_prob_thresh",
      "min_speech_coverage",
      "strong_det_conf",
      "neg_det_conf_max",
      "neg_max_prob_max",
      "neg_horizontal_coverage_max",
    ] as const;
    for (const field of unitFields) {
      const safeBase = field === "neg_det_conf_max" ? { strong_det_conf: 1 } : {};
      expect(filterError({ ...safeBase, [field]: -0.01 })).toBeTruthy();
      expect(filterError({ ...safeBase, [field]: 1.01 })).toBeTruthy();
      expect(filterError({ ...safeBase, [field]: Number.NaN })).toBeTruthy();
      expect(filterError({ ...safeBase, [field]: Number.POSITIVE_INFINITY })).toBeTruthy();
    }

    expect(filterError({ strong_det_conf: 0.42, neg_det_conf_max: 0.43 })).toMatch(
      /不得大于/,
    );
    expect(filterError({ audio_window_margin_ms: -1 })).toBeTruthy();
    expect(filterError({ audio_window_margin_ms: 5001 })).toBeTruthy();
    expect(filterError({ audio_window_margin_ms: 1.5 })).toBeTruthy();
    expect(filterError({ audio_window_margin_ms: Number.NaN })).toBeTruthy();
    expect(filterError({ max_neg_valid_det_frames: -1 })).toBeTruthy();
    expect(filterError({ max_neg_valid_det_frames: 1.5 })).toBeTruthy();
    expect(filterError({ max_neg_valid_det_frames: Number.POSITIVE_INFINITY })).toBeTruthy();
    expect(filterError({ max_neg_valid_det_frames: 4294967296 })).toMatch(/4294967295/);
  });

  it("浮点边界按 Rust f32 精度比较", () => {
    expect(validateRun({ ...run, fps: 10.0000001 })).toEqual({});
    expect(validateRun({ ...run, fps: 10.00001 }).fps).toBeTruthy();
    expect(validateRun({ ...run, anchor_expand_x: 5.0000001 })).toEqual({});
    expect(validateRun({ ...run, anchor_expand_x: 5.00001 }).anchor_expand_x).toBeTruthy();
    expect(
      validateRun({ ...run, vad: { ...run.vad, enabled: false, threshold: 0.0499999999 } }),
    ).toEqual({});
    expect(
      validateRun({ ...run, vad: { ...run.vad, enabled: false, threshold: 0.04999 } }).vad,
    ).toBeTruthy();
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

describe("IPC 请求输入类型契约", () => {
  it("请求类型允许缺省字段与 null 语义，同时 Store 类型保持完整", () => {
    const roi = { x: 0.1, y: 0.8, w: 0.8, h: 0.1 };
    const regions: NonNullable<PreviewOcrFrameRequest["regions"]> = [
      { roi, anchor: {} },
      { roi, anchor: null },
      { roi, anchor: { dedup_expand_x: 0 } },
    ];
    const legacyRun: RunSettingsInput = {
      fps: 2,
      dedup_mode: "iou",
      iou_threshold: 0.8,
      mad_threshold: 0.02,
      stitch_width: 1024,
      batch_size: 8,
      mode: "auto",
    };
    const runOmitted: EnqueueTasksRequest["run"] = legacyRun;
    const runPartialVad: EnqueueTasksRequest["run"] = {
      ...legacyRun,
      vad: { enabled: true },
    };
    const runPartialPreOcr: EnqueueTasksRequest["run"] = {
      ...legacyRun,
      pre_ocr_filter: { mode: "enforce" },
    };
    // @ts-expect-error 请求锚点显式 null 拓展系数应编译失败
    const badAnchor: SubtitleRegionInput = { roi, anchor: { dedup_expand_x: null } };
    // @ts-expect-error Store 中 run.vad 仍要求完整 6 项
    const incompleteVad: RunSettings = { ...run, vad: { enabled: true } };

    expect(regions).toHaveLength(3);
    expect(runOmitted.fps).toBe(2);
    expect(runPartialVad.vad?.enabled).toBe(true);
    expect(runPartialPreOcr.pre_ocr_filter?.mode).toBe("enforce");
    expect(badAnchor).toBeTruthy();
    expect(incompleteVad).toBeTruthy();
  });
});
