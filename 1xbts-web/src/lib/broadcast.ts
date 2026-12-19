// Service category names of C.R1001-G Table 9.3.1-1 and Table 9.3.3-1.
const CATEGORY_NAMES: Record<number, string> = {
  0x0001: "Emergency Broadcasts",
  0x0002: "Administrative",
  0x0003: "Maintenance",
  0x0014: "Local Weather",
  0x0015: "Area Traffic Reports",
  0x1000: "Presidential Alert",
  0x1001: "Extreme Threat",
  0x1002: "Severe Threat",
  0x1003: "AMBER Alert",
  0x1004: "CMAS Test Message",
};

const CATEGORY_ENUM_VALUES: Record<string, number> = {
  BROADCAST_SERVICE_CATEGORY_EMERGENCY_BROADCASTS: 0x0001,
  BROADCAST_SERVICE_CATEGORY_ADMINISTRATIVE: 0x0002,
  BROADCAST_SERVICE_CATEGORY_MAINTENANCE: 0x0003,
  BROADCAST_SERVICE_CATEGORY_LOCAL_WEATHER: 0x0014,
  BROADCAST_SERVICE_CATEGORY_AREA_TRAFFIC_REPORTS: 0x0015,
  BROADCAST_SERVICE_CATEGORY_CMAS_PRESIDENTIAL: 0x1000,
  BROADCAST_SERVICE_CATEGORY_CMAS_EXTREME: 0x1001,
  BROADCAST_SERVICE_CATEGORY_CMAS_SEVERE: 0x1002,
  BROADCAST_SERVICE_CATEGORY_CMAS_AMBER: 0x1003,
  BROADCAST_SERVICE_CATEGORY_CMAS_TEST: 0x1004,
};

export function broadcastCategoryName(category: number | string): string {
  const value = typeof category === "number" ? category : CATEGORY_ENUM_VALUES[category];
  if (value === undefined) return String(category);
  const hex = `0x${value.toString(16).toUpperCase().padStart(4, "0")}`;
  return CATEGORY_NAMES[value] ? `${CATEGORY_NAMES[value]} (${hex})` : hex;
}

// Each list is indexed by the TIA-1149-0 field value.
export const CMAS_CATEGORIES = [
  "Geophysical", "Meteorological", "Safety", "Security", "Rescue", "Fire",
  "Health", "Environmental", "Transportation", "Infrastructure", "CBRNE", "Other",
];
export const CMAS_RESPONSE_TYPES = [
  "Shelter", "Evacuate", "Prepare", "Execute", "Monitor", "Assess", "None",
];
export const CMAS_SEVERITIES = ["Extreme", "Severe"];
export const CMAS_URGENCIES = ["Immediate", "Expected"];
export const CMAS_CERTAINTIES = ["Observed", "Likely"];

export function cmasLabel(labels: string[], value: number | undefined): string | null {
  if (value === undefined) return null;
  return labels[value] ? `${labels[value]} (${value})` : String(value);
}
