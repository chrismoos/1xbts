"use client";

import { cellDetailHref } from "@/lib/cell-identity";

import Link from "next/link";
import { usePathname, useRouter, useSearchParams } from "next/navigation";
import {
  attachStateLabel,
  cellHref,
  cellOptionValue,
  cellToken,
  parseCellOption,
} from "@/lib/cell";
import { useBtsList } from "@/lib/use-bts-list";

export function CellSelector({ selected }: { selected?: string | null }) {
  const { cells } = useBtsList();
  const router = useRouter();
  const pathname = usePathname();
  const baseStation = useSearchParams().get("baseStation") ?? "";

  const withCell = cells.filter((cell) => cell.cell);
  if (withCell.length <= 1) return null;
  const multiBs = new Set(withCell.map((cell) => cell.baseStation)).size > 1;

  const current = withCell.find(
    (cell) =>
      cellToken(cell.cell) === selected &&
      (!baseStation || cell.baseStation === baseStation),
  );
  const value = current
    ? cellOptionValue(cellToken(current.cell) ?? "", current.baseStation)
    : "";

  return (
    <div className="flex items-center gap-2">
      <label
        htmlFor="cell-selector"
        className="text-muted text-xs uppercase tracking-wide"
      >
        Cell
      </label>
      <select
        id="cell-selector"
        value={value}
        onChange={(event) => {
          const { token, baseStation: bs } = parseCellOption(event.target.value);
          router.push(cellHref(pathname, token, bs));
        }}
        className="glass-input text-sm"
      >
        {!value && <option value="">Select a cell</option>}
        {withCell.map((cell) => {
          const token = cellToken(cell.cell) ?? "";
          const prefix = multiBs ? `${cell.baseStationId || "Base station"} ` : "";
          return (
            <option
              key={cellOptionValue(token, cell.baseStation)}
              value={cellOptionValue(token, cell.baseStation)}
            >
              {`${prefix}${token} · ${attachStateLabel(cell.state)}`}
            </option>
          );
        })}
      </select>
      {current?.peerId && (
        <Link
          href={cellDetailHref(current)}
          className="text-xs text-accent-green hover:text-accent-green transition-colors"
        >
          Cell detail &rarr;
        </Link>
      )}
    </div>
  );
}
