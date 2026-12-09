import { describe, expect, it } from "vitest";

import type { ApiSettings, RunSettings } from "../ipc/types";
import { firstMissingApiField, validateApi, validateRun } from "./settings";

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
};

describe("设置即时校验", () => {
  it("默认值合法", () => {
    expect(validateRun(run)).toEqual({});
    expect(validateApi(api)).toEqual({});
    expect(firstMissingApiField(api)).toBeUndefined();
  });

  it("范围外参数给出字段级错误", () => {
    expect(validateRun({ ...run, fps: 9 }).fps).toMatch(/1~5/);
    expect(validateRun({ ...run, batch_size: 21 }).batch_size).toMatch(/15~20/);
    expect(validateRun({ ...run, iou_threshold: 0.2 }).iou_threshold).toMatch(/0.50/);
    expect(validateRun({ ...run, mad_threshold: 0.5 }).mad_threshold).toMatch(/0.000/);
    expect(validateApi({ ...api, base_url: "ftp://x" }).base_url).toMatch(/http/);
    expect(validateApi({ ...api, concurrency: 8 }).concurrency).toMatch(/3~5/);
  });

  it("缺失字段按 Base URL → 模型 → Key 的顺序返回", () => {
    expect(firstMissingApiField({ ...api, base_url: "" })).toBe("base_url");
    expect(firstMissingApiField({ ...api, model: " " })).toBe("model");
    expect(firstMissingApiField({ ...api, api_key: "" })).toBe("api_key");
  });
});
