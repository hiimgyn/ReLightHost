import { Card, Button, Space, Tooltip, theme, message, Input } from '../../ui';
import {
  X,
  Power,
  Loader2,
  CheckCircle2,
  AlertTriangle,
  RotateCcw,
  Sliders,
  Pencil,
  Check,
  Maximize2,
} from '../../icons';
import { memo, useState } from 'react';
import type { PluginInstanceInfo, PluginStatus } from '../../lib/types';
import * as tauri from '../../lib/tauri';
import PluginMetaChips from './PluginMetaChips';
import BuiltinPluginGuiSwitch from './BuiltinPluginGuiSwitch';
import PluginParametersModal from './PluginParametersModal';
import PluginSlotMenu from './PluginSlotMenu';
import { usePluginStore } from '../../stores/pluginStore';
import { usePluginRename } from './usePluginRename';
import { usePluginLaunch } from './usePluginLaunch';
import { getPluginStatusPalette } from './pluginStatusPalette';
import { useTranslation } from '../../i18n';

interface PluginCardProps {
  plugin: PluginInstanceInfo;
  crashStatus?: PluginStatus;
  interactionLocked?: boolean;
  onRemove: (instanceId: string) => Promise<void> | void;
  onToggleBypass: (instanceId: string) => Promise<void> | void;
  onCrashStatusChanged?: () => Promise<void> | void;
  onLaunch?: (instanceId: string) => Promise<void> | void;
}

function PluginCard({
  plugin,
  crashStatus,
  interactionLocked = false,
  onRemove,
  onToggleBypass,
  onCrashStatusChanged,
  onLaunch,
}: PluginCardProps) {
  const { token } = theme.useToken();
  const { t } = useTranslation();
  const [messageApi, contextHolder] = message.useMessage();
  const [checkingStatus, setCheckingStatus] = useState(false);
  const [showBuiltinGui, setShowBuiltinGui] = useState(false);
  const [showParameters, setShowParameters] = useState(false);
  const [isBypassBusy, setIsBypassBusy] = useState(false);
  const [isRemovingBusy, setIsRemovingBusy] = useState(false);

  const { isLaunching, handleLaunch } = usePluginLaunch({
    instanceId: plugin.instance_id,
    pluginName: plugin.name,
    guiOpen: plugin.gui_open,
    interactionLocked,
    onLaunch,
  });

  const {
    isRenaming,
    isRenamingBusy,
    editName,
    setEditName,
    renameInputRef,
    startRenaming,
    confirmRename,
    cancelRename,
  } = usePluginRename({
    instanceId: plugin.instance_id,
    pluginName: plugin.name,
    interactionLocked,
    messageApi,
  });

  // An isolated plugin whose process died: start it again in a new process
  // with its last settings (a new instance takes this card's place).
  const canRestart = !!plugin.isolated && plugin.format !== 'builtin';
  const handleRestart = async () => {
    if (interactionLocked) return;
    try {
      setCheckingStatus(true);
      await tauri.setPluginIsolated(plugin.instance_id, true);
      await usePluginStore.getState().fetchChain();
      await onCrashStatusChanged?.();
      messageApi.success(t('card.restartSuccess'));
    } catch (err) {
      messageApi.error(t('card.restartFailed', { error: String(err) }));
    } finally {
      setCheckingStatus(false);
    }
  };

  const handleResetCrash = async () => {
    if (interactionLocked) return;
    try {
      console.debug('PluginCard: resetCrash clicked', { instanceId: plugin.instance_id, name: plugin.name });
      setCheckingStatus(true);
      await tauri.resetPluginCrashProtection(plugin.instance_id);
      await onCrashStatusChanged?.();
      messageApi.success(t('card.resetSuccess'));
    } catch (err) {
      console.debug('PluginCard: resetCrash failed', err);
      messageApi.error(t('card.resetFailed', { error: String(err) }));
    } finally {
      setCheckingStatus(false);
    }
  };

  const handleToggleBypassClick = async () => {
    if (isControlLocked) return;
    console.debug('PluginCard: toggle bypass clicked', { instanceId: plugin.instance_id, name: plugin.name, currentlyBypassed: plugin.bypassed });
    try {
      setIsBypassBusy(true);
      await onToggleBypass(plugin.instance_id);
    } catch (err) {
      messageApi.error(t('card.bypassFailed', { error: String(err) }));
    } finally {
      setIsBypassBusy(false);
    }
  };

  const handleRemoveClick = async () => {
    if (isControlLocked) return;
    console.debug('PluginCard: remove clicked', { instanceId: plugin.instance_id, name: plugin.name });
    try {
      setIsRemovingBusy(true);
      await onRemove(plugin.instance_id);
    } catch (err) {
      messageApi.error(t('card.removeFailed', { error: String(err) }));
    } finally {
      setIsRemovingBusy(false);
    }
  };

  const [isClosingGui, setIsClosingGui] = useState(false);

  const handleCloseNativeGui = async () => {
    if (isControlLocked || isClosingGui) return;
    try {
      setIsClosingGui(true);
      await tauri.closePlugins([plugin.instance_id]);
      messageApi.info(t('card.guiClosed'));
    } catch (err) {
      messageApi.error(t('card.closeGuiFailed', { error: String(err) }));
    } finally {
      setIsClosingGui(false);
    }
  };

  const isControlLocked = interactionLocked || isLaunching || checkingStatus || isRenamingBusy || isBypassBusy || isRemovingBusy || isClosingGui;
  const effectivePlugin = { ...plugin, gui_open: plugin.gui_open || showBuiltinGui };
  const {
    isCrashed,
    statusKind,
    bypassButtonColor,
    bypassButtonBg,
    bypassButtonBorder,
  } = getPluginStatusPalette(effectivePlugin, crashStatus, token);

  const statusText = statusKind === 'crashed'
    ? t('card.crashed')
    : statusKind === 'bypassed'
    ? t('card.bypassed')
    : statusKind === 'live'
    ? t('card.live')
    : t('card.active');

  const effectiveCrashStatus = crashStatus ?? { type: 'Ok' as const };

  // Determine launch button appearance
  const launchButtonProps = (() => {
    if (plugin.format === 'builtin') {
      return {
        icon: <Sliders size={14} style={{ color: token.colorAccentTeal }} />,
        label: t('card.settings'),
        tooltip: showBuiltinGui ? t('card.closeSettingsTooltip') : t('card.openSettingsTooltip'),
        onClick: () => setShowBuiltinGui((prev) => !prev),
      };
    }
    if (plugin.gui_open) {
      return {
        icon: <CheckCircle2 size={14} />,
        label: t('card.open'),
        tooltip: t('card.closeGuiTooltip'),
        onClick: handleCloseNativeGui,
      };
    }
    if (isLaunching) {
      return {
        icon: <Loader2 size={14} className="animate-spin" />,
        label: t('card.launching'),
        tooltip: t('card.launchingTooltip'),
        onClick: () => {},
      };
    }
    return {
      icon: <Maximize2 size={14} style={{ color: token.colorAccentSky }} />,
      label: t('card.launch'),
      tooltip: t('card.launchTooltip'),
      onClick: handleLaunch,
    };
  })();

  return (
    <>
    {contextHolder}
    <div
      className="rh-card-wrap rh-card-enter"
      data-bypassed={plugin.bypassed}
      data-state={statusKind}
      style={{ width: '100%', height: '100%', position: 'relative' }}
    >
    <Card
      size="small"
      className="rh-plugin-card"
      styles={{ body: { padding: '11px 9px 10px 12px', display: 'flex', flexDirection: 'column', height: '100%' } }}
    >
      <div style={{ width: '100%', display: 'flex', flexDirection: 'column', height: '100%', gap: 6 }}>

        {/* ── Name row ────────────────────────────────────────────── */}
        <div style={{ display: 'flex', alignItems: 'flex-start', gap: 5, minHeight: 26 }}>
          {isRenaming ? (
            <Input
              ref={renameInputRef}
              size="small"
              disabled={isControlLocked}
              value={editName}
              onChange={(e: React.ChangeEvent<HTMLInputElement>) => setEditName(e.target.value)}
              onPressEnter={confirmRename}
              onKeyDown={(e: React.KeyboardEvent<HTMLInputElement>) => e.key === 'Escape' && cancelRename()}
              style={{ flex: 1, fontWeight: 560, fontSize: 12 }}
              suffix={
                <Space size={4}>
                  <Check
                    size={14}
                    style={{ color: token.colorSuccess, cursor: 'pointer' }}
                    onClick={confirmRename}
                  />
                  <X
                    size={14}
                    style={{ color: token.colorTextSecondary, cursor: 'pointer' }}
                    onClick={cancelRename}
                  />
                </Space>
              }
            />
          ) : (
            <>
              <Tooltip title={plugin.name}>
                <span style={{
                  fontWeight: 700,
                  fontSize: 12.5,
                  lineHeight: 1.25,
                  color: token.colorText,
                  flex: 1,
                  minWidth: 0,
                  overflow: 'hidden',
                  textOverflow: 'ellipsis',
                  display: '-webkit-box',
                  WebkitLineClamp: 2,
                  WebkitBoxOrient: 'vertical',
                  wordBreak: 'break-word',
                }}>
                  {plugin.name}
                </span>
              </Tooltip>
              <Space size={0} style={{ alignItems: 'flex-start', flexShrink: 0 }}>
                {!isCrashed && <PluginSlotMenu plugin={plugin} disabled={isControlLocked} />}
                {plugin.format !== 'builtin' && !isCrashed && (
                  <Tooltip title={t('card.parameters')}>
                    <Sliders
                      size={12}
                      className="rh-card-icon"
                      style={{ color: token.colorAccentTeal, cursor: 'pointer', flexShrink: 0, marginTop: 2 }}
                      onClick={() => setShowParameters(true)}
                    />
                  </Tooltip>
                )}
                <Tooltip title={t('card.rename')}>
                  <Pencil
                    size={12}
                    className="rh-card-icon"
                    style={{ color: token.colorAccentAmber, cursor: 'pointer', flexShrink: 0, marginTop: 2 }}
                    onClick={startRenaming}
                  />
                </Tooltip>
                <Tooltip title={t('card.removeFromChain')}>
                  <X
                    size={13}
                    className="rh-card-icon"
                    style={{ color: token.colorError, cursor: isControlLocked ? 'default' : 'pointer', flexShrink: 0, marginTop: 2 }}
                    onClick={() => { if (!isControlLocked) void handleRemoveClick(); }}
                  />
                </Tooltip>
              </Space>
            </>
          )}
        </div>

        {/* ── Meta chips row ──────────────────────────────────────── */}
        <PluginMetaChips plugin={plugin} />

        {/* ── Crash status if crashed ─────────────────────────────── */}
        {isCrashed ? (
          <div
            style={{
              display: 'flex',
              alignItems: 'center',
              gap: 6,
              borderRadius: 6,
              padding: '4px 8px',
              fontSize: 10.5,
              color: token.colorErrorText,
              background: token.colorErrorBg,
              border: `1px solid ${token.colorErrorBorder}`,
            }}
          >
            <AlertTriangle size={14} style={{ flexShrink: 0 }} />
            <span
              title={'data' in effectiveCrashStatus ? String(effectiveCrashStatus.data) : undefined}
              style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}
            >
              {effectiveCrashStatus.type === 'Timeout'
                ? t('card.timeout')
                : `${effectiveCrashStatus.type}: ${'data' in effectiveCrashStatus ? effectiveCrashStatus.data : ''}`}
            </span>
          </div>
        ) : null}

        {/* ── Bottom status + actions ────────────────────────────── */}
        <div className="rh-plugin-foot">
          {isCrashed && canRestart && (
            <Tooltip title={t('card.restartPluginHint')}>
              <Button
                size="small"
                icon={<RotateCcw size={14} />}
                onClick={handleRestart}
                loading={checkingStatus}
                disabled={interactionLocked}
                className="btn-pill btn-reset"
                style={{ flex: 1, height: 28 }}
              >
                {t('card.restartPlugin')}
              </Button>
            </Tooltip>
          )}
          {isCrashed && !canRestart && (
            <Tooltip title={t('card.resetCrash')}>
              <Button
                size="small"
                icon={<RotateCcw size={14} />}
                onClick={handleResetCrash}
                loading={checkingStatus}
                disabled={interactionLocked}
                className="btn-pill btn-reset"
                style={{ flex: 1, height: 28 }}
              >
                {t('common.reset')}
              </Button>
            </Tooltip>
          )}

          {/* Left group: bypass toggle + live status. */}
          {!isCrashed && (
            <Tooltip title={plugin.bypassed ? t('card.enablePlugin') : t('card.bypassPlugin')}>
              {/* One control: the power key also carries the status (no separate caption). */}
              <Button
                type="text"
                size="small"
                icon={<Power size={13} weight="bold" />}
                onClick={() => { void handleToggleBypassClick(); }}
                loading={isBypassBusy}
                className="rh-plugin-power"
                disabled={isControlLocked}
                aria-pressed={!plugin.bypassed}
                style={{ color: bypassButtonColor, background: bypassButtonBg, borderColor: bypassButtonBorder }}
              >
                {statusText}
              </Button>
            </Tooltip>
          )}

          {/* Right group: launch control. */}
          <div style={{ display: 'flex', alignItems: 'center', gap: 6, marginLeft: isCrashed ? 0 : 'auto' }}>
          {!isCrashed && (
            <Tooltip title={launchButtonProps.tooltip}>
              <Button
                size="small"
                icon={launchButtonProps.icon}
                onClick={launchButtonProps.onClick}
                loading={isLaunching || isClosingGui}
                disabled={isControlLocked}
                className="btn-tonal rh-plugin-launch"
                style={{
                  color: (plugin.gui_open || showBuiltinGui) ? token.colorSuccess : undefined,
                  borderColor: (plugin.gui_open || showBuiltinGui) ? token.colorSuccessBorder : undefined,
                }}
                aria-label={launchButtonProps.label}
              />
            </Tooltip>
          )}
          </div>
        </div>
      </div>
    </Card>
    </div>

    <BuiltinPluginGuiSwitch
      plugin={plugin}
      open={showBuiltinGui}
      onClose={() => setShowBuiltinGui(false)}
    />
    {plugin.format !== 'builtin' && (
      <PluginParametersModal plugin={plugin} open={showParameters} onClose={() => setShowParameters(false)} />
    )}
  </>
  );
}

export default memo(PluginCard);
