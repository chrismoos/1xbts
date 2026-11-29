"use client";

import { useEffect, useState } from "react";
import { ErrorNotice } from "@/components/error-notice";
import { apiFetch } from "@/lib/api-client";
import type { BtsConfig } from "@/lib/proto/bsc/v1/service";

const MIN_DB = -40;
const STEP_DB = 0.5;
// 0.30 is the level the forward composite is tested clean at under load.
const CLEAN_MAX = 0.3;
const CLIP_EXPECTED_ABOVE = 0.5;
const SCALE_MARKS = [-40, -30, -20, -10, 0];

const toDb = (linear: number) => 20 * Math.log10(linear);
const toLinear = (db: number) => Math.pow(10, db / 20);
const snap = (db: number) => Math.min(0, Math.max(MIN_DB, Math.round(db / STEP_DB) * STEP_DB));
const percent = (db: number) => ((Math.min(0, Math.max(MIN_DB, db)) - MIN_DB) / -MIN_DB) * 100;
const formatLinear = (linear: number) => `×${linear.toFixed(linear < 0.1 ? 3 : 2)}`;
const formatDb = (db: number) => `${db < 0 ? "−" : ""}${Math.abs(db).toFixed(1)}`;

function zone(linear: number) {
  if (linear > CLIP_EXPECTED_ABOVE + 1e-3) {
    return { label: "Clipping expected", className: "bg-badge-red-bg text-badge-red-text", confirm: true };
  }
  if (linear > CLEAN_MAX + 1e-2) {
    return { label: "Peaks may clip", className: "bg-badge-yellow-bg text-badge-yellow-text", confirm: false };
  }
  return { label: "Clean", className: "bg-badge-green-bg text-badge-green-text", confirm: false };
}

export function TxBackoffDialog({
  config,
  label,
  endpoint,
  onApplied,
  onClose,
}: {
  config: BtsConfig;
  label?: string | null;
  endpoint: string;
  onApplied: (txDigitalBackoff: number) => void;
  onClose: () => void;
}) {
  const live = config.txDigitalBackoff;
  const configured = config.configuredTxDigitalBackoff || live;
  const [sliderDb, setSliderDb] = useState(() => snap(toDb(live)));
  const [busy, setBusy] = useState(false);
  const [applied, setApplied] = useState(false);
  const [error, setError] = useState<unknown>(null);

  useEffect(() => {
    setSliderDb(snap(toDb(live)));
  }, [live]);

  useEffect(() => {
    const onKey = (event: KeyboardEvent) => event.key === "Escape" && onClose();
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [onClose]);

  const dirty = Math.abs(sliderDb - snap(toDb(live))) > 1e-6;
  const shown = dirty ? toLinear(sliderDb) : live;
  const shownDb = toDb(shown);
  const deltaDb = shownDb - toDb(configured);
  const shownZone = zone(shown);
  const differsFromConfig = Math.abs(toDb(live) - toDb(configured)) > 0.05;

  async function send(value: number) {
    setBusy(true);
    try {
      const result = await apiFetch<{ txDigitalBackoff: number }>(
        endpoint,
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ txDigitalBackoff: value }),
        },
        "change the TX digital backoff",
      );
      onApplied(result.txDigitalBackoff);
      setApplied(true);
      setError(null);
    } catch (err) {
      setError(err);
    } finally {
      setBusy(false);
    }
  }

  function apply() {
    if (shownZone.confirm && !window.confirm("Clipping is expected at this level. Apply anyway?")) return;
    void send(toLinear(sliderDb));
  }

  return (
    <div
      className="fixed inset-0 z-50 grid place-items-center bg-black/55 p-4"
      onClick={(event) => event.target === event.currentTarget && onClose()}
      role="dialog"
      aria-modal="true"
      aria-label="TX digital backoff"
    >
      <div className="w-full max-w-2xl rounded-xl border border-border bg-surface-solid shadow-2xl">
        <div className="flex items-center justify-between border-b border-border px-4 py-3">
          <span className="text-sm font-semibold text-primary">
            {label ? `TX digital backoff · ${label}` : "TX digital backoff"}
          </span>
          <button type="button" onClick={onClose} className="text-muted hover:text-secondary" aria-label="Close">
            ✕
          </button>
        </div>
        <div className="p-4">
          {differsFromConfig && (
            <p className="mb-3 text-xs text-accent-amber">
              Live value differs from config. A restart returns to {formatLinear(configured)}
            </p>
          )}
      <div className="mb-3 flex flex-wrap items-baseline gap-x-3.5 gap-y-1">
        <span className="font-mono text-3xl font-semibold text-primary">{formatLinear(shown)}</span>
        <span className="font-mono text-sm text-muted">{formatDb(shownDb)} dBFS average</span>
        {Math.abs(deltaDb) >= 0.05 && (
          <span className="font-mono text-sm text-muted">
            {deltaDb > 0 ? "+" : "−"}
            {Math.abs(deltaDb).toFixed(1)} dB vs config
          </span>
        )}
        <span className={`rounded-full px-2 py-0.5 text-xs ${shownZone.className}`}>{shownZone.label}</span>
      </div>

      <div className="relative h-[38px]">
        <div className="absolute inset-x-0 top-[14px] flex h-[10px] overflow-hidden rounded-[5px]">
          <span className="bg-accent-green opacity-55" style={{ width: `${percent(toDb(CLEAN_MAX))}%` }} />
          <span
            className="bg-accent-amber opacity-70"
            style={{ width: `${percent(toDb(CLIP_EXPECTED_ABOVE)) - percent(toDb(CLEAN_MAX))}%` }}
          />
          <span className="flex-1 bg-accent-red opacity-75" />
        </div>
        <div
          className="absolute top-2 h-[22px] w-0.5 -translate-x-px bg-accent-indigo-text"
          style={{ left: `${percent(toDb(configured))}%` }}
        >
          <span className="absolute -top-[17px] left-1/2 -translate-x-1/2 whitespace-nowrap text-[10px] text-accent-indigo-text">
            config {formatLinear(configured)}
          </span>
        </div>
        <input
          type="range"
          className="backoff-range absolute inset-x-0 top-2 m-0 h-[22px] w-full"
          min={MIN_DB}
          max={0}
          step={STEP_DB}
          value={sliderDb}
          disabled={busy}
          aria-label="TX digital backoff in dB"
          onChange={(event) => {
            setSliderDb(Number(event.target.value));
            setApplied(false);
          }}
        />
      </div>
      <div className="mt-0.5 flex justify-between font-mono text-[11px] leading-tight text-dimmed">
        {SCALE_MARKS.map((db) => (
          <span key={db}>
            {db === MIN_DB || db === 0 ? `${formatDb(db).replace(".0", "")} dB` : formatDb(db).replace(".0", "")}
            <br />
            {formatLinear(toLinear(db))}
          </span>
        ))}
      </div>

      <div className="mt-3.5 flex flex-wrap items-center justify-between gap-3">
        <div className="min-h-5 text-sm">
          {dirty ? (
            <span className="text-muted">Not applied. The cell is at {formatLinear(live)}.</span>
          ) : applied ? (
            <span className="text-accent-green">Applied.</span>
          ) : null}
        </div>
        <div className="flex gap-2">
          <button
            type="button"
            onClick={() => void send(configured)}
            disabled={busy || (!dirty && !differsFromConfig)}
            className="rounded border border-border-input bg-surface-solid px-3 py-1.5 text-sm text-secondary disabled:opacity-50"
          >
            Reset to config
          </button>
          <button
            type="button"
            onClick={apply}
            disabled={busy || !dirty}
            className="rounded border border-accent-indigo/40 bg-accent-indigo-bg px-3 py-1.5 text-sm text-accent-indigo-text disabled:opacity-50"
          >
            {dirty && shownZone.confirm ? "Apply (confirm)" : "Apply"}
          </button>
        </div>
      </div>

      <div className="mt-3 flex flex-wrap gap-x-4 gap-y-1 text-xs text-muted">
        <span>
          <i className="mr-1.5 inline-block h-2.5 w-2.5 rounded-sm bg-accent-green align-[-1px]" />
          Tested clean under load (up to ×0.30)
        </span>
        <span>
          <i className="mr-1.5 inline-block h-2.5 w-2.5 rounded-sm bg-accent-amber align-[-1px]" />
          Peaks may clip under load (×0.30 to ×0.50)
        </span>
        <span>
          <i className="mr-1.5 inline-block h-2.5 w-2.5 rounded-sm bg-accent-red align-[-1px]" />
          Clipping expected (above ×0.50)
        </span>
      </div>
      <ErrorNotice error={error} />
        </div>
      </div>
    </div>
  );
}
