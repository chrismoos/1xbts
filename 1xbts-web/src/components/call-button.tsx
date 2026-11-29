"use client";

import { useEffect, useRef, useState } from "react";

const DEFAULT_SERVICE_OPTION = 3;
const VOICE_CODECS: [serviceOption: number, label: string, detail: string][] = [
  [DEFAULT_SERVICE_OPTION, "EVRC", "SO 3 · default"],
  [32768, "QCELP 13K", "SO 32768 · RC2"],
];

const VARIANTS = {
  green: {
    button:
      "text-xs px-3 py-1.5 bg-accent-green-bg text-accent-green border border-accent-green/20 hover:bg-accent-green/15",
    arrow: "border-l-0 px-2",
  },
  blue: {
    button: "text-xs px-4 py-2 bg-accent-blue hover:bg-accent-blue/80 text-primary border border-transparent",
    arrow: "border-l-white/25 px-2.5",
  },
};

export function CallButton({
  label,
  pendingLabel = "Calling...",
  pending,
  disabled,
  variant = "green",
  onCall,
}: {
  label: string;
  pendingLabel?: string;
  pending: boolean;
  disabled?: boolean;
  variant?: keyof typeof VARIANTS;
  onCall: (serviceOption: number) => void;
}) {
  const [open, setOpen] = useState(false);
  const root = useRef<HTMLDivElement>(null);
  const style = VARIANTS[variant];
  const blocked = pending || !!disabled;

  useEffect(() => {
    if (!open) return;
    const onClick = (event: MouseEvent) => {
      if (!root.current?.contains(event.target as Node)) setOpen(false);
    };
    const onKey = (event: KeyboardEvent) => event.key === "Escape" && setOpen(false);
    document.addEventListener("mousedown", onClick);
    document.addEventListener("keydown", onKey);
    return () => {
      document.removeEventListener("mousedown", onClick);
      document.removeEventListener("keydown", onKey);
    };
  }, [open]);

  return (
    <div ref={root} className="relative inline-flex">
      <button
        type="button"
        onClick={() => onCall(DEFAULT_SERVICE_OPTION)}
        disabled={blocked}
        className={`rounded-l transition-colors disabled:opacity-50 ${style.button}`}
      >
        {pending ? pendingLabel : label}
      </button>
      <button
        type="button"
        onClick={() => setOpen((prev) => !prev)}
        disabled={blocked}
        aria-label="Call with another codec"
        aria-haspopup="menu"
        aria-expanded={open}
        className={`rounded-r transition-colors disabled:opacity-50 ${style.button} ${style.arrow}`}
      >
        <svg
          width="10"
          height="10"
          viewBox="0 0 10 10"
          className={`block transition-transform ${open ? "rotate-180" : ""}`}
        >
          <path
            d="M1.5 3.5 5 7l3.5-3.5"
            fill="none"
            stroke="currentColor"
            strokeWidth="1.5"
            strokeLinecap="round"
            strokeLinejoin="round"
          />
        </svg>
      </button>
      {open && (
        <div
          role="menu"
          className="absolute left-0 top-[calc(100%+6px)] z-20 min-w-[230px] rounded-lg border border-border-input bg-popover p-1 shadow-2xl"
        >
          <div className="px-2.5 pb-1 pt-1.5 text-[10px] uppercase tracking-wider text-muted">Call with</div>
          {VOICE_CODECS.map(([serviceOption, codec, detail]) => (
            <button
              key={serviceOption}
              type="button"
              role="menuitem"
              onClick={() => {
                setOpen(false);
                onCall(serviceOption);
              }}
              className="flex w-full items-baseline justify-between gap-4 rounded px-2.5 py-1.5 text-left text-[13px] text-secondary hover:bg-surface-raised"
            >
              {codec}
              <span className="whitespace-nowrap font-mono text-[11px] text-muted">{detail}</span>
            </button>
          ))}
        </div>
      )}
    </div>
  );
}
