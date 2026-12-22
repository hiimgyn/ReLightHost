import { useEffect, useState } from 'react';
import { App, Button, Empty, Input, Modal, Space, Tooltip } from '../../ui';
import { Check, FileUp, Pencil, Save, Trash2, X } from '../../icons';
import { open as openFileDialog } from '@tauri-apps/plugin-dialog';
import type { PluginInstanceInfo } from '../../lib/types';
import * as tauri from '../../lib/tauri';
import { useTranslation } from '../../i18n';
import { isValidName } from './PresetMenu';

interface PluginPresetsModalProps {
  plugin: PluginInstanceInfo;
  open: boolean;
  onClose: () => void;
}

/** Mirrors PresetManager::plugin_preset_path: the file name, as NTFS compares it. */
const fileKey = (preset: string) => preset.trim().replace(/ /g, '_').toLowerCase();

/** Saved states of one plugin: save the current one, apply, rename, delete; import a .vstpreset (VST3). */
export default function PluginPresetsModal({ plugin, open, onClose }: PluginPresetsModalProps) {
  const { t } = useTranslation();
  const { message, modal } = App.useApp();
  const [presets, setPresets] = useState<string[]>([]);
  const [name, setName] = useState('');
  const [busy, setBusy] = useState(false);
  const [renaming, setRenaming] = useState<{ from: string; to: string } | null>(null);
  const id = plugin.instance_id;

  const fail = (error: unknown) => message.error(t('chain.presetFailed', { error: String(error) }));
  const refresh = () => tauri.listPluginPresets(id).then(setPresets).catch(fail);
  /** Runs one preset action; the list is re-read afterwards either way. */
  const run = async (action: () => Promise<void>, done: string) => {
    setBusy(true);
    try {
      await action();
      message.success(done);
    } catch (e) {
      fail(e);
    } finally {
      setBusy(false);
      void refresh();
    }
  };

  useEffect(() => {
    if (open) void refresh();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open, id]);

  const save = () => {
    if (!isValidName(name)) return;
    const doSave = () => run(() => tauri.savePluginPreset(id, name.trim()), t('chain.presetSaved', { name: name.trim() })).then(() => setName(''));
    const existing = presets.find((p) => fileKey(p) === fileKey(name));
    if (!existing) return void doSave();
    modal.confirm({
      title: t('chain.overwritePresetConfirm', { name: existing }),
      content: t('chain.overwritePresetConfirmDesc'),
      okButtonProps: { danger: true },
      onOk: doSave,
    });
  };

  const confirmRename = () => {
    if (!renaming || !isValidName(renaming.to)) return;
    const { from, to } = renaming;
    setRenaming(null);
    if (to.trim() !== from) void run(() => tauri.renamePluginPreset(id, from, to.trim()), t('card.pluginPresetRenamed', { name: to.trim() }));
  };

  const remove = (preset: string) =>
    modal.confirm({
      title: t('chain.deletePresetConfirm', { name: preset }),
      okButtonProps: { danger: true },
      onOk: () => run(() => tauri.deletePluginPreset(id, preset), t('chain.presetDeleted', { name: preset })),
    });

  const importVstPreset = async () => {
    const path = await openFileDialog({ multiple: false, filters: [{ name: 'VST3 preset', extensions: ['vstpreset'] }] });
    if (typeof path === 'string') await run(() => tauri.importVstPreset(id, path), t('card.vstPresetImported'));
  };

  const nameInvalid = name.length > 0 && !isValidName(name);

  return (
    <Modal open={open} onCancel={onClose} footer={null} title={`${plugin.name} · ${t('card.pluginPresets')}`} width={420} destroyOnHidden>
      <Space.Compact style={{ width: '100%' }}>
        <Input
          placeholder={t('chain.presetName')}
          value={name}
          maxLength={64}
          status={nameInvalid ? 'error' : undefined}
          onChange={(e: React.ChangeEvent<HTMLInputElement>) => setName(e.target.value)}
          onPressEnter={save}
        />
        <Button type="primary" icon={<Save size={14} />} disabled={!isValidName(name)} loading={busy} onClick={save}>
          {t('common.save')}
        </Button>
      </Space.Compact>
      {nameInvalid && <div style={{ color: 'var(--rh-error)', fontSize: 12, marginTop: 6 }}>{t('chain.presetNameInvalid')}</div>}

      <div style={{ margin: '12px 0', maxHeight: 'calc(100vh - 380px)', overflowY: 'auto' }}>
        {presets.length === 0 ? (
          <Empty image={Empty.PRESENTED_IMAGE_SIMPLE} description={t('chain.noPresets')} />
        ) : (
          presets.map((preset) =>
            renaming?.from === preset ? (
              <Input
                key={preset}
                autoFocus
                size="small"
                value={renaming.to}
                maxLength={64}
                status={isValidName(renaming.to) ? undefined : 'error'}
                onChange={(e: React.ChangeEvent<HTMLInputElement>) => setRenaming({ from: preset, to: e.target.value })}
                onPressEnter={confirmRename}
                onKeyDown={(e: React.KeyboardEvent<HTMLInputElement>) => { if (e.key === 'Escape') { e.preventDefault(); setRenaming(null); } }}
                suffix={
                  <Space size={4}>
                    <Check size={14} style={{ cursor: 'pointer' }} onClick={confirmRename} />
                    <X size={14} style={{ cursor: 'pointer' }} onClick={() => setRenaming(null)} />
                  </Space>
                }
                style={{ marginBottom: 4 }}
              />
            ) : (
              <div key={preset} style={{ display: 'flex', alignItems: 'center', gap: 4, marginBottom: 4 }}>
                <Button
                  type="text"
                  size="small"
                  disabled={busy}
                  style={{ flex: 1, minWidth: 0, justifyContent: 'flex-start', overflow: 'hidden', textOverflow: 'ellipsis' }}
                  onClick={() => void run(() => tauri.loadPluginPreset(id, preset), t('card.pluginPresetApplied', { name: preset }))}
                >
                  {preset}
                </Button>
                <Tooltip title={t('card.rename')}>
                  <Button type="text" size="small" icon={<Pencil size={13} />} aria-label={t('card.rename')} onClick={() => setRenaming({ from: preset, to: preset })} />
                </Tooltip>
                <Button
                  type="text"
                  size="small"
                  danger
                  icon={<Trash2 size={13} />}
                  aria-label={t('chain.deletePresetConfirm', { name: preset })}
                  onClick={() => remove(preset)}
                />
              </div>
            ),
          )
        )}
      </div>

      {plugin.format === 'vst3' && (
        <Button size="small" icon={<FileUp size={14} />} disabled={busy} onClick={() => void importVstPreset()}>
          {t('card.importVstPreset')}
        </Button>
      )}
    </Modal>
  );
}
