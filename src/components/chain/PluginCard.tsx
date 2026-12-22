import { Card, Button, Space, Tooltip, theme, message, Input } from 'antd';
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
  GripVertical,
  Maximize2,
} from 'lucide-react';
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
  onDragHandlePointerDown?: (e: React.PointerEvent) => void;
  onDragHandleKeyDown?: (e: React.KeyboardEvent) => void;
  isDragging?: boolean;
}

function PluginCard({
  plugin,
  crashStatus,
  interactionLocked = false,
  onRemove,
  onToggleBypass,
  onCrashStatusChanged,
  onLaunch,
  onDragHandlePointerDown,
  onDragHandleKeyDown,
  isDragging = false,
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
    isActive,
    statusKind,
    bypassButtonColor,
    bypassButtonBg,
    bypassButtonBorder,
    color: statusDotColor,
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
        icon: <Sliders size={14} />,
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
      icon: <Maximize2 size={14} />,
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
      style={{ width: '100%', height: '100%', position: 'relative' }}
    >
    <Card
      size="small"
      className="rh-plugin-card"
      style={{
        borderRadius: 12,
        background: isCrashed
          ? 'rgba(244, 63, 94, 0.12)'
          : token.colorBgElevated,
        display: 'flex',
        flexDirection: 'column',
        height: 158,
        border: isCrashed
          ? `1px solid rgba(244, 63, 94, 0.35)`
          : isActive
          ? `1px solid ${token.colorPrimary}44`
          : `1px solid ${token.colorBorder}`,
        boxShadow: isActive
          ? `0 6px 20px -2px rgba(0, 0, 0, 0.4), 0 0 16px ${token.colorPrimary}18`
          : '0 4px 16px rgba(0, 0, 0, 0.25)',
        transition: 'border-color 180ms ease, box-shadow 180ms ease',
      }}
      styles={{ body: { padding: '12px 14px', display: 'flex', flexDirection: 'column', height: '100%' } }}
    >
      <div style={{ width: '100%', display: 'flex', flexDirection: 'column', height: '100%', gap: 6 }}>

        {/* ── Name row ────────────────────────────────────────────── */}
        <div style={{ display: 'flex', alignItems: 'flex-start', gap: 8, minHeight: 26 }}>
          {isRenaming ? (
            <Input
              ref={renameInputRef}
              size="small"
              disabled={isControlLocked}
              value={editName}
              onChange={e => setEditName(e.target.value)}
              onPressEnter={confirmRename}
              onKeyDown={e => e.key === 'Escape' && cancelRename()}
              style={{ flex: 1, fontWeight: 600, fontSize: 14 }}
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
              {onDragHandlePointerDown && (
                <Tooltip title={t('card.dragToReorder')}>
                  <span
                    role="button"
                    tabIndex={0}
                    aria-label={t('card.dragToReorder')}
                    onPointerDown={onDragHandlePointerDown}
                    onKeyDown={onDragHandleKeyDown}
                    style={{
                      touchAction: 'none',
                      display: 'inline-flex',
                      alignItems: 'center',
                      justifyContent: 'center',
                      width: 22,
                      height: 22,
                      borderRadius: 999,
                      marginTop: 1,
                      color: isDragging ? token.colorTextLightSolid : token.colorTextTertiary,
                      background: isDragging ? token.colorPrimary : token.colorFillQuaternary,
                      cursor: 'grab',
                      flexShrink: 0,
                      transition: 'all 160ms ease',
                    }}
                  >
                    <GripVertical size={12} />
                  </span>
                </Tooltip>
              )}
              <Tooltip title={plugin.name}>
                <span style={{
                  fontWeight: 700,
                  fontSize: 13.5,
                  lineHeight: 1.2,
                  color: token.colorText,
                  flex: 1,
                  minWidth: 0,
                  overflow: 'hidden',
                  textOverflow: 'ellipsis',
                  display: '-webkit-box',
                  WebkitLineClamp: 2,
                  WebkitBoxOrient: 'vertical',
                  wordBreak: 'break-word',
                  fontFamily: 'Inter, system-ui, sans-serif',
                }}>
                  {plugin.name}
                </span>
              </Tooltip>
              <Space size={4} style={{ alignItems: 'flex-start', flexShrink: 0 }}>
                {!isCrashed && <PluginSlotMenu plugin={plugin} disabled={isControlLocked} />}
                {plugin.format !== 'builtin' && !isCrashed && (
                  <Tooltip title={t('card.parameters')}>
                    <Sliders
                      size={12}
                      style={{ color: token.colorTextQuaternary, cursor: 'pointer', flexShrink: 0, marginTop: 2 }}
                      onClick={() => setShowParameters(true)}
                    />
                  </Tooltip>
                )}
                <Tooltip title={t('card.rename')}>
                  <Pencil
                    size={12}
                    style={{ color: token.colorTextQuaternary, cursor: 'pointer', flexShrink: 0, marginTop: 2 }}
                    onClick={startRenaming}
                  />
                </Tooltip>
                <Tooltip title={t('card.removeFromChain')}>
                  <X
                    size={13}
                    style={{ color: token.colorTextQuaternary, cursor: isControlLocked ? 'default' : 'pointer', flexShrink: 0, marginTop: 2, opacity: isControlLocked ? 0.5 : 1 }}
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
        <div style={{ display: 'flex', gap: 6, width: '100%', alignItems: 'center', marginTop: 'auto' }}>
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
            <div style={{ display: 'flex', flexDirection: 'column', alignItems: 'center', gap: 3, flexShrink: 0 }}>
              <Tooltip title={plugin.bypassed ? t('card.enablePlugin') : t('card.bypassPlugin')}>
                <Button
                  type="text"
                  size="small"
                  icon={<Power size={14} strokeWidth={2.2} />}
                  onClick={() => { void handleToggleBypassClick(); }}
                  loading={isBypassBusy}
                  className="btn-pill"
                  disabled={isControlLocked}
                  aria-label={plugin.bypassed ? t('card.enablePlugin') : t('card.bypassPlugin')}
                  style={{
                    minWidth: 32,
                    width: 32,
                    height: 28,
                    justifyContent: 'center',
                    paddingInline: 0,
                    color: plugin.bypassed ? token.colorTextSecondary : bypassButtonColor,
                    background: bypassButtonBg,
                    borderColor: bypassButtonBorder,
                    boxShadow: isActive ? `0 0 10px ${bypassButtonColor}22` : 'none',
                  }}
                />
              </Tooltip>
              {/* Status caption — plain text under the toggle, not a badge */}
              <span
                style={{
                  display: 'inline-flex',
                  alignItems: 'center',
                  gap: 3,
                  fontSize: 8,
                  fontWeight: 700,
                  letterSpacing: '0.03em',
                  textTransform: 'uppercase',
                  color: statusDotColor,
                  whiteSpace: 'nowrap',
                }}
              >
                <span
                  style={{
                    width: 4,
                    height: 4,
                    borderRadius: '50%',
                    background: statusDotColor,
                    boxShadow: isActive ? `0 0 4px ${statusDotColor}` : 'none',
                    flexShrink: 0,
                  }}
                />
                {statusText}
              </span>
            </div>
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
                className="btn-pill btn-tonal"
                style={{
                  width: 28,
                  minWidth: 28,
                  height: 28,
                  paddingInline: 0,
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
