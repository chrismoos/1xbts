import type { EvdoSummary } from "@/lib/evdo";
import { useLive } from "@/lib/live";
import { genuineEsn, matchingMobileIdentity } from "./mobile-identity";

import type { AccessEvent, PagingEvent, TrafficEvent } from "@/lib/proto/bsc/v1/service";

export interface MobileDirectoryEntry {
  address: string;
  state?: string;
  esn?: number;
  imsi?: string;
  meid?: string;
  phoneNumber?: string;
  subscriberId?: string;
  subscriberDisplayName?: string;
  trafficWalshCode?: number;
  evdo?: EvdoSummary;
}

export interface PacketSessionDirectoryFields {
  accessTechnology?: string;
  mobileAddress?: string;
  subscriberId?: string;
  imsi?: string;
  meid?: string;
  mnId?: string;
  mnIdSource?: string;
  subscriberImsi?: string;
  esn?: number;
  trafficWalshCode?: number;
}

export function useMobileDirectory(): MobileDirectoryEntry[] {
  const { data } = useMobileDirectoryResource<MobileDirectoryEntry>();
  return Array.isArray(data) ? data : EMPTY_DIRECTORY;
}

export function useMobileDirectoryResource<T>() {
  const live = useLive<{ mobiles: T[]; unavailableBaseStations: string[] }>("/api/mobiles");
  return { ...live, data: live.data?.mobiles, unavailableBaseStations: live.data?.unavailableBaseStations ?? [] };
}

const EMPTY_DIRECTORY: MobileDirectoryEntry[] = [];

export function mobileForEvent(
  event: AccessEvent | PagingEvent | TrafficEvent,
  mobiles: MobileDirectoryEntry[],
): MobileDirectoryEntry | undefined {
  const header = "header" in event ? event.header : undefined;
  const meid = "meid" in event ? event.meid : undefined;
  const esn = ("esn" in event ? event.esn : undefined) ?? header?.address?.esn;
  if (meid || genuineEsn(esn)) return matchingMobileIdentity({ meid, esn }, mobiles);
  const address = ("resolvedAddress" in event ? event.resolvedAddress : undefined)
    || header?.resolvedAddress || ("address" in event && typeof event.address === "string" ? event.address : undefined);
  if (address) {
    const matches = mobiles.filter((mobile) => mobile.address === address);
    if (matches.length > 0) return matches.length === 1 ? matches[0] : undefined;
  }
  if ("subscriberId" in event && event.subscriberId) {
    return matchingMobileIdentity({ subscriberId: event.subscriberId }, mobiles);
  }
  const walsh = ("trafficWalshCode" in event ? event.trafficWalshCode : undefined)
    ?? ("walshCode" in event ? event.walshCode : undefined);
  const matches = walsh == null ? [] : mobiles.filter((mobile) => mobile.trafficWalshCode === walsh);
  return matches.length === 1 ? matches[0] : undefined;
}

export function isSyntheticPacketMobileAddress(address?: string): boolean {
  return Boolean(
    address &&
      (address.startsWith("hrpd-uati-session:") ||
        address.startsWith("uati:") ||
        address.startsWith("pcf-session:")),
  );
}

export function mobileForPacketSession(
  session: PacketSessionDirectoryFields,
  mobiles: MobileDirectoryEntry[],
): MobileDirectoryEntry | undefined {
  if (session.meid || genuineEsn(session.esn) || session.subscriberId || session.subscriberImsi || session.imsi) {
    return matchingMobileIdentity({ ...session, imsi: session.subscriberImsi || session.imsi }, mobiles);
  }
  if (session.mobileAddress && !isSyntheticPacketMobileAddress(session.mobileAddress)) {
    const matches = mobiles.filter((mobile) => mobile.address === session.mobileAddress);
    return matches.length === 1 ? matches[0] : undefined;
  }
  if (session.accessTechnology !== "HRPD" && session.trafficWalshCode != null) {
    const matches = mobiles.filter((mobile) => mobile.trafficWalshCode === session.trafficWalshCode);
    return matches.length === 1 ? matches[0] : undefined;
  }
  return undefined;
}

export type MobileLabelKind = "P" | "I" | "E" | "M" | "?";

export interface MobileLabel {
  kind: MobileLabelKind;
  value: string;
  full: string;
}

export function mobileLabel(mobile: MobileDirectoryEntry): MobileLabel {
  if (mobile.phoneNumber) {
    return { kind: "P", value: mobile.phoneNumber, full: "phone" };
  }
  if (mobile.meid) {
    return { kind: "M", value: mobile.meid.toUpperCase(), full: "MEID" };
  }
  if (genuineEsn(mobile.esn)) {
    return {
      kind: "E",
      value: `0x${(mobile.esn >>> 0).toString(16).toUpperCase().padStart(8, "0")}`,
      full: "ESN",
    };
  }
  if (mobile.imsi) {
    return { kind: "I", value: mobile.imsi, full: "IMSI" };
  }
  return { kind: "?", value: "Unidentified handset", full: "handset" };
}
