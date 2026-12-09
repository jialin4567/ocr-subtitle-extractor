import { useEffect, useRef } from "react";

export function useDebounce<T extends (...args: never[]) => void>(fn: T, delay = 300): T {
  const timer = useRef<number | undefined>(undefined);
  const fnRef = useRef(fn);
  fnRef.current = fn;
  useEffect(() => () => window.clearTimeout(timer.current), []);
  return ((...args: Parameters<T>) => {
    window.clearTimeout(timer.current);
    timer.current = window.setTimeout(() => fnRef.current(...args), delay);
  }) as T;
}
