import { ReactNode, useEffect, useRef, useState } from 'react';
import { ConfigProvider, theme, App, Button, InputNumber, Space, Typography, Divider, Tooltip } from '../../ui';
import { useShallow } from 'zustand/react/shallow';
import { getThemeTokens, applyThemeCssVars } from '../../theme';
import { Heart } from '../../icons';
import Header from './Header';
import { VUMeter } from './VUMeter';
import { useThemeStore } from '../../stores/themeStore';
import { useAudioStore } from '../../stores/audioStore';
import { usePluginStore } from '../../stores/pluginStore';
import { getSystemStats, getTempo, openExternalUrl, setTempo } from '../../lib/tauri';
import { MAX_BPM, MIN_BPM, tapTempo } from './tapTempo';
import { APP_AUTHOR, APP_GITHUB_URL } from '../../lib/appInfo';
import type { SystemStats } from '../../lib/types';
import { useVisibleInterval } from '../../lib/useVisibleInterval';
import { useTranslation } from '../../i18n';

const { Text } = Typography;

interface LayoutProps {
  children: ReactNode;
}

/** Inner shell — lives inside ConfigProvider so it can read design tokens. */
function AppShell({ children, isDark }: { children: ReactNode; isDark: boolean }) {
  const { token } = theme.useToken();
  const { status, fetchStatus, toggleMonitoring } = useAudioStore(useShallow((s) => ({
    status: s.status,
    fetchStatus: s.fetchStatus,
    toggleMonitoring: s.toggleMonitoring,
  })));
  const { notification, message } = App.useApp();
  const { t } = useTranslation();
  const shownStreamError = useRef<string | null>(null);

  // Device unplugged / lost: the backend stopped monitoring — say so once,
  // with a one-click restart. The backend also retries by itself once the
  // device is back; when the error clears, drop the notice.
  useEffect(() => {
    const err = status.stream_error ?? null;
    const key = 'stream-error';
    if (!err) {
      if (shownStreamError.current) {
        notification.destroy(key);
        if (status.is_monitoring) message.success(t('audioSettings.streamRestored'));
      }
      shownStreamError.current = null;
      return;
    }
    if (err === shownStreamError.current) return;
    shownStreamError.current = err;
    notification.error({
      key,
      title: t('audioSettings.streamLost'),
      description: err,
      duration: 0,
      actions: (
        <Button
          type="primary"
          size="small"
          onClick={async () => {
            notification.destroy(key);
            try {
              await toggleMonitoring(true);
            } finally {
              await fetchStatus();
            }
          }}
        >
          {t('audioSettings.restartAudio')}
        </Button>
      ),
    });
  }, [status.stream_error, status.is_monitoring, notification, message, t, toggleMonitoring, fetchStatus]);
  const pluginChain = usePluginStore((s) => s.pluginChain);

  useEffect(() => {
    fetchStatus();
  }, [fetchStatus]);

  useVisibleInterval(() => {
    fetchStatus();
  }, status.is_monitoring ? 4000 : 12000, true, [status.is_monitoring, fetchStatus]);

  return (
    <div
      className="flex flex-col h-screen min-h-0"
      style={{
        background: 'transparent',
        color: token.colorText,
      }}
    >
      <Header />
      <div className="flex-1 overflow-hidden min-h-0">{children}</div>
      <Footer status={status} pluginCount={pluginChain.length} isDark={isDark} />
    </div>
  );
}

export default function Layout({ children }: LayoutProps) {
  const { theme, backgrounds, accent } = useThemeStore();
  const background = backgrounds[theme];

  // Keep the dark CSS class in sync with the persisted theme value.
  useEffect(() => {
    if (theme === 'dark') {
      document.documentElement.classList.add('dark');
    } else {
      document.documentElement.classList.remove('dark');
    }
    // Apply shared palette tokens to the document root.
    const tokens = getThemeTokens(theme === 'dark', background, accent);
    applyThemeCssVars(tokens, theme === 'dark', background, accent);
  }, [theme, background, accent]);

  const isDark = theme === 'dark';
  return (
    <ConfigProvider>
      <AppShell isDark={isDark}>{children}</AppShell>
    </ConfigProvider>
  );
}

function MiniMeter({ value, color, width = 60 }: { value: number; color: string; width?: number }) {
  const clamped = Math.min(100, Math.max(0, value));
  return (
    <div
      style={{
        width,
        height: 6,
        background: 'rgba(0, 0, 0, 0.25)',
        borderRadius: 3,
        overflow: 'hidden',
        display: 'inline-block',
        verticalAlign: 'middle',
        border: '1px solid var(--rh-border-subtle)',
      }}
    >
      <div
        style={{
          width: `${clamped}%`,
          height: '100%',
          background: color,
          borderRadius: 3,
          transition: 'width 0.55s linear',
        }}
      />
    </div>
  );
}

/** Host tempo: a number to type, and a button to tap it in. */
function TempoControl() {
  const { token } = theme.useToken();
  const { t } = useTranslation();
  const [bpm, setBpm] = useState<number | null>(120);
  const taps = useRef<number[]>([]);

  useEffect(() => {
    void getTempo().then(setBpm).catch(() => { /* backend not ready yet */ });
  }, []);

  // The backend clamps and answers with the tempo actually in effect.
  const commit = (value: number | null) => {
    if (value === null || !Number.isFinite(value)) {
      void getTempo().then(setBpm).catch(() => {});
      return;
    }
    void setTempo(value).then(setBpm).catch((error) => console.error('Failed to set tempo:', error));
  };

  const handleTap = () => {
    const next = tapTempo(taps.current, performance.now());
    taps.current = next.taps;
    if (next.bpm !== null) {
      setBpm(next.bpm);
      commit(next.bpm);
    }
  };

  return (
    <Tooltip title={t('footer.tempoTooltip')}>
      <Space size={2} style={{ cursor: 'default' }}>
        <InputNumber
          size="small"
          variant="borderless"
          controls={false}
          min={MIN_BPM}
          max={MAX_BPM}
          precision={1}
          value={bpm}
          onChange={setBpm}
          onBlur={() => commit(bpm)}
          onPressEnter={() => commit(bpm)}
          aria-label={t('footer.tempoTooltip')}
          style={{ width: 46, fontSize: 11 }}
          styles={{ input: { fontSize: 11, padding: '0 2px', textAlign: 'right', color: token.colorTextTertiary } }}
        />
        <Text style={{ fontSize: 11, color: token.colorTextTertiary }}>BPM</Text>
        <Button
          type="text"
          size="small"
          onClick={handleTap}
          aria-label={t('footer.tapTempo')}
          style={{ fontSize: 10, height: 18, padding: '0 5px', color: token.colorTextTertiary }}
        >
          TAP
        </Button>
      </Space>
    </Tooltip>
  );
}

function Footer({ status, pluginCount, isDark }: {
  status: { sample_rate: number; buffer_size: number; latency_ms: number; plugin_latency_ms?: number; underrun_count?: number; overrun_count?: number; trimmed_frames?: number };
  pluginCount: number;
  isDark: boolean;
}) {
  const { token } = theme.useToken();
  const { t } = useTranslation();
  const [sys, setSys] = useState<SystemStats>({ cpu_percent: 0, ram_percent: 0, ram_used_mb: 0, ram_total_mb: 0 });

  const handleOpenGitHub = async () => {
    try {
      await openExternalUrl(APP_GITHUB_URL);
    } catch (error) {
      console.error('Failed to open GitHub repository:', error);
    }
  };

  useEffect(() => {
    void getSystemStats()
      .then(setSys)
      .catch(() => { /* backend not ready yet */ });
  }, []);

  useVisibleInterval(() => {
    void (async () => {
      try {
        const s = await getSystemStats();
        setSys(s);
      } catch { /* backend not ready yet */ }
    })();
  }, 4000, true);

  const cpuColor = sys.cpu_percent > 80 ? 'var(--rh-error)' : sys.cpu_percent > 50 ? 'var(--rh-warning)' : 'var(--rh-success)';
  const ramColor = sys.ram_percent > 85 ? 'var(--rh-error)' : sys.ram_percent > 65 ? 'var(--rh-warning)' : 'var(--rh-info)';

  const sep = <Divider orientation="vertical" style={{ margin: '0 6px', height: 12 }} />;
  const underruns = status.underrun_count ?? 0;
  const overruns = status.overrun_count ?? 0;
  const trimmed = status.trimmed_frames ?? 0;
  const xruns = underruns + overruns + trimmed;

  return (
    <footer
      className="glass-panel"
      style={{
        margin: 0,
        borderRadius: 0,
        background: 'var(--rh-surface-soft-gradient)',
        border: 'none',
        boxShadow: 'none',
        padding: '0 20px',
        flexShrink: 0,
        display: 'flex',
        alignItems: 'center',
        gap: 12,
        height: 36,
        whiteSpace: 'nowrap',
        overflow: 'hidden',
      }}
    >
      {/* Left: audio engine info — keeps its natural width; the VU meter in
          the middle is what gives way when the window narrows. */}
      <Space size={0} style={{ flexShrink: 0 }}>
        <Text style={{ fontSize: 11, color: token.colorTextTertiary }}>
          {(status.sample_rate / 1000).toFixed(1)} kHz
        </Text>
        {sep}
        <Text style={{ fontSize: 11, color: token.colorTextTertiary }}>
          {status.buffer_size} smp
        </Text>
        {sep}
        <Tooltip title={t('footer.latencyTooltip', {
          buffer: status.latency_ms.toFixed(1),
          plugins: (status.plugin_latency_ms ?? 0).toFixed(1),
        })}>
          <Text style={{ fontSize: 11, color: token.colorTextTertiary, cursor: 'default' }}>
            {(status.latency_ms + (status.plugin_latency_ms ?? 0)).toFixed(1)} ms
          </Text>
        </Tooltip>
        {sep}
        <Tooltip title={t('footer.xrunsTooltip', { under: underruns, over: overruns, trim: trimmed })}>
          <Text style={{ fontSize: 11, color: xruns > 0 ? 'var(--rh-warning)' : token.colorTextTertiary, cursor: 'default' }}>
            {t('footer.xruns', { count: xruns })}
          </Text>
        </Tooltip>
        {sep}
        {/* Already shown in the chain toolbar — dropped on narrow windows. */}
        <span className="hidden xl:inline-flex items-center">
          <Text style={{ fontSize: 11, color: token.colorTextTertiary }}>
            {t('footer.pluginsCount', { count: pluginCount, plural: pluginCount !== 1 ? 's' : '' })}
          </Text>
          {sep}
        </span>
        <TempoControl />
      </Space>

      {/* Center: VU Meter */}
      <div
        style={{
          flex: 1,
          minWidth: 0,
          display: 'flex',
          justifyContent: 'center',
          alignItems: 'center',
          pointerEvents: 'none',
        }}
      >
        <VUMeter isDark={isDark} />
      </div>

      {/* Right: real-time system meters */}
      <div style={{ flexShrink: 0, display: 'flex', justifyContent: 'flex-end' }}>
      <Space size={0}>
        {/* CPU meter */}
        <Tooltip title={t('footer.cpuTooltip', { percent: sys.cpu_percent.toFixed(1) })}>
          <Space size={4} style={{ cursor: 'default' }}>
            <Text style={{ fontSize: 11, color: token.colorTextTertiary, width: 28, display: 'inline-block' }}>
              CPU
            </Text>
            <MiniMeter value={sys.cpu_percent} color={cpuColor} width={56} />
            <Text style={{ fontSize: 11, color: token.colorTextTertiary, fontFamily: 'monospace', width: 36, display: 'inline-block', textAlign: 'right' }}>
              {sys.cpu_percent.toFixed(0)}%
            </Text>
          </Space>
        </Tooltip>
        {sep}
        {/* RAM meter */}
        <Tooltip title={t('footer.ramTooltip', { used: sys.ram_used_mb })}>
          <Space size={4} style={{ cursor: 'default' }}>
            <Text style={{ fontSize: 11, color: token.colorTextTertiary, width: 28, display: 'inline-block' }}>
              RAM
            </Text>
            <MiniMeter value={sys.ram_percent} color={ramColor} width={56} />
            <Text style={{ fontSize: 11, color: token.colorTextTertiary, fontFamily: 'monospace', width: 36, display: 'inline-block', textAlign: 'right' }}>
              {sys.ram_percent.toFixed(0)}%
            </Text>
          </Space>
        </Tooltip>
        {/* Credit gives its room to the VU meter on narrow windows. */}
        <span className="hidden xl:inline-flex items-center">
        {sep}
        <Text style={{ fontSize: 11, color: token.colorTextSecondary }}>
          <Heart size={11} fill="currentColor" style={{ color: token.colorError, display: 'inline-block', verticalAlign: '-1px' }} />{' '}
          <Tooltip title={t('footer.openGithub')}>
            <button
              type="button"
              onClick={handleOpenGitHub}
              style={{
                color: 'inherit',
                textDecoration: 'none',
                background: 'transparent',
                border: 'none',
                padding: 0,
                cursor: 'pointer',
                font: 'inherit',
              }}
            >
              {APP_AUTHOR}
            </button>
          </Tooltip>
        </Text>
        </span>
      </Space>
      </div>
    </footer>
  );
}
