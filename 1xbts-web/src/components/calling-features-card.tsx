"use client";

import { useCallback, useEffect, useRef, useState } from "react";
import { Card } from "@/components/card";
import { apiFetch } from "@/lib/api-client";
import { ErrorNotice } from "@/components/error-notice";
import { useEventStream } from "@/lib/use-event-stream";

const MAX_ACTIVITY = 8;

/** `SupplementaryServiceEvent` in its JSON form. */
interface SupplementaryActivity {
  at?: string;
  callId?: string;
  subscriberId?: string;
  action?: string;
  state?: string;
  otherPartyNumber?: string;
  dialedDigits?: string;
}

function enumLabel(value: string | undefined, prefix: string): string {
  if (!value) return "";
  const words = value.replace(prefix, "").toLowerCase().split("_");
  const text = words.join(" ");
  return text.charAt(0).toUpperCase() + text.slice(1);
}

/** The HLR rejects longer names. */
const CALLER_ID_NAME_MAX_CHARS = 32;

interface ServiceProfile {
  callWaitingAuthorized: boolean;
  callWaitingActive: boolean;
  threeWayCallingAuthorized: boolean;
  cnipAuthorized: boolean;
  cnapAuthorized: boolean;
  cnirMode: number;
  doNotDisturb: boolean;
  terminationDenied: boolean;
  originationRestriction: number;
  originationSingleNumber: string;
  voicemailEnabled: boolean;
  callerIdName: string;
  messageWaitingCount: number;
  messageWaitingNotified?: number;
  forwarding: CallForwarding[];
}

/** `CallForwarding` in its JSON form. */
interface CallForwarding {
  condition: number;
  authorized: boolean;
  active: boolean;
  forwardTo: string;
  toVoicemail: boolean;
  noAnswerSeconds: number;
}

const FORWARDING_CONDITIONS: { condition: number; label: string; code: string }[] = [
  { condition: 1, label: "Always", code: "*72" },
  { condition: 2, label: "When busy", code: "*90" },
  { condition: 3, label: "When not answered or unreachable", code: "*92" },
];

function forwardingRow(profile: ServiceProfile, condition: number): CallForwarding {
  return (
    profile.forwarding?.find((row) => row.condition === condition) ?? {
      condition,
      authorized: true,
      active: false,
      forwardTo: "",
      toVoicemail: false,
      noAnswerSeconds: 0,
    }
  );
}

type BooleanFeature =
  | "callWaitingAuthorized"
  | "callWaitingActive"
  | "threeWayCallingAuthorized"
  | "cnipAuthorized"
  | "cnapAuthorized"
  | "voicemailEnabled"
  | "doNotDisturb"
  | "terminationDenied";

const CNIR_MODES: { value: number; label: string }[] = [
  { value: 0, label: "Shown unless *67 is dialed" },
  { value: 2, label: "Withheld unless *82 is dialed" },
  { value: 3, label: "Always withheld" },
  { value: 1, label: "Always shown" },
];

const FEATURES: { key: BooleanFeature; label: string; hint: string }[] = [
  {
    key: "callWaitingAuthorized",
    label: "Call waiting authorized",
    hint: "The subscriber may use call waiting.",
  },
  {
    key: "callWaitingActive",
    label: "Call waiting active",
    hint: "A second call during a call is offered with a tone instead of busy.",
  },
  {
    key: "threeWayCallingAuthorized",
    label: "Three-way calling authorized",
    hint: "The subscriber may add a third party to a call.",
  },
  {
    key: "cnipAuthorized",
    label: "Caller number display",
    hint: "Incoming calls show the caller's number.",
  },
  {
    key: "cnapAuthorized",
    label: "Caller name display",
    hint: "Incoming calls show the caller's name.",
  },
  {
    key: "voicemailEnabled",
    label: "Voicemail indicator",
    hint: "The handset shows the number of waiting voice messages.",
  },
  {
    key: "doNotDisturb",
    label: "Do not disturb",
    hint: "Incoming calls are not offered. They follow no-answer forwarding when it is active.",
  },
  {
    key: "terminationDenied",
    label: "Incoming calls barred",
    hint: "Every incoming call is rejected.",
  },
];

const ORIGINATION_RESTRICTIONS: { value: number; label: string }[] = [
  { value: 0, label: "Any number" },
  { value: 1, label: "None (feature codes only)" },
  { value: 2, label: "Only one number" },
];

export function CallingFeaturesCard({ subscriberId }: { subscriberId: string }) {
  const [profile, setProfile] = useState<ServiceProfile | null>(null);
  // Saves are queued so a click never waits on the previous save.
  const saveQueue = useRef<Promise<void>>(Promise.resolve());
  const [error, setError] = useState<unknown>(null);
  const [activity, setActivity] = useState<SupplementaryActivity[]>([]);
  const url = `/api/subscribers/${encodeURIComponent(subscriberId)}/service-profile`;

  useEventStream(
    "supplementary",
    useCallback(
      (data: string) => {
        const event: SupplementaryActivity = JSON.parse(data);
        if (event.subscriberId !== subscriberId) return;
        setActivity((prev) => [event, ...prev].slice(0, MAX_ACTIVITY));
      },
      [subscriberId],
    ),
  );

  const load = useCallback(async () => {
    try {
      setProfile(await apiFetch<ServiceProfile>(url, undefined, "load the calling features"));
    } catch (e) {
      setError(e);
    }
  }, [url]);

  useEffect(() => {
    let live = true;
    apiFetch<ServiceProfile>(url, undefined, "load the calling features").then(
      (loaded) => live && setProfile(loaded),
      (e) => live && setError(e),
    );
    return () => {
      live = false;
    };
  }, [url]);

  const toggle = (key: BooleanFeature) => {
    if (!profile) return;
    save({ ...profile, [key]: !profile[key] });
  };

  const enqueue = (request: () => Promise<void>) => {
    saveQueue.current = saveQueue.current.then(async () => {
      try {
        await request();
      } catch (e) {
        setError(e);
        await load();
      }
    });
  };

  const setMessageCount = (count: number) => {
    if (!profile) return;
    setError(null);
    setProfile({ ...profile, messageWaitingCount: count });
    enqueue(async () => {
      await apiFetch(
        `/api/subscribers/${encodeURIComponent(subscriberId)}/message-waiting`,
        {
          method: "PUT",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ count }),
        },
        "set the voicemail count",
      );
      await load();
    });
  };

  const saveForwarding = (row: CallForwarding) => {
    if (!profile) return;
    // The HLR rejects an active row without a destination.
    if (!row.toVoicemail && !row.forwardTo) row = { ...row, active: false };
    const others = (profile.forwarding ?? []).filter((entry) => entry.condition !== row.condition);
    save({ ...profile, forwarding: [...others, row] });
  };

  const save = (next: ServiceProfile) => {
    setError(null);
    setProfile(next);
    enqueue(async () => {
      await apiFetch(
        url,
        {
          method: "PUT",
          headers: { "content-type": "application/json" },
          body: JSON.stringify(next),
        },
        "save the calling features",
      );
    });
  };

  return (
    <Card title="Calling Features">
      <ErrorNotice error={error} />
      {profile && (
        <div className="space-y-2 text-sm">
          {FEATURES.map(({ key, label, hint }) => (
            <label key={key} className="flex items-start gap-2">
              <input
                type="checkbox"
                className="mt-1"
                checked={profile[key]}
                onChange={() => toggle(key)}
              />
              <span>
                <span className="block">{label}</span>
                <span className="block text-xs text-muted">{hint}</span>
              </span>
            </label>
          ))}
          <label className="block">
            <span className="block">Caller ID name</span>
            <span className="block text-xs text-muted">
              Shown to people this subscriber calls. Leave empty to use the display name.
            </span>
            <input
              type="text"
              maxLength={CALLER_ID_NAME_MAX_CHARS}
              placeholder="Display name"
              className="mt-1 w-56 rounded border border-border-input bg-transparent px-2 py-1 text-sm"
              defaultValue={profile.callerIdName ?? ""}
              key={`caller-id-name-${profile.callerIdName ?? ""}`}
              onBlur={(e) => {
                const callerIdName = e.target.value.trim();
                if (callerIdName !== (profile.callerIdName ?? "")) save({ ...profile, callerIdName });
              }}
            />
          </label>
          <label className="block">
            <span className="block">Own number on outgoing calls</span>
            <select
              className="mt-1 rounded border border-border-input bg-transparent px-2 py-1 text-sm"
              value={profile.cnirMode}
              onChange={(e) => save({ ...profile, cnirMode: Number(e.target.value) })}
            >
              {CNIR_MODES.map(({ value, label }) => (
                <option key={value} value={value}>
                  {label}
                </option>
              ))}
            </select>
          </label>
          <label className="block">
            <span className="block">Outgoing calls allowed to</span>
            <span className="mt-1 flex flex-wrap items-center gap-2">
              <select
                className="rounded border border-border-input bg-transparent px-2 py-1 text-sm"
                value={profile.originationRestriction}
                onChange={(e) => save({ ...profile, originationRestriction: Number(e.target.value) })}
              >
                {ORIGINATION_RESTRICTIONS.map(({ value, label }) => (
                  <option key={value} value={value}>
                    {label}
                  </option>
                ))}
              </select>
              {profile.originationRestriction === 2 && (
                <input
                  type="tel"
                  placeholder="Allowed number"
                  className="w-36 rounded border border-border-input bg-transparent px-2 py-1 text-sm"
                  defaultValue={profile.originationSingleNumber}
                  key={`single-${profile.originationSingleNumber}`}
                  onBlur={(e) => {
                    const originationSingleNumber = e.target.value.replace(/[^0-9]/g, "");
                    if (originationSingleNumber !== profile.originationSingleNumber)
                      save({ ...profile, originationSingleNumber });
                  }}
                />
              )}
            </span>
          </label>
          <div className="border-t border-border-input pt-2">
            <span className="block">Call forwarding</span>
            {FORWARDING_CONDITIONS.map(({ condition, label, code }) => {
              const row = forwardingRow(profile, condition);
              return (
                <div key={condition} className="mt-1 flex flex-wrap items-center gap-2">
                  <label className="flex w-56 items-center gap-2">
                    <input
                      type="checkbox"
                      checked={row.active}
                      disabled={!row.authorized || (!row.toVoicemail && !row.forwardTo)}
                      title={
                        !row.toVoicemail && !row.forwardTo
                          ? "Enter a forward-to number or check Voicemail first"
                          : undefined
                      }
                      onChange={() => saveForwarding({ ...row, active: !row.active })}
                    />
                    <span>
                      {label} <span className="text-xs text-muted">{code}</span>
                    </span>
                  </label>
                  <input
                    type="tel"
                    placeholder="Forward-to number"
                    className="w-36 rounded border border-border-input bg-transparent px-2 py-1 text-sm"
                    defaultValue={row.forwardTo}
                    key={`${condition}-${row.forwardTo}`}
                    disabled={row.toVoicemail}
                    onBlur={(e) => {
                      const forwardTo = e.target.value.replace(/[^0-9]/g, "");
                      if (forwardTo !== row.forwardTo) saveForwarding({ ...row, forwardTo });
                    }}
                  />
                  <label className="flex items-center gap-1 text-xs">
                    <input
                      type="checkbox"
                      checked={row.toVoicemail}
                      onChange={() => saveForwarding({ ...row, toVoicemail: !row.toVoicemail })}
                    />
                    Voicemail
                  </label>
                  {condition === 3 && (
                    <label className="flex items-center gap-1 text-xs">
                      after
                      <input
                        type="number"
                        min={0}
                        max={120}
                        className="w-16 rounded border border-border-input bg-transparent px-2 py-1 text-sm"
                        defaultValue={row.noAnswerSeconds || ""}
                        key={`na-${row.noAnswerSeconds}`}
                        placeholder="20"
                        onBlur={(e) => {
                          const noAnswerSeconds = Number(e.target.value) || 0;
                          if (noAnswerSeconds !== row.noAnswerSeconds) saveForwarding({ ...row, noAnswerSeconds });
                        }}
                      />
                      s
                    </label>
                  )}
                </div>
              );
            })}
          </div>
          {profile.voicemailEnabled && (
            <div className="flex items-center gap-2">
              <span>Voice messages waiting</span>
              <input
                type="number"
                min={0}
                max={255}
                className="w-20 rounded border border-border-input bg-transparent px-2 py-1 text-sm"
                defaultValue={profile.messageWaitingCount}
                key={profile.messageWaitingCount}
                onBlur={(e) => {
                  const count = Number(e.target.value);
                  if (count !== profile.messageWaitingCount) setMessageCount(count);
                }}
              />
              <span className="text-xs text-muted">
                {profile.messageWaitingNotified === profile.messageWaitingCount
                  ? "Handset notified"
                  : "Handset not yet notified"}
              </span>
            </div>
          )}
        </div>
      )}
      {activity.length > 0 && (
        <div className="mt-3 border-t border-border-input pt-2 text-xs space-y-1">
          {activity.map((event, i) => (
            <div key={i} className="flex gap-2">
              <span className="text-muted font-mono">
                {event.at ? new Date(event.at).toLocaleTimeString() : ""}
              </span>
              <span>{enumLabel(event.action, "SUPPLEMENTARY_ACTION_")}</span>
              {event.otherPartyNumber && <span className="font-mono">{event.otherPartyNumber}</span>}
              {event.dialedDigits && <span className="font-mono">{event.dialedDigits}</span>}
              <span className="text-muted">{enumLabel(event.state, "SUPPLEMENTARY_CALL_STATE_")}</span>
            </div>
          ))}
        </div>
      )}
    </Card>
  );
}
