import {
  useCallback,
  useEffect,
  useRef,
  useState,
  type PointerEvent as ReactPointerEvent,
  type RefObject,
} from "react";

import type { RoiDto } from "../ipc/types";
import { applyRoiDrag, MIN_ROI, roiFromPoints, type RoiDragMode } from "../lib/roi";

interface DragSession {
  mode: RoiDragMode;
  pointerId: number;
  startX: number;
  startY: number;
  startRoi: RoiDto;
  id?: string;
  onChange: (roi: RoiDto) => void;
}

export interface RoiDragTarget {
  id?: string;
  roi?: RoiDto;
  onChange?: (roi: RoiDto) => void;
}

export interface UseRoiDragOptions {
  roi: RoiDto;
  onChange: (roi: RoiDto) => void;
  /** 画布（图片显示区域）引用，用于把像素位移换算成相对比例。 */
  boundsRef: RefObject<HTMLElement>;
  minSize?: number;
}

/** 指针拖拽 + Esc 取消；ROI 始终以相对比例计算，窗口缩放不漂移。 */
export function useRoiDrag({ roi, onChange, boundsRef, minSize = MIN_ROI }: UseRoiDragOptions) {
  const [session, setSession] = useState<DragSession | null>(null);
  const [draft, setDraft] = useState<RoiDto | null>(null);
  const roiRef = useRef(roi);
  roiRef.current = roi;
  const captureRef = useRef<{ element: HTMLElement; pointerId: number } | null>(null);

  const releaseCapture = useCallback(() => {
    const capture = captureRef.current;
    captureRef.current = null;
    if (!capture) return;
    try {
      capture.element.releasePointerCapture?.(capture.pointerId);
    } catch {
      // 指针已释放/元素已卸载时忽略。
    }
  }, []);

  const begin = useCallback(
    (
      mode: RoiDragMode,
      event: ReactPointerEvent<HTMLElement>,
      target?: RoiDragTarget,
    ) => {
      if (event.button !== 0) return;
      event.preventDefault();
      event.stopPropagation();
      const capture = boundsRef.current ?? (event.currentTarget as HTMLElement | null);
      capture?.setPointerCapture?.(event.pointerId);
      captureRef.current = capture ? { element: capture, pointerId: event.pointerId } : null;
      const rect = boundsRef.current?.getBoundingClientRect();
      let startRoi = target?.roi ?? roiRef.current;
      if (mode === "create" && rect && rect.width > 0 && rect.height > 0) {
        const x = (event.clientX - rect.left) / rect.width;
        const y = (event.clientY - rect.top) / rect.height;
        startRoi = { x, y, w: 0, h: 0 };
        setDraft(startRoi);
      }
      setSession({
        mode,
        pointerId: event.pointerId,
        startX: event.clientX,
        startY: event.clientY,
        startRoi,
        id: target?.id,
        onChange: target?.onChange ?? onChange,
      });
    },
    [boundsRef, onChange],
  );

  useEffect(() => releaseCapture, [releaseCapture]);

  const move = useCallback(
    (event: ReactPointerEvent<HTMLElement>) => {
      if (!session || event.pointerId !== session.pointerId) return;
      const rect = boundsRef.current?.getBoundingClientRect();
      if (!rect || rect.width === 0 || rect.height === 0) return;
      const dx = (event.clientX - session.startX) / rect.width;
      const dy = (event.clientY - session.startY) / rect.height;
      const next =
        session.mode === "create"
          ? roiFromPoints(
              session.startRoi.x,
              session.startRoi.y,
              session.startRoi.x + dx,
              session.startRoi.y + dy,
              minSize,
            )
          : applyRoiDrag(session.startRoi, session.mode, dx, dy, minSize);
      setDraft(next);
      session.onChange(next);
    },
    [boundsRef, minSize, session],
  );

  const end = useCallback(
    (event: ReactPointerEvent<HTMLElement>) => {
      if (!session || event.pointerId !== session.pointerId) return;
      releaseCapture();
      setSession(null);
      setDraft(null);
    },
    [releaseCapture, session],
  );

  const cancel = useCallback(() => {
    if (!session) return;
    releaseCapture();
    session.onChange(session.startRoi);
    setSession(null);
    setDraft(null);
  }, [releaseCapture, session]);

  useEffect(() => {
    if (!session) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      event.preventDefault();
      event.stopPropagation();
      releaseCapture();
      session.onChange(session.startRoi);
      setSession(null);
      setDraft(null);
    };
    document.addEventListener("keydown", onKeyDown, true);
    return () => document.removeEventListener("keydown", onKeyDown, true);
  }, [releaseCapture, session]);

  return {
    viewRoi: draft ?? roi,
    dragging: session !== null,
    dragId: session?.id,
    mode: session?.mode,
    begin,
    move,
    end,
    cancel,
  };
}
