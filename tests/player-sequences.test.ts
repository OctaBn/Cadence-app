// Thousands of short, seeded runs of queue actions against the real Player,
// each checked against a small model of what the listener expects. The model
// knows songs by title: every queue entry gets its own, even when two entries
// are the same song (same id). Shuffle's order isn't modelled, only what it
// must keep. A failure prints the seed and the actions to replay it.
import { test, beforeEach, mock } from "node:test";
import assert from "node:assert/strict";
import { Player } from "../src/player.ts";
import { resetApi } from "./stubs/api.ts";

const RUNS = Number(process.env.SEQ_RUNS ?? 3000);
const STEPS = 30;

/** mulberry32: small, seeded, good enough for picking actions. */
function rng(seed: number) {
  return () => {
    seed = (seed + 0x6d2b79f5) | 0;
    let t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

interface Model {
  queue: string[];
  index: number;
  history: string[];
  /** Songs queued by hand still to come, in the order they will play. */
  manual: string[];
  /** False once a drag may have moved songs in or out of the queued group. */
  manualKnown: boolean;
  repeat: "off" | "all" | "one";
  shuffle: boolean;
  cleared: string[] | null;
}

const count = (xs: string[]) => {
  const m = new Map<string, number>();
  for (const x of xs) m.set(x, (m.get(x) ?? 0) + 1);
  return [...m].sort(([a], [b]) => (a < b ? -1 : 1));
};

beforeEach(() => {
  localStorage.clear();
  resetApi();
  mock.timers.reset();
  mock.timers.enable({ apis: ["setTimeout"] });
});

function run(seed: number) {
  const random = rng(seed);
  const pick = (n: number) => Math.floor(random() * n);
  const realRandom = Math.random;
  Math.random = random;
  localStorage.clear();
  const p = new Player();
  const m: Model = { queue: [], index: -1, history: [], manual: [], manualKnown: true, repeat: "off", shuffle: false, cleared: null };
  let made = 0;
  /** A new entry; one in four is a song already somewhere in the queue. */
  const entry = () => {
    const title = `E${made++}`;
    const again = m.queue.length && pick(4) === 0 ? p.queue[pick(p.queue.length)]?.id : undefined;
    return { id: again ?? `yt:${title}`, title, artist: "A" };
  };
  const log: string[] = [];
  const titles = () => p.queue.map((t) => t.title);
  const current = () => m.queue[m.index];
  /** Model moves to queue place `i`, remembering the song left behind. */
  const go = (i: number, remember = true) => {
    if (remember && m.index >= 0 && m.index !== i) m.history.push(current());
    const target = m.queue[i];
    m.manual = m.manual.filter((t) => t !== target);
    if (!m.manualKnown) {
      // Which songs count as queued is unknown after a drag: follow the player.
      [m.queue, m.index] = [titles(), p.index];
      return;
    }
    // Songs queued by hand that haven't played go right after the new song.
    const rest = m.queue.filter((t) => !m.manual.includes(t));
    m.index = rest.indexOf(target);
    rest.splice(m.index + 1, 0, ...m.manual);
    m.queue = rest;
  };

  try {
    for (let step = 0; step < STEPS; step++) {
      const kind = m.queue.length ? pick(13) : 0;
      const upcoming = m.queue.length - 1 - m.index;
      let action = "";
      const say = (a: string) => (action = a);
      if (kind === 0) {
        const list = Array.from({ length: pick(8) === 0 ? 0 : 1 + pick(12) }, entry);
        const start = list.length ? pick(list.length) : 0;
        log.push(say(`playList(${list.length}, ${start})`));
        p.playList(list, start);
        m.history = [];
        m.manual = [];
        m.manualKnown = true;
        if (!list.length) [m.queue, m.index] = [[], -1];
        else if (!m.shuffle) [m.queue, m.index] = [list.map((t) => t.title), start];
        else {
          // Shuffle: the song asked for first, then all the others in some order.
          assert.equal(titles()[0], list[start].title, "shuffled start plays the song asked for");
          assert.deepEqual(count(titles()), count(list.map((t) => t.title)), "shuffle keeps every song");
          [m.queue, m.index] = [titles(), 0];
        }
      } else if (kind === 1) {
        log.push(say("next()"));
        p.next();
        if (m.index + 1 < m.queue.length) go(m.index + 1);
        else if (m.repeat === "all") go(0);
      } else if (kind === 2) {
        log.push(say("prev()"));
        p.prev();
        let back: string | undefined;
        while ((back = m.history.pop()) !== undefined && !m.queue.includes(back));
        if (back !== undefined) go(m.queue.indexOf(back), false);
        else if (m.index > 0) go(m.index - 1, false);
      } else if (kind === 3 || kind === 4) {
        const t = entry();
        log.push(say(`${kind === 3 ? "addToQueue" : "playNext"}(${t.title})`));
        if (kind === 3) p.addToQueue(t);
        else p.playNext(t);
        const at = m.index + 1 + (kind === 3 ? m.manual.length : 0);
        if (m.manualKnown) {
          m.queue.splice(at, 0, t.title);
          if (kind === 3) m.manual.push(t.title);
          else m.manual.unshift(t.title);
        } else {
          m.manual.length = 0;
          m.queue = titles();
        }
      } else if (kind === 5) {
        log.push(say("clearUpcoming()"));
        m.cleared = m.queue.slice(m.index + 1);
        const saved = p.queue.slice(p.index + 1);
        p.clearUpcoming();
        m.queue = [current()];
        m.index = 0;
        m.history = [];
        m.manual = [];
        // The next action is Undo half the time.
        if (pick(2) === 0) {
          log.push(say("undo: setUpcoming(cleared)"));
          p.setUpcoming(saved);
          m.manual = m.cleared.filter((t) => p.isQueued(m.cleared!.indexOf(t) + 1));
          m.queue.push(...m.cleared);
        }
      } else if (kind === 6 && upcoming > 0) {
        const i = m.index + 1 + pick(upcoming);
        log.push(say(`removeAt(${i})`));
        const gone = m.queue[i];
        p.removeAt(i);
        m.queue.splice(i, 1);
        m.manual = m.manual.filter((t) => t !== gone);
      } else if (kind === 7 && m.queue.length > 1) {
        const from = pick(m.queue.length);
        const to = pick(m.queue.length);
        log.push(say(`move(${from}, ${to})`));
        const playing = current();
        p.move(from, to);
        const [t] = m.queue.splice(from, 1);
        m.queue.splice(to, 0, t);
        m.index = m.queue.indexOf(playing);
        if (from !== to) m.manualKnown = false;
      } else if (kind === 8) {
        log.push(say(`setShuffle(${!m.shuffle})`));
        const before = { queue: m.queue.slice(), index: m.index };
        p.setShuffle(!m.shuffle);
        m.shuffle = !m.shuffle;
        if (m.index >= 0) {
          assert.equal(p.current?.title, current(), "shuffle keeps the playing song");
          const now = titles();
          if (m.shuffle) {
            assert.deepEqual(now.slice(0, m.index + 1), before.queue.slice(0, m.index + 1), "shuffle on leaves played songs alone");
            assert.deepEqual(count(now), count(before.queue), "shuffle on keeps every song");
          } else {
            assert.deepEqual(count(now), count(before.queue), "shuffle off keeps every song");
          }
          m.queue = now;
          m.index = p.index;
        }
      } else if (kind === 9) {
        log.push(say("cycleRepeat()"));
        p.cycleRepeat();
        m.repeat = m.repeat === "off" ? "all" : m.repeat === "all" ? "one" : "off";
      } else if (kind === 10) {
        const i = pick(m.queue.length);
        log.push(say(`jump(${i})`));
        p.jump(i);
        go(i);
      } else {
        continue;
      }

      // ---- the rules, after every action ----
      assert.equal(p.queue.length ? p.index >= 0 && p.index < p.queue.length : p.index === -1, true, "a valid place in the queue");
      assert.deepEqual(titles(), m.queue, "queue order");
      assert.equal(p.index, m.index, "playing place");
      if (m.manualKnown) {
        const next = titles().slice(p.index + 1, p.index + 1 + m.manual.length);
        assert.deepEqual(next, m.manual, "songs queued by hand come first, in the order queued");
      }
    }
  } catch (e) {
    const err = e as Error;
    err.message = `seed ${seed}\nactions (the last one failed):\n  ${log.join("\n  ")}\n${err.message}`;
    throw err;
  } finally {
    Math.random = realRandom;
  }
}

test(`${RUNS} random runs of ${STEPS} queue actions follow the model`, () => {
  const first = Number(process.env.SEQ_SEED ?? 1);
  for (let seed = first; seed < first + RUNS; seed++) run(seed);
});
