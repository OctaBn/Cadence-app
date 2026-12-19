// Times Player.saveQueue() on a shuffled queue of 1,000, 5,000 and 10,000
// distinct songs, storage write included (in memory, so JSON.stringify).
// Usage: node --import ./tests/setup.mjs tests/bench/queue-save.bench.ts [path to player.ts]
import { pathToFileURL } from "node:url";

const file = process.argv[2] ? pathToFileURL(process.argv[2]).href : new URL("../../src/player.ts", import.meta.url).href;
const { Player } = await import(file);
localStorage.setItem("cadence.shuffle", "true");

for (const n of [1000, 5000, 10000]) {
  const list = Array.from({ length: n }, (_, i) => ({ id: `yt:${i}`, title: `Song ${i}`, artist: "Band" })).reverse();
  const p = new Player();
  p.playList(list, n - 1);
  const save = () => (p as { saveQueue(): void }).saveQueue();
  for (let i = 0; i < 4; i++) save();
  const times: number[] = [];
  for (let i = 0; i < 20; i++) {
    const t = performance.now();
    save();
    times.push(performance.now() - t);
  }
  times.sort((a, b) => a - b);
  console.log(`${n} songs: median ${times[10].toFixed(2)} ms (range ${times[0].toFixed(2)}–${times[19].toFixed(2)})`);
}
process.exit(0);
