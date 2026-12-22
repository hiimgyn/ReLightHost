import { useCallback, useEffect, useState } from 'react';
import { Button, Input, Select, Typography, message } from '../../ui';
import { listen } from '@tauri-apps/api/event';
import { Trash2, X } from '../../icons';
import { useTranslation } from '../../i18n';
import type { TranslationKey } from '../../i18n';
import { usePluginStore } from '../../stores/pluginStore';
import * as tauri from '../../lib/tauri';
import type {
  ControlAction,
  ControlSettings as ControlSettingsData,
  MidiStatus,
  MidiTarget,
  MidiTrigger,
  PluginInstanceInfo,
  PluginParameter,
  PluginSlot,
} from '../../lib/types';

const { Text, Paragraph } = Typography;

const ACTIONS: { action: ControlAction; label: TranslationKey }[] = [
  { action: 'toggle_mute', label: 'control.actionToggleMute' },
  { action: 'toggle_loopback', label: 'control.actionToggleLoopback' },
  { action: 'toggle_chain_bypass', label: 'control.actionToggleChainBypass' },
  { action: 'reload_audio', label: 'control.actionReloadAudio' },
  { action: 'toggle_window', label: 'control.actionToggleWindow' },
];

type TargetKind = 'mute' | 'chain_bypass' | 'bypass_toggle' | 'bypass_set' | 'param';

const MIDI_OFF = '__off';
const MIDI_ALL = '*';

/** "Ctrl+Alt+KeyM" from a keydown; null while only modifiers are held. */
function acceleratorFromEvent(e: React.KeyboardEvent): string | null {
  if (/^(Control|Shift|Alt|Meta|OS)/.test(e.code) || !e.code) return null;
  const mods = [e.ctrlKey && 'Ctrl', e.altKey && 'Alt', e.shiftKey && 'Shift', e.metaKey && 'Super'].filter(Boolean);
  return [...mods, e.code].join('+');
}

const prettyAccelerator = (accelerator: string) =>
  accelerator.split('+').map((k) => k.replace(/^(Key|Digit)/, '')).join(' + ');

// A chain slot the backend can find again after a restart: plugin file +
// which copy of it in chain order (mirrors control::slot_of / resolve_slot).
const sameFile = (p: PluginInstanceInfo, path: string, subIndex: number) =>
  p.path === path && (p.sub_index ?? 0) === subIndex;

function slotOf(chain: PluginInstanceInfo[], index: number): PluginSlot {
  const { path, sub_index = 0 } = chain[index];
  return { path, sub_index, occurrence: chain.slice(0, index).filter((p) => sameFile(p, path, sub_index)).length };
}

function resolveSlot(chain: PluginInstanceInfo[], slot: PluginSlot): PluginInstanceInfo | undefined {
  return chain.filter((p) => sameFile(p, slot.path, slot.sub_index))[slot.occurrence];
}

const triggerLabel = (t: MidiTrigger) =>
  `${{ cc: 'CC', note: 'Note', program: 'PC' }[t.kind]} ${t.number} · ch ${t.channel + 1}`;

export default function ControlSettings({ isOpen }: { isOpen: boolean }) {
  const { t } = useTranslation();
  const chain = usePluginStore((s) => s.pluginChain);

  const [settings, setSettings] = useState<ControlSettingsData | null>(null);
  const [hotkeyFailures, setHotkeyFailures] = useState<Partial<Record<ControlAction, string>>>({});
  const [midiInputs, setMidiInputs] = useState<string[]>([]);
  const [kind, setKind] = useState<TargetKind>('mute');
  const [instanceId, setInstanceId] = useState<string | null>(null);
  const [params, setParams] = useState<PluginParameter[]>([]);
  const [paramId, setParamId] = useState<number | null>(null);

  const reload = useCallback(() => {
    tauri.getControlSettings().then(setSettings).catch((e) => console.error('Failed to load control settings:', e));
  }, []);

  useEffect(() => {
    if (!isOpen) return;
    reload();
    const unlisten = listen('midi-mapping-learned', reload);
    return () => {
      unlisten.then((f) => f());
      tauri.midiLearn(null).catch(() => {});
    };
  }, [isOpen, reload]);

  const needsPlugin = kind === 'bypass_toggle' || kind === 'bypass_set' || kind === 'param';
  const pluginIndex = chain.findIndex((p) => p.instance_id === instanceId);

  useEffect(() => {
    setParams([]);
    setParamId(null);
    if (kind !== 'param' || !instanceId) return;
    let stale = false;
    tauri.getPluginParameters(instanceId).then((list) => { if (!stale) setParams(list); }).catch(() => {});
    return () => { stale = true; };
  }, [kind, instanceId]);

  const setHotkey = async (action: ControlAction, accelerator: string) => {
    try {
      await tauri.setHotkey(action, accelerator);
      setHotkeyFailures((f) => ({ ...f, [action]: undefined }));
    } catch (error) {
      // Taken by another app, or not a valid combination: say so, keep the old one.
      setHotkeyFailures((f) => ({ ...f, [action]: String(error) }));
      message.error(t('control.hotkeyFailed', { error: String(error) }));
    }
    reload();
  };

  const applyMidiStatus = (midi_status: MidiStatus) => setSettings((s) => (s ? { ...s, midi_status } : s));

  const rescanMidi = async () => {
    try {
      const { inputs, status } = await tauri.listMidiInputs();
      setMidiInputs(inputs);
      applyMidiStatus(status);
    } catch (error) {
      console.error('Failed to list MIDI inputs:', error);
    }
  };

  const selectMidiInput = async (value: string) => {
    const device = value === MIDI_OFF ? null : value;
    try {
      const status = await tauri.setMidiInput(device);
      setSettings((s) => (s ? { ...s, midi_input: device, midi_status: status, midi_learning: false } : s));
    } catch (error) {
      message.error(String(error));
    }
  };

  const learnTarget = (): MidiTarget | null => {
    if (kind === 'mute' || kind === 'chain_bypass') return { type: kind };
    if (pluginIndex < 0) return null;
    const slot = slotOf(chain, pluginIndex);
    if (kind !== 'param') return { type: 'plugin_bypass', slot, toggle: kind === 'bypass_toggle' };
    const param = params.find((p) => p.id === paramId);
    return param ? { type: 'plugin_param', slot, param_id: param.id, param_name: param.name } : null;
  };

  const target = learnTarget();
  const learning = settings?.midi_learning ?? false;

  const toggleLearn = async () => {
    await tauri.midiLearn(learning ? null : target).catch((e) => message.error(String(e)));
    reload();
  };

  const targetLabel = (m: MidiTarget): string => {
    if (m.type === 'mute') return t('control.targetMute');
    if (m.type === 'chain_bypass') return t('control.targetChainBypass');
    const plugin = resolveSlot(chain, m.slot);
    const fileName = m.slot.path.split(/[\\/]/).pop() ?? m.slot.path;
    const name = plugin ? plugin.name : `${fileName} (${t('control.pluginMissing')})`;
    if (m.type === 'plugin_param') return `${name}: ${m.param_name || `#${m.param_id}`}`;
    return `${name}: ${t(m.toggle ? 'control.targetPluginBypassToggle' : 'control.targetPluginBypassSet')}`;
  };

  const cardStyle: React.CSSProperties = {
    padding: '13px 14px',
    background: 'var(--rh-settings-glass-row)',
    borderRadius: 14,
    border: '1px solid var(--rh-settings-glass-border)',
  };
  const rowStyle: React.CSSProperties = { display: 'flex', alignItems: 'center', gap: 9, marginTop: 9 };

  const midiStatus = settings?.midi_status;
  const midiInput = settings?.midi_input ?? null;
  const deviceOptions = [
    { value: MIDI_OFF, label: t('control.midiOff') },
    { value: MIDI_ALL, label: t('control.midiAll') },
    ...midiInputs.map((name) => ({ value: name, label: name })),
    // A saved device that is unplugged stays selectable (and selected).
    ...(midiInput && midiInput !== MIDI_ALL && !midiInputs.includes(midiInput)
      ? [{ value: midiInput, label: midiInput }]
      : []),
  ];

  return (
    <div className="rh-control-settings" style={{ display: 'flex', flexDirection: 'column', gap: 10, marginTop: 4, maxHeight: '62vh', overflowY: 'auto', padding: '1px 2px 5px' }}>
      {/* Global hotkeys */}
      <div className="rh-control-card" style={cardStyle}>
        <Text strong style={{ fontSize: 13 }}>{t('control.hotkeys')}</Text>
        <Paragraph type="secondary" style={{ marginBottom: 0, fontSize: 11.5 }}>{t('control.hotkeysDesc')}</Paragraph>
        {ACTIONS.map(({ action, label }) => {
          const value = settings?.hotkeys[action] ?? '';
          const inactive = settings?.hotkey_errors[action];
          const failure = hotkeyFailures[action];
          return (
            <div key={action}>
              <div className="rh-control-row" style={rowStyle}>
                <Text style={{ flex: 1, fontSize: 12.5 }}>{t(label)}</Text>
                <Input
                  readOnly
                  size="small"
                  style={{ width: 190, fontFamily: 'JetBrains Mono, monospace', fontSize: 12 }}
                  status={inactive || failure ? 'error' : undefined}
                  value={prettyAccelerator(value)}
                  placeholder={t('control.hotkeyPlaceholder')}
                  aria-label={t(label)}
                  onKeyDown={(e: React.KeyboardEvent<HTMLInputElement>) => {
                    if (e.key === 'Tab') return; // keep keyboard navigation working
                    e.preventDefault();
                    const accelerator = acceleratorFromEvent(e);
                    if (accelerator === 'Escape') e.currentTarget.blur();
                    else if (accelerator === 'Backspace' || accelerator === 'Delete') setHotkey(action, '');
                    else if (accelerator) setHotkey(action, accelerator);
                  }}
                />
                <Button
                  size="small"
                  type="text"
                  icon={<X size={13} />}
                  disabled={!value}
                  aria-label={t('control.hotkeyClear')}
                  title={t('control.hotkeyClear')}
                  onClick={() => setHotkey(action, '')}
                />
              </div>
              {(failure || inactive) && (
                <Text type="danger" style={{ fontSize: 11, display: 'block', textAlign: 'right' }}>
                  {failure ?? t('control.hotkeyInactive', { error: inactive ?? '' })}
                </Text>
              )}
            </div>
          );
        })}
      </div>

      {/* MIDI control */}
      <div className="rh-control-card" style={cardStyle}>
        <Text strong style={{ fontSize: 13 }}>{t('control.midi')}</Text>
        <Paragraph type="secondary" style={{ marginBottom: 0, fontSize: 11.5 }}>{t('control.midiDesc')}</Paragraph>
        <div style={rowStyle}>
          <Text style={{ flex: 1, fontSize: 12.5 }}>{t('control.midiDevice')}</Text>
          <Select
            size="small"
            style={{ width: 230 }}
            value={midiInput ?? MIDI_OFF}
            options={deviceOptions}
            onOpenChange={(open: boolean) => { if (open) rescanMidi(); }}
            onChange={selectMidiInput}
          />
        </div>
        {midiStatus && midiStatus.state !== 'off' && (
          <Text
            type={midiStatus.state === 'connected' ? 'success' : midiStatus.state === 'missing' ? 'warning' : 'danger'}
            style={{ fontSize: 11, display: 'block', textAlign: 'right' }}
          >
            {midiStatus.state === 'connected'
              ? t('control.midiConnected', { names: midiStatus.connected.join(', ') })
              : midiStatus.state === 'missing'
                ? t('control.midiMissing')
                : t('control.midiError', { error: midiStatus.error ?? '' })}
          </Text>
        )}

        <div style={{ ...rowStyle, flexWrap: 'wrap' }}>
          <Select<TargetKind>
            size="small"
            style={{ width: 190 }}
            value={kind}
            disabled={learning}
            onChange={setKind}
            options={[
              { value: 'mute', label: t('control.targetMute') },
              { value: 'chain_bypass', label: t('control.targetChainBypass') },
              { value: 'bypass_toggle', label: t('control.targetPluginBypassToggle') },
              { value: 'bypass_set', label: t('control.targetPluginBypassSet') },
              { value: 'param', label: t('control.targetPluginParam') },
            ]}
          />
          {needsPlugin && (
            <Select
              size="small"
              style={{ flex: 1, minWidth: 120 }}
              placeholder={t('control.selectPlugin')}
              value={pluginIndex >= 0 ? instanceId : null}
              disabled={learning}
              onChange={setInstanceId}
              options={chain.map((p, i) => ({ value: p.instance_id, label: `${i + 1}. ${p.name}` }))}
            />
          )}
          {kind === 'param' && (
            <Select
              size="small"
              showSearch
              optionFilterProp="label"
              style={{ flex: 1, minWidth: 120 }}
              placeholder={t('control.selectParam')}
              value={paramId}
              disabled={learning || pluginIndex < 0}
              onChange={setParamId}
              options={params.map((p) => ({ value: p.id, label: p.name }))}
            />
          )}
          <Button
            size="small"
            type={learning ? 'default' : 'primary'}
            disabled={!learning && (!target || midiStatus?.state !== 'connected')}
            title={midiStatus?.state !== 'connected' ? t('control.learnNeedsDevice') : undefined}
            onClick={toggleLearn}
          >
            {learning ? t('control.learnCancel') : t('control.learn')}
          </Button>
        </div>
        {learning && (
          <Text type="warning" style={{ fontSize: 11.5, display: 'block', marginTop: 6 }}>{t('control.learning')}</Text>
        )}

        <div style={{ marginTop: 8 }}>
          {settings && settings.midi_mappings.length === 0 && (
            <Text type="secondary" style={{ fontSize: 11.5 }}>{t('control.noMappings')}</Text>
          )}
          {settings?.midi_mappings.map((m, index) => (
            <div key={index} style={{ display: 'flex', alignItems: 'center', gap: 8, fontSize: 12 }}>
              <Text code style={{ fontSize: 11.5, flexShrink: 0 }}>{triggerLabel(m.trigger)}</Text>
              <Text style={{ flex: 1, fontSize: 12 }} ellipsis>{targetLabel(m.target)}</Text>
              <Button
                size="small"
                type="text"
                icon={<Trash2 size={13} />}
                aria-label={t('control.removeMapping')}
                title={t('control.removeMapping')}
                onClick={() => tauri.removeMidiMapping(index).then(reload).catch((e) => message.error(String(e)))}
              />
            </div>
          ))}
        </div>
      </div>
    </div>
  );
}
