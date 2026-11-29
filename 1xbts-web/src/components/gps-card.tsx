"use client";

import { memo, useEffect, useState, type ReactNode } from "react";
import { TimeLock, type GpsStatus, type TimeStatus } from "@/lib/proto/bsc/v1/service";

const CLOCK_TICK_MS = 1000;
const NANOS_PER_MICRO = 1000;
const MS_PER_SECOND = 1000;
const SECONDS_PER_MINUTE = 60;
const SECONDS_PER_HOUR = 3600;
const MINUTES_PER_HOUR = 60;
const MINUTES_PER_DEGREE = 60;
const LATITUDE_DEGREE_DIGITS = 2;
const LONGITUDE_DEGREE_DIGITS = 3;
// Spans shorter than this show a tenth of a second.
const PRECISE_BELOW_SECONDS = 10;
// C.S0010-E §4.1.2 allows a base station carrier 0.05 ppm of error.
const FREQUENCY_LIMIT_PPB = 50;
const STABILITY_FINE_BELOW_PPB = 1;
const HDOP_GOOD = 2;
const HDOP_FAIR = 5;
const MAP_LATITUDE_SPAN = 0.008;
const MAP_LONGITUDE_SPAN = 0.012;
const MAP_ZOOM = 15;
// A GPS position wanders by a few meters from one report to the next. The map is
// redrawn only for a move beyond this, about 30 m, since a redraw reloads it.
const MAP_REDRAW_DEGREES = 0.0003;

type GpsState = "locked" | "waiting" | "holdover" | "unlocked";

export function LocationMap({
  latitude,
  longitude,
  title,
}: {
  latitude: number;
  longitude: number;
  title: string;
}) {
  const [shown, setShown] = useState({ latitude, longitude });
  if (
    Math.abs(latitude - shown.latitude) > MAP_REDRAW_DEGREES ||
    Math.abs(longitude - shown.longitude) > MAP_REDRAW_DEGREES
  ) {
    setShown({ latitude, longitude });
  }
  return <StaticMap latitude={shown.latitude} longitude={shown.longitude} title={title} />;
}

const StaticMap = memo(function StaticMap({
  latitude,
  longitude,
  title,
}: {
  latitude: number;
  longitude: number;
  title: string;
}) {
  const bounds = [
    longitude - MAP_LONGITUDE_SPAN,
    latitude - MAP_LATITUDE_SPAN,
    longitude + MAP_LONGITUDE_SPAN,
    latitude + MAP_LATITUDE_SPAN,
  ].join(",");
  const marker = `${latitude},${longitude}`;
  const mapUrl = `https://www.openstreetmap.org/export/embed.html?bbox=${encodeURIComponent(bounds)}&layer=mapnik&marker=${encodeURIComponent(marker)}`;
  const detailUrl = `https://www.openstreetmap.org/?mlat=${encodeURIComponent(latitude)}&mlon=${encodeURIComponent(longitude)}#map=${MAP_ZOOM}/${encodeURIComponent(latitude)}/${encodeURIComponent(longitude)}`;

  return (
    <div className="overflow-hidden rounded-lg border border-border">
      <iframe title={title} src={mapUrl} className="h-64 w-full bg-surface-solid" loading="lazy" />
      <div className="border-t border-border px-3 py-2 text-right">
        <a
          href={detailUrl}
          target="_blank"
          rel="noreferrer"
          className="text-xs text-accent-green hover:text-accent-green"
        >
          Open larger map &rarr;
        </a>
      </div>
    </div>
  );
});

function useNow(): number {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    const timer = setInterval(() => setNow(Date.now()), CLOCK_TICK_MS);
    return () => clearInterval(timer);
  }, []);
  return now;
}

function formatSpan(milliseconds: number): string {
  const exact = Math.max(0, milliseconds / MS_PER_SECOND);
  if (exact < PRECISE_BELOW_SECONDS) return `${exact.toFixed(1)} s`;
  const seconds = Math.round(exact);
  if (seconds < SECONDS_PER_MINUTE) return `${seconds} s`;
  const minutes = Math.floor(seconds / SECONDS_PER_MINUTE);
  if (seconds < SECONDS_PER_HOUR) {
    return `${minutes} min ${String(seconds % SECONDS_PER_MINUTE).padStart(2, "0")} s`;
  }
  const hours = Math.floor(seconds / SECONDS_PER_HOUR);
  return `${hours} h ${String(minutes % MINUTES_PER_HOUR).padStart(2, "0")} min`;
}

function formatUtc(unixSeconds: number): string {
  return new Date(unixSeconds * MS_PER_SECOND).toISOString().slice(0, 19).replace("T", " ");
}

function formatUtcTime(unixSeconds: number): string {
  return `${new Date(unixSeconds * MS_PER_SECOND).toISOString().slice(11, 19)} UTC`;
}

function formatUncertainty(nanoseconds: number): string {
  const micros = nanoseconds / NANOS_PER_MICRO;
  return micros < 1 ? `${nanoseconds} ns` : `${micros.toFixed(1)} µs`;
}

function formatSigned(value: number, digits: number): string {
  return `${value >= 0 ? "+" : "−"}${Math.abs(value).toFixed(digits)}`;
}

function degreesMinutes(value: number, positive: string, negative: string, degreeDigits: number): string {
  const magnitude = Math.abs(value);
  const degrees = Math.floor(magnitude);
  const minutes = (magnitude - degrees) * MINUTES_PER_DEGREE;
  return `${String(degrees).padStart(degreeDigits, "0")}° ${minutes.toFixed(4)}′ ${value >= 0 ? positive : negative}`;
}

function hdopNote(hdop: number): string {
  if (hdop <= HDOP_GOOD) return "good";
  if (hdop <= HDOP_FAIR) return "fair";
  return "poor";
}

function gpsState(status: TimeStatus, gps: GpsStatus): GpsState {
  if (status.lock === TimeLock.TIME_LOCK_LOCKED) return "locked";
  if (status.lock === TimeLock.TIME_LOCK_HOLDOVER) return "holdover";
  return gps.lockDeadlineUnixMs != null ? "waiting" : "unlocked";
}

const PILL_CLASS: Record<GpsState, string> = {
  locked: "bg-accent-green-bg text-accent-green",
  waiting: "bg-accent-amber-bg text-accent-amber",
  holdover: "bg-accent-red-bg text-accent-red",
  unlocked: "bg-accent-red-bg text-accent-red",
};

function Tile({ label, value, detail, dim }: { label: string; value: ReactNode; detail?: ReactNode; dim?: boolean }) {
  return (
    <div className="rounded-lg bg-surface-raised px-3 py-2">
      <div className="text-[10px] uppercase tracking-wide text-muted">{label}</div>
      <div className={`text-[15px] font-semibold tabular-nums ${dim ? "text-muted" : "text-primary"}`}>{value}</div>
      <div className="min-h-4 text-[11px] tabular-nums text-muted">{detail}</div>
    </div>
  );
}

function Rows({ title, rows }: { title: string; rows: [label: string, value: ReactNode, note?: ReactNode][] }) {
  return (
    <div className="min-w-0">
      <h4 className="mb-1 text-[10px] uppercase tracking-wider text-muted">{title}</h4>
      <dl className="grid grid-cols-[auto_1fr] gap-x-4 gap-y-1 text-sm">
        {rows.map(([label, value, note]) => (
          <div key={label} className="contents">
            <dt className="whitespace-nowrap text-muted">{label}</dt>
            <dd className="text-right font-mono text-[13px] tabular-nums text-secondary">
              <span className="whitespace-nowrap">{value}</span>
              {note && <span className="ml-1.5 whitespace-nowrap font-sans text-xs text-muted">{note}</span>}
            </dd>
          </div>
        ))}
      </dl>
    </div>
  );
}

function ProgressBar({ fraction, barClass }: { fraction: number; barClass: string }) {
  const percent = Math.min(100, Math.max(0, fraction * 100));
  return (
    <div className="mt-3 h-1.5 overflow-hidden rounded-full bg-signal-bar-off">
      <div className={`h-full ${barClass}`} style={{ width: `${percent}%` }} />
    </div>
  );
}

export function GpsCard({ status, carrierHz }: { status: TimeStatus | undefined; carrierHz: number }) {
  const now = useNow();
  const gps = status?.gps;
  if (!status || !gps) return null;

  const state = gpsState(status, gps);
  const sinceChange = formatSpan(now - gps.lockChangedUnixMs);
  const pill: Record<GpsState, string> = {
    locked: `Locked · ${sinceChange}`,
    waiting: "Waiting for a fix · TX off",
    holdover: `Holdover · ${sinceChange}`,
    unlocked: status.txMuted ? "GPS lost · TX muted" : "GPS lost",
  };

  const hasPosition = gps.latitudeDeg != null && gps.longitudeDeg != null;
  const reportAgeMs = gps.receiverUnixSeconds != null ? now - gps.receiverUnixSeconds * MS_PER_SECOND : null;
  const reportAge = reportAgeMs != null ? `${formatSpan(reportAgeMs)} ago` : undefined;
  const measured = state !== "waiting" && status.oscillatorErrorPpb != null;
  const carrierErrorHz = measured ? Math.abs((status.oscillatorErrorPpb! * carrierHz) / 1e9) : null;
  const satellites = gps.satellites != null ? `${gps.satellites} satellites in use` : "satellite count not reported";
  const stale = state !== "locked";

  const receiverRows: [string, ReactNode, ReactNode?][] = [
    ["Fix", gps.receiverFix ? "yes" : "none"],
    ["Satellites in use", gps.satellites ?? "—"],
  ];
  if (gps.hdop != null) receiverRows.push(["Horizontal dilution", gps.hdop.toFixed(1), hdopNote(gps.hdop)]);
  if (hasPosition) {
    receiverRows.push(["Latitude", degreesMinutes(gps.latitudeDeg!, "N", "S", LATITUDE_DEGREE_DIGITS)]);
    receiverRows.push(["Longitude", degreesMinutes(gps.longitudeDeg!, "E", "W", LONGITUDE_DEGREE_DIGITS)]);
  }
  if (gps.altitudeM != null) receiverRows.push(["Altitude", `${gps.altitudeM.toFixed(1)} m`]);
  if (gps.receiverUnixSeconds != null) {
    // A fixed width keeps the time from moving as the age changes.
    receiverRows.push([
      "Last report",
      formatUtcTime(gps.receiverUnixSeconds),
      <span key="age" className="inline-block w-[4.75rem] text-right">{reportAge}</span>,
    ]);
  }

  const clockRows: [string, ReactNode, ReactNode?][] = [
    [
      "State",
      { locked: "Locked", waiting: "Waiting", holdover: "Holdover", unlocked: "Unlocked" }[state],
      <span key="since" className="inline-block w-[5.5rem] text-right">{sinceChange}</span>,
    ],
  ];
  if (measured) {
    clockRows.push(["Radio oscillator", `${formatSigned(status.oscillatorErrorPpb!, 1)} ppb`]);
    clockRows.push(["Carrier error", `${carrierErrorHz!.toFixed(0)} Hz`, "corrected"]);
    if (status.pulseOffsetNs != null) {
      clockRows.push(["GPS pulse offset", `${formatSigned(status.pulseOffsetNs, 0)} ns`]);
    }
  }
  if (status.uncertaintyNs != null) clockRows.push(["Time uncertainty", formatUncertainty(status.uncertaintyNs)]);
  clockRows.push(["Pulses tracked", gps.acceptedPulses.toLocaleString()]);
  clockRows.push(["Pulses rejected", gps.rejectedPulses.toLocaleString()]);
  if (state === "locked") {
    if (gps.frequencyStabilityPpb != null) {
      clockRows.push([
        "Frequency stability",
        `±${gps.frequencyStabilityPpb.toFixed(gps.frequencyStabilityPpb < STABILITY_FINE_BELOW_PPB ? 2 : 1)} ppb`,
        `limit ±${FREQUENCY_LIMIT_PPB}`,
      ]);
    }
    clockRows.push(["Tracking", gps.settled ? "settled" : "settling"]);
  }

  return (
    <div className="glass-card p-4">
      <h2 className="glass-card-title -mx-4 -mt-4 mb-3 flex items-center justify-between gap-3">
        GPS
        <span className={`rounded-full px-2 py-0.5 text-[10px] font-normal normal-case tracking-normal ${PILL_CLASS[state]}`}>
          {pill[state]}
        </span>
      </h2>

      <div className="grid grid-cols-2 gap-3 lg:grid-cols-4">
        <Tile label="Receiver" value={gps.receiverFix ? "Fix" : "No fix"} detail={satellites} />
        <Tile
          label={stale && state !== "waiting" ? "Last GPS time (UTC)" : "GPS time (UTC)"}
          value={gps.receiverUnixSeconds != null ? formatUtc(gps.receiverUnixSeconds) : "not known yet"}
          dim={gps.receiverUnixSeconds == null}
          detail={state === "waiting" && gps.receiverUnixSeconds != null ? "not yet confirmed" : reportAge}
        />
        <Tile
          label={stale && hasPosition ? "Last position" : "Position"}
          value={hasPosition ? `${gps.latitudeDeg!.toFixed(4)}, ${gps.longitudeDeg!.toFixed(4)}` : "not known yet"}
          dim={!hasPosition}
          detail={gps.altitudeM != null ? `${gps.altitudeM.toFixed(0)} m altitude` : undefined}
        />
        <Tile
          label="Radio oscillator"
          value={measured ? `${formatSigned(status.oscillatorErrorPpb!, 0)} ppb` : "not measured yet"}
          dim={!measured}
          detail={
            measured
              ? state === "locked"
                ? `${carrierErrorHz!.toFixed(0)} Hz at the carrier, corrected`
                : "last measured, still applied"
              : undefined
          }
        />
      </div>

      {state === "waiting" && gps.lockDeadlineUnixMs != null && (
        <>
          <ProgressBar
            fraction={(now - gps.lockChangedUnixMs) / (gps.lockDeadlineUnixMs - gps.lockChangedUnixMs)}
            barClass="bg-accent-amber"
          />
          <p className="mt-1.5 text-xs text-muted">
            Waiting {formatSpan(now - gps.lockChangedUnixMs)}. The cell starts transmitting when the receiver has a fix
            and its pulses are tracked. If there is no fix in {formatSpan(gps.lockDeadlineUnixMs - now)}, the cell stops.
          </p>
        </>
      )}

      {(state === "holdover" || state === "unlocked") && status.uncertaintyNs != null && gps.muteOffsetNs > 0 && (
        <>
          <ProgressBar fraction={status.uncertaintyNs / gps.muteOffsetNs} barClass="bg-accent-red" />
          <p className="mt-1.5 text-xs text-muted">
            Time uncertainty {formatUncertainty(status.uncertaintyNs)}
            {state === "holdover" ? " and growing" : ""}. Warning at {formatUncertainty(gps.warnOffsetNs)}, TX mutes
            at {formatUncertainty(gps.muteOffsetNs)}.
          </p>
        </>
      )}

      {state !== "waiting" && (
        <div className={`mt-4 grid grid-cols-1 gap-5 ${hasPosition ? "2xl:grid-cols-[minmax(0,2fr)_minmax(0,3fr)]" : ""}`}>
          {hasPosition && (
            <LocationMap
              latitude={gps.latitudeDeg!}
              longitude={gps.longitudeDeg!}
              title={stale ? "Last GPS position of the cell" : "GPS position of the cell"}
            />
          )}
          <div className="grid min-w-0 grid-cols-1 gap-x-8 gap-y-4 md:grid-cols-2">
            <Rows title="Receiver" rows={receiverRows} />
            <Rows title="Clock" rows={clockRows} />
          </div>
        </div>
      )}
    </div>
  );
}
