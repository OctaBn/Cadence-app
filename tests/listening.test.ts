// Listening history (src/listening.ts) against a player that only sends the
// events it listens to.
import { test, beforeEach } from "node:test";
import assert from "node:assert/strict";
import { trackListening } from "../src/listening.ts";
import type { Player } from "../src/player.ts";
import { api, resetApi, goAway } from "./stubs/api.ts";

class FakePlayer extends EventTarget {
  current: { id: string; title: string; artist: string } | null = null;
  audio = { currentTime: 0, duration: 200, loop: false };
  playing = true;
  play(id: string, duration = 200) {
    this.current = { id, title: id, artist: "Band" };
    Object.assign(this.audio, { currentTime: 0, duration });
    this.dispatchEvent(new Event("track"));
  }
  /** Plays on for \`seconds\`, in time updates a quarter second apart. */
  listen(seconds: number) {
    for (let i = 0; i < seconds * 4; i++) {
      this.audio.currentTime += 0.25;
      this.dispatchEvent(new Event("time"));
    }
  }
  seek(to: number) {
    this.audio.currentTime = to;
    this.dispatchEvent(new Event("time"));
  }
}

let starts: { id: string; seconds: number }[];
let times: { play: number; seconds: number }[];
const tick = () => new Promise((r) => setImmediate(r));

beforeEach(() => {
  resetApi();
  starts = [];
  times = [];
  api.playStart = async (t: { id: string }, seconds: number) => (starts.push({ id: t.id, seconds }), starts.length);
  api.playTime = async (play: number, seconds: number) => void times.push({ play, seconds });
});

function setup() {
  const p = new FakePlayer();
  trackListening(p as unknown as Player);
  return p;
}

test("A song counts once, after 30 seconds", async () => {
  const p = setup();
  p.play("yt:a");
  p.listen(29);
  assert.equal(starts.length, 0);
  p.listen(1);
  p.listen(10);
  await tick();
  assert.deepEqual(starts, [{ id: "yt:a", seconds: 30 }]);
});

test("A short song counts after 80% of it", () => {
  const p = setup();
  p.play("yt:short", 20);
  p.listen(15.75);
  assert.equal(starts.length, 0);
  p.listen(0.25);
  assert.equal(starts.length, 1);
});

test("Seeking forward or back adds no listening time", () => {
  const p = setup();
  p.play("yt:a");
  p.listen(10);
  p.seek(150);
  p.listen(10);
  p.seek(5);
  p.listen(9.75);
  assert.equal(starts.length, 0, "29.75 s heard, whatever the seeks");
  p.listen(0.25);
  assert.equal(starts.length, 1);
});

test("Paused time doesn't count", () => {
  const p = setup();
  p.play("yt:a");
  p.listen(20);
  p.playing = false;
  p.listen(20);
  assert.equal(starts.length, 0);
});

test("Later saves update the same play, and a new song saves what was left", async () => {
  const p = setup();
  p.play("yt:a");
  p.listen(46);
  await tick();
  assert.deepEqual(times, [{ play: 1, seconds: 45 }]);
  p.listen(4);
  p.play("yt:b");
  await tick();
  assert.deepEqual(times.at(-1), { play: 1, seconds: 50 });
  assert.equal(starts.length, 1);
});

test("Going to the background saves the time so far", async () => {
  const p = setup();
  p.play("yt:a");
  p.listen(35);
  goAway();
  await tick();
  assert.deepEqual(times.at(-1), { play: 1, seconds: 35 });
});

test("Repeat One counts each time round as a play", () => {
  const p = setup();
  p.audio.loop = true;
  p.play("yt:a", 60);
  p.listen(59);
  p.seek(0.2);
  p.listen(31);
  assert.equal(starts.length, 2);
});

test("Podcast episodes stay out of the music history", () => {
  const p = setup();
  p.play("pod:ep1", 3600);
  p.listen(120);
  assert.equal(starts.length, 0);
});
