import { useEffect, useState } from "react";
import { Button } from "./Button";

export interface PromptProps {
  open: boolean;
  title: string;
  /** Initial input content. */
  value: string;
  placeholder?: string;
  /** Shown above the input. */
  tip?: string;
  /** Commit `value`. Resolve to an promise to keep the prompt open. */
  onSave: (value: string) => Promise<string | void>;
  onClose: () => void;
}

/** A single-line text prompt. */
export function Prompt({
  open,
  title,
  value,
  placeholder,
  tip,
  onSave,
  onClose,
}: PromptProps) {
  const [mounted, setMounted] = useState(false);
  const [animateIn, setAnimateIn] = useState(false);
  const [draft, setDraft] = useState(value);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    if (open) {
      setDraft(value);
      setError("");
      setMounted(true);
      setAnimateIn(false);
      const raf = requestAnimationFrame(() => setAnimateIn(true));
      return () => cancelAnimationFrame(raf);
    }
    setAnimateIn(false);
    const timer = setTimeout(() => setMounted(false), 150);
    return () => clearTimeout(timer);
  }, [open]);

  useEffect(() => {
    if (!open) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") onClose();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [open, onClose]);

  const commit = async () => {
    if (busy) return;
    setBusy(true);
    const failure = await onSave(draft).catch((e) =>
      e instanceof Error ? e.message : String(e)
    );
    setBusy(false);
    if (failure) setError(failure);
    else onClose();
  };

  if (!mounted) return null;

  const overlayClasses = animateIn ? "opacity-100" : "opacity-0";
  const contentClasses = animateIn
    ? "opacity-100 scale-100 translate-y-0"
    : "opacity-0 scale-95 translate-y-2";

  return (
    <div
      className={`fixed inset-0 z-50 m-5 flex items-center justify-center bg-dim transition-all duration-150 ease-out ${overlayClasses}`}
      onClick={onClose}
    >
      <div
        className={`rounded-md shadow-lg p-4 w-96 flex flex-col gap-3 bg-window transition-all duration-150 ease-out ${contentClasses}`}
        onClick={(e) => e.stopPropagation()}
      >
        <h2 className="text-sm font-semibold text-1">{title}</h2>

        {tip && (
          <p className="text-xs font-mono text-2 -mt-1">
            {tip}
          </p>
        )}

        <div className="relative">
          <input
            type="text"
            value={draft}
            autoFocus
            placeholder={placeholder}
            onChange={(e) => setDraft(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter") {
                e.preventDefault();
                commit();
              }
            }}
            className={`w-full px-3 py-1.5 pr-8 rounded-md text-sm font-mono outline-none input-border ${error ? "border-warn" : ""
              }`}
          />
          {draft && (
            <button
              title="Clear"
              onClick={() => setDraft("")}
              className="absolute right-2 top-1/2 -translate-y-1/2 p-1 rounded interactive-text-1"
            >
              <svg
                xmlns="http://www.w3.org/2000/svg"
                width="14"
                height="14"
                viewBox="0 0 24 24"
                fill="none"
                stroke="currentColor"
                strokeWidth="2"
                strokeLinecap="round"
                strokeLinejoin="round"
              >
                <path d="M18 6 6 18" />
                <path d="m6 6 12 12" />
              </svg>
            </button>
          )}
        </div>

        {error && <p className="text-xs text-warn -mt-1">{error}</p>}

        <div className="flex justify-end gap-2">
          <Button onClick={onClose}>Cancel</Button>
          <Button variant="normal" onClick={commit} disabled={busy}>
            Save
          </Button>
        </div>
      </div>
    </div>
  );
}
