import type { AccessDelay, CellId, TrafficDelay } from "@/lib/proto/bsc/v1/service";

const NS_PER_ACCESS_DELAY_UNIT = 100;
const METERS_PER_NS = 0.299792458;
// The difference in transmit timing between handsets.
const HANDSET_UNCERTAINTY_M = 20;
// An access delay is reported in 100 ns units, which is 30 m.
const ACCESS_UNCERTAINTY_M = 30;
const DISTANCE_ROUNDING_M = 10;
const METERS_PER_KM = 1000;

// One-way delay between a cell and a mobile, from a traffic channel when the
// mobile has one and from its last access message otherwise.
export interface DelayReading {
  cell?: CellId;
  oneWayDelayNs: number;
  // Access message the delay was measured on. Absent for a traffic channel.
  message?: string;
  measuredAtMs: number;
}

export interface DelaySources {
  accessDelay?: AccessDelay;
  trafficDelay?: TrafficDelay;
}

export function currentDelay(mobile: DelaySources): DelayReading | undefined {
  if (mobile.trafficDelay) {
    return {
      cell: mobile.trafficDelay.cell,
      oneWayDelayNs: mobile.trafficDelay.oneWayDelayNs,
      measuredAtMs: mobile.trafficDelay.measuredAtMs,
    };
  }
  if (mobile.accessDelay) {
    return {
      cell: mobile.accessDelay.cell,
      oneWayDelayNs: mobile.accessDelay.oneWayDelay100ns * NS_PER_ACCESS_DELAY_UNIT,
      message: mobile.accessDelay.message,
      measuredAtMs: mobile.accessDelay.measuredAtMs,
    };
  }
  return undefined;
}

export interface Distance {
  meters: number;
  uncertaintyM: number;
  lowM: number;
  highM: number;
}

export function distance(reading: DelayReading): Distance {
  const rounded =
    Math.round((reading.oneWayDelayNs * METERS_PER_NS) / DISTANCE_ROUNDING_M) * DISTANCE_ROUNDING_M;
  const meters = Math.max(0, rounded);
  const uncertaintyM = reading.message == null ? HANDSET_UNCERTAINTY_M : ACCESS_UNCERTAINTY_M;
  return {
    meters,
    uncertaintyM,
    lowM: Math.max(0, meters - uncertaintyM),
    highM: meters + uncertaintyM,
  };
}

export function formatDistance(meters: number): string {
  return meters < METERS_PER_KM ? `${meters} m` : `${Number((meters / METERS_PER_KM).toFixed(2))} km`;
}

export function formatUncertainty(uncertaintyM: number): string {
  return `±${uncertaintyM} m`;
}

export function formatOneWayDelay(reading: DelayReading): string {
  return `${Math.round(reading.oneWayDelayNs)} ns`;
}
