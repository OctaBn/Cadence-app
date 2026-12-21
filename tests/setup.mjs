// Runs before every test file: the browser pieces the player touches, in
// memory. Audio elements play only when told to (see FakeAudio).
import { register } from "node:module";

register("./hooks.mjs", import.meta.url);

/** localStorage: keys are the object's own properties, as in a browser. */
class MemoryStorage {
  getItem(k) { return Object.hasOwn(this, k) ? this[k] : null; }
  setItem(k, v) { this[k] = String(v); }
  removeItem(k) { delete this[k]; }
  clear() { for (const k of Object.keys(this)) delete this[k]; }
  key(i) { return Object.keys(this)[i] ?? null; }
  get length() { return Object.keys(this).length; }
}

/** An <audio> element that plays nothing: tests move time and fire events. */
class FakeAudio extends EventTarget {
  #src = null;
  paused = true;
  currentTime = 0;
  duration = NaN;
  readyState = 0;
  loop = false;
  volume = 1;
  playbackRate = 1;
  preload = "";
  crossOrigin = null;
  get src() { return this.#src ?? ""; }
  set src(v) { this.#src = String(v); this.paused = true; this.currentTime = 0; FakeAudio.loads.push(this.#src); }
  hasAttribute(name) { return name === "src" && this.#src !== null; }
  removeAttribute(name) { if (name === "src") this.#src = null; }
  load() {}
  play() {
    if (this.paused) { this.paused = false; this.dispatchEvent(new Event("play")); }
    return Promise.resolve();
  }
  pause() {
    if (!this.paused) { this.paused = true; this.dispatchEvent(new Event("pause")); }
  }
  /** Every source set on any element, in order. */
  static loads = [];
}

/** Web Audio, enough for the player's graph: nodes connect and params keep values. */
class FakeParam {
  value = 1;
  cancelScheduledValues() {}
  setValueAtTime(v) { this.value = v; }
  linearRampToValueAtTime(v) { this.value = v; }
  setTargetAtTime(v) { this.value = v; }
}
const node = () => ({ gain: new FakeParam(), frequency: new FakeParam(), Q: new FakeParam(), type: "", connect: (next) => next });
class FakeAudioContext {
  state = "running";
  currentTime = 0;
  sampleRate = 48000;
  destination = node();
  createGain() { return node(); }
  createBiquadFilter() { return node(); }
  createMediaElementSource() { return node(); }
  async resume() {}
}

Object.assign(globalThis, {
  AudioContext: FakeAudioContext,
  window: globalThis,
  localStorage: new MemoryStorage(),
  Audio: FakeAudio,
  HTMLMediaElement: { HAVE_FUTURE_DATA: 3 },
});
