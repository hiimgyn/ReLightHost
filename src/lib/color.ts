/** h 0..360, s and v 0..1. */
export interface Hsv { h: number; s: number; v: number }

/** `#rgb`, `#rrggbb`, with or without `#` → lowercase `#rrggbb`; null if it isn't a color. */
export function normalizeHex(input: string): string | null {
  const hex = input.trim().replace(/^#/, '').toLowerCase();
  if (/^[0-9a-f]{6}$/.test(hex)) return `#${hex}`;
  if (/^[0-9a-f]{3}$/.test(hex)) return `#${[...hex].map((c) => c + c).join('')}`;
  return null;
}

const channels = (hex: string) => [1, 3, 5].map((i) => parseInt(hex.slice(i, i + 2), 16));
const toHex = (rgb: number[]) => `#${rgb.map((c) => Math.round(c).toString(16).padStart(2, '0')).join('')}`;

export function hexToHsv(hex: string): Hsv {
  const [r, g, b] = channels(hex).map((c) => c / 255);
  const max = Math.max(r, g, b);
  const d = max - Math.min(r, g, b);
  let h = 0;
  if (d > 0) {
    if (max === r) h = ((g - b) / d + 6) % 6;
    else if (max === g) h = (b - r) / d + 2;
    else h = (r - g) / d + 4;
  }
  return { h: h * 60, s: max === 0 ? 0 : d / max, v: max };
}

export function hsvToHex({ h, s, v }: Hsv): string {
  const f = (n: number) => {
    const k = (n + h / 60) % 6;
    return 255 * (v - v * s * Math.max(0, Math.min(k, 4 - k, 1)));
  };
  return toHex([f(5), f(3), f(1)]);
}

/** `amount` 0 = a, 1 = b. */
export function mixHex(a: string, b: string, amount: number): string {
  const to = channels(b);
  return toHex(channels(a).map((c, i) => c + (to[i] - c) * amount));
}

/** WCAG relative luminance, 0..1. */
export function luminance(hex: string): number {
  const [r, g, b] = channels(hex).map((c) => {
    const x = c / 255;
    return x <= 0.04045 ? x / 12.92 : ((x + 0.055) / 1.055) ** 2.4;
  });
  return 0.2126 * r + 0.7152 * g + 0.0722 * b;
}

/** WCAG contrast ratio, 1..21. */
export function contrast(a: string, b: string): number {
  const [hi, lo] = [luminance(a), luminance(b)].sort((x, y) => y - x);
  return (hi + 0.05) / (lo + 0.05);
}

/**
 * What a user-picked accent turns into: the button gradient (and its hover
 * pair), a softer tint, and whichever of white / ink text reads better on
 * the gradient (checked in color.check.ts).
 */
export function accentVars(accent: string) {
  const from = mixHex(accent, '#ffffff', 0.08);
  const to = mixHex(accent, '#000000', 0.12);
  const worst = (text: string) => Math.min(contrast(text, from), contrast(text, to));
  return {
    from,
    to,
    hoverFrom: mixHex(accent, '#ffffff', 0.18),
    hoverTo: accent,
    soft: mixHex(accent, '#ffffff', 0.3),
    on: worst('#ffffff') >= worst('#1b1524') ? '#ffffff' : '#1b1524',
  };
}

/** Whether a background needs the dark theme's light text. */
export const isDarkColor = (hex: string) => luminance(hex) < 0.12;

/**
 * Panel colors for a user-picked background: the same hue, stepped towards
 * white, so panels stay distinguishable and the theme's text stays readable
 * on them (checked in color.check.ts).
 */
export function surfacesFor(background: string, isDark: boolean) {
  const step = (dark: number, light: number) => mixHex(background, '#ffffff', isDark ? dark : light);
  return { base: background, low: step(0.03, 0.6), container: step(0.06, 0.72), elevated: step(0.09, 0.8) };
}
