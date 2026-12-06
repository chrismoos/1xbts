import { baseStationHref } from "@/lib/base-station-identity";
import { matchingMobileIdentity, mobileHref } from "@/lib/mobile-identity";
import Link from "next/link";
import type { ReactNode } from "react";
import type { BaseStationSummary } from "@/lib/proto/msc_management/v1/service";
import type { MobileDirectoryEntry } from "@/lib/mobile-directory";

export function BaseStationLink({
  baseStation,
  nodes,
}: {
  baseStation?: string;
  nodes: BaseStationSummary[];
}) {
  if (!baseStation) return <>—</>;
  const node = nodes.find(
    (candidate) => candidate.nodeId === baseStation || candidate.managementEndpoint === baseStation,
  );
  return (
    <Link
      href={baseStationHref(node)}
      className="hover:text-accent-green hover:underline transition-colors"
    >
      {node?.nodeId || "Base station"}
    </Link>
  );
}

export function MobileIdentityLink({
  identity,
  mobiles,
  children,
}: {
  identity: { imsi?: string; esn?: number; meid?: string; subscriberId?: string };
  mobiles: MobileDirectoryEntry[];
  children: ReactNode;
}) {
  const mobile = matchingMobileIdentity(identity, mobiles);
  const href = mobile
    ? mobileHref(mobile)
    : identity.subscriberId
      ? `/subscribers/${encodeURIComponent(identity.subscriberId)}`
      : undefined;
  return href ? (
    <Link href={href} className="group hover:text-accent-green hover:underline transition-colors">
      {children}
    </Link>
  ) : <>{children}</>;
}
