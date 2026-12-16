import { describe, expect, it } from "vitest";

import type { Settings } from "../ipc/types";
import { DEFAULT_SETTINGS } from "../store/useSettings";
import {
  calculateActualCost,
  computeActualUsage,
  currencySymbol,
  estimateEpisodeCost,
  formatActualUsage,
  formatMoney,
  missingPriceHint,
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
    expect(estimate.missingPriceSide).toBeNull();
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

  it("3~6 个有效框按实际框数倍增估算，0 个有效框返回 0 批", () => {
    const pricing = { input: 2, output: 8, currency: "CNY" as const };
    const single = estimateEpisodeCost(600_000, 2, 18, false, pricing, 1);
    const three = estimateEpisodeCost(600_000, 2, 18, true, pricing, 3);
    const six = estimateEpisodeCost(600_000, 2, 18, 6, pricing);
    const zero = estimateEpisodeCost(600_000, 2, 18, true, pricing, 0);

    expect(three.batches).toBe(single.batches * 3);
    expect(three.cost).toBeCloseTo((single.cost ?? 0) * 3, 6);
    expect(six.batches).toBe(single.batches * 6);
    expect(six.cost).toBeCloseTo((single.cost ?? 0) * 6, 6);
    expect(zero.batches).toBe(0);
    expect(zero.cost).toBeUndefined();
    expect(zero.missingPriceSide).toBeNull();
  });

  it("兼容分项单价（单侧填 0 或仅填一侧）并返回缺失单价侧标记", () => {
    const onlyInput = estimateEpisodeCost(600_000, 2, 18, false, { input: 2, currency: "CNY" });
    expect(onlyInput.cost).toBeCloseTo(0.14, 6);
    expect(onlyInput.missingPriceSide).toBe("output");
    expect(missingPriceHint(onlyInput.missingPriceSide)).toBe("未配置输出单价，按 0 计");

    const zeroOutput = estimateEpisodeCost(600_000, 2, 18, false, {
      input: 2,
      output: 0,
      currency: "CNY",
    });
    expect(zeroOutput.cost).toBeCloseTo(0.14, 6);
    expect(zeroOutput.missingPriceSide).toBeNull();

    const onlyOutput = estimateEpisodeCost(600_000, 2, 18, false, { output: 8, currency: "CNY" });
    expect(onlyOutput.cost).toBeCloseTo(0.1, 6);
    expect(onlyOutput.missingPriceSide).toBe("input");
    expect(missingPriceHint(onlyOutput.missingPriceSide)).toBe("未配置输入单价，按 0 计");

    const zeroBoth = estimateEpisodeCost(600_000, 2, 18, false, {
      input: 0,
      output: 0,
      currency: "CNY",
    });
    expect(zeroBoth.cost).toBe(0);
    expect(zeroBoth.missingPriceSide).toBeNull();
  });

  it("缺少分项单价时回退旧版统一单价", () => {
    const estimate = estimateEpisodeCost(600_000, 2, 18, false, {
      combined: 10,
      currency: "CNY",
    });
    expect(estimate.cost).toBeCloseTo(0.825, 6);
    expect(estimate.missingPriceSide).toBeNull();
  });

  it("未设置单价或时长无效时返回零批次与无费用", () => {
    const noPrice = estimateEpisodeCost(600_000, 2, 18, false, { currency: "CNY" });
    expect(noPrice.cost).toBeUndefined();
    expect(noPrice.missingPriceSide).toBeNull();
    const invalid = estimateEpisodeCost(0, 2, 18, false, { input: 1, currency: "CNY" });
    expect(invalid.batches).toBe(0);
    expect(invalid.cost).toBeUndefined();
    expect(invalid.missingPriceSide).toBeNull();
  });
});

describe("calculateActualCost", () => {
  it("优先按输入/输出分项 token 计算", () => {
    const res = calculateActualCost(1_000_000, 500_000, 1_500_000, {
      input: 2,
      output: 8,
      currency: "CNY",
    });
    expect(res.cost).toBeCloseTo(6, 6);
    expect(res.missingPriceSide).toBeNull();
  });

  it("无分项 token 时回退总 token × 旧统一单价", () => {
    const res = calculateActualCost(0, 0, 1_500_000, { combined: 10, currency: "CNY" });
    expect(res.cost).toBeCloseTo(15, 6);
    expect(res.missingPriceSide).toBeNull();
  });

  it("配置了分项单价但任务缺少分项 token 时仍回退综合单价", () => {
    const res = calculateActualCost(0, 0, 1_500_000, {
      input: 2,
      output: 8,
      combined: 10,
      currency: "CNY",
    });
    expect(res.cost).toBeCloseTo(15, 6);
    expect(res.missingPriceSide).toBeNull();
  });

  it("既无分项 token 也无综合单价时返回 undefined", () => {
    const res = calculateActualCost(0, 0, 1_500_000, { input: 2, output: 8, currency: "CNY" });
    expect(res.cost).toBeUndefined();
    expect(res.missingPriceSide).toBeNull();
  });

  it("未配置任何单价时返回 undefined", () => {
    const res = calculateActualCost(100, 20, 120, { currency: "CNY" });
    expect(res.cost).toBeUndefined();
    expect(res.missingPriceSide).toBeNull();
  });

  it("token 为 0 时返回 undefined，即使已配置单价", () => {
    expect(
      calculateActualCost(0, 0, 0, { input: 2, output: 8, currency: "CNY" }).cost,
    ).toBeUndefined();
    expect(
      calculateActualCost(0, 0, 0, { combined: 10, currency: "CNY" }).cost,
    ).toBeUndefined();
  });

  it("分项单价仅填一侧或一侧填 0 时正常计算并标记缺失侧", () => {
    const onlyInput = calculateActualCost(1_000_000, 500_000, 1_500_000, {
      input: 2,
      currency: "CNY",
    });
    expect(onlyInput.cost).toBeCloseTo(2, 6);
    expect(onlyInput.missingPriceSide).toBe("output");

    const onlyOutput = calculateActualCost(1_000_000, 500_000, 1_500_000, {
      output: 8,
      currency: "CNY",
    });
    expect(onlyOutput.cost).toBeCloseTo(4, 6);
    expect(onlyOutput.missingPriceSide).toBe("input");

    const explicitZeroInput = calculateActualCost(1_000_000, 500_000, 1_500_000, {
      input: 0,
      output: 8,
      currency: "CNY",
    });
    expect(explicitZeroInput.cost).toBeCloseTo(4, 6);
    expect(explicitZeroInput.missingPriceSide).toBeNull();

    const bothZero = calculateActualCost(1_000_000, 500_000, 1_500_000, {
      input: 0,
      output: 0,
      currency: "CNY",
    });
    expect(bothZero.cost).toBe(0);
    expect(bothZero.missingPriceSide).toBeNull();
  });
});

describe("computeActualUsage / formatActualUsage", () => {
  it("按分项 token 与同一份单价表计算实际消耗并紧凑展示", () => {
    const usage = computeActualUsage(
      {
        batches_done: 182,
        prompt_tokens: 200_000,
        completion_tokens: 34_000,
        tokens: 234_000,
        frames_extracted: 300,
        frames_kept: 260,
        model: "qwen-vl-max",
      },
      { input: 0.5, output: 2, currency: "CNY" },
    );
    expect(usage.tokens).toBe(234_000);
    expect(usage.batches).toBe(182);
    expect(usage.frames).toBe(260);
    expect(usage.cost).toBeCloseTo(0.168, 6);
    expect(formatActualUsage(usage)).toBe("实耗 182 批 · 23.4万 tok · 实费 ¥0.168");
  });

  it("frames_kept 缺省或为 0 时回退 frames_extracted", () => {
    expect(
      computeActualUsage(
        { batches_done: 2, frames_extracted: 300, frames_kept: 0 },
        { currency: "CNY" },
      ).frames,
    ).toBe(300);
    expect(
      computeActualUsage({ batches_done: 2, frames_extracted: 300 }, { currency: "CNY" })
        .frames,
    ).toBe(300);
    expect(
      computeActualUsage({ batches_done: 2, frames_kept: 120 }, { currency: "CNY" }).frames,
    ).toBe(120);
  });

  it("缺少单价或 token 为 0 时只展示批数与 Token", () => {
    const noPrice = computeActualUsage(
      { batches_done: 18, prompt_tokens: 10_000, completion_tokens: 2_000 },
      { currency: "CNY" },
    );
    expect(noPrice.cost).toBeUndefined();
    expect(formatActualUsage(noPrice)).toBe("实耗 18 批 · 1.2万 tok");

    const zero = computeActualUsage(
      { batches_done: 4, tokens: 0 },
      { input: 2, output: 8, currency: "USD" },
    );
    expect(zero.cost).toBeUndefined();
    expect(formatActualUsage(zero)).toBe("实耗 4 批");
  });

  it("旧任务缺少分项 token 时回退总 token 与综合单价", () => {
    const usage = computeActualUsage(
      { batches_done: 10, tokens: 1_500_000 },
      { combined: 10, currency: "CNY" },
    );
    expect(usage.cost).toBeCloseTo(15, 6);
    expect(formatActualUsage(usage)).toBe("实耗 10 批 · 150万 tok · 实费 ¥15.00");
  });

  it("仅配置一侧单价时在 formatActualUsage 标明按 0 计", () => {
    const onlyInput = computeActualUsage(
      { batches_done: 10, prompt_tokens: 1_000_000, completion_tokens: 100_000 },
      { input: 2, currency: "CNY" },
    );
    expect(onlyInput.missingPriceSide).toBe("output");
    expect(formatActualUsage(onlyInput)).toBe(
      "实耗 10 批 · 110万 tok · 实费 ¥2.00（未配置输出单价，按 0 计）",
    );

    const onlyOutput = computeActualUsage(
      { batches_done: 10, prompt_tokens: 1_000_000, completion_tokens: 100_000 },
      { output: 8, currency: "USD" },
    );
    expect(onlyOutput.missingPriceSide).toBe("input");
    expect(formatActualUsage(onlyOutput)).toBe(
      "实耗 10 批 · 110万 tok · 实费 $0.800（未配置输入单价，按 0 计）",
    );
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
