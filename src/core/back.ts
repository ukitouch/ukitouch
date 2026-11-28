import { useEffect, useRef } from "react";

type BackFn = () => boolean;

/** LIFO stack */
const stack: BackFn[] = [];
let fallback: BackFn | null = null;

export function setBackFallback(fn: BackFn | null): void {
  fallback = fn;
}

/**
 * Handle one hardware back press.
 *
 * @returns `true` when the press was consumed.
 */
export function invokeBack(): boolean {
  for (let i = stack.length - 1; i >= 0; i--) {
    if (stack[i]()) return true;
  }
  return fallback?.() ?? false;
}

/**
 * Register a handler for the hardware back button.
 * Handlers run from the deepest mounted component up.
 * 
 * @param fn - return `true` when the press was consumed,
 * `false` to pass it on, ending at the shell default:
 * leave the current page, or quit on Home.
 */
export function useBack(fn: BackFn): void {
  const ref = useRef(fn);
  ref.current = fn;
  useEffect(() => {
    const wrapper = () => ref.current();
    stack.push(wrapper);
    return () => {
      const i = stack.lastIndexOf(wrapper);
      if (i >= 0) stack.splice(i, 1);
    };
  }, []);
}
