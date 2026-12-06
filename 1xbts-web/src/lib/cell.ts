import {
  BtsAttachState,
  type BtsSummary,
  type CellRequest,
} from "@/lib/proto/bts_management/v1/service";
import type { CellId } from "@/lib/proto/bsc/v1/service";
import type { BsSelector } from "@/lib/proto/mgmt/v1/service";

// Cell/sector numbers are unique only within one base station.
const CELL_OPTION_SEP = "@@";

export function shortBaseStation(endpoint: string): string {
  return endpoint.replace(/^https?:\/\//, "");
}

export function cellOptionValue(token: string, baseStation: string): string {
  return `${token}${CELL_OPTION_SEP}${baseStation}`;
}

export function parseCellOption(value: string): {
  token: string;
  baseStation: string;
} {
  const [token = "", baseStation = ""] = value.split(CELL_OPTION_SEP);
  return { token, baseStation };
}

export function cellToken(cell: CellId | null | undefined): string | null {
  if (!cell) return null;
  return `${cell.cell}:${cell.sector}`;
}

export function parseCellToken(
  token: string | null | undefined,
): CellId | undefined {
  if (!token) return undefined;
  const [cellPart, sectorPart] = token.split(":");
  const cell = Number(cellPart);
  const sector = Number(sectorPart);
  if (!Number.isInteger(cell) || !Number.isInteger(sector)) return undefined;
  return { cell, sector };
}

export function cellRequestFromUrl(url: string): { cell?: CellId } {
  const raw = new URL(url).searchParams.get("cell");
  return { cell: parseCellToken(raw) };
}

export function peerRequestFromUrl(url: string): {
  peerId?: string;
  cell?: CellId;
} {
  const params = new URL(url).searchParams;
  const peerId = params.get("peerId");
  if (peerId) return { peerId };
  return { cell: parseCellToken(params.get("cell")) };
}

// The MSC resolves an empty selector only when one base station is configured.
export function selectorFromUrl(url: string): BsSelector {
  return { baseStation: new URL(url).searchParams.get("baseStation") ?? "" };
}

export function bsRequestFromUrl(url: string): { selector: BsSelector } {
  return { selector: selectorFromUrl(url) };
}

export function cellScopedRequestFromUrl(url: string): {
  selector: BsSelector;
  request: CellRequest;
} {
  return { selector: selectorFromUrl(url), request: peerRequestFromUrl(url) };
}

export function defaultCellToken(cells: BtsSummary[]): string | null {
  const inService = cells.find(
    (summary) => summary.state === BtsAttachState.BTS_ATTACH_STATE_IN_SERVICE,
  );
  return cellToken((inService ?? cells[0])?.cell);
}

export function cellLabel(cell: CellId | null | undefined): string {
  return cell ? `${cell.cell}/${cell.sector}` : "-";
}

export function cellTitle(cell: CellId | null | undefined): string {
  return cell ? `Cell ${cell.cell} · Sector ${cell.sector}` : "Cell";
}

export function sameCell(
  a: CellId | null | undefined,
  b: CellId | null | undefined,
): boolean {
  return !!a && !!b && a.cell === b.cell && a.sector === b.sector;
}

export function cellHref(
  path: string,
  token: string | null | undefined,
  baseStation?: string | null,
): string {
  if (!token) return path;
  const params = new URLSearchParams({ cell: token });
  if (baseStation) params.set("baseStation", baseStation);
  return `${path}?${params.toString()}`;
}

export function peerHref(
  path: string,
  peerId: string | null | undefined,
  baseStation?: string | null,
): string {
  if (!peerId) return path;
  const params = new URLSearchParams({ peerId });
  if (baseStation) params.set("baseStation", baseStation);
  return `${path}?${params.toString()}`;
}

export function cellForColorCode(
  cells: BtsSummary[],
  colorCode: number | null | undefined,
): CellId | undefined {
  if (colorCode == null) return undefined;
  const matches = cells.filter((cell) => cell.evdoColorCode === colorCode);
  return matches.length === 1 ? matches[0].cell : undefined;
}

export function attachStateLabel(state: BtsAttachState): string {
  switch (state) {
    case BtsAttachState.BTS_ATTACH_STATE_IN_SERVICE:
      return "In Service";
    case BtsAttachState.BTS_ATTACH_STATE_ENROLLED:
      return "Enrolled";
    case BtsAttachState.BTS_ATTACH_STATE_DISCONNECTED:
      return "Disconnected";
    default:
      return "Unknown";
  }
}

export function attachStateBadgeClass(state: BtsAttachState): string {
  switch (state) {
    case BtsAttachState.BTS_ATTACH_STATE_IN_SERVICE:
      return "bg-badge-green-bg text-badge-green-text";
    case BtsAttachState.BTS_ATTACH_STATE_ENROLLED:
      return "bg-badge-yellow-bg text-badge-yellow-text";
    case BtsAttachState.BTS_ATTACH_STATE_DISCONNECTED:
      return "bg-badge-red-bg text-badge-red-text";
    default:
      return "bg-surface-raised text-muted";
  }
}
