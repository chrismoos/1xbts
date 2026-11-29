"use client";

import Link from "next/link";
import { useEffect, useState, type ReactNode } from "react";
import { Card } from "@/components/card";
import { cellLabel, peerIdForCell } from "@/lib/cell";
import type { BtsSummary } from "@/lib/proto/bts_management/v1/service";
import {
  CellHistoryKind,
  RegistrationType,
  SoftHandoffEventKind,
  SoftHandoffLegState,
  SoftHandoffRemovalReason,
  type CellHistoryEvent,
  type CellId,
  type SoftHandoffEvent,
} from "@/lib/proto/bsc/v1/service";

export interface SoftHandoffLegInfo {
  cell?: CellId;
  pilotPn: number;
  walshCode: number;
  state: SoftHandoffLegState;
  primary: boolean;
  goodFrames: number;
  badFrames: number;
  usedFrames?: number;
  oneWayDelay100ns?: number;
}

export interface CellPower {
  effectiveTargetEbNtDb: number;
  manualTargetOverrideDb?: number;
  ferPct: number;
  framesTotal: number;
  framesCrcError: number;
}

const LEG_STATE_LABEL: Partial<Record<SoftHandoffLegState, string>> = {
  [SoftHandoffLegState.SOFT_HANDOFF_LEG_STATE_ADDING]: "adding",
  [SoftHandoffLegState.SOFT_HANDOFF_LEG_STATE_ACTIVE]: "active",
  [SoftHandoffLegState.SOFT_HANDOFF_LEG_STATE_DROPPING]: "dropping",
};

const REMOVAL_LABEL: Partial<Record<SoftHandoffRemovalReason, string>> = {
  [SoftHandoffRemovalReason.SOFT_HANDOFF_REMOVAL_REASON_DROPPED]:
    "the phone dropped its pilot",
  [SoftHandoffRemovalReason.SOFT_HANDOFF_REMOVAL_REASON_NOT_CONFIRMED]:
    "the phone never confirmed it",
  [SoftHandoffRemovalReason.SOFT_HANDOFF_REMOVAL_REASON_NEVER_HEARD]:
    "the cell never heard the phone",
  [SoftHandoffRemovalReason.SOFT_HANDOFF_REMOVAL_REASON_LOST]:
    "the cell released the channel",
  [SoftHandoffRemovalReason.SOFT_HANDOFF_REMOVAL_REASON_CELL_DETACHED]:
    "the cell disconnected",
};

// REG_TYPE values of the Registration Message (C.S0005 Table 2.7.1.3.2.1-1).
const REGISTRATION_TYPE_LABEL: Partial<Record<RegistrationType, string>> = {
  [RegistrationType.REGISTRATION_TYPE_TIMER_BASED]: "timer",
  [RegistrationType.REGISTRATION_TYPE_POWER_UP]: "power-up",
  [RegistrationType.REGISTRATION_TYPE_ZONE_BASED]: "zone change",
  [RegistrationType.REGISTRATION_TYPE_POWER_DOWN]: "power-down",
  [RegistrationType.REGISTRATION_TYPE_PARAMETER_CHANGE]: "parameter change",
  [RegistrationType.REGISTRATION_TYPE_ORDERED]: "ordered",
  [RegistrationType.REGISTRATION_TYPE_DISTANCE_BASED]: "distance",
  [RegistrationType.REGISTRATION_TYPE_USER_ZONE_BASED]: "user zone",
  [RegistrationType.REGISTRATION_TYPE_ENCRYPTION_RESYNC]: "encryption re-sync",
  [RegistrationType.REGISTRATION_TYPE_BCMC]: "BCMC",
};

const CELL_HISTORY_LABEL: Partial<Record<CellHistoryKind, string>> = {
  [CellHistoryKind.CELL_HISTORY_KIND_REGISTRATION]: "Registered",
  [CellHistoryKind.CELL_HISTORY_KIND_ORIGINATION]: "Origination",
  [CellHistoryKind.CELL_HISTORY_KIND_PAGE_RESPONSE]: "Page response",
};

const MS_PER_SECOND = 1000;
const SECONDS_PER_MINUTE = 60;
const SECONDS_PER_HOUR = 3600;
const METERS_PER_KM = 1000;
const CLOCK_TICK_MS = 1000;
const RECENT_CELL_CHANGE_MS = SECONDS_PER_HOUR * MS_PER_SECOND;
// Ec/Io range the strength bars span, in dB.
const PILOT_BAR_FLOOR_DB = -20;

const ONE_WAY_DELAY_UNIT_S = 1e-7;
const SPEED_OF_LIGHT_M_PER_S = 299_792_458;
const CHIP_RATE_HZ = 1_228_800;

export function legKey(leg: { cell?: CellId; walshCode: number }): string {
  return `${leg.cell?.cell}:${leg.cell?.sector}:${leg.walshCode}`;
}

export function CellLink({
  cell,
  cells,
  capitalize,
}: {
  cell: CellId | null | undefined;
  cells: BtsSummary[];
  capitalize?: boolean;
}) {
  const text = `${capitalize ? "Cell" : "cell"} ${cellLabel(cell)}`;
  const peerId = peerIdForCell(cells, cell);
  if (!peerId) return <>{text}</>;
  return (
    <Link
      href={`/bts/${encodeURIComponent(peerId)}`}
      className="text-accent-indigo-text hover:underline"
    >
      {text}
    </Link>
  );
}

function Tile({
  label,
  sub,
  children,
}: {
  label: string;
  sub?: string;
  children: ReactNode;
}) {
  return (
    <div className="rounded-lg bg-surface-raised px-3 py-2">
      <div className="text-[10px] uppercase tracking-wide text-muted">
        {label}
      </div>
      <div className="mt-0.5 text-lg font-semibold text-primary">
        {children}
      </div>
      {sub && <div className="text-[11px] text-muted">{sub}</div>}
    </div>
  );
}

function Pill({
  tone,
  children,
}: {
  tone: "main" | "ok" | "warn";
  children: ReactNode;
}) {
  const className = {
    main: "bg-accent-indigo-bg text-accent-indigo-text",
    ok: "bg-badge-green-bg text-badge-green-text",
    warn: "bg-badge-yellow-bg text-badge-yellow-text",
  }[tone];
  return (
    <span className={`rounded-full px-1.5 py-px text-[10px] ${className}`}>
      {children}
    </span>
  );
}

function Row({ label, children }: { label: string; children: ReactNode }) {
  return (
    <div className="contents">
      <dt className="text-muted">{label}</dt>
      <dd className="text-right font-mono text-secondary">{children}</dd>
    </div>
  );
}

function duration(ms: number): string {
  const seconds = Math.max(0, Math.round(ms / MS_PER_SECOND));
  return `${Math.floor(seconds / SECONDS_PER_MINUTE)}:${String(seconds % SECONDS_PER_MINUTE).padStart(2, "0")}`;
}

function summarize(history: SoftHandoffEvent[], live: boolean, nowMs: number) {
  const events = [...history].sort((a, b) => a.timeMs - b.timeMs);
  const confirmMs = new Map<SoftHandoffEvent, number>();
  let added = 0;
  let removed = 0;
  let moved = 0;
  let extraCells = 0;
  let sharedSince: number | null = null;
  let sharedMs = 0;
  let changeSince: number | null = null;
  for (const event of events) {
    switch (event.kind) {
      case SoftHandoffEventKind.SOFT_HANDOFF_EVENT_KIND_LEG_ADDED:
        added += 1;
        if (extraCells === 0) sharedSince = event.timeMs;
        extraCells += 1;
        changeSince ??= event.timeMs;
        break;
      case SoftHandoffEventKind.SOFT_HANDOFF_EVENT_KIND_LEG_REMOVED:
        removed += 1;
        extraCells = Math.max(0, extraCells - 1);
        if (extraCells === 0 && sharedSince != null) {
          sharedMs += event.timeMs - sharedSince;
          sharedSince = null;
        }
        changeSince ??= event.timeMs;
        break;
      case SoftHandoffEventKind.SOFT_HANDOFF_EVENT_KIND_ACTIVE_SET_CONFIRMED:
        if (changeSince != null)
          confirmMs.set(event, event.timeMs - changeSince);
        changeSince = null;
        break;
      case SoftHandoffEventKind.SOFT_HANDOFF_EVENT_KIND_CALL_MOVED:
        moved += 1;
        break;
    }
  }
  if (sharedSince != null && live) sharedMs += nowMs - sharedSince;
  const confirms = [...confirmMs.values()];
  const averageConfirmMs =
    confirms.length > 0
      ? confirms.reduce((sum, ms) => sum + ms, 0) / confirms.length
      : null;
  return {
    events: events.reverse(),
    confirmMs,
    added,
    removed,
    moved,
    sharedMs,
    averageConfirmMs,
  };
}

function HistoryRow({
  event,
  confirmMs,
  cells,
}: {
  event: SoftHandoffEvent;
  confirmMs?: number;
  cells: BtsSummary[];
}) {
  let dot = "bg-dimmed";
  let body: ReactNode = "Unknown change";
  switch (event.kind) {
    case SoftHandoffEventKind.SOFT_HANDOFF_EVENT_KIND_LEG_ADDED:
      dot = "bg-accent-green";
      body = (
        <>
          Added <CellLink cell={event.cell} cells={cells} /> PN {event.pilotPn}{" "}
          W{event.walshCode}
        </>
      );
      break;
    case SoftHandoffEventKind.SOFT_HANDOFF_EVENT_KIND_ACTIVE_SET_CONFIRMED:
      body = (
        <>
          Active set confirmed:{" "}
          {event.activeSetPilotPns.map((pn) => `PN ${pn}`).join(", ")}
          {confirmMs != null && (
            <span className="text-muted">
              {" "}
              · {(confirmMs / MS_PER_SECOND).toFixed(2)} s
            </span>
          )}
        </>
      );
      break;
    case SoftHandoffEventKind.SOFT_HANDOFF_EVENT_KIND_LEG_REMOVED: {
      const reason = REMOVAL_LABEL[event.removalReason];
      dot = "bg-accent-amber";
      body = (
        <>
          Removed <CellLink cell={event.cell} cells={cells} /> PN{" "}
          {event.pilotPn} W{event.walshCode}
          {reason && <span className="text-muted"> · {reason}</span>}
        </>
      );
      break;
    }
    case SoftHandoffEventKind.SOFT_HANDOFF_EVENT_KIND_CALL_MOVED:
      dot = "bg-accent-indigo-text";
      body = (
        <>
          Call moved from <CellLink cell={event.fromCell} cells={cells} /> W
          {event.fromWalshCode} to <CellLink cell={event.cell} cells={cells} />{" "}
          W{event.walshCode}
        </>
      );
      break;
  }
  return (
    <li className="grid grid-cols-[86px_1fr] gap-2.5 border-b border-border py-1.5 text-sm last:border-0">
      <time className="font-mono text-xs leading-5 text-muted">
        {new Date(event.timeMs).toLocaleTimeString()}
      </time>
      <span className="flex items-baseline gap-2 text-secondary">
        <i
          className={`h-[7px] w-[7px] flex-none -translate-y-px rounded-full ${dot}`}
        />
        <span>{body}</span>
      </span>
    </li>
  );
}

function ago(ms: number): string {
  const seconds = Math.max(0, Math.round(ms / MS_PER_SECOND));
  if (seconds < SECONDS_PER_MINUTE) return `${seconds} s ago`;
  if (seconds < SECONDS_PER_HOUR) return `${Math.round(seconds / SECONDS_PER_MINUTE)} min ago`;
  return `${Math.round(seconds / SECONDS_PER_HOUR)} h ago`;
}

function pilotText(db: number): string {
  return `${db.toFixed(1)} dB`;
}

function PilotBar({ db, tone }: { db: number; tone: string }) {
  const share = Math.min(1, Math.max(0, 1 - db / PILOT_BAR_FLOOR_DB));
  return (
    <span className="mr-2 inline-block h-1.5 w-28 overflow-hidden rounded-full bg-signal-bar-off align-middle">
      <span
        className={`block h-full ${tone}`}
        style={{ width: `${share * 100}%` }}
      />
    </span>
  );
}

function CellsSeenCard({
  access,
  cells,
}: {
  access: CellHistoryEvent;
  cells: BtsSummary[];
}) {
  const servingPilotPn = cells.find(
    (summary) =>
      summary.cell?.cell === access.cell?.cell &&
      summary.cell?.sector === access.cell?.sector,
  )?.pilotPn;
  return (
    <Card
      title="Cells this phone sees"
      action={
        <span className="text-[11px] text-muted">
          from its last access, {new Date(access.timeMs).toLocaleTimeString()}
        </span>
      }
    >
      <table className="w-full text-[13px]">
        <thead>
          <tr className="text-left text-[10px] uppercase tracking-wide text-muted">
            <th className="pb-1.5 font-medium">Cell</th>
            <th className="pb-1.5 font-medium">Pilot</th>
            <th className="pb-1.5 font-medium">Ec/Io the phone measured</th>
            <th />
          </tr>
        </thead>
        <tbody>
          <tr className="border-t border-border">
            <td className="py-1.5">
              <CellLink cell={access.cell} cells={cells} capitalize />
            </td>
            <td className="font-mono">
              {servingPilotPn != null ? `PN ${servingPilotPn}` : "-"}
            </td>
            <td className="font-mono">
              {access.pilotEcIoDb != null ? (
                <>
                  <PilotBar db={access.pilotEcIoDb} tone="bg-accent-green" />
                  {pilotText(access.pilotEcIoDb)}
                </>
              ) : (
                "-"
              )}
            </td>
            <td className="text-right">
              <Pill tone="main">serving</Pill>
            </td>
          </tr>
          {access.otherPilots.map((pilot) => (
            <tr key={pilot.pilotPn} className="border-t border-border">
              <td className="py-1.5">
                {pilot.cell ? (
                  <CellLink cell={pilot.cell} cells={cells} capitalize />
                ) : (
                  <span className="text-muted">Unknown</span>
                )}
              </td>
              <td className="font-mono">PN {pilot.pilotPn}</td>
              <td className="font-mono">
                <PilotBar
                  db={pilot.ecIoDb}
                  tone={pilot.cell ? "bg-accent-blue" : "bg-dimmed"}
                />
                {pilotText(pilot.ecIoDb)}
              </td>
              <td className="text-right">
                <span className="rounded-full bg-surface-raised px-1.5 py-px text-[10px] text-muted">
                  {pilot.cell ? "also seen" : "not ours"}
                </span>
              </td>
            </tr>
          ))}
        </tbody>
      </table>
    </Card>
  );
}

function CellHistoryCard({
  events,
  cells,
}: {
  events: CellHistoryEvent[];
  cells: BtsSummary[];
}) {
  const row = (key: string, timeMs: number, dot: string, body: ReactNode) => (
    <li
      key={key}
      className="grid grid-cols-[86px_1fr] gap-2.5 border-b border-border py-1.5 text-sm last:border-0"
    >
      <time className="font-mono text-xs leading-5 text-muted">
        {new Date(timeMs).toLocaleTimeString()}
      </time>
      <span className="flex items-baseline gap-2 text-secondary">
        <i
          className={`h-[7px] w-[7px] flex-none -translate-y-px rounded-full ${dot}`}
        />
        <span>{body}</span>
      </span>
    </li>
  );
  return (
    <Card
      title="Cell history"
      action={<span className="text-[11px] text-muted">newest first</span>}
    >
      {events.length === 0 ? (
        <p className="py-4 text-center text-xs text-muted">
          The phone has not accessed the network yet.
        </p>
      ) : (
        <ol>
          {[...events].reverse().flatMap((event, index) => {
            const key = `${event.timeMs}-${index}`;
            const rows: ReactNode[] = [];
            if (event.kind === CellHistoryKind.CELL_HISTORY_KIND_CALL) {
              rows.push(
                row(
                  key,
                  event.timeMs,
                  "bg-accent-green",
                  <>
                    Call ended on <CellLink cell={event.cell} cells={cells} />
                    <span className="text-muted">
                      {" "}
                      · {duration(event.callDurationS * MS_PER_SECOND)} ·{" "}
                      {event.callHandoffs} handoff
                      {event.callHandoffs === 1 ? "" : "s"}
                      {event.callStartCell && (
                        <>
                          {" "}
                          · started on{" "}
                          <CellLink cell={event.callStartCell} cells={cells} />
                        </>
                      )}
                    </span>
                  </>,
                ),
              );
            } else {
              const registration =
                event.kind === CellHistoryKind.CELL_HISTORY_KIND_REGISTRATION &&
                event.registrationType != null
                  ? REGISTRATION_TYPE_LABEL[event.registrationType]
                  : undefined;
              rows.push(
                row(
                  key,
                  event.timeMs,
                  "bg-dimmed",
                  <>
                    {CELL_HISTORY_LABEL[event.kind] ?? "Access"} on{" "}
                    <CellLink cell={event.cell} cells={cells} />
                    <span className="text-muted">
                      {registration && ` · ${registration}`}
                      {event.pilotEcIoDb != null &&
                        ` · pilot ${pilotText(event.pilotEcIoDb)}`}
                      {event.otherPilots.map((pilot) => (
                        <span key={pilot.pilotPn}>
                          {" "}
                          · also saw{" "}
                          {pilot.cell ? (
                            <CellLink cell={pilot.cell} cells={cells} />
                          ) : (
                            `PN ${pilot.pilotPn}`
                          )}{" "}
                          at {pilotText(pilot.ecIoDb)}
                        </span>
                      ))}
                    </span>
                  </>,
                ),
              );
            }
            if (event.movedFrom) {
              rows.push(
                row(
                  `${key}-moved`,
                  event.timeMs,
                  "bg-accent-indigo-text",
                  <>
                    Moved from <CellLink cell={event.movedFrom} cells={cells} />{" "}
                    to <CellLink cell={event.cell} cells={cells} />
                    <span className="text-muted">
                      {" "}
                      · while idle, seen at this access
                    </span>
                  </>,
                ),
              );
            }
            return rows;
          })}
        </ol>
      )}
    </Card>
  );
}

export function CellsTab({
  legs,
  history,
  live,
  cells,
  pilotEcIoDb,
  cellHistory,
  servingCell,
}: {
  cellHistory: CellHistoryEvent[];
  servingCell?: CellId;
  legs: SoftHandoffLegInfo[];
  history: SoftHandoffEvent[];
  live: boolean;
  cells: BtsSummary[];
  // Pilot strengths the phone last reported, in the order of `legs`.
  pilotEcIoDb?: number[];
}) {
  const [nowMs, setNowMs] = useState(() => Date.now());
  useEffect(() => {
    if (!live) return;
    const timer = setInterval(() => setNowMs(Date.now()), CLOCK_TICK_MS);
    return () => clearInterval(timer);
  }, [live]);
  const summary = summarize(history, live, nowMs);
  const usedTotal = legs.reduce((sum, leg) => sum + (leg.usedFrames ?? 0), 0);
  const pilots =
    pilotEcIoDb && pilotEcIoDb.length === legs.length ? pilotEcIoDb : null;
  const lastAccess = [...cellHistory]
    .reverse()
    .find((event) => event.kind !== CellHistoryKind.CELL_HISTORY_KIND_CALL);
  const lastPilot = [...cellHistory]
    .reverse()
    .find((event) => event.pilotEcIoDb != null);
  const recentChanges = cellHistory.filter(
    (event) => event.movedFrom && nowMs - event.timeMs < RECENT_CELL_CHANGE_MS,
  ).length;
  const hasCallData = legs.length > 0 || history.length > 0;
  const idleSections = (
    <>
      <div className="grid grid-cols-2 gap-3 lg:grid-cols-4">
        <Tile
          label="Serving cell"
          sub={
            lastAccess
              ? `last heard ${ago(nowMs - lastAccess.timeMs)}`
              : undefined
          }
        >
          {servingCell ? (
            <CellLink cell={servingCell} cells={cells} capitalize />
          ) : (
            "-"
          )}
        </Tile>
        <Tile
          label="Pilot Ec/Io at last access"
          sub={
            lastPilot
              ? `${(CELL_HISTORY_LABEL[lastPilot.kind] ?? "access").toLowerCase()}, ${ago(nowMs - lastPilot.timeMs)}`
              : "not reported yet"
          }
        >
          {lastPilot?.pilotEcIoDb != null
            ? pilotText(lastPilot.pilotEcIoDb)
            : "-"}
        </Tile>
        <Tile label="Cells seen" sub="at the last access">
          {lastAccess ? 1 + lastAccess.otherPilots.length : "-"}
        </Tile>
        <Tile label="Cell changes" sub="in the last hour">
          {recentChanges}
        </Tile>
      </div>
      {lastAccess && <CellsSeenCard access={lastAccess} cells={cells} />}
      <CellHistoryCard events={cellHistory} cells={cells} />
    </>
  );
  const callSections = hasCallData && (
    <>
      <div className="grid grid-cols-2 gap-3 lg:grid-cols-4">
        <Tile
          label="Cells in call"
          sub={
            legs.length > 1 ? "in soft handoff" : live ? "one cell" : "no call"
          }
        >
          {live ? Math.max(1, legs.length) : "-"}
        </Tile>
        <Tile
          label={live ? "Handoffs this call" : "Handoffs last call"}
          sub={`${summary.added} added · ${summary.removed} removed · ${summary.moved} moved`}
        >
          {summary.added + summary.removed}
        </Tile>
        <Tile label="Handoff time" sub="change to confirmed, average">
          {summary.averageConfirmMs != null
            ? `${(summary.averageConfirmMs / MS_PER_SECOND).toFixed(2)} s`
            : "-"}
        </Tile>
        <Tile label="In soft handoff" sub="on more than one cell">
          {duration(summary.sharedMs)}
        </Tile>
      </div>

      {legs.length > 0 && (
        <Card
          title="Cells in the call"
          action={<span className="text-[11px] text-accent-green">● live</span>}
        >
          <div className="grid grid-cols-1 gap-4 md:grid-cols-2">
            {legs.map((leg, index) => {
              const frames = leg.goodFrames + leg.badFrames;
              const usedShare =
                usedTotal > 0
                  ? ((leg.usedFrames ?? 0) / usedTotal) * 100
                  : null;
              const delay = leg.oneWayDelay100ns;
              return (
                <div
                  key={legKey(leg)}
                  className={`rounded-lg border bg-surface-raised p-3 ${
                    leg.primary ? "border-accent-indigo/45" : "border-border"
                  }`}
                >
                  <h4 className="mb-2 flex flex-wrap items-center gap-2 text-sm font-semibold text-primary">
                    <CellLink cell={leg.cell} cells={cells} capitalize />
                    {leg.primary && <Pill tone="main">main</Pill>}
                    <Pill
                      tone={
                        leg.state ===
                        SoftHandoffLegState.SOFT_HANDOFF_LEG_STATE_ACTIVE
                          ? "ok"
                          : "warn"
                      }
                    >
                      {LEG_STATE_LABEL[leg.state] ?? "unknown"}
                    </Pill>
                  </h4>
                  <dl className="grid grid-cols-[auto_1fr] gap-x-4 gap-y-0.5 text-[13px]">
                    <Row label="Pilot">
                      PN {leg.pilotPn}
                      {pilots && ` · ${pilots[index].toFixed(1)} dB`}
                    </Row>
                    <Row label="Channel">W{leg.walshCode}</Row>
                    <Row label="Distance">
                      {delay != null
                        ? `${((delay * ONE_WAY_DELAY_UNIT_S * SPEED_OF_LIGHT_M_PER_S) / METERS_PER_KM).toFixed(2)} km · ${(
                            delay *
                            ONE_WAY_DELAY_UNIT_S *
                            CHIP_RATE_HZ
                          ).toFixed(1)} chips`
                        : "-"}
                    </Row>
                    <Row label="Reverse frames">
                      {frames > 0
                        ? `${leg.goodFrames} good · ${leg.badFrames} bad`
                        : "none yet"}
                    </Row>
                    <Row label="Frames used">
                      {usedShare != null ? `${usedShare.toFixed(0)}%` : "-"}
                    </Row>
                  </dl>
                  <div className="mt-2 h-1.5 overflow-hidden rounded-full bg-signal-bar-off">
                    <div
                      className={`h-full ${leg.primary ? "bg-accent-green" : "bg-accent-blue"}`}
                      style={{ width: `${usedShare ?? 0}%` }}
                    />
                  </div>
                </div>
              );
            })}
          </div>
        </Card>
      )}

      <Card
        title="Soft handoff history"
        action={
          <span className="text-[11px] text-muted">
            {live ? "this call" : "last call"}
          </span>
        }
      >
        {summary.events.length === 0 ? (
          <p className="py-4 text-center text-xs text-muted">
            No cell has been added to this call.
          </p>
        ) : (
          <ol>
            {summary.events.map((event, index) => (
              <HistoryRow
                key={`${event.timeMs}-${index}`}
                event={event}
                confirmMs={summary.confirmMs.get(event)}
                cells={cells}
              />
            ))}
          </ol>
        )}
      </Card>
    </>
  );
  return (
    <div className="space-y-4">
      {live && callSections}
      {idleSections}
      {!live && callSections && (
        <>
          <div className="flex items-center gap-2.5 pt-2 text-[11px] uppercase tracking-wider text-muted">
            Last call
            <span className="h-px flex-1 bg-border" />
          </div>
          {callSections}
        </>
      )}
    </div>
  );
}

export function CellPowerBoxes({
  legs,
  departed,
  cells,
  metricLabel,
  readings,
}: {
  legs: SoftHandoffLegInfo[];
  // Keys of the cells that left the call a moment ago.
  departed: Set<string>;
  cells: BtsSummary[];
  metricLabel: string;
  readings: Record<string, { measuredDb?: number; power?: CellPower }>;
}) {
  return (
    <div className="grid grid-cols-1 gap-4 lg:grid-cols-2">
      {legs.map((leg) => {
        const { measuredDb, power } = readings[legKey(leg)] ?? {};
        const lifetimeFerPct =
          power && power.framesTotal > 0
            ? (power.framesCrcError / power.framesTotal) * 100
            : null;
        const ferClass = (pct: number) =>
          pct > 1 ? "text-accent-amber" : "text-accent-green";
        const left = departed.has(legKey(leg));
        return (
          <div
            key={legKey(leg)}
            className={`rounded-lg border p-3 ${
              left
                ? "border-border opacity-60"
                : leg.primary
                  ? "border-accent-indigo/45"
                  : "border-border"
            }`}
          >
            <h4 className="mb-2 flex flex-wrap items-center gap-2 text-sm font-semibold text-primary">
              <CellLink cell={leg.cell} cells={cells} capitalize />
              <span className="font-mono font-normal text-muted">
                W{leg.walshCode}
              </span>
              {left ? (
                <Pill tone="warn">left the call</Pill>
              ) : (
                leg.primary && <Pill tone="main">main</Pill>
              )}
            </h4>
            <div className="grid grid-cols-2 gap-2 sm:grid-cols-4">
              <Tile
                label={`Reverse ${metricLabel}`}
                sub="measured by this cell"
              >
                {measuredDb != null ? measuredDb.toFixed(1) : "-"}{" "}
                <span className="text-xs font-normal text-muted">dB</span>
              </Tile>
              <Tile
                label="Target"
                sub={power?.manualTargetOverrideDb != null ? "pinned" : "auto"}
              >
                {power ? power.effectiveTargetEbNtDb.toFixed(1) : "-"}{" "}
                <span className="text-xs font-normal text-muted">dB</span>
              </Tile>
              <Tile label="Reverse FER" sub="sliding window">
                {power ? (
                  <span className={ferClass(power.ferPct)}>
                    {power.ferPct.toFixed(1)}%
                  </span>
                ) : (
                  "-"
                )}
              </Tile>
              <Tile
                label="Lifetime FER"
                sub={
                  power
                    ? `${power.framesCrcError} / ${power.framesTotal.toLocaleString()} frames`
                    : undefined
                }
              >
                {lifetimeFerPct != null ? (
                  <span className={ferClass(lifetimeFerPct)}>
                    {lifetimeFerPct.toFixed(2)}%
                  </span>
                ) : (
                  "-"
                )}
              </Tile>
            </div>
          </div>
        );
      })}
    </div>
  );
}
