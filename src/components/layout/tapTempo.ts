export const MIN_BPM = 20;
export const MAX_BPM = 999;

/** A pause longer than this starts a new count. */
const RESET_MS = 2000;
/** Taps averaged: the last five, i.e. four intervals. */
const MAX_TAPS = 5;

export function clampBpm(bpm: number): number {
  return Math.min(MAX_BPM, Math.max(MIN_BPM, bpm));
}

/**
 * Adds a tap at `now` (ms) to the earlier `taps` and returns the taps to keep
 * plus the tempo they give: 60 s over the mean interval, rounded to a whole
 * BPM — `null` until there are two taps.
 */
export function tapTempo(taps: number[], now: number): { taps: number[]; bpm: number | null } {
  const last = taps[taps.length - 1];
  const kept = last !== undefined && now - last <= RESET_MS && now > last ? [...taps, now].slice(-MAX_TAPS) : [now];
  if (kept.length < 2) return { taps: kept, bpm: null };
  const meanInterval = (kept[kept.length - 1] - kept[0]) / (kept.length - 1);
  return { taps: kept, bpm: clampBpm(Math.round(60000 / meanInterval)) };
}
