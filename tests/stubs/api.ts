// Stands in for src/api.ts: tests replace the calls they care about.
// Anything else resolves to nothing, as if the back end had no answer.
export type { Track } from "../../src/api.ts";

const calls = new Map<string, (...args: never[]) => unknown>();

export const api = new Proxy({} as Record<string, (...args: unknown[]) => Promise<unknown>>, {
  get: (_, name: string) => calls.get(name) ?? (async () => undefined),
  set: (_, name: string, fn) => (calls.set(name, fn), true),
  deleteProperty: (_, name: string) => calls.delete(name),
});

/** Takes back every replacement. */
export function resetApi() {
  calls.clear();
}

export const streamUrl = (t: { id: string }) => `media://stream/${t.id}`;
export const artUrl = () => null;

/** The page's "the app went to the background" hook; tests call `goAway`. */
const away: ((away: boolean) => void)[] = [];
export const onAway = (fn: (away: boolean) => void) => void away.push(fn);
export const goAway = () => away.forEach((fn) => fn(true));
