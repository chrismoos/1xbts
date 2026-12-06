import assert from "node:assert/strict";
import { test } from "node:test";
import { cellDetailHref, cellEntryForCell, cellRouteMatches, decodeCellSegment } from "./cell-identity.ts";

const native = { peerId: "bts-1", baseStationId: "bsc", baseStation: "http://127.0.0.1:17016", managementEndpoint: "http://127.0.0.1:17024", cell: { cell: 1, sector: 1 } };
const other = { ...native, baseStationId: "bsc-2", baseStation: "http://127.0.0.1:17116" };
const femto = { peerId: "0005B9193EA8", baseStationId: "femto-fcs-1", baseStation: "http://127.0.0.1:17031" };

test("native and femtocell URLs use node and peer IDs", () => {
  assert.equal(cellDetailHref(native), "/base-stations/bsc/cells/bts-1");
  assert.equal(cellDetailHref(femto), "/base-stations/femto-fcs-1/cells/0005B9193EA8");
  assert.equal(cellDetailHref({ ...native, baseStation: "changed", cell: undefined }), cellDetailHref(native));
  assert.equal(cellDetailHref({ ...native, cell: { cell: 7, sector: 2 } }), cellDetailHref(native));
});

test("configured offline cells resolve without an enrolled cell identity", () => {
  assert.deepEqual(cellRouteMatches([femto], femto.peerId, femto.baseStationId), [femto]);
});

test("repeated peer IDs require an explicit node", () => {
  assert.equal(cellRouteMatches([native, other], "bts-1", "").length, 0);
  assert.deepEqual(cellRouteMatches([native, other], "bts-1", "bsc"), [native]);
  assert.deepEqual(cellRouteMatches([native, other], "bts-1", "bsc-2"), [other]);
  assert.deepEqual(cellRouteMatches([native, other], "bts-1", "unknown"), []);
});

test("management endpoints are not public cell identifiers", () => {
  assert.deepEqual(cellRouteMatches([native], native.managementEndpoint, "bsc"), []);
  assert.deepEqual(cellRouteMatches([native], "bts-1", native.baseStation), []);
});

test("cell number links decline ambiguous base-station matches", () => {
  assert.equal(cellEntryForCell([native, other], native.cell), undefined);
  assert.equal(cellEntryForCell([native, other], native.cell, native.baseStation), native);
  assert.equal(cellEntryForCell([native, other], native.cell, "bsc-2"), other);
  assert.equal(cellEntryForCell([native], undefined), undefined);
});

test("URL segments are encoded individually and invalid escapes are rejected", () => {
  const special = { peerId: "roof/one", baseStationId: "bsc west" };
  assert.equal(cellDetailHref(special), "/base-stations/bsc%20west/cells/roof%2Fone");
  assert.equal(decodeCellSegment("roof%2Fone"), "roof/one");
  assert.equal(decodeCellSegment("%invalid"), null);
  assert.equal(cellDetailHref({ peerId: "bts-1" }), "/bts");
});
