// Run: node src/components/layout/tapTempo.check.ts   (Node >= 23.6 strips TS types natively)
import { clampBpm, tapTempo } from './tapTempo.ts';

const same = (name: string, got: unknown, want: unknown) => {
  if (JSON.stringify(got) !== JSON.stringify(want)) {
    throw new Error(`FAIL ${name}: got ${JSON.stringify(got)}, want ${JSON.stringify(want)}`);
  }
};

let state = tapTempo([], 1000);
same('one tap is not a tempo', state.bpm, null);
state = tapTempo(state.taps, 1500);
same('500 ms apart', state.bpm, 120);
state = tapTempo(state.taps, 2100);
same('mean of 500 and 600 ms', state.bpm, 109);

// Only the last five taps count: the four old slow intervals drop out.
let taps: number[] = [];
for (const t of [0, 1000, 2000, 3000, 4000, 4400, 4800, 5200, 5600]) taps = tapTempo(taps, t).taps;
same('last five taps kept', taps, [4000, 4400, 4800, 5200, 5600]);
same('four 400 ms intervals', tapTempo(taps, 6000).bpm, 150);

same('a long pause starts over', tapTempo([0, 500], 5000), { taps: [5000], bpm: null });
same('no zero interval', tapTempo([1000], 1000), { taps: [1000], bpm: null });
same('clamped to the host range', tapTempo([0], 10).bpm, 999);
same('slowest tap pair', tapTempo([0], 2000).bpm, 30);
same('clamp low', clampBpm(5), 20);

console.log('tap tempo: ok');
