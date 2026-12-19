// The phone's media controls at podcast speeds (src/drift.ts): a steady
// clock, 240 time updates 250 ms apart, audio moving at the chosen speed
// with no seeks. Each "correction" would resend everything to Android.
import { test } from "node:test";
import assert from "node:assert/strict";
import { drifted, type Sent } from "../src/drift.ts";

/** Corrections over a minute of steady playback at \`rate\`. \`check\` decides. */
function corrections(rate: number, check: (sent: Sent, now: number, position: number, rate: number) => boolean) {
  let sent: Sent = { position: 0, at: 0, playing: true, rate };
  let n = 0;
  for (let i = 1; i <= 240; i++) {
    const now = i * 250;
    const position = (now / 1000) * rate;
    if (check(sent, now, position, rate)) {
      n++;
      sent = { position, at: now, playing: true, rate };
    }
  }
  return n;
}

/** The check before speeds were sent: it assumed normal speed. */
const before = (sent: Sent, now: number, position: number) => drifted({ ...sent, rate: 1 }, now, position, 1);

test("No corrections at any podcast speed (before: 14, 0, 14, 26, 48)", () => {
  const rates = [0.5, 1, 1.5, 2, 3];
  assert.deepEqual(rates.map((r) => corrections(r, before)), [14, 0, 14, 26, 48]);
  assert.deepEqual(rates.map((r) => corrections(r, drifted)), [0, 0, 0, 0, 0]);
});

test("A real seek, a pause and a speed change are still sent", () => {
  const sent: Sent = { position: 10, at: 0, playing: true, rate: 1.5 };
  assert.equal(drifted(sent, 1000, 11.5, 1.5), false);
  assert.equal(drifted(sent, 1000, 60, 1.5), true, "seek");
  assert.equal(drifted(sent, 1000, 11.5, 2), true, "speed");
  assert.equal(drifted({ ...sent, playing: false }, 5000, 10, 1.5), false, "paused, not moving");
});
