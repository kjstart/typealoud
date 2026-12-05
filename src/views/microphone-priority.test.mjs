import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import vm from "node:vm";

const window = {};
vm.runInNewContext(readFileSync(new URL("./microphone-access.js", import.meta.url), "utf8"), { window, navigator: {}, console });
const mic = window.TypeAloudMicrophone;
const dev = (deviceId, label) => ({ kind: "audioinput", deviceId, label });

test("picks the topmost ticked connected microphone and skips virtual ones", () => {
  const devices = [dev("default", "Default - USB"), dev("u", "USB"), dev("b", "Bluetooth")];
  const list = [{ name: "Bluetooth", enabled: true }, { name: "USB", enabled: true }];
  assert.equal(mic.pickDeviceId(devices, list), "b");
  // Bluetooth not connected: its entry stays, the next one is used.
  assert.equal(mic.pickDeviceId([devices[0], devices[1]], list), "u");
  assert.equal(mic.pickDeviceId(devices, [{ name: "Bluetooth", enabled: false }]), null);
  assert.equal(mic.pickDeviceId(devices, []), null);
});

test("detected microphones are appended unticked; nothing is removed or reordered", () => {
  const list = [{ name: "B", enabled: true }, { name: "A", enabled: false }];
  const { list: merged, changed } = mic.mergeDetected(list, ["A", "C"]);
  assert.equal(changed, true);
  assert.deepEqual(merged.map((e) => e.name), ["B", "A", "C"]);
  assert.equal(merged[2].enabled, false);
  assert.equal(mic.mergeDetected(merged, ["C"]).changed, false);
});
