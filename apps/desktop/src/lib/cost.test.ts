import { describe, expect, it } from "vitest";

import type { Settings } from "../ipc/types";
import { DEFAULT_SETTINGS } from "../store/useSettings";
import {
  calculateActualCost,
  currencySymbol,
  estimateEpisodeCost,
  formatMoney,
  resolvePricing,
} from "./cost";

describe("estimateEpisodeCost", () => {
  it("按时长/采样率/去重率/每批行数估算批次与分项费用", () => {
    const estimate = estimateEpisodeCost(600_000, 2, 18, false, {
      input: 2,
      output: 8,
      currency: "CNY",
    });
    // 1200 帧 × 75% ≈ 900 帧 → 50 批；每批 1400 输入 + 250 输出。
    expect(estimate.batches).toBe(50);
    expect(estimate.inputTokens).toBe(70_000);
    expect(estimate.outputTokens).toBe(12_500);
    expect(estimate.totalTokens).toBe(82_500);
    expect(estimate.cost).toBeCloseTo(0.24, 6);
    expect(estimate.currency).toBe("CNY");
  });

  it("双框区按两套识别使批次翻倍", () => {
    const single = estimateEpisodeCost(600_000, 2, 18, false, {
      input: 2,
      output: 8,
      currency: "CNY",
    });
    const dual = estimateEpisodeCost(600_000, 2, 18, true, {
      input: 2,
      output: 8,
      currency: "CNY",
    });
    expect(dual.batches).toBe(single.batches * 2);
    expect(dual.cost).toBeCloseTo((single.cost ?? 0) * 2, 6);

    // 非整除场景：13s @ 2fps = 26 帧 × 0.75 = 20 keptFrames，rows=18 → 单框 2 批、双框 2*2=4 批（不能按 40/18=3 批）。
    const singleOdd = estimateEpisodeCost(13_000, 2, 18, false, { input: 2, output: 8, currency: "CNY" });
    const dualOdd = estimateEpisodeCost(13_000, 2, 18, true, { input: 2, output: 8, currency: "CNY" });
    expect(singleOdd.batches).toBe(2);
    expect(dualOdd.batches).toBe(4);
  });

  it("兼容分项单价（单侧填 0 或仅填一侧）", () => {
    const onlyInput = estimateEpisodeCost(600_000, 2, 18, false, { input: 2, currency: "CNY" });
    expect(onlyInput.cost).toBeCloseTo(0.14, 6);

    const zeroOutput = estimateEpisodeCost(600_000, 2, 18, false, {
      input: 2,
      output: 0,
      currency: "CNY",
    });
    expect(zeroOutput.cost).toBeCloseTo(0.14, 6);

    const onlyOutput = estimateEpisodeCost(600_000, 2, 18, false, { output: 8, currency: "CNY" });
    expect(onlyOutput.cost).toBeCloseTo(0.1, 6);

    const zeroBoth = estimateEpisodeCost(600_000, 2, 18, false, {
      input: 0,
      output: 0,
      currency: "CNY",
    });
    expect(zeroBoth.cost).toBe(0);
  });

  it("缺少分项单价时回退旧版统一单价", () => {
    const estimate = estimateEpisodeCost(600_000, 2, 18, false, {
      combined: 10,
      currency: "CNY",
    });
    expect(estimate.cost).toBeCloseTo(0.825, 6);
  });

  it("未设置单价或时长无效时返回零批次与无费用", () => {
    const noPrice = estimateEpisodeCost(600_000, 2, 18, false, { currency: "CNY" });
    expect(noPrice.cost).toBeUndefined();
    const invalid = estimateEpisodeCost(0, 2, 18, false, { input: 1, currency: "CNY" });
    expect(invalid.batches).toBe(0);
    expect(invalid.cost).toBeUndefined();
  });
});

describe("calculateActualCost", () => {
  it("优先按输入/输出分项 token 计算", () => {
    expect(
      calculateActualCost(1_000_000, 500_000, 1_500_000, {
        input: 2,
        output: 8,
        currency: "CNY",
      }),
    ).toBeCloseTo(6, 6);
  });

  it("无分项 token 时回退总 token × 旧统一单价", () => {
    expect(
      calculateActualCost(0, 0, 1_500_000, { combined: 10, currency: "CNY" }),
    ).toBeCloseTo(15, 6);
  });

  it("配置了分项单价但任务缺少分项 token 时仍回退综合单价", () => {
    expect(
      calculateActualCost(0, 0, 1_500_000, {
        input: 2,
        output: 8,
        combined: 10,
        currency: "CNY",
      }),
    ).toBeCloseTo(15, 6);
  });

  it("既无分项 token 也无综合单价时返回 undefined", () => {
    expect(
      calculateActualCost(0, 0, 1_500_000, { input: 2, output: 8, currency: "CNY" }),
    ).toBeUndefined();
  });

  it("未配置任何单价时返回 undefined", () => {
    expect(calculateActualCost(100, 20, 120, { currency: "CNY" })).toBeUndefined();
  });

  it("分项单价仅填一侧或一侧填 0 时正常计算", () => {
    expect(
      calculateActualCost(1_000_000, 500_000, 1_500_000, { input: 2, currency: "CNY" }),
    ).toBeCloseTo(2, 6);
    expect(
      calculateActualCost(1_000_000, 500_000, 1_500_000, { output: 8, currency: "CNY" }),
    ).toBeCloseTo(4, 6);
    expect(
      calculateActualCost(1_000_000, 500_000, 1_500_000, {
        input: 0,
        output: 8,
        currency: "CNY",
      }),
    ).toBeCloseTo(4, 6);
    expect(
      calculateActualCost(1_000_000, 500_000, 1_500_000, {
        input: 0,
        output: 0,
        currency: "CNY",
      }),
    ).toBe(0);
  });
});

describe("resolvePricing", () => {
  it("活跃配置档优先于顶层字段", () => {
    const settings: Settings = {
      ...DEFAULT_SETTINGS,
      currency: "CNY",
      input_cost_per_million: 1,
      output_cost_per_million: 2,
      profiles: [
        {
          id: "p1",
          name: "美元档",
          api: DEFAULT_SETTINGS.api,
          input_cost_per_million: 3,
          output_cost_per_million: 4,
          currency: "USD",
        },
      ],
      active_ocr_profile_id: "p1",
    };
    expect(resolvePricing(settings)).toMatchObject({
      input: 3,
      output: 4,
      currency: "USD",
    });
  });

  it("无活跃档时使用顶层分项/旧综合单价", () => {
    const settings: Settings = {
      ...DEFAULT_SETTINGS,
      input_cost_per_million: 5,
      cost_per_million_tokens: 9,
      currency: "USD",
    };
    expect(resolvePricing(settings)).toMatchObject({
      input: 5,
      combined: 9,
      currency: "USD",
    });
  });
});

describe("formatMoney", () => {
  it("按币种符号与金额大小选择小数位", () => {
    expect(currencySymbol("CNY")).toBe("¥");
    expect(currencySymbol("USD")).toBe("$");
    expect(formatMoney(0, "CNY")).toBe("¥0.00");
    expect(formatMoney(0.008, "CNY")).toBe("¥0.0080");
    expect(formatMoney(0.825, "USD")).toBe("$0.825");
    expect(formatMoney(1.5, "CNY")).toBe("¥1.50");
    expect(formatMoney(Number.NaN, "CNY")).toBe("—");
  });
});
