import { lazy, Suspense, useEffect, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { message, notification, Button } from './ui';
import { getCurrentWindow } from '@tauri-apps/api/window';
import { useAudioStore } from './stores/audioStore';
import { usePluginStore } from './stores/pluginStore';
import LoadingScreen from './components/layout/LoadingScreen';
import ErrorBoundary from './components/layout/ErrorBoundary';
import { getMinimizeToTray } from './lib/tauri';
import { initWindowVisibilitySync, setWindowVisible } from './lib/windowVisibility';
import { useTranslation } from './i18n';

const Layout = lazy(() => import('./components/layout'));
const PluginChain = lazy(() => import('./components/chain'));
const AudioSettings = lazy(() => import('./components/audio'));

function InstallUpdateButton() {
  const { t } = useTranslation();
  const [installing, setInstalling] = useState(false);
  const handleInstall = async () => {
    setInstalling(true);
    try {
      await invoke('install_update');
    } catch (error) {
      console.error('Failed to install update:', error);
      message.error(t('app.updateFailed', { error: String(error) }));
      setInstalling(false);
    }
  };
  return (
    <Button type="primary" size="small" loading={installing} onClick={handleInstall}>
      {t('app.installRestart')}
    </Button>
  );
}

// Once per page load: StrictMode's dev double-mount must not issue a second
// restore_session (the backend guards per process, but the second call would
// still re-run the whole frontend restore flow — toasts, monitoring start).
let restoreSessionStarted = false;

function App() {
  const [showFirstTimeAudio, setShowFirstTimeAudio] = useState(false);
  const [isBooting, setIsBooting] = useState(true);
  const bootStartRef = useRef(Date.now());
  const asioRetryRef = useRef(false);
  const updateCheckRef = useRef(false);
  const { syncFromBackend, fetchStatus, fetchDevices, toggleMonitoring } = useAudioStore();
  const [messageApi, contextHolder] = message.useMessage();
  const { t } = useTranslation();
  const [notificationApi, notificationContextHolder] = notification.useNotification();

  // ── Session restore on mount ──────────────────────────────────────────────
  useEffect(() => {
    let asioRetryIds: ReturnType<typeof setTimeout>[] = [];
    const restoreSession = async () => {
      try {
        usePluginStore.getState().setRestoreTargetCount(null);
        usePluginStore.getState().setRestoring(true);
        const result = await invoke<{
          audio_restored: boolean;
          plugins_restored: number;
          needs_deferred_start: boolean;
          deferred_start_ms: number;
        }>('restore_session');
        usePluginStore.getState().setRestoring(false);

        usePluginStore
          .getState()
          .setRestoreTargetCount(result.plugins_restored > 0 ? result.plugins_restored : null);

        // Startup race guard: ensure chain store is refreshed even if
        // plugin-chain-changed event was emitted before listener attached.
        await usePluginStore.getState().fetchChain();
        await usePluginStore.getState().fetchCrashStatuses();

        // Sync the frontend store so AudioSettings shows the restored values.
        await syncFromBackend();
        await fetchStatus();
        // Pre-fetch device list so AudioSettings host-type detection works
        // immediately when the user opens the modal.
        fetchDevices();

        if (result.audio_restored || result.plugins_restored > 0) {
          // Session found — suppress the first-time setup modal.

          if (result.needs_deferred_start) {
            // Wait out the rest of the backend's safe-start window
            // (Voicemeeter / VST3 warm-up) before opening the stream.
            await new Promise((r) => setTimeout(r, result.deferred_start_ms));
            try {
              await toggleMonitoring(true);
              await fetchStatus();
            } catch (e) {
              console.error('Deferred backend start failed:', e);
            }
          } else if (result.audio_restored) {
            await fetchStatus();
          }

          if (result.plugins_restored > 0) {
              messageApi.success(t('app.sessionRestored', { count: result.plugins_restored }), 4);
          }
        } else {
          // No session.json — try to start the stream with whatever device is
          // currently configured (covers the case where the user configured audio
          // previously but the session file was deleted).
          // This runs AFTER restore_session has fully completed, so there is no
          // race with the session restore path.
          try { await toggleMonitoring(true); } catch { /* no device configured */ }

          // Truly first time — show the setup modal.
          setTimeout(() => setShowFirstTimeAudio(true), 600);
        }
      } catch (error) {
        console.error('Failed to restore session:', error);
        usePluginStore.getState().setRestoring(false);
        usePluginStore.getState().setRestoreTargetCount(null);
        void usePluginStore.getState().fetchChain();
        setTimeout(() => setShowFirstTimeAudio(true), 600);
      } finally {
        // Settings/autosave files that failed to parse were moved aside by
        // the backend (some only during restore_session, hence here).
        invoke<string[]>('get_unreadable_file_backups')
          .then((files) => {
            if (files.length === 0) return;
            notificationApi.warning({
              key: 'unreadable-files-warning',
              title: t('app.unreadableFilesTitle'),
              description: t('app.unreadableFilesDesc', { files: files.join(', ') }),
              duration: 0,
            });
          })
          .catch((e) => console.warn('Unreadable-file check failed:', e));
        if (!asioRetryRef.current) {
          const retryDelays = [1200, 3200, 5200];
          asioRetryRef.current = true;
          asioRetryIds = retryDelays.map((delay) =>
            setTimeout(async () => {
              const state = useAudioStore.getState();
              const isAsio = (state.selectedInputDevice ?? state.selectedDevice)?.startsWith('asio_');
              if (!isAsio) return;
              try {
                if (!state.status.is_monitoring) {
                  await state.toggleMonitoring(true);
                  await state.fetchStatus();
                }
              } catch (e) {
                console.warn('ASIO auto-start retry failed:', e);
              }
            }, delay)
          );
        }
        const elapsed = Date.now() - bootStartRef.current;
        const minBootMs = 700;
        const delay = Math.max(0, minBootMs - elapsed);
        setTimeout(() => setIsBooting(false), delay);
      }
    };

    if (!restoreSessionStarted) {
      restoreSessionStarted = true;
      restoreSession();
    }
    return () => { asioRetryIds.forEach(clearTimeout); };
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // ── Auto-check for updates on startup ─────────────────────────────────────
  useEffect(() => {
    if (updateCheckRef.current) return;
    updateCheckRef.current = true;

    const checkForUpdate = async () => {
      try {
        const info = await invoke<{ available: boolean; version?: string; notes?: string }>(
          'check_for_update'
        );
        if (!info.available) return;

        notificationApi.open({
          key: `update-${info.version}`,
          title: t('app.updateAvailable', { version: info.version ?? '' }),
          description: info.notes || t('app.updateReady'),
          duration: 0,
          actions: <InstallUpdateButton />,
        });
      } catch (error) {
        // Silent — this is a background check; the Settings page still
        // exposes a manual "Check for updates" button that surfaces errors.
        console.warn('Background update check failed:', error);
      }
    };

    checkForUpdate();
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // ── Warn if a VST3 plugin was active during an unclean exit ──────────────
  // A native crash never runs any of our own code, so this is the app's
  // only way to attribute "it disappeared last time" to a specific plugin —
  // see crash_marker.rs on the Rust side. restore_session brings such a
  // plugin back bypassed (safe mode); this tells the user why.
  useEffect(() => {
    const checkCrashWarning = async () => {
      try {
        const paths = await invoke<string[]>('get_startup_crash_warning');
        if (paths.length === 0) return;
        const names = paths.map((p) => p.split(/[\\/]/).pop() || p);
        notificationApi.warning({
          key: 'unclean-exit-warning',
          title: t('app.uncleanExitTitle'),
          description: t('app.uncleanExitDesc', { names: names.join(', ') }),
          duration: 0,
        });
      } catch (error) {
        console.warn('Startup crash-warning check failed:', error);
      }
    };

    checkCrashWarning();
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // ── Window visibility synchronization ────────────────────────────────────
  useEffect(() => {
    return initWindowVisibilitySync();
  }, []);

  // ── Window resize / close listeners ──────────────────────────────────────
  useEffect(() => {
    const appWindow = getCurrentWindow();

    const closePromise = appWindow.onCloseRequested(async (event) => {
      event.preventDefault();

      let minimizeToTray = false;
      try {
        minimizeToTray = await getMinimizeToTray();
        localStorage.setItem('minimizeToTray', String(minimizeToTray));
      } catch (error) {
        console.warn('Failed to read minimize_to_tray during close:', error);
        minimizeToTray = localStorage.getItem('minimizeToTray') === 'true';
      }

      try { console.log('onCloseRequested fired; minimizeToTray=', minimizeToTray); } catch {}

      // Only intercept the close to hide to tray when the option is enabled.
      if (minimizeToTray) {
        setWindowVisible(false);
        await appWindow.hide();
        return;
      }

      // Otherwise close plugin GUIs first, then exit the app explicitly.
      // This avoids shutdown getting stuck in plugin teardown during Drop.
      try {
        await invoke('close_plugins');
      } catch (error) {
        console.error('Failed to close plugins before exit:', error);
      }
      await invoke('quit_app');
    });

    return () => {
      closePromise.then(fn => fn());
    };
  }, []);

  return (
    <ErrorBoundary>
    <Suspense fallback={<LoadingScreen />}>
      {contextHolder}
      {notificationContextHolder}
      <Layout>
        <main className="h-full w-full p-2.5 md:p-3.5 flex flex-col min-h-0 overflow-hidden">
          <PluginChain />
        </main>
        {showFirstTimeAudio && (
          <Suspense fallback={null}>
            <AudioSettings
              isOpen
              onClose={() => setShowFirstTimeAudio(false)}
            />
          </Suspense>
        )}
      </Layout>
      {isBooting && <LoadingScreen />}
    </Suspense>
    </ErrorBoundary>
  )
}

export default App
