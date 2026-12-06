import { selectorFromUrl } from "@/lib/cell";
import {
  getMscManagementClient,
  getNetworkManagementClient,
  waitForManagementReady,
} from "@/lib/grpc/client";
import type { BtsSummary } from "@/lib/proto/bts_management/v1/service";
import { apiError, badRequest } from "@/lib/api-error";

export const dynamic = "force-dynamic";

type TaggedCell = BtsSummary & { baseStation: string; baseStationId: string };

export async function GET(request: Request) {
  const abort = new AbortController();
  const timeout = setTimeout(() => abort.abort(), 5000);

  try {
    await waitForManagementReady();
    const net = getNetworkManagementClient();
    const baseStation = selectorFromUrl(request.url).baseStation;

    const { nodes } = await getMscManagementClient().listBaseStations({}, { signal: abort.signal });
    const targets = baseStation ? nodes.filter((node) => node.nodeId === baseStation || node.managementEndpoint === baseStation) : nodes;
    if (baseStation && targets.length !== 1) return badRequest("Choose a configured base station.", "baseStation");
    const unavailableBaseStations: string[] = [];

    const bts: TaggedCell[] = [];
    for (const target of targets) {
      try {
        const result = await net.listBts(
          { selector: { baseStation: target.managementEndpoint } },
          { signal: abort.signal },
        );
        for (const cell of result.bts) {
          bts.push({ ...cell, baseStation: target.managementEndpoint, baseStationId: target.nodeId });
        }
      } catch {
        unavailableBaseStations.push(target.nodeId || "Unenrolled base station");
      }
    }
    return Response.json({ bts, unavailableBaseStations });
  } catch (err) {
    return apiError(err, "load BTS status");
  } finally {
    clearTimeout(timeout);
  }
}
