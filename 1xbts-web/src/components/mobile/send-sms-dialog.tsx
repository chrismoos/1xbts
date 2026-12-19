"use client";

import { useEffect, useRef, useState } from "react";
import { apiFetch } from "@/lib/api-client";
import { ResultNotice, type ActionResult } from "@/components/error-notice";

import { SmsComposeOptions, SmsEncodingPreview, useSmsPreview, type SmsOptions } from "./sms-compose-options";

export function SendSmsDialog({
  open,
  onClose,
  phoneNumber,
  imsi,
  onSent,
}: {
  open: boolean;
  onClose: () => void;
  phoneNumber?: string;
  imsi?: string;
  onSent?: (to: string) => void;
}) {
  const [from, setFrom] = useState("5551234");
  const [text, setText] = useState("");
  const [options, setOptions] = useState<SmsOptions>({});
  const preview = useSmsPreview(open ? text : "", from, options);
  const [sending, setSending] = useState(false);
  const [result, setResult] = useState<ActionResult | null>(null);
  const textRef = useRef<HTMLTextAreaElement>(null);
  // onClose changes on every live event. Depending on it steals focus.
  const onCloseRef = useRef(onClose);
  useEffect(() => {
    onCloseRef.current = onClose;
  }, [onClose]);

  useEffect(() => {
    if (!open) return;
    setResult(null);
    textRef.current?.focus();
    const onKey = (e: KeyboardEvent) => e.key === "Escape" && onCloseRef.current();
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [open]);

  if (!open) return null;

  const send = async () => {
    if (!text.trim()) return;
    setSending(true);
    setResult(null);
    try {
      await apiFetch(
        "/api/sms",
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            originatingNumber: from,
            text,
            options,
            destinationNumber: phoneNumber || undefined,
            destinationImsi: phoneNumber ? undefined : imsi || undefined,
          }),
        },
        "send the message",
      );
      setResult({ ok: true, text: "Message accepted for delivery." });
      setText("");
      onSent?.(phoneNumber || (imsi ? `IMSI ${imsi}` : "the mobile"));
      onClose();
    } catch (err) {
      setResult({ ok: false, error: err });
    } finally {
      setSending(false);
    }
  };

  return (
    <div
      className="fixed inset-0 z-50 grid place-items-center bg-black/55 p-4"
      onClick={(e) => e.target === e.currentTarget && onClose()}
      role="dialog"
      aria-modal="true"
      aria-label="Send SMS"
    >
      <div className="max-h-[90dvh] w-full max-w-md overflow-y-auto rounded-xl border border-border bg-surface-solid shadow-2xl">
        <div className="flex items-center justify-between border-b border-border px-4 py-3">
          <span className="text-sm font-semibold text-primary">Send SMS to {phoneNumber || (imsi ? `IMSI ${imsi}` : "this mobile")}</span>
          <button type="button" onClick={onClose} className="text-muted hover:text-secondary" aria-label="Close">
            ✕
          </button>
        </div>
        <div className="space-y-3 p-4">
          <label className="flex items-center gap-3 text-xs text-muted">
            From
            <input
              type="text"
              value={from}
              onChange={(e) => setFrom(e.target.value)}
              className="w-36 glass-input font-mono"
            />
          </label>
          <textarea
            ref={textRef}
            value={text}
            onChange={(e) => setText(e.target.value)}
            rows={4}
            aria-label="Message text"
            className="w-full glass-input resize-none"
            placeholder="Text message"
          />
          <SmsEncodingPreview text={text} state={preview} />
          <SmsComposeOptions value={options} onChange={setOptions} />
          <div className="flex items-center justify-end gap-3">
            <div className="flex gap-2">
              <button
                type="button"
                onClick={onClose}
                className="px-3 py-1.5 text-sm rounded border border-border text-secondary hover:bg-surface-raised"
              >
                Cancel
              </button>
              <button
                type="button"
                onClick={send}
                disabled={sending || !text.trim() || preview.pending || preview.error != null}
                className="px-4 py-1.5 text-sm rounded bg-accent-green-bg text-accent-green border border-accent-green/20 hover:bg-accent-green/15 disabled:opacity-50"
              >
                {sending ? "Sending..." : "Send"}
              </button>
            </div>
          </div>
          {result && (
            <ResultNotice result={result} />
          )}
        </div>
      </div>
    </div>
  );
}
