export function baseStationHref(node?: { nodeId: string }): string {
  return node?.nodeId ? `/base-stations/${encodeURIComponent(node.nodeId)}` : "/base-stations";
}
