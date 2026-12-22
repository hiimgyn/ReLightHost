import { useState } from 'react';
import { App, Button, Popover, Segmented, Slider, Switch, Tooltip, theme } from '../../ui';
import { Bookmark, Faders } from '../../icons';
import type { PluginInstanceInfo } from '../../lib/types';
import * as tauri from '../../lib/tauri';
import { usePluginStore } from '../../stores/pluginStore';
import { useTranslation } from '../../i18n';
import PluginPresetsModal from './PluginPresetsModal';

/** One icon on the plugin card: wet/dry mix, output gain, A/B and the plugin's presets. */
export default function PluginSlotMenu({ plugin, disabled }: { plugin: PluginInstanceInfo; disabled: boolean }) {
  const { token } = theme.useToken();
  const { t } = useTranslation();
  const { message } = App.useApp();
  const fetchChain = usePluginStore((s) => s.fetchChain);
  const [open, setOpen] = useState(false);
  const [presetsOpen, setPresetsOpen] = useState(false);
  const [isolating, setIsolating] = useState(false);
  // While the popover is open the sliders own the values (the chain is not
  // refetched on every step of a drag).
  const [mix, setMix] = useState(100);
  const [gainDb, setGainDb] = useState(0);
  const id = plugin.instance_id;
  const changed = (plugin.mix ?? 100) !== 100 || (plugin.gain_db ?? 0) !== 0;
  const [live, other] = plugin.ab_b ? ['B', 'A'] : ['A', 'B'];

  const apply = (nextMix: number, nextGain: number) => {
    setMix(nextMix);
    setGainDb(nextGain);
    tauri.setPluginOutput(id, nextMix, nextGain).catch((e) => message.error(String(e)));
  };
  const ab = async (copy: boolean) => {
    try {
      await tauri.pluginAb(id, copy);
      if (copy) message.success(t('card.abCopy', { from: live, to: other }));
      else await fetchChain();
    } catch (e) {
      message.error(t('card.abFailed', { error: String(e) }));
    }
  };

  // Re-creates the plugin (new instance id): the chain is refetched and
  // this card replaced, so the popover closes first.
  const isolate = async (next: boolean) => {
    setIsolating(true);
    try {
      await tauri.setPluginIsolated(id, next);
      setOpen(false);
      await fetchChain();
    } catch (e) {
      message.error(t('card.isolateFailed', { error: String(e) }));
    } finally {
      setIsolating(false);
    }
  };

  const row = { display: 'flex', justifyContent: 'space-between', fontSize: 12 } as const;
  const content = (
    <div style={{ width: 220 }}>
      <div style={row}>
        <span>{t('card.mix')}</span>
        <span style={{ color: token.colorTextSecondary }}>{Math.round(mix)} %</span>
      </div>
      <Slider min={0} max={100} value={mix} onChange={(v) => apply(v, gainDb)} onChangeComplete={() => void fetchChain()} tooltip={{ open: false }} />
      <div style={row}>
        <span>{t('card.outputGain')}</span>
        <span style={{ color: token.colorTextSecondary }}>{gainDb > 0 ? '+' : ''}{gainDb.toFixed(1)} dB</span>
      </div>
      <Slider min={-24} max={24} step={0.5} value={gainDb} onChange={(v) => apply(mix, v)} onChangeComplete={() => void fetchChain()} tooltip={{ open: false }} />
      {/* Add-ons keep their settings as parameters, not as a state blob to swap. */}
      {plugin.format !== 'builtin' && (
        <div style={{ display: 'flex', alignItems: 'center', gap: 8, marginBottom: 8 }}>
          <Tooltip title={t('card.abSwitch')}>
            <Segmented size="small" options={['A', 'B']} value={live} onChange={() => void ab(false)} />
          </Tooltip>
          <Button size="small" type="text" onClick={() => void ab(true)}>{t('card.abCopy', { from: live, to: other })}</Button>
        </div>
      )}
      {/* Add-ons are part of the app: nothing to isolate. */}
      {plugin.format !== 'builtin' && (
        <div style={{ marginBottom: 10 }}>
          <div style={{ ...row, alignItems: 'center' }}>
            <span>{t('card.isolate')}</span>
            <Switch size="small" checked={!!plugin.isolated} loading={isolating} onChange={(next) => void isolate(next)} />
          </div>
          <div style={{ fontSize: 11, lineHeight: 1.35, marginTop: 2, color: token.colorTextTertiary }}>{t('card.isolateHint')}</div>
        </div>
      )}
      <Button size="small" block icon={<Bookmark size={13} style={{ color: token.colorAccentAmber }} />} onClick={() => { setOpen(false); setPresetsOpen(true); }}>
        {t('card.pluginPresets')}
      </Button>
    </div>
  );

  return (
    <>
      <Popover
        trigger="click"
        placement="bottomRight"
        content={content}
        open={open}
        onOpenChange={(next) => {
          if (next && disabled) return;
          if (next) {
            setMix(plugin.mix ?? 100);
            setGainDb(plugin.gain_db ?? 0);
          }
          setOpen(next);
        }}
      >
        <Tooltip title={open ? '' : t('card.slotMenu')}>
          <Faders
            size={12}
            role="button"
            aria-label={t('card.slotMenu')}
            className={`rh-card-icon${changed ? ' is-on' : ''}`}
            style={{ color: token.colorPrimary, cursor: 'pointer', flexShrink: 0, marginTop: 2 }}
          />
        </Tooltip>
      </Popover>
      <PluginPresetsModal plugin={plugin} open={presetsOpen} onClose={() => setPresetsOpen(false)} />
    </>
  );
}
