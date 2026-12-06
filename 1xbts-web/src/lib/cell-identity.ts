export interface CellIdentity {
  peerId?: string;
  baseStation?: string;
  baseStationId?: string;
  managementEndpoint?: string;
  cell?: { cell: number; sector: number };
}

export function cellDetailHref(cell?: CellIdentity): string {
  return cell?.baseStationId && cell.peerId
    ? `/base-stations/${encodeURIComponent(cell.baseStationId)}/cells/${encodeURIComponent(cell.peerId)}`
    : "/bts";
}

export function cellEntryForCell<T extends CellIdentity>(
  cells: T[], cell?: { cell: number; sector: number } | null, baseStation?: string | null,
): T | undefined {
  if (!cell) return undefined;
  const matches = cells.filter((entry) => entry.cell?.cell === cell.cell && entry.cell?.sector === cell.sector
    && (!baseStation || entry.baseStation === baseStation || entry.baseStationId === baseStation));
  return matches.length === 1 ? matches[0] : undefined;
}

export function cellRouteMatches<T extends CellIdentity>(
  cells: T[], peerId: string, baseStation: string,
): T[] {
  return cells.filter((entry) => entry.peerId === peerId && entry.baseStationId === baseStation);
}

export function decodeCellSegment(value: string): string | null {
  try { return decodeURIComponent(value); } catch { return null; }
}
