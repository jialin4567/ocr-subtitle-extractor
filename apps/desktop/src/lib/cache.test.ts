import { describe, expect, it } from "vitest";

import type { CacheDirInfoDto } from "../ipc/types";
import { cacheModeLabel } from "./cache";

function info(patch: Partial<CacheDirInfoDto> = {}): CacheDirInfoDto {
  return {
    path: "/cache",
    is_portable: false,
    is_custom: false,
    size_bytes: 0,
    task_count: 0,
    ...patch,
  };
}

describe("缓存目录模式标签", () => {
  it("按自定义 / 便携 / 系统的优先级展示", () => {
    expect(cacheModeLabel(info({ is_custom: true, is_portable: true }))).toBe("自定义目录");
    expect(cacheModeLabel(info({ is_portable: true }))).toBe("便携模式");
    expect(cacheModeLabel(info())).toBe("系统目录");
    expect(cacheModeLabel(undefined)).toBe("未知");
  });
});
