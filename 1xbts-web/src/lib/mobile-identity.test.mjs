import assert from "node:assert/strict";
import { test } from "node:test";
import { genuineEsn, matchingMobileIdentity, mobileDisplayName, mobileHref, mobileLookup, mobileLookupLabel, mobileMatches } from "./mobile-identity.ts";

const subscriberId = "e75171a9-4cb0-4a95-8683-2ab42c0ccfa3";
const imsi = "310550000001004";
const meid = "a0000025f07973";
const raw = "IMSI_CLASS0:s1=16369633,s2=999,mcc=209,imsi_11_12=44";

test("handset URLs survive radio address, subscription, and display-name changes", () => {
  const mobile = { address: raw, imsi, meid, esn: 0x8012ceab, phoneNumber: "1004", subscriberId };
  const href = mobileHref(mobile);
  assert.equal(href, "/mobiles/meid/A0000025F07973");
  assert.equal(mobileHref({ ...mobile, address: "ESN:0x8012CEAB", imsi: "001010000555999", phoneNumber: "999" }), href);
  const lookup = mobileLookup("meid", meid);
  assert.ok(lookup);
  assert.ok(mobileMatches(mobile, lookup));
});

test("genuine ESNs are handset keys, pseudo-ESNs and missing identities are not", () => {
  assert.equal(mobileHref({ esn: 0x4cdc1d09, imsi }), "/mobiles/esn/4CDC1D09");
  assert.equal(mobileHref({ esn: 0x8012ceab, imsi }), `/mobiles/imsi/${imsi}`);
  assert.equal(mobileHref({ esn: 0x8012ceab, subscriberId }), `/subscribers/${subscriberId}`);
  assert.equal(mobileHref({ address: raw }), "/mobiles");
  for (const esn of [0, -1, NaN, 0x100000000, 0x8012ceab]) assert.equal(genuineEsn(esn), false);
});

test("typed identifiers validate format and preserve leading zeros", () => {
  assert.deepEqual(mobileLookup("esn", "0012cEaB"), { kind: "esn", value: "0012CEAB" });
  assert.deepEqual(mobileLookup("imsi", "001010000555999"), { kind: "imsi", value: "001010000555999" });
  assert.equal(mobileLookup("esn", "8012CEAB"), null);
  assert.equal(mobileLookup("meid", "not-a-meid"), null);
  assert.equal(mobileLookup("imsi", "1004"), null);
  assert.equal(mobileLookup("subscriber", "bad-id"), null);
});

test("radio address strings are not accepted as public handset identifiers", () => {
  assert.equal(mobileLookup("address", raw), null);
  assert.equal(mobileLookup("meid", "%invalid"), null);
  assert.equal(mobileLookup("meid", ""), null);
  assert.equal(mobileLookupLabel(null), "Invalid handset identifier");
  assert.equal(mobileDisplayName({ address: raw }), "Unidentified handset");
});

test("shared IMSIs and subscriber accounts never choose the first handset", () => {
  const mobiles = [{ imsi, subscriberId, meid }, { imsi, subscriberId, meid: "A000004CDF53AB" }];
  assert.equal(matchingMobileIdentity({ imsi }, mobiles), undefined);
  assert.equal(matchingMobileIdentity({ subscriberId }, mobiles), undefined);
  assert.equal(matchingMobileIdentity({ imsi, subscriberId }, mobiles), undefined);
  assert.equal(matchingMobileIdentity({ meid: meid.toUpperCase() }, mobiles), mobiles[0]);
  assert.equal(matchingMobileIdentity({ meid: "FFFFFFFFFFFFFF", imsi }, mobiles), undefined);
  const lookup = mobileLookup("imsi", imsi);
  assert.equal(mobiles.filter((mobile) => mobileMatches(mobile, lookup)).length, 2);
});

test("duplicate hardware records and pseudo-ESN collisions are ambiguous", () => {
  assert.equal(matchingMobileIdentity({ meid }, [{ meid }, { meid: meid.toUpperCase() }]), undefined);
  assert.equal(matchingMobileIdentity({ esn: 0x8012ceab }, [{ esn: 0x8012ceab }]), undefined);
  assert.equal(matchingMobileIdentity({ esn: 0x4cdc1d09 }, [{ esn: 0x4cdc1d09 }, { esn: 0x4cdc1d09 }]), undefined);
});

test("readable labels never fall back to serialized radio addresses", () => {
  assert.equal(mobileDisplayName({ address: raw, subscriberDisplayName: "Chris", phoneNumber: "1004" }), "Chris");
  assert.equal(mobileDisplayName({ address: raw, phoneNumber: "1004" }), "1004");
  assert.equal(mobileDisplayName({ address: raw, meid, esn: 0x8012ceab }), "MEID A0000025F07973");
  assert.equal(mobileDisplayName({ address: raw, imsi, esn: 0x8012ceab }), `IMSI ${imsi}`);
});
