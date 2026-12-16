import type { Currency, Settings } from "../ipc/types";
import { formatCompactTokens } from "./format";

/**
 * 费用估算的经验参数：
 * - 抽帧后经去重通常保留约 75%（约 25% 被判定为重复帧）；
 * - 每批拼图约 1400 输入 token + 250 输出 token。
 */
export const DEDUP_KEEP_RATE = 0.75;
export const INPUT_TOKENS_PER_BATCH = 1400;
export const OUTPUT_TOKENS_PER_BATCH = 250;

export interface CostPricing {
  /** 输入 token 单价（每百万 token）。 */
  input?: number;
  /** 输出 token 单价（每百万 token）。 */
  output?: number;
  /** 旧版统一单价（每百万 token），无分项单价时兜底。 */
  combined?: number;
  currency: Currency;
}

export type MissingPriceSide = "input" | "output" | null;

export interface EpisodeCostEstimate {
  /** 预计识别批次数（按有效框数倍增）。 */
  batches: number;
  inputTokens: number;
  outputTokens: number;
  totalTokens: number;
  /** 缺少任何可用单价时为 undefined。 */
  cost?: number;
  /** 分项单价仅配置一侧时标明缺失侧，供 UI 提示「按 0 计」。 */
  missingPriceSide: MissingPriceSide;
  currency: Currency;
}

export interface ActualCostResult {
  cost?: number;
  /** 分项单价仅配置一侧时标明缺失侧，供 UI 提示「按 0 计」。 */
  missingPriceSide: MissingPriceSide;
}

function validPrice(value: number | undefined): number | undefined {
  return typeof value === "number" && Number.isFinite(value) && value >= 0 ? value : undefined;
}

function splitMissingSide(
  input: number | undefined,
  output: number | undefined,
): MissingPriceSide {
  if (input !== undefined && output === undefined) return "output";
  if (input === undefined && output !== undefined) return "input";
  return null;
}

export function missingPriceHint(side?: MissingPriceSide): string | undefined {
  if (side === "output") return "未配置输出单价，按 0 计";
  if (side === "input") return "未配置输入单价，按 0 计";
  return undefined;
}

export function currencySymbol(currency: Currency): string {
  return currency === "USD" ? "$" : "¥";
}

/** 金额展示：小额保留更多小数，避免「约 ¥0.00」看不出差异。 */
export function formatMoney(amount: number, currency: Currency = "CNY"): string {
  if (!Number.isFinite(amount) || amount < 0) return "—";
  const symbol = currencySymbol(currency);
  if (amount === 0) return `${symbol}0.00`;
  if (amount < 0.01) return `${symbol}${amount.toFixed(4)}`;
  if (amount < 1) return `${symbol}${amount.toFixed(3)}`;
  return `${symbol}${amount.toFixed(2)}`;
}

/** 当前设置对应的计价：活跃配置档优先，旧顶层字段兜底。 */
export function resolvePricing(settings: Settings): CostPricing {
  const profile = settings.profiles?.find((p) => p.id === settings.active_ocr_profile_id);
  if (profile) {
    return {
      input: validPrice(profile.input_cost_per_million),
      output: validPrice(profile.output_cost_per_million),
      combined: validPrice(settings.cost_per_million_tokens),
      currency: profile.currency === "USD" ? "USD" : "CNY",
    };
  }
  return {
    input: validPrice(settings.input_cost_per_million),
    output: validPrice(settings.output_cost_per_million),
    combined: validPrice(settings.cost_per_million_tokens),
    currency: settings.currency === "USD" ? "USD" : "CNY",
  };
}

/** 是否至少配置了一种单价。 */
export function hasPricing(pricing: CostPricing): boolean {
  return (
    validPrice(pricing.input) !== undefined ||
    validPrice(pricing.output) !== undefined ||
    validPrice(pricing.combined) !== undefined
  );
}

/**
 * 单集预估费用：结合时长、采样率、经验去重率、每批行数与有效字幕框数，
 * 先估算批次数，再按每批经验 token 量换算金额。
 */
export function estimateEpisodeCost(
  durationMs: number,
  fps: number,
  batchRows: number,
  dualRoiOrRegions: boolean | number,
  pricing: CostPricing,
  regionCount?: number,
): EpisodeCostEstimate {
  const currency = pricing.currency;
  const regions =
    regionCount !== undefined
      ? Number.isFinite(regionCount)
        ? Math.max(0, Math.floor(regionCount))
        : 0
      : typeof dualRoiOrRegions === "number"
        ? Number.isFinite(dualRoiOrRegions)
          ? Math.max(0, Math.floor(dualRoiOrRegions))
          : 0
        : dualRoiOrRegions
          ? 2
          : 1;

  if (
    regions <= 0 ||
    !Number.isFinite(durationMs) ||
    durationMs <= 0 ||
    !Number.isFinite(fps) ||
    fps <= 0
  ) {
    return {
      batches: 0,
      inputTokens: 0,
      outputTokens: 0,
      totalTokens: 0,
      missingPriceSide: null,
      currency,
    };
  }
  const rows = Number.isFinite(batchRows) && batchRows > 0 ? Math.floor(batchRows) : 18;
  const frames = Math.max(1, Math.ceil((durationMs / 1000) * fps));
  const keptFrames = Math.max(1, Math.ceil(frames * DEDUP_KEEP_RATE));
  // 每个有效框区各自独立抽帧去重并分批，批次数按有效框数倍增。
  const batchesPerStream = Math.max(1, Math.ceil(keptFrames / rows));
  const batches = batchesPerStream * regions;
  const inputTokens = batches * INPUT_TOKENS_PER_BATCH;
  const outputTokens = batches * OUTPUT_TOKENS_PER_BATCH;
  const totalTokens = inputTokens + outputTokens;

  const input = validPrice(pricing.input);
  const output = validPrice(pricing.output);
  const combined = validPrice(pricing.combined);
  let cost: number | undefined;
  let missingPriceSide: MissingPriceSide = null;
  if (input !== undefined || output !== undefined) {
    cost = (inputTokens / 1_000_000) * (input ?? 0) + (outputTokens / 1_000_000) * (output ?? 0);
    missingPriceSide = splitMissingSide(input, output);
  } else if (combined !== undefined) {
    cost = (totalTokens / 1_000_000) * combined;
  }

  return { batches, inputTokens, outputTokens, totalTokens, cost, missingPriceSide, currency };
}

/**
 * 实际花费：优先使用分项 token（输入/输出各自单价），
 * 缺少分项时回退旧版综合单价 × 总 token。
 */
export function calculateActualCost(
  promptTokens: number | undefined,
  completionTokens: number | undefined,
  totalTokens: number | undefined,
  pricing: CostPricing,
): ActualCostResult {
  const prompt = Number.isFinite(promptTokens) ? Math.max(0, promptTokens ?? 0) : 0;
  const completion = Number.isFinite(completionTokens) ? Math.max(0, completionTokens ?? 0) : 0;
  const total = Number.isFinite(totalTokens) ? Math.max(0, totalTokens ?? 0) : 0;
  const input = validPrice(pricing.input);
  const output = validPrice(pricing.output);
  const combined = validPrice(pricing.combined);
  const hasSplit = input !== undefined || output !== undefined;
  const hasBreakdown = prompt > 0 || completion > 0;
  const effectiveTotal = hasBreakdown ? prompt + completion : total;

  // 没有任何 token 消耗时无法计算实际费用，优雅降级为 undefined。
  if (effectiveTotal <= 0) return { cost: undefined, missingPriceSide: null };

  // 分项 token 与分项单价都齐全时优先精确计算。
  if (hasSplit && hasBreakdown) {
    const cost = (prompt / 1_000_000) * (input ?? 0) + (completion / 1_000_000) * (output ?? 0);
    if (!Number.isFinite(cost)) return { cost: undefined, missingPriceSide: null };
    return { cost, missingPriceSide: splitMissingSide(input, output) };
  }
  // 旧任务缺少分项 token 时回退综合单价；没有综合单价则隐藏费用而非显示 0。
  if (combined !== undefined) {
    const tokens = total > 0 ? total : prompt + completion;
    const cost = (tokens / 1_000_000) * combined;
    return {
      cost: Number.isFinite(cost) ? cost : undefined,
      missingPriceSide: null,
    };
  }
  return { cost: undefined, missingPriceSide: null };
}

export interface ActualUsageInput {
  prompt_tokens?: number;
  completion_tokens?: number;
  tokens?: number;
  batches_done?: number;
  frames_extracted?: number;
  frames_kept?: number;
  model?: string;
}

export interface ActualUsage {
  batches: number;
  tokens: number;
  frames: number;
  model?: string;
  /** 缺少单价或 token 为 0 时为 undefined。 */
  cost?: number;
  missingPriceSide: MissingPriceSide;
  currency: Currency;
}

/** 汇总已完成任务的实耗批数、Token、帧数与实际费用。 */
export function computeActualUsage(
  progress: ActualUsageInput,
  pricing: CostPricing,
): ActualUsage {
  const prompt = Number.isFinite(progress.prompt_tokens)
    ? Math.max(0, progress.prompt_tokens ?? 0)
    : 0;
  const completion = Number.isFinite(progress.completion_tokens)
    ? Math.max(0, progress.completion_tokens ?? 0)
    : 0;
  const breakdown = prompt + completion;
  const total = Number.isFinite(progress.tokens) ? Math.max(0, progress.tokens ?? 0) : 0;
  const tokens = breakdown > 0 ? breakdown : total;
  const batches = Number.isFinite(progress.batches_done)
    ? Math.max(0, Math.round(progress.batches_done ?? 0))
    : 0;
  const framesKept =
    Number.isFinite(progress.frames_kept) ? Math.max(0, progress.frames_kept ?? 0) : 0;
  const framesExtracted = Number.isFinite(progress.frames_extracted)
    ? Math.max(0, progress.frames_extracted ?? 0)
    : 0;
  const frames = framesKept > 0 ? framesKept : framesExtracted;
  // 统一用分项 token 或总 token 走同一份模型单价表；无单价时返回 undefined。
  const costResult =
    tokens > 0
      ? calculateActualCost(prompt, completion, tokens, pricing)
      : { cost: undefined, missingPriceSide: null as MissingPriceSide };
  return {
    batches,
    tokens,
    frames,
    model: progress.model,
    cost: costResult.cost,
    missingPriceSide: costResult.missingPriceSide,
    currency: pricing.currency,
  };
}

/** 紧凑展示：实耗 182 批 · 23.4万 tok · 实费 ¥0.128；单侧缺单价时标明按 0 计。 */
export function formatActualUsage(usage: ActualUsage): string {
  const parts = [`实耗 ${usage.batches} 批`];
  if (usage.tokens > 0) parts.push(`${formatCompactTokens(usage.tokens)} tok`);
  if (usage.cost !== undefined) {
    const hint = missingPriceHint(usage.missingPriceSide);
    parts.push(
      hint
        ? `实费 ${formatMoney(usage.cost, usage.currency)}（${hint}）`
        : `实费 ${formatMoney(usage.cost, usage.currency)}`,
    );
  }
  return parts.join(" · ");
}
