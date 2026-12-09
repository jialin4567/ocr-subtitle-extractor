/** 与 Rust `masked_key` 保持一致的字符级脱敏。 */
export function maskKey(key: string): string {
  const chars = Array.from(key.trim());
  if (chars.length === 0) return "<未设置>";
  if (chars.length <= 8) return "*".repeat(chars.length);
  return `${chars.slice(0, 4).join("")}***${chars.slice(-4).join("")}`;
}
