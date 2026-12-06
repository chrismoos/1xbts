"use client";

import { useState } from "react";
import { useLive } from "@/lib/live";
import type { BtsSummary } from "@/lib/proto/bts_management/v1/service";

import { defaultCellToken } from "@/lib/cell";
import type { ApiErrorBody } from "./api-error-body";

export type CellEntry = BtsSummary & { baseStation: string; baseStationId: string };

interface BtsListState {
  cells: CellEntry[];
  error: ApiErrorBody | string | null;
  loading: boolean;
  unavailableBaseStations: string[];
}

export function useBtsList(): BtsListState {
  const { data, error, errorBody, loading } = useLive<{ bts?: CellEntry[]; unavailableBaseStations?: string[] }>("/api/bts");
  return { cells: data?.bts ?? NO_CELLS, error: errorBody ?? error, loading, unavailableBaseStations: data?.unavailableBaseStations ?? [] };
}

const NO_CELLS: CellEntry[] = [];

// Pin the default so a status refresh cannot retarget controls to another cell.
export function usePinnedDefaultCell(cells: BtsSummary[]): string | null {
  const [pinned, setPinned] = useState<string | null>(null);
  const fallback = defaultCellToken(cells);
  if (pinned === null && fallback !== null) {

    setPinned(fallback);
  }
  return pinned ?? fallback;
}
