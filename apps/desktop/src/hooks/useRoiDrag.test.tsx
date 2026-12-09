import { act, renderHook } from "@testing-library/react";
import type { RefObject } from "react";
import { describe, expect, it, vi } from "vitest";

import type { RoiDto } from "../ipc/types";
import { useRoiDrag } from "./useRoiDrag";

function pointer(pointerId: number, clientX: number, clientY: number): React.PointerEvent<HTMLElement> {
  return {
    pointerId,
    clientX,
    clientY,
    button: 0,
    preventDefault: () => {},
    stopPropagation: () => {},
  } as unknown as React.PointerEvent<HTMLElement>;
}

function boundsRef(): RefObject<HTMLElement> {
  return {
    current: {
      getBoundingClientRect: () => ({
        left: 0,
        top: 0,
        width: 400,
        height: 200,
        right: 400,
        bottom: 200,
        x: 0,
        y: 0,
        toJSON: () => ({}),
      }),
      setPointerCapture: vi.fn(),
      releasePointerCapture: vi.fn(),
    } as unknown as HTMLElement,
  };
}

const start: RoiDto = { x: 0.1, y: 0.1, w: 0.3, h: 0.3 };

describe("useRoiDrag", () => {
  it("指针拖拽按比例换算并在 Esc 时恢复", () => {
    const onChange = vi.fn();
    const ref = boundsRef();
    const { result } = renderHook(() =>
      useRoiDrag({ roi: start, onChange, boundsRef: ref }),
    );

    act(() => result.current.begin("se", pointer(1, 0, 0)));
    expect(result.current.dragging).toBe(true);

    act(() => result.current.move(pointer(1, 40, 20)));
    expect(onChange).toHaveBeenLastCalledWith({
      x: 0.1,
      y: 0.1,
      w: 0.4,
      h: 0.4,
    });

    act(() => {
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" }));
    });
    expect(onChange).toHaveBeenLastCalledWith(start);
    expect(result.current.dragging).toBe(false);
    expect(ref.current!.releasePointerCapture).toHaveBeenCalledWith(1);
  });

  it("非按下指针的移动事件被忽略", () => {
    const onChange = vi.fn();
    const { result } = renderHook(() =>
      useRoiDrag({ roi: start, onChange, boundsRef: boundsRef() }),
    );
    act(() => result.current.begin("move", pointer(1, 0, 0)));
    act(() => result.current.move(pointer(2, 200, 100)));
    expect(onChange).not.toHaveBeenCalled();
  });
});
