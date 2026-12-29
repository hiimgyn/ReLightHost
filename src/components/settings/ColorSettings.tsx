import { useEffect, useRef, useState } from 'react';
import type { CSSProperties } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { Button, Space, Switch, Typography } from '../../ui';
import ColorPicker from '../../ui/ColorPicker';
import { RotateCcw } from '../../icons';
import { useThemeStore } from '../../stores/themeStore';
import { DEFAULT_ACCENT, DEFAULT_BACKGROUND } from '../../theme';
import { useTranslation } from '../../i18n';

const { Text, Paragraph } = Typography;

const BACKGROUND_PRESETS = ['#100d15', '#0b1220', '#0d1a17', '#1f1014', '#1c1c1e', '#000000', '#f3eefb', '#eaf3fb', '#ebf5ee', '#fbeef1', '#f6f1e7', '#ffffff'];
const ACCENT_PRESETS = ['#9275d2', '#b99cff', '#5b8def', '#3d97d6', '#2a9d8f', '#4caf7d', '#d6962a', '#ff8a4c', '#e5637a', '#cf5fb4', '#8a8a93', '#ffffff'];
const BORDER_PRESETS = ['#ffffff', '#000000', '#b99cff', '#6aa9d8', '#5bbdae', '#86d4b1', '#e9c17f', '#ff8a4c', '#ec5f6f', '#cf88c2', '#8a8a93', '#ffd400'];

export default function ColorSettings({ rowStyle }: { rowStyle: CSSProperties }) {
  const { t } = useTranslation();
  const { theme, backgrounds, setBackground, accent, setAccent } = useThemeStore();
  // The other theme's color as it was before the picker opened: a drag that
  // crosses from dark to light must not leave its last dark step behind.
  const beforePicking = useRef(backgrounds);
  const [trayBorder, setTrayBorder] = useState({ enabled: true, color: '#ffffff' });
  const trayBorderSave = useRef<number | undefined>(undefined);

  useEffect(() => {
    invoke<string | null>('get_tray_border_color')
      .then((color) => setTrayBorder((prev) => ({ enabled: color !== null, color: color ?? prev.color })))
      .catch((error) => console.error('Failed to load tray border color:', error));
  }, []);

  // The color picker fires on every drag step; save only once it settles.
  const handleTrayBorderChange = (next: { enabled: boolean; color: string }) => {
    setTrayBorder(next);
    window.clearTimeout(trayBorderSave.current);
    trayBorderSave.current = window.setTimeout(() => {
      invoke('set_tray_border_color', { color: next.enabled ? next.color : null })
        .catch((error) => console.error('Failed to save tray border color:', error));
    }, 150);
  };

  const row = (title: string, description: string, control: React.ReactNode) => (
    <div className="rh-settings-row" style={rowStyle}>
      <div style={{ flex: 1, paddingRight: 16 }}>
        <Text strong style={{ fontSize: 13 }}>{title}</Text>
        <Paragraph type="secondary" style={{ marginBottom: 0, fontSize: 11.5 }}>{description}</Paragraph>
      </div>
      {control}
    </div>
  );

  return (
    <div style={{ display: 'flex', flexDirection: 'column', gap: 8, marginTop: 4 }}>
      {row(t('appSettings.background'), t('appSettings.backgroundDesc'), (
        <Space size={8}>
          {/* Hidden, not removed: Space keys children by position, so the
              picker would remount (and close) on the first color picked. */}
          <Button
            type="text"
            size="small"
            icon={<RotateCcw size={13} />}
            aria-label={t('appSettings.colorReset')}
            title={t('appSettings.colorReset')}
            style={{ visibility: backgrounds[theme] ? 'visible' : 'hidden' }}
            onClick={() => setBackground(null)}
          />
          <ColorPicker
            label={t('appSettings.background')}
            value={backgrounds[theme] ?? DEFAULT_BACKGROUND[theme]}
            presets={BACKGROUND_PRESETS}
            onOpenChange={(open) => { if (open) beforePicking.current = backgrounds; }}
            onChange={(hex) => setBackground(hex, beforePicking.current)}
          />
        </Space>
      ))}
      {row(t('appSettings.accent'), t('appSettings.accentDesc'), (
        <Space size={8}>
          <Button
            type="text"
            size="small"
            icon={<RotateCcw size={13} />}
            aria-label={t('appSettings.colorReset')}
            title={t('appSettings.colorReset')}
            style={{ visibility: accent ? 'visible' : 'hidden' }}
            onClick={() => setAccent(null)}
          />
          <ColorPicker
            label={t('appSettings.accent')}
            value={accent ?? DEFAULT_ACCENT[theme]}
            presets={ACCENT_PRESETS}
            onChange={setAccent}
          />
        </Space>
      ))}
      {row(t('appSettings.trayBorder'), t('appSettings.trayBorderDesc'), (
        <Space size={10}>
          <ColorPicker
            label={t('appSettings.trayBorder')}
            value={trayBorder.color}
            presets={BORDER_PRESETS}
            disabled={!trayBorder.enabled}
            onChange={(color) => handleTrayBorderChange({ enabled: true, color })}
          />
          <Switch
            aria-label={t('appSettings.trayBorder')}
            checked={trayBorder.enabled}
            onChange={(enabled: boolean) => handleTrayBorderChange({ ...trayBorder, enabled })}
          />
        </Space>
      ))}
    </div>
  );
}
