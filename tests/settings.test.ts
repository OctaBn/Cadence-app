// Settings in backups (src/settings.ts): what a restore brings back.
import { test, beforeEach } from "node:test";
import assert from "node:assert/strict";
import { settings } from "../src/settings.ts";

beforeEach(() => localStorage.clear());

test("Restoring settings brings back exactly the saved ones and leaves others alone", () => {
  settings.set("volume", 0.5);
  settings.set("eq", [1, 2, 3]);
  settings.set("queue", { tracks: [{ id: "yt:a" }], index: 0 });
  localStorage.setItem("other.app", "keep");
  const saved = settings.exportAll();

  settings.set("volume", 1);
  settings.set("added.later", true);
  localStorage.removeItem("cadence.eq");
  settings.importAll(saved);

  assert.equal(settings.get("volume", 0), 0.5);
  assert.deepEqual(settings.get("eq", []), [1, 2, 3]);
  assert.deepEqual(settings.get("queue", null), { tracks: [{ id: "yt:a" }], index: 0 });
  assert.equal(settings.get("added.later", "gone"), "gone");
  assert.equal(localStorage.getItem("other.app"), "keep");
});

test("A backup with unreadable settings keeps the current ones", () => {
  settings.set("volume", 0.3);
  settings.importAll("not json");
  assert.equal(settings.get("volume", 0), 0.3);
});
