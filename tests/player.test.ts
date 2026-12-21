// The player's queue rules, run against the real Player with audio, storage
// and the back end faked (tests/setup.mjs).
import { test, beforeEach, mock } from "node:test";
import assert from "node:assert/strict";
import { EQ_PRESETS, Player, eqPeak } from "../src/player.ts";
import { api, resetApi } from "./stubs/api.ts";

type T = { id: string; title: string; artist: string };
const song = (name: string): T => ({ id: `yt:${name}`, title: name, artist: "Someone" });
const ids = (p: Player) => p.queue.map((t) => t.title);

/** A promise the test settles when it wants. */
function held<V>() {
  let settle!: (v: V) => void;
  const promise = new Promise<V>((r) => (settle = r));
  return { promise, settle };
}

/** Counts a player's events by name. */
function counter(p: Player) {
  const n: Record<string, number> = {};
  for (const type of ["track", "queue", "state"]) p.addEventListener(type, () => (n[type] = (n[type] ?? 0) + 1));
  return n;
}

const tick = () => new Promise((r) => setImmediate(r));

beforeEach(() => {
  localStorage.clear();
  resetApi();
  mock.timers.reset();
  mock.timers.enable({ apis: ["setTimeout"] });
});

test("YouTube network errors keep the selected song and Play reloads its failed source", async (t) => {
  const probe = t.mock.method(globalThis, "fetch", async () => new Response("No address associated with hostname", { status: 502 }));
  const p = new Player();
  p.playList([song("A"), song("B")], 0);
  const el = p.audio;
  el.currentTime = 37;
  Object.defineProperty(el, "error", { value: { code: 2 } });
  el.dispatchEvent(new Event("error"));
  mock.timers.tick(1500);
  await tick();
  mock.timers.tick(3000);
  assert.equal(p.index, 0);
  assert.equal(p.playing, false);
  assert.equal(probe.mock.callCount(), 1);
  p.play();
  assert.equal(el.currentTime, 0);
  el.dispatchEvent(new Event("loadedmetadata"));
  assert.equal(el.currentTime, 37);
  assert.equal(p.playing, true);
});

test("YouTube verification and request failures don't leak technical details or advance the queue", async (t) => {
  let reason = "";
  t.mock.method(globalThis, "fetch", async () => new Response(reason, { status: 502 }));
  const p = new Player();
  let message = "";
  p.addEventListener("error", (e) => { message = (e as CustomEvent<string>).detail; });
  for (const [failure, expected] of [
    ["Sign in to confirm you’re not a bot. Use --cookies", /verification/],
    ["error sending request for url https:\/\/cdn.invalid", /connection/],
  ] as const) {
    reason = failure;
    p.playList([song("A"), song("B")], 0);
    p.audio.dispatchEvent(new Event("error"));
    mock.timers.tick(1500);
    await tick();
    mock.timers.tick(3000);
    assert.match(message, expected);
    assert.doesNotMatch(message, /cookies|https/);
    assert.equal(p.index, 0);
  }
});

test("a recovered stream retries once and a failed retry doesn't skip", async (t) => {
  t.mock.method(globalThis, "fetch", async () => new Response("ok"));
  const p = new Player();
  p.playList([song("A"), song("B")], 0);
  for (const playing of [true, false]) {
    p.audio.dispatchEvent(new Event("error"));
    mock.timers.tick(1500);
    await tick();
    mock.timers.tick(3000);
    assert.equal(p.playing, playing);
    assert.equal(p.index, 0);
  }
});

test("a delayed error can't skip a new play of the same track", async (t) => {
  t.mock.method(globalThis, "fetch", async () => new Response("Private video", { status: 502 }));
  const p = new Player();
  p.playList([song("A"), song("B")], 0);
  for (const replay of [true, false]) {
    p.audio.dispatchEvent(new Event("error"));
    mock.timers.tick(1500);
    await tick();
    if (replay) p.jump(0);
    mock.timers.tick(1500);
    assert.equal(p.index, replay ? 0 : 1);
  }
});

test("pause cancels a pending retry", async (t) => {
  const response = held<Response>();
  t.mock.method(globalThis, "fetch", () => response.promise);
  const p = new Player();
  p.playList([song("A"), song("B")], 0);
  p.audio.dispatchEvent(new Event("error"));
  mock.timers.tick(1500);
  p.pause();
  response.settle(new Response("ok"));
  await tick();
  assert.equal(p.playing, false);
});

// ---- 1. Clear and Undo keep the playing song ----------------------------------------

test("Clear keeps the playing song, and Undo brings back the rest without restarting it", () => {
  const [a, b, c] = [song("A"), song("B"), song("C")];
  const p = new Player();
  p.playList([a, b, c], 1);
  const el = p.audio;
  el.currentTime = 42;
  const events = counter(p);

  const upcoming = p.queue.slice(p.index + 1);
  p.clearUpcoming();
  assert.equal(p.current, b);
  assert.equal(p.index, 0);
  assert.deepEqual(ids(p), ["B"]);

  p.setUpcoming(upcoming);
  assert.equal(p.current, b);
  assert.deepEqual(ids(p), ["B", "C"]);
  assert.equal(p.audio, el);
  assert.equal(el.paused, false);
  assert.equal(el.currentTime, 42);
  assert.equal(events.track ?? 0, 0, "neither action may load a song");
  const saved = JSON.parse(localStorage.getItem("cadence.queue")!);
  assert.equal(saved.tracks[saved.index].title, "B");
});

test("Clear on the first song, the last song and an empty queue", () => {
  const p = new Player();
  p.clearUpcoming();
  assert.equal(p.index, -1);
  assert.deepEqual(ids(p), []);

  p.playList([song("A"), song("B")], 0);
  p.clearUpcoming();
  assert.deepEqual([ids(p), p.index], [["A"], 0]);

  p.playList([song("A"), song("B")], 1);
  p.clearUpcoming();
  assert.deepEqual([ids(p), p.index], [["B"], 0]);
});

test("Clear with the playing song in the list twice keeps that copy", () => {
  const [a, b] = [song("A"), song("B")];
  const p = new Player();
  p.playList([b, a, b, a], 2);
  const playing = p.current;
  p.clearUpcoming();
  assert.equal(p.current, playing);
  assert.deepEqual(ids(p), ["B"]);
});

test("Previous after Clear restarts the song instead of jumping into the old list", () => {
  const p = new Player();
  p.playList([song("A"), song("B"), song("C")], 0);
  p.next();
  p.next();
  p.clearUpcoming();
  const events = counter(p);
  p.audio.currentTime = 1;
  p.prev();
  assert.equal(p.current?.title, "C");
  assert.equal(p.audio.currentTime, 0);
  assert.equal(events.track ?? 0, 0);
});

// ---- 2. Turning Autoplay off drops recommendations still on their way ---------------

test("Autoplay turned off while its songs load: they never join the queue", async () => {
  const reply = held<T[]>();
  api.recommendations = () => reply.promise;
  const p = new Player();
  p.playList([song("A")], 0);
  p.setAutoplay(true);
  p.setAutoplay(false);
  reply.settle([song("B")]);
  await tick();
  assert.deepEqual(ids(p), ["A"]);
});

test("Autoplay turned off, then the song ends while its songs load: nothing more plays", async () => {
  const reply = held<T[]>();
  api.recommendations = () => reply.promise;
  const p = new Player();
  p.playList([song("A")], 0);
  p.setAutoplay(true);
  p.setAutoplay(false);
  p.audio.dispatchEvent(new Event("ended"));
  reply.settle([song("B")]);
  await tick();
  assert.deepEqual(ids(p), ["A"]);
  assert.equal(p.current?.title, "A");
});

test("Autoplay on and the song ends while its songs load: the first one plays when they arrive", async () => {
  const reply = held<T[]>();
  let asked = 0;
  api.recommendations = () => (asked++, reply.promise);
  const p = new Player();
  p.playList([song("A")], 0);
  p.setAutoplay(true);
  p.audio.dispatchEvent(new Event("ended"));
  reply.settle([song("B"), song("C")]);
  await tick();
  assert.equal(asked, 1, "one request, shared");
  assert.deepEqual(ids(p), ["A", "B", "C"]);
  assert.equal(p.current?.title, "B");
});

test("Autoplay songs for an old list don't land in a new one", async () => {
  const reply = held<T[]>();
  api.recommendations = () => reply.promise;
  const p = new Player();
  p.playList([song("A")], 0);
  p.setAutoplay(true);
  api.recommendations = () => new Promise(() => {});
  p.playList([song("X"), song("Y")], 0);
  reply.settle([song("B")]);
  await tick();
  assert.deepEqual(ids(p), ["X", "Y"]);
});

test("Autoplay off and on again while its songs load: they join once", async () => {
  const reply = held<T[]>();
  let asked = 0;
  api.recommendations = () => (asked++, reply.promise);
  const p = new Player();
  p.playList([song("A")], 0);
  p.setAutoplay(true);
  p.setAutoplay(false);
  p.setAutoplay(true);
  reply.settle([song("B")]);
  await tick();
  assert.equal(asked, 1);
  assert.deepEqual(ids(p), ["A", "B"]);
});

test("Autoplay leaves out songs hidden while its songs load", async () => {
  const reply = held<T[]>();
  api.recommendations = () => reply.promise;
  const p = new Player();
  p.playList([song("A")], 0);
  p.setAutoplay(true);
  p.hidden.add("yt:B");
  reply.settle([song("B"), song("C")]);
  await tick();
  assert.deepEqual(ids(p), ["A", "C"]);
});

// ---- Saving the queue -----------------------------------------------------------------

test("Starting a list saves the queue and announces it once", () => {
  const p = new Player();
  const events = counter(p);
  let saves = 0;
  const set = localStorage.setItem.bind(localStorage);
  localStorage.setItem = (k: string, v: string) => (k === "cadence.queue" && saves++, set(k, v));
  p.playList([song("A"), song("B")], 1);
  delete (localStorage as { setItem?: unknown }).setItem;
  assert.equal(saves, 1);
  assert.equal(events.queue, 1);
  assert.equal(events.track, 1);
});

test("Starting an empty list leaves nothing playing", () => {
  const p = new Player();
  p.playList([song("A")], 0);
  p.playList([], 0);
  assert.equal(p.index, -1);
  assert.equal(p.current, null);
});

for (const size of [999, 1000, 1001, 2500]) {
  for (const at of [0, Math.floor(size / 2), size - 1]) {
    test(`A restart brings back the playing song: ${size} songs, playing number ${at + 1}`, () => {
      const list = Array.from({ length: size }, (_, i) => song(`S${i}`));
      const p = new Player();
      p.playList(list, at);
      p.next();
      const playing = p.current;
      const after = p.queue.slice(p.index, p.index + 3).map((t) => t.title);
      const restarted = new Player();
      assert.equal(restarted.current?.title, playing?.title);
      assert.deepEqual(restarted.queue.slice(restarted.index, restarted.index + 3).map((t) => t.title), after);
    });
  }
}

test("A restart keeps shuffle's own order for the songs it saved", () => {
  localStorage.setItem("cadence.shuffle", "true");
  const list = Array.from({ length: 1200 }, (_, i) => song(`S${i}`));
  const p = new Player();
  p.playList(list, 1100);
  const restarted = new Player();
  assert.equal(restarted.current?.title, "S1100");
  restarted.setShuffle(false);
  // Back in the list's own order, the playing song among them.
  const order = restarted.queue.map((t) => Number(t.title.slice(1)));
  assert.equal(order.length, 1000);
  assert.ok(order.every((n, i) => i === 0 || n > order[i - 1]));
  assert.equal(restarted.current?.title, "S1100");
});

// ---- Found by the random runs (player-sequences.test.ts), kept short --------------

test("Previous after dragging songs goes back to the song played before", () => {
  const p = new Player();
  p.playList([song("A"), song("B"), song("C"), song("D")], 2);
  p.next();
  p.move(2, 3);
  p.prev();
  assert.equal(p.current?.title, "C");
});

test("Previous after Play Next goes back to the song played before", () => {
  const p = new Player();
  p.playList([song("A"), song("B"), song("C")], 1);
  p.jump(0);
  p.playNext(song("X"));
  p.prev();
  assert.equal(p.current?.title, "B");
});

test("Previous after shuffle goes back to the song played before", () => {
  const p = new Player();
  p.playList(["A", "B", "C", "D", "E", "F"].map(song), 3);
  p.jump(1);
  p.setShuffle(true);
  p.prev();
  assert.equal(p.current?.title, "D");
  p.setShuffle(false);
  p.jump(5);
  p.setShuffle(true);
  p.setShuffle(false);
  p.prev();
  assert.equal(p.current?.title, "D");
});

test("Shuffle off keeps a song queued by hand that already played", () => {
  const p = new Player();
  p.setShuffle(true);
  p.playList(["A", "B", "C", "D"].map(song), 0);
  p.addToQueue(song("X"));
  p.next();
  p.next();
  p.setShuffle(false);
  assert.ok(ids(p).includes("X"));
  assert.equal(p.queue.length, 5);
});

test("Shuffle on and off keeps songs queued by hand in the order queued", () => {
  const p = new Player();
  p.playList([song("A")], 0);
  p.addToQueue(song("X"));
  p.setShuffle(true);
  p.addToQueue(song("Y"));
  p.setShuffle(false);
  assert.deepEqual(ids(p), ["A", "X", "Y"]);
});

// ---- Predictive loading --------------------------------------------------------------

function prefetched() {
  const calls: string[] = [];
  api.prefetch = async (id) => {
    calls.push(String(id));
    return true;
  };
  return calls;
}

test("Only the settled next song is prepared, after playback starts and after edits", async () => {
  const calls = prefetched();
  const p = new Player();
  p.playList(["A", "B", "C", "D"].map(song), 0);
  p.playNext(song("X"));
  mock.timers.tick(1000);
  assert.deepEqual(calls, [], "the current song is still loading");
  p.audio.dispatchEvent(new Event("playing"));
  p.playNext(song("Y"));
  p.playNext(song("Z"));
  mock.timers.tick(500);
  assert.deepEqual(calls, ["yt:Z"]);
  await tick();
  p.setShuffle(true);
  mock.timers.tick(500);
  assert.deepEqual(calls, ["yt:Z"], "shuffle keeps the queued song next");
  p.removeAt(1);
  mock.timers.tick(500);
  assert.deepEqual(calls, ["yt:Z", "yt:Y"]);
  p.playNext(song("T"));
  p.next();
  mock.timers.tick(1000);
  assert.deepEqual(calls, ["yt:Z", "yt:Y"], "a manual skip cancels the pending lookup");
});

test("Late autoplay results prepare the new next song", async () => {
  const calls = prefetched();
  const radio = held<T[]>();
  api.recommendations = () => radio.promise;
  const p = new Player();
  p.setAutoplay(true);
  p.playList([song("A")], 0);
  p.audio.dispatchEvent(new Event("playing"));
  mock.timers.tick(3000);
  radio.settle([song("B"), song("C")]);
  await tick();
  mock.timers.tick(500);
  assert.deepEqual(calls, ["yt:B"]);
});

test("Pause, sleep timer, repeat one and local tracks suppress speculative requests", () => {
  const calls = prefetched();
  const p = new Player();
  p.playList(["A", "B"].map(song), 0);
  p.audio.dispatchEvent(new Event("playing"));
  p.pause();
  mock.timers.tick(500);
  p.play();
  p.audio.dispatchEvent(new Event("playing"));
  p.stopAtEnd = true;
  mock.timers.tick(500);
  p.stopAtEnd = false;
  p.cycleRepeat();
  p.cycleRepeat();
  mock.timers.tick(500);
  p.cycleRepeat();
  for (const id of ["local:1", "pod:2"]) {
    p.setUpcoming([{ ...song("C"), id }]);
    mock.timers.tick(500);
  }
  assert.deepEqual(calls, []);
  p.playList(["A", "B"].map(song), 1);
  p.audio.dispatchEvent(new Event("playing"));
  p.cycleRepeat();
  mock.timers.tick(500);
  assert.deepEqual(calls, ["yt:A"], "repeat all wraps to the first song");
});

test("A page lookup and the queue share a busy result and retry just once", async () => {
  const first = held<boolean>();
  let calls = 0;
  api.prefetch = async () => (++calls === 1 ? first.promise : false);
  const p = new Player();
  p.warm(song("B"));
  p.playList(["A", "B"].map(song), 0);
  p.audio.dispatchEvent(new Event("playing"));
  mock.timers.tick(500);
  assert.equal(calls, 1);
  first.settle(false);
  await tick();
  mock.timers.tick(2000);
  await tick();
  mock.timers.tick(2000);
  assert.equal(calls, 2);
});

test("A busy result from an old queue cannot schedule a retry after the queue changes", async () => {
  const first = held<boolean>();
  const calls: unknown[] = [];
  api.prefetch = async (id) => (calls.push(id), id === "yt:B" ? first.promise : true);
  const p = new Player();
  p.playList(["A", "B"].map(song), 0);
  p.audio.dispatchEvent(new Event("playing"));
  mock.timers.tick(500);
  p.playNext(song("C"));
  first.settle(false);
  await tick();
  mock.timers.tick(3000);
  assert.deepEqual(calls, ["yt:B", "yt:C"]);
});

test("Smart shuffle prepares the immediate next song first and limits extra lookups to unmetered networks", async () => {
  const calls = prefetched();
  api.recommendations = async () => ["S1", "S2"].map(song);
  api.unmetered = async () => false;
  const p = new Player();
  p.playList(["A", "B", "C", "D", "E", "F", "G"].map(song), 0);
  p.setSmart(true);
  await tick();
  p.audio.dispatchEvent(new Event("playing"));
  mock.timers.tick(500);
  await tick();
  assert.deepEqual(calls, [p.queue[1].id]);
  api.unmetered = async () => true;
  p.move(2, 1);
  mock.timers.tick(500);
  await tick();
  assert.deepEqual(calls.slice(1), [p.queue[1].id, ...p.queue.filter((_, i) => p.isSuggested(i)).map((t) => t.id)]);
});

test("Editing the queue in the last second cancels a stale gapless transition", () => {
  const p = new Player();
  p.playList(["A", "B"].map(song), 0);
  const a = p.audio;
  a.duration = 200;
  a.currentTime = 199.2;
  a.dispatchEvent(new Event("timeupdate"));
  const spare = (p as unknown as { elements: HTMLAudioElement[] }).elements.find((el) => el !== a)!;
  Object.assign(spare, { readyState: 4 });
  a.dispatchEvent(new Event("timeupdate"));
  p.playNext(song("C"));
  assert.equal(spare.hasAttribute("src"), false);
  mock.timers.tick(1000);
  assert.equal(p.current?.title, "A");
  finish(p);
  assert.equal(p.current?.title, "C");
});

// ---- Smart shuffle -------------------------------------------------------------------

test("Smart shuffle off takes out its suggestions and keeps songs queued by hand", async () => {
  api.recommendations = async () => ["S1", "S2", "S3"].map(song);
  const p = new Player();
  p.playList(["A", "B", "C", "D", "E", "F", "G"].map(song), 0);
  p.setSmart(true);
  await tick();
  assert.ok(p.queue.some((_, i) => p.isSuggested(i)), "suggestions joined");
  p.addToQueue(song("X"));
  const playing = p.current;
  p.setSmart(false);
  assert.equal(p.current, playing);
  assert.ok(!p.queue.some((_, i) => p.isSuggested(i)));
  assert.ok(!ids(p).some((t) => t.startsWith("S")));
  assert.equal(ids(p)[1], "X");
});

test("Smart shuffle leaves out hidden songs", async () => {
  api.recommendations = async () => ["S1", "S2", "S3"].map(song);
  const p = new Player();
  p.hidden.add("yt:S2");
  p.playList(["A", "B", "C", "D", "E", "F", "G"].map(song), 0);
  p.setSmart(true);
  await tick();
  assert.ok(!ids(p).includes("S2"));
});

// ---- Sleep timer: "end of this song" ---------------------------------------------------

/** Plays the current song to its end, as the element would. */
function finish(p: Player) {
  const el = p.audio;
  if (el.loop) return (el.currentTime = 0); // loops by itself: no "ended"
  el.dispatchEvent(new Event("ended"));
}

test("End of this song stops at the end, with the next song waiting", () => {
  const p = new Player();
  p.playList([song("A"), song("B")], 0);
  p.stopAtEnd = true;
  finish(p);
  assert.equal(p.current?.title, "A");
  assert.equal(p.audio.paused, true);
  assert.equal(p.stopAtEnd, false);
});

test("End of this song stops even with Repeat One on", () => {
  const p = new Player();
  p.playList([song("A"), song("B")], 0);
  p.cycleRepeat();
  p.cycleRepeat();
  assert.equal(p.repeat, "one");
  p.stopAtEnd = true;
  finish(p);
  assert.equal(p.audio.paused, true);
  assert.equal(p.audio.loop, true, "repeating again once stopped");
});

test("End of this song stops even with Repeat All and Autoplay on", async () => {
  let asked = 0;
  api.recommendations = async () => (asked++, [song("Z")]);
  const p = new Player();
  p.playList([song("A")], 0);
  p.setAutoplay(true);
  await tick();
  p.stopAtEnd = true;
  finish(p);
  await tick();
  assert.equal(p.current?.title, "A");
  assert.equal(p.audio.paused, true);
});

test("End of this song set in the last second cancels the next song lined up", () => {
  const p = new Player();
  p.playList([song("A"), song("B")], 0);
  const a = p.audio;
  a.duration = 200;
  a.currentTime = 199.2;
  // The next song is loaded and ready, so a timer lines it up for the end.
  a.dispatchEvent(new Event("timeupdate"));
  const spare = p.queue.length && (p as unknown as { elements: { readyState: number }[] }).elements.find((e) => e !== a)!;
  spare.readyState = 4;
  a.dispatchEvent(new Event("timeupdate"));
  p.stopAtEnd = true;
  mock.timers.tick(1000);
  assert.equal(p.current?.title, "A");
});

for (const size of [999, 1000, 1001]) {
  test(`Clear, Undo and a restart with ${size} songs, some of them the same song twice`, () => {
    // Every tenth entry repeats the song before it (same id, its own entry).
    const list = Array.from({ length: size }, (_, i) => song(`S${i % 10 === 9 ? i - 1 : i}`));
    for (const shuffle of [false, true]) {
      localStorage.clear();
      if (shuffle) localStorage.setItem("cadence.shuffle", "true");
      const p = new Player();
      p.playList(list, size - 2);
      const playing = p.current;
      const upcoming = p.queue.slice(p.index + 1);
      p.clearUpcoming();
      p.setUpcoming(upcoming);
      assert.equal(p.current, playing);
      const restarted = new Player();
      assert.equal(restarted.current?.title, playing?.title);
      // At most 1,000 songs are kept: the ones from the playing song on match.
      const kept = restarted.queue.slice(restarted.index).map((t) => t.title);
      assert.ok(restarted.queue.length <= 1000);
      assert.deepEqual(kept, p.queue.slice(p.index, p.index + kept.length).map((t) => t.title));
    }
  });
}

test("Previous after smart shuffle adds or takes out suggestions goes back to the song played before", async () => {
  api.recommendations = async () => ["S1", "S2", "S3", "S4"].map(song);
  const p = new Player();
  p.playList(["A", "B", "C", "D", "E", "F", "G", "H"].map(song), 6);
  p.jump(1);
  p.setSmart(true);
  await tick();
  assert.ok(ids(p).some((t) => t.startsWith("S")), "suggestions joined");
  p.prev();
  assert.equal(p.current?.title, "G");
  p.jump(1);
  p.setSmart(false);
  p.prev();
  assert.equal(p.current?.title, "G");
});

test("songs queued by hand stay next after Previous, as in Spotify", () => {
  const p = new Player();
  p.playList(["A", "B", "C", "D"].map(song), 1);
  p.addToQueue(song("Q1"));
  p.addToQueue(song("Q2"));
  p.prev(false);
  assert.equal(p.current?.title, "A");
  assert.deepEqual(ids(p), ["A", "Q1", "Q2", "B", "C", "D"]);
  p.next();
  assert.equal(p.current?.title, "Q1");
  assert.ok(!p.isQueued(p.index + 1) || p.queue[p.index + 1].title === "Q2");
});

test("tapping a song further on or back keeps the queued songs next", () => {
  const p = new Player();
  p.playList(["A", "B", "C", "D", "E"].map(song), 0);
  p.playNext(song("Q"));
  assert.deepEqual(ids(p), ["A", "Q", "B", "C", "D", "E"]);
  p.jump(5);
  assert.equal(p.current?.title, "E");
  assert.deepEqual(ids(p), ["A", "B", "C", "D", "E", "Q"]);
  p.jump(1);
  assert.equal(p.current?.title, "B");
  assert.deepEqual(ids(p), ["A", "B", "Q", "C", "D", "E"]);
  // Previous still goes back through the songs played, wherever they went.
  p.prev(false);
  assert.equal(p.current?.title, "E");
  p.prev(false);
  assert.equal(p.current?.title, "A");
});

test("tapping a queued song plays it and the other queued songs follow", () => {
  const p = new Player();
  p.playList(["A", "B", "C"].map(song), 0);
  p.addToQueue(song("Q1"));
  p.addToQueue(song("Q2"));
  p.prev(false);
  p.jump(ids(p).indexOf("Q2"));
  assert.equal(p.current?.title, "Q2");
  assert.equal(p.queue[p.index + 1].title, "Q1");
  assert.ok(p.isQueued(p.index + 1));
});

test("songs play at full volume, whatever an old backup says", () => {
  localStorage.setItem("cadence.volume", "0.3");
  const p = new Player();
  p.playList([song("A")], 0);
  assert.equal(p.audio.volume, 1);
});

test("the equalizer's headroom is what its bands add together", () => {
  assert.equal(eqPeak(EQ_PRESETS.Flat), 0);
  // Only cuts: nothing to make room for.
  assert.ok(eqPeak(EQ_PRESETS.Flat.map(() => -6)) < 0.01);
  // One band alone adds its own gain.
  assert.ok(Math.abs(eqPeak([0, 0, 0, 0, 0, 6, 0, 0, 0, 0]) - 6) < 0.1);
  // The outer two are slopes, still rising where hearing ends.
  for (const band of [0, 9]) {
    const peak = eqPeak(EQ_PRESETS.Flat.map((_, i) => (i === band ? 6 : 0)));
    assert.ok(peak > 3 && peak <= 6.01, `${band}: ${peak}`);
  }
  // Neighbours overlap.
  const bass = eqPeak(EQ_PRESETS["Bass boost"]);
  assert.ok(bass > 6 && bass < 6 + 5 + 4 + 2, String(bass));
});
