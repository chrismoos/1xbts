export function smsEncodingName(value?: number): string {
  if (value == null) return "—";
  return ["Binary", "IS-91", "ASCII", "IA5", "Unicode", "Shift-JIS", "Korean", "Latin/Hebrew", "Latin", "GSM 7-bit", "GSM DCS"][value] ?? `Encoding ${value}`;
}
