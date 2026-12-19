"use client";

import { useEffect, useState } from "react";
import { apiFetch } from "@/lib/api-client";
import { ErrorNotice } from "@/components/error-notice";
import { smsEncodingName } from "@/lib/sms-encoding";
import { SmsTextEncoding, SmsConcatMethod, SmsUnencodablePolicy, type BearerOptions, type PreviewMtEncodingResponse } from "@/lib/proto/smsc/v1/service";

export type SmsOptions = Partial<BearerOptions>;

export function useSmsPreview(text: string, from: string, options?: SmsOptions) {
  const input = JSON.stringify({ text, originatingNumber: from, options });
  const [state, setState] = useState<{ input: string; preview?: PreviewMtEncodingResponse; error?: unknown }>();
  useEffect(() => {
    if (!text) return;
    const abort = new AbortController();
    const timer = setTimeout(() => {
      apiFetch<PreviewMtEncodingResponse>("/api/sms/preview", {
        method: "POST", headers: { "Content-Type": "application/json" }, body: input, signal: abort.signal,
      }, "preview the message encoding")
        .then((preview) => { if (!abort.signal.aborted) setState({ input, preview }); })
        .catch((error) => { if (!abort.signal.aborted) setState({ input, error }); });
    }, 250);
    return () => { clearTimeout(timer); abort.abort(); };
  }, [input, text]);
  const current = state?.input === input ? state : undefined;
  return { preview: current?.preview, error: current?.error, pending: !!text && !current };
}

export function SmsEncodingPreview({ text, state }: { text: string; state: ReturnType<typeof useSmsPreview> }) {
  return (
    <div className="space-y-2 text-xs text-muted" aria-live="polite">
      <p>{Array.from(text).length} characters{state.pending ? " · Checking encoding…" : state.preview ? ` · ${smsEncodingName(state.preview.encoding)} · ${state.preview.segments} ${state.preview.segments === 1 ? "part" : "parts"}` : ""}</p>
      {state.preview?.degraded && <p className="text-accent-amber">Some characters will be replaced to fit the selected encoding.</p>}
      {state.error != null && <ErrorNotice error={state.error} />}
    </div>
  );
}

export function SmsComposeOptions({ value, onChange }: { value: SmsOptions; onChange: (value: SmsOptions) => void }) {
  return (
    <details className="text-xs text-muted">
      <summary className="cursor-pointer py-1 text-secondary">Message options</summary>
      <div className="grid grid-cols-1 gap-3 pt-3 sm:grid-cols-2">
        <label className="space-y-1">Text encoding
          <select className="glass-input w-full" value={value.textEncoding ?? "default"} onChange={(event) => onChange({ ...value, textEncoding: event.target.value === "default" ? undefined : Number(event.target.value) })}>
            <option value="default">Use network default</option>
            <option value={SmsTextEncoding.SMS_TEXT_ENCODING_AUTO}>Auto (ASCII or Unicode)</option>
            <option value={SmsTextEncoding.SMS_TEXT_ENCODING_ASCII}>7-bit ASCII</option>
            <option value={SmsTextEncoding.SMS_TEXT_ENCODING_LATIN}>Latin</option>
            <option value={SmsTextEncoding.SMS_TEXT_ENCODING_UNICODE}>Unicode (UTF-16)</option>
            <option value={SmsTextEncoding.SMS_TEXT_ENCODING_GSM7}>GSM 7-bit</option>
          </select>
        </label>
        <label className="space-y-1">Long messages
          <select className="glass-input w-full" value={value.concat ?? "default"} onChange={(event) => onChange({ ...value, concat: event.target.value === "default" ? undefined : Number(event.target.value) })}>
            <option value="default">Use network default</option>
            <option value={SmsConcatMethod.SMS_CONCAT_METHOD_HEADER}>Joined parts (WEMT headers)</option>
            <option value={SmsConcatMethod.SMS_CONCAT_METHOD_TEXT_PREFIX}>Numbered parts</option>
            <option value={SmsConcatMethod.SMS_CONCAT_METHOD_OFF}>Single part only</option>
          </select>
        </label>
        <label className="space-y-1 sm:col-span-2">Characters outside the selected encoding
          <select className="glass-input w-full" value={value.unencodable ?? "default"} onChange={(event) => onChange({ ...value, unencodable: event.target.value === "default" ? undefined : Number(event.target.value) })}>
            <option value="default">Use network default</option>
            <option value={SmsUnencodablePolicy.SMS_UNENCODABLE_POLICY_REJECT}>Reject the message</option>
            <option value={SmsUnencodablePolicy.SMS_UNENCODABLE_POLICY_REPLACE}>Replace unsupported characters</option>
          </select>
        </label>
        <label className="space-y-1">Priority
          <select className="glass-input w-full" value={value.priority ?? 0} onChange={(event) => onChange({ ...value, priority: Number(event.target.value) })}>
            {["Normal", "Interactive", "Urgent", "Emergency"].map((label, index) => <option key={label} value={index}>{label}</option>)}
          </select>
        </label>
        <label className="space-y-1">Callback number
          <input className="glass-input w-full" type="tel" value={value.callbackNumber ?? ""} onChange={(event) => onChange({ ...value, callbackNumber: event.target.value || undefined })} />
        </label>
        <label className="flex items-center gap-2"><input type="checkbox" checked={value.userAckRequested ?? false} onChange={(event) => onChange({ ...value, userAckRequested: event.target.checked })} /><span className="min-w-0 break-words">Request user acknowledgment</span></label>
        <label className="flex items-center gap-2"><input type="checkbox" checked={value.readAckRequested ?? false} onChange={(event) => onChange({ ...value, readAckRequested: event.target.checked })} /><span className="min-w-0 break-words">Request read acknowledgment</span></label>
      </div>
      <p className="mt-2">Overrides apply to this message only. Joined parts and acknowledgments depend on handset support.</p>
    </details>
  );
}
