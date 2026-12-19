/** What the phone's media controls were last told about the playing song. */
export interface Sent {
  position: number;
  /** When, as \`performance.now()\`. */
  at: number;
  playing: boolean;
  rate: number;
}

/**
 * Whether the controls, which move their position bar on their own at the
 * speed they were told, need telling again: the speed changed, or they are
 * more than 2 s off where the song really is.
 */
export function drifted(sent: Sent, now: number, position: number, rate: number): boolean {
  const expected = sent.position + (sent.playing ? ((now - sent.at) / 1000) * sent.rate : 0);
  return rate !== sent.rate || Math.abs(position - expected) > 2;
}
