export function formatDuration(ms: number): string {
  const total = Math.max(0, Math.floor(ms / 1000));
  const h = Math.floor(total / 3600);
  const m = Math.floor((total % 3600) / 60);
  const s = total % 60;
  const pad = (n: number) => String(n).padStart(2, "0");
  return h > 0 ? `${h}:${pad(m)}:${pad(s)}` : `${pad(m)}:${pad(s)}`;
}

export function formatTokens(n: number): string {
  return n >= 1000 ? `${(n / 1000).toFixed(1)}k` : String(n);
}

/** 实际消耗 token 的紧凑中文写法：23.4万 / 110万 / 2.3k。 */
export function formatCompactTokens(n: number): string {
  if (!Number.isFinite(n) || n <= 0) return "0";
  const trim = (value: number) => value.toFixed(1).replace(/\.0$/, "");
  if (n >= 100_000_000) return `${trim(n / 100_000_000)}亿`;
  if (n >= 10_000) return `${trim(n / 10_000)}万`;
  if (n >= 1_000) return `${trim(n / 1_000)}k`;
  return String(Math.round(n));
}

/**
 * 按每百万 token 单价换算预估费用。
 * 金额很小时保留 4 位小数，较大时保留 2 位，避免「≈ ¥0.00」看不清。
 */
export function formatCost(tokens: number, pricePerMillion: number): string {
  const cost = (tokens / 1_000_000) * pricePerMillion;
  if (!Number.isFinite(cost) || cost < 0) return "—";
  if (cost === 0) return "0.00";
  if (cost < 0.01) return cost.toFixed(4);
  if (cost < 1) return cost.toFixed(3);
  return cost.toFixed(2);
}

export function clamp(value: number, min: number, max: number): number {
  return Math.min(max, Math.max(min, value));
}

/** 字节数 → 易读容量（B/KB/MB/GB/TB），缓存目录与清理反馈共用。 */
export function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return "0 B";
  const units = ["B", "KB", "MB", "GB", "TB"];
  let value = bytes;
  let index = 0;
  while (value >= 1024 && index < units.length - 1) {
    value /= 1024;
    index += 1;
  }
  const digits = index === 0 ? 0 : value < 10 ? 1 : 0;
  return `${value.toFixed(digits)} ${units[index]}`;
}
