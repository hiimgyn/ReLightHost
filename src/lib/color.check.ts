// Run: node src/lib/color.check.ts   (Node >= 23.6 strips TS types natively)
import { accentVars, contrast, hexToHsv, hsvToHex, isDarkColor, normalizeHex, surfacesFor } from './color.ts';

const same = (name: string, got: unknown, want: unknown) => {
  if (got !== want) throw new Error(`FAIL ${name}: got ${got}, want ${want}`);
};

same('short hex', normalizeHex('F0a'), '#ff00aa');
same('spaces and case', normalizeHex(' #ABCDEF '), '#abcdef');
same('not a color', normalizeHex('#12345'), null);
same('hue wraps', hsvToHex({ h: 360, s: 1, v: 1 }), '#ff0000');

let worst = 21;
let worstOnAccent = 21;
for (let r = 0; r < 256; r += 15) for (let g = 0; g < 256; g += 15) for (let b = 0; b < 256; b += 15) {
  const hex = `#${[r, g, b].map((c) => c.toString(16).padStart(2, '0')).join('')}`;
  same(`round trip ${hex}`, hsvToHex(hexToHsv(hex)), hex);
  const dark = isDarkColor(hex);
  const { low, container, elevated } = surfacesFor(hex, dark);
  for (const surface of [low, container, elevated]) worst = Math.min(worst, contrast(surface, dark ? '#f8f4ff' : '#292333'));
  const accent = accentVars(hex);
  for (const end of [accent.from, accent.to, accent.hoverFrom, accent.hoverTo]) worstOnAccent = Math.min(worstOnAccent, contrast(accent.on, end));
}
if (worst < 4.5) throw new Error(`FAIL text contrast on panels drops to ${worst.toFixed(2)}`);
// Button labels are short and semi-bold: the 3:1 floor for UI components.
if (worstOnAccent < 3) throw new Error(`FAIL text contrast on accent buttons drops to ${worstOnAccent.toFixed(2)}`);
console.log(`color: ok (worst text contrast ${worst.toFixed(2)}, on accent buttons ${worstOnAccent.toFixed(2)})`);
