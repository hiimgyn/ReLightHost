import { useState } from 'react';
import type { KeyboardEvent, PointerEvent } from 'react';
import { Input, Popover } from '.';
import { useTranslation } from '../i18n';
import { hexToHsv, hsvToHex, normalizeHex, type Hsv } from '../lib/color';

const clamp01 = (n: number) => Math.min(1, Math.max(0, n));

interface ColorPickerProps {
  /** `#rrggbb` */
  value: string;
  /** Called on every step of a drag. */
  onChange: (hex: string) => void;
  onOpenChange?: (open: boolean) => void;
  presets: string[];
  disabled?: boolean;
  label: string;
}

/** A swatch button that opens a saturation/brightness square, a hue bar, a hex field and presets. */
export default function ColorPicker({ value, onChange, onOpenChange, presets, disabled, label }: ColorPickerProps) {
  const { t } = useTranslation();
  // Kept next to `value`: a hex can't hold the hue of a gray or black.
  const [picked, setPicked] = useState<Hsv>(() => hexToHsv(value));
  const hsv = hsvToHex(picked) === value ? picked : hexToHsv(value);
  const [draft, setDraft] = useState<string | null>(null);

  const pick = (next: Hsv) => {
    setPicked(next);
    setDraft(null);
    onChange(hsvToHex(next));
  };

  const pickAt = (e: PointerEvent<HTMLDivElement>) => {
    const box = e.currentTarget.getBoundingClientRect();
    pick({
      h: hsv.h,
      s: clamp01((e.clientX - box.left) / box.width),
      v: 1 - clamp01((e.clientY - box.top) / box.height),
    });
  };

  const onSquareKey = (e: KeyboardEvent) => {
    const step = e.shiftKey ? 0.1 : 0.01;
    const [ds, dv] = ({ ArrowLeft: [-step, 0], ArrowRight: [step, 0], ArrowUp: [0, step], ArrowDown: [0, -step] } as Record<string, number[]>)[e.key] ?? [0, 0];
    if (!ds && !dv) return;
    e.preventDefault();
    pick({ h: hsv.h, s: clamp01(hsv.s + ds), v: clamp01(hsv.v + dv) });
  };

  const panel = (
    <div className="ui-color" role="group" aria-label={label}>
      <div
        className="ui-color-square"
        role="slider"
        tabIndex={0}
        aria-label={t('appSettings.colorShade')}
        aria-valuenow={Math.round(hsv.v * 100)}
        aria-valuetext={value}
        style={{ backgroundColor: `hsl(${hsv.h} 100% 50%)` }}
        onPointerDown={(e) => { e.currentTarget.setPointerCapture(e.pointerId); pickAt(e); }}
        onPointerMove={(e) => { if (e.currentTarget.hasPointerCapture(e.pointerId)) pickAt(e); }}
        onKeyDown={onSquareKey}
      >
        <i style={{ left: `${hsv.s * 100}%`, top: `${(1 - hsv.v) * 100}%`, background: value }} />
      </div>
      <input
        className="ui-color-hue"
        type="range"
        min={0}
        max={359}
        value={Math.round(hsv.h)}
        aria-label={t('appSettings.colorHue')}
        onChange={(e) => pick({ ...hsv, h: Number(e.target.value) })}
      />
      <Input
        size="small"
        aria-label={t('appSettings.colorHex')}
        spellCheck={false}
        maxLength={7}
        prefix={<span className="ui-color-chip" style={{ background: value }} />}
        value={draft ?? value}
        onChange={(e: React.ChangeEvent<HTMLInputElement>) => {
          setDraft(e.target.value);
          // Only complete colors: "#abc" may be the start of "#abcdef".
          const hex = e.target.value.replace('#', '').length === 6 ? normalizeHex(e.target.value) : null;
          if (hex) onChange(hex);
        }}
        onPressEnter={() => { const hex = draft && normalizeHex(draft); if (hex) onChange(hex); setDraft(null); }}
        onBlur={() => { const hex = draft && normalizeHex(draft); if (hex) onChange(hex); setDraft(null); }}
      />
      <div className="ui-color-presets">
        {presets.map((hex) => (
          <button
            type="button"
            key={hex}
            aria-label={hex}
            aria-pressed={hex === value}
            style={{ background: hex }}
            onClick={() => pick(hexToHsv(hex))}
          />
        ))}
      </div>
    </div>
  );

  return (
    <Popover content={panel} onOpenChange={onOpenChange}>
      <button type="button" className="ui-color-swatch" aria-label={`${label}: ${value}`} disabled={disabled}>
        <span className="ui-color-chip" style={{ background: value }} />
        <span>{value}</span>
      </button>
    </Popover>
  );
}
