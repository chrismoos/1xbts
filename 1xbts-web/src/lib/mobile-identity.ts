export interface MobileIdentityFields {
  address?: string;
  subscriberId?: string;
  subscriberDisplayName?: string;
  phoneNumber?: string;
  meid?: string;
  esn?: number;
  imsi?: string;
}

export type MobileIdentityKind = "meid" | "esn" | "imsi" | "subscriber";
export interface MobileLookup {
  kind: MobileIdentityKind;
  value: string;
}

const PSEUDO_ESN_MANUFACTURER = 0x80;
const ESN_MANUFACTURER_SHIFT = 24;
const UUID_PATTERN = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

export function genuineEsn(esn?: number): esn is number {
  return esn != null && Number.isInteger(esn) && esn > 0 && esn <= 0xffffffff
    && (esn >>> ESN_MANUFACTURER_SHIFT) !== PSEUDO_ESN_MANUFACTURER;
}

export function mobileLookup(kind: string, value: string): MobileLookup | null {
  try {
    kind = decodeURIComponent(kind);
    value = decodeURIComponent(value);
  } catch {
    return null;
  }
  if (kind === "meid" && /^[0-9a-f]{14}$/i.test(value)) return { kind, value: value.toUpperCase() };
  if (kind === "esn" && /^[0-9a-f]{8}$/i.test(value) && genuineEsn(parseInt(value, 16))) {
    return { kind, value: value.toUpperCase() };
  }
  if (kind === "imsi" && /^\d{15}$/.test(value)) return { kind, value };
  if (kind === "subscriber" && UUID_PATTERN.test(value)) return { kind, value: value.toLowerCase() };
  return null;
}

export function mobileHref(mobile: MobileIdentityFields): string {
  if (mobile.meid && /^[0-9a-f]{14}$/i.test(mobile.meid)) return `/mobiles/meid/${mobile.meid.toUpperCase()}`;
  if (genuineEsn(mobile.esn)) return `/mobiles/esn/${mobile.esn.toString(16).toUpperCase().padStart(8, "0")}`;
  if (mobile.imsi && /^\d{15}$/.test(mobile.imsi)) return `/mobiles/imsi/${mobile.imsi}`;
  if (mobile.subscriberId) return `/subscribers/${encodeURIComponent(mobile.subscriberId)}`;
  return "/mobiles";
}

export function mobileMatches(mobile: MobileIdentityFields, lookup: MobileLookup): boolean {
  switch (lookup.kind) {
    case "meid": return mobile.meid?.toUpperCase() === lookup.value;
    case "esn": return genuineEsn(mobile.esn) && mobile.esn === parseInt(lookup.value, 16);
    case "imsi": return mobile.imsi === lookup.value;
    case "subscriber": return mobile.subscriberId?.toLowerCase() === lookup.value;
  }
}

export function mobileDisplayName(mobile: MobileIdentityFields): string {
  if (mobile.subscriberDisplayName) return mobile.subscriberDisplayName;
  if (mobile.phoneNumber) return mobile.phoneNumber;
  if (mobile.meid) return `MEID ${mobile.meid.toUpperCase()}`;
  if (genuineEsn(mobile.esn)) return `ESN ${mobile.esn.toString(16).toUpperCase().padStart(8, "0")}`;
  if (mobile.imsi) return `IMSI ${mobile.imsi}`;
  return "Unidentified handset";
}

export function mobileLookupLabel(lookup: MobileLookup | null): string {
  if (!lookup) return "Invalid handset identifier";
  if (lookup.kind === "subscriber") return "Subscriber devices";
  return `${lookup.kind.toUpperCase()} ${lookup.value}`;
}

export function matchingMobileIdentity<T extends MobileIdentityFields>(identity: MobileIdentityFields, mobiles: T[]): T | undefined {
  const matches = mobiles.filter((mobile) => {
    if (identity.meid) return mobile.meid?.toUpperCase() === identity.meid.toUpperCase();
    if (genuineEsn(identity.esn)) return mobile.esn === identity.esn;
    if (identity.subscriberId && mobile.subscriberId !== identity.subscriberId) return false;
    if (identity.imsi && mobile.imsi !== identity.imsi) return false;
    return Boolean(identity.subscriberId || identity.imsi);
  });
  return matches.length === 1 ? matches[0] : undefined;
}
