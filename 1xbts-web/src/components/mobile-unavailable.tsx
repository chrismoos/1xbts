"use client";

import { useEffect, useState } from "react";
import Link from "next/link";
import { apiFetch } from "@/lib/api-client";
import { mobileDisplayName, mobileHref, mobileLookupLabel, type MobileIdentityFields, type MobileLookup } from "@/lib/mobile-identity";
import { ErrorNotice } from "./error-notice";

export function MobileUnavailable({ lookup, matches, error, unavailableBaseStations, onRetry }: {
  lookup: MobileLookup | null;
  matches: MobileIdentityFields[];
  error: unknown;
  unavailableBaseStations: string[];
  onRetry: () => void;
}) {
  const [known, setKnown] = useState<{ key: string; subscriber?: { subscriberId: string; displayName: string; phoneNumber: string }; error?: unknown }>();
  const [lookupAttempt, setLookupAttempt] = useState(0);
  const key = lookup && !error && matches.length === 0 && unavailableBaseStations.length === 0
    ? new URLSearchParams({ kind: lookup.kind, value: lookup.value }).toString() : null;
  useEffect(() => {
    if (!key) return;
    const abort = new AbortController();
    apiFetch<{ subscriber?: { subscriberId: string; displayName: string; phoneNumber: string } }>(
      `/api/mobile-identity?${key}`, { signal: abort.signal }, "look up the handset",
    ).then((data) => setKnown({ key, ...data })).catch((err) => {
      if (!abort.signal.aborted) setKnown({ key, error: err });
    });
    return () => abort.abort();
  }, [key, lookupAttempt]);
  const current = known?.key === key ? known : undefined;
  return (
    <div className="page-container space-y-4">
      <Link href="/mobiles" className="text-sm text-muted hover:text-secondary">&larr; Back to Mobiles</Link>
      <h1 className="text-lg font-bold break-all">{mobileLookupLabel(lookup)}</h1>
      {error ? <ErrorNotice error={error} onRetry={onRetry} boxed /> : !lookup ? (
        <p role="alert" className="text-sm text-accent-amber">This handset identifier is invalid. Open a handset from the mobile list.</p>
      ) : matches.length > 1 ? (
        <div className="space-y-3">
          <p className="text-sm text-secondary">More than one handset matches this identifier. Choose a device with a distinct MEID or ESN, or open its subscriber.</p>
          <ul className="space-y-2">
            {matches.map((mobile, index) => {
              const href = mobileHref(mobile);
              const shared = matches.filter((candidate) => mobileHref(candidate) === href).length > 1;
              const target = shared ? mobile.subscriberId ? `/subscribers/${encodeURIComponent(mobile.subscriberId)}` : "/mobiles" : href;
              return <li key={index}><Link href={target} className="text-sm text-accent-green hover:underline">{mobileDisplayName(mobile)}{mobile.meid ? ` · MEID ${mobile.meid.toUpperCase()}` : mobile.esn != null ? ` · ESN ${mobile.esn.toString(16).toUpperCase().padStart(8, "0")}` : ""}</Link></li>;
            })}
          </ul>
        </div>
      ) : unavailableBaseStations.length > 0 ? (
        <div className="space-y-2 text-sm text-secondary">
          <p>The mobile list is incomplete. This handset may be connected to a base station that could not be reached.</p>
          <button onClick={onRetry} className="text-accent-green hover:underline">Try again</button>
          <Link href="/base-stations" className="ml-4 text-accent-green hover:underline">Check base stations</Link>
        </div>
      ) : (
        <div className="space-y-3 text-sm text-secondary">
          <p>This handset is not currently registered.</p>
          {key && !current ? <p>Looking up subscriber details…</p> : null}
          {current?.error ? <ErrorNotice error={current.error} onRetry={() => { setKnown(undefined); setLookupAttempt((attempt) => attempt + 1); onRetry(); }} /> : null}
          {current?.subscriber ? (
            <Link href={`/subscribers/${encodeURIComponent(current.subscriber.subscriberId)}`} className="inline-block text-accent-green hover:underline">Open subscriber {current.subscriber.displayName || current.subscriber.phoneNumber}</Link>
          ) : null}
        </div>
      )}
    </div>
  );
}
