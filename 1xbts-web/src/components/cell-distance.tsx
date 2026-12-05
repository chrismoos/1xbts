"use client";

import { useState } from "react";
import Link from "next/link";
import { Card } from "@/components/card";
import { formatDelaySource } from "@/components/signal-quality";
import { sameCell } from "@/lib/cell";
import {
  currentDelay,
  distance,
  formatDistance,
  formatUncertainty,
  type DelayReading,
  type DelaySources,
  type Distance,
} from "@/lib/cell-distance";
import { formatEsn } from "@/lib/format";
import type { CellId } from "@/lib/proto/bsc/v1/service";

export function DistanceCell({ mobile }: { mobile: DelaySources }) {
  const reading = currentDelay(mobile);
  if (!reading) return <span className="text-dimmed">-</span>;
  const { meters, uncertaintyM } = distance(reading);
  return (
    <span
      className="inline-flex flex-col font-mono text-xs leading-tight text-secondary whitespace-nowrap"
      title={formatDelaySource(reading)}
    >
      {formatDistance(meters)}
      <span className="text-muted text-[11px]">{formatUncertainty(uncertaintyM)}</span>
    </span>
  );
}

export interface DistanceMapMobile extends DelaySources {
  address: string;
  phoneNumber?: string;
  imsi?: string;
  esn?: number;
}

function mobileLabel(mobile: DistanceMapMobile): string {
  if (mobile.phoneNumber) return mobile.phoneNumber;
  if (mobile.imsi) return `IMSI ${mobile.imsi}`;
  if (mobile.esn != null) return `ESN ${formatEsn(mobile.esn)}`;
  return mobile.address;
}

const MAP_SIZE = 320;
const MAP_CENTER = MAP_SIZE / 2;
const MAP_RADIUS = 140;
const MAP_RING_COUNT = 3;
const MAP_MIN_OUTER_M = 60;
const MAP_DOT_RADIUS = 5;
// Keeps a dot at the cell clear of the cell marker.
const MAP_MIN_DOT_OFFSET = 14;
const MAP_CELL_MARKER = 8;
const MAP_LABEL_OFFSET = 9;
const RING_STEP_MANTISSAS = [1, 2, 5, 10];
const FULL_TURN_RAD = 2 * Math.PI;
// Keeps the first dot of a ring off the ring labels at the top, and the dots
// of neighboring rings off the same spoke.
const FIRST_DOT_ANGLE_RAD = Math.PI / 4;
const RING_STAGGER_RAD = Math.PI / 6;
const BAND_OPACITY = 0.12;
const BAND_HOVER_OPACITY = 0.3;

// Ring spacing of 1, 2 or 5 times a power of ten that fits `outerM` in
// `MAP_RING_COUNT` rings.
function ringStepM(outerM: number): number {
  const raw = outerM / MAP_RING_COUNT;
  const magnitude = 10 ** Math.floor(Math.log10(raw));
  const mantissa = RING_STEP_MANTISSAS.find((m) => m * magnitude >= raw) ?? 10;
  return mantissa * magnitude;
}

interface PlacedMobile {
  mobile: DistanceMapMobile;
  reading: DelayReading;
  distance: Distance;
  // The delay gives no direction, so the angle only spreads the dots out.
  angleRad: number;
}

function bandKey({ lowM, highM }: Distance): string {
  return `${lowM}-${highM}`;
}

function bandCenterM({ lowM, highM }: Distance): number {
  return (lowM + highM) / 2;
}

function placeMobiles(cell: CellId | null | undefined, mobiles: DistanceMapMobile[]): PlacedMobile[][] {
  const groups = new Map<string, PlacedMobile[]>();
  for (const mobile of [...mobiles].sort((a, b) => a.address.localeCompare(b.address))) {
    const reading = currentDelay(mobile);
    if (!reading || !sameCell(reading.cell, cell)) continue;
    const placed = { mobile, reading, distance: distance(reading), angleRad: 0 };
    const key = bandKey(placed.distance);
    const group = groups.get(key) ?? [];
    group.push(placed);
    groups.set(key, group);
  }
  return [...groups.values()]
    .sort(
      ([a], [b]) => a.distance.highM - b.distance.highM || a.distance.lowM - b.distance.lowM,
    )
    .map((group, groupIndex) =>
      group.map((placed, i) => ({
        ...placed,
        angleRad:
          FIRST_DOT_ANGLE_RAD + groupIndex * RING_STAGGER_RAD + (i * FULL_TURN_RAD) / group.length,
      })),
    );
}

export function CellDistanceMap({
  cell,
  mobiles,
}: {
  cell: CellId | null | undefined;
  mobiles: DistanceMapMobile[];
}) {
  const [hovered, setHovered] = useState<string | null>(null);
  const groups = placeMobiles(cell, mobiles);
  const placed = groups.flat();

  if (placed.length === 0) {
    return (
      <Card title="Mobiles around this cell">
        <p className="text-dimmed text-sm">No delay measured on this cell yet.</p>
      </Card>
    );
  }

  const furthestM = Math.max(MAP_MIN_OUTER_M, ...placed.map((p) => p.distance.highM));
  const stepM = ringStepM(furthestM);
  const ringsM = Array.from({ length: Math.ceil(furthestM / stepM) }, (_, i) => (i + 1) * stepM);
  const pxPerM = MAP_RADIUS / ringsM[ringsM.length - 1];

  return (
    <Card
      title="Mobiles around this cell"
      action={<span className="text-[11px] text-muted">distance only · direction not known</span>}
    >
      <div className="grid grid-cols-1 items-start gap-5 md:grid-cols-[minmax(240px,340px)_1fr]">
        <svg
          viewBox={`0 0 ${MAP_SIZE} ${MAP_SIZE}`}
          className="block h-auto w-full overflow-visible"
          role="img"
          aria-label="Mobiles around the cell by distance"
        >
          {groups.map((group) => {
            const band = group[0].distance;
            const active = group.some((p) => p.mobile.address === hovered);
            return (
              <circle
                key={bandKey(band)}
                cx={MAP_CENTER}
                cy={MAP_CENTER}
                r={bandCenterM(band) * pxPerM}
                strokeWidth={(band.highM - band.lowM) * pxPerM}
                className="fill-none stroke-accent-cyan"
                strokeOpacity={active ? BAND_HOVER_OPACITY : BAND_OPACITY}
              />
            );
          })}
          {ringsM.map((m) => (
            <g key={m}>
              <circle
                cx={MAP_CENTER}
                cy={MAP_CENTER}
                r={m * pxPerM}
                className="fill-none stroke-muted"
                strokeOpacity={0.45}
                strokeDasharray="3 4"
              />
              <text
                x={MAP_CENTER}
                y={MAP_CENTER - m * pxPerM - 4}
                textAnchor="middle"
                className="fill-muted font-mono text-[9px]"
              >
                {formatDistance(m)}
              </text>
            </g>
          ))}
          <rect
            x={MAP_CENTER - MAP_CELL_MARKER / 2}
            y={MAP_CENTER - MAP_CELL_MARKER / 2}
            width={MAP_CELL_MARKER}
            height={MAP_CELL_MARKER}
            className="fill-accent-indigo"
          />
          {placed.map(({ mobile, distance: band, angleRad }) => {
            const radius = Math.max(bandCenterM(band) * pxPerM, MAP_MIN_DOT_OFFSET);
            const x = MAP_CENTER + radius * Math.sin(angleRad);
            const y = MAP_CENTER - radius * Math.cos(angleRad);
            const labelOnRight = Math.sin(angleRad) >= 0;
            return (
              <Link
                key={mobile.address}
                href={`/mobiles/${encodeURIComponent(mobile.address)}`}
                onMouseEnter={() => setHovered(mobile.address)}
                onMouseLeave={() => setHovered(null)}
                onFocus={() => setHovered(mobile.address)}
                onBlur={() => setHovered(null)}
              >
                <circle
                  cx={x}
                  cy={y}
                  r={MAP_DOT_RADIUS}
                  strokeWidth={1.5}
                  className={`fill-accent-cyan ${hovered === mobile.address ? "stroke-primary" : "stroke-body"}`}
                />
                <text
                  x={x + (labelOnRight ? MAP_LABEL_OFFSET : -MAP_LABEL_OFFSET)}
                  y={y + 4}
                  textAnchor={labelOnRight ? "start" : "end"}
                  className="fill-secondary font-mono text-[10px]"
                >
                  {mobileLabel(mobile)}
                </text>
              </Link>
            );
          })}
        </svg>
        <div className="overflow-x-auto">
          <table className="data-table">
            <thead>
              <tr>
                <th>Mobile</th>
                <th>Distance</th>
                <th>Measured</th>
              </tr>
            </thead>
            <tbody>
              {placed.map(({ mobile, reading }) => (
                <tr
                  key={mobile.address}
                  className={hovered === mobile.address ? "bg-surface-raised" : undefined}
                  onMouseEnter={() => setHovered(mobile.address)}
                  onMouseLeave={() => setHovered(null)}
                >
                  <td>
                    <Link
                      href={`/mobiles/${encodeURIComponent(mobile.address)}`}
                      className="font-mono text-secondary hover:text-accent-green hover:underline"
                    >
                      {mobileLabel(mobile)}
                    </Link>
                  </td>
                  <td>
                    <DistanceCell mobile={mobile} />
                  </td>
                  <td className="text-muted">{formatDelaySource(reading)}</td>
                </tr>
              ))}
            </tbody>
          </table>
          <p className="mt-3 text-xs text-muted">
            Each mobile is somewhere in its ring. The position of a dot around the ring has no
            meaning.
          </p>
        </div>
      </div>
    </Card>
  );
}
