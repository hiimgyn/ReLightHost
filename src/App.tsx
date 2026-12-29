import { lazy, Suspense, useEffect, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { message, notification, Button } from './ui';
import { useAudioStore } from './stores/audioStore';
import { usePluginStore } from './stores/pluginStore';
import LoadingScreen from './components/layout/LoadingScreen';
import ErrorBoundary from './components/layout/ErrorBoundary';
import { initWindowVisibilitySync, whenWindowVisible } from './lib/windowVisibility';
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

// Once per page load: StrictMode's dev double-mount must not run the
// frontend restore flow (toasts, store sync) a second time.
let restoreSessionStarted = false;

// Startup notices wait until someone can see them (the app may start hidden)
// and are shown once per run, not each time the window is reopened from the
// tray. One claim per page load, shared by all of them.
let noticesClaim: Promise<boolean> | null = null;
function claimStartupNotices(): Promise<boolean> {
  noticesClaim ??= whenWindowVisible().then(() => invoke<boolean>('claim_startup_notices'));
  return noticesClaim;
}

function App() {
  const [showFirstTimeAudio, setShowFirstTimeAudio] = useState(false);
  const [isBooting, setIsBooting] = useState(true);
  const bootStartRef = useRef(Date.now());
  const updateCheckRef = useRef(false);
  const { syncFromBackend, fetchStatus, fetchDevices } = useAudioStore();
  const [messageApi, contextHolder] = message.useMessage();
  const { t } = useTranslation();
  const [notificationApi, notificationContextHolder] = notification.useNotification();

  // ── Session restore on mount ──────────────────────────────────────────────
  // The backend restores the session and starts audio on its own (it may have
  // been running in the tray for hours); the page waits for that and syncs.
  useEffect(() => {
    const restoreSession = async () => {
      // False when startup was already over: the window was reopened from
      // the tray, so there is nothing to wait for or announce.
      let watchedStartup = true;
      try {
        usePluginStore.getState().setRestoreTargetCount(null);
        usePluginStore.getState().setRestoring(true);
        // The restore began before this page existed: catch up on the
        // progress events it missed.
        void invoke<[number, number]>('get_restore_progress').then(([total, done]) => {
          if (total > 0 && usePluginStore.getState().isRestoring) {
            usePluginStore.setState({ restoreTargetCount: total, restoreProgressCount: done });
          }
        });
        const result = await invoke<{
          already_restored: boolean;
          audio_restored: boolean;
          plugins_restored: number;
        }>('restore_session');
        watchedStartup = !result.already_restored;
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

        void claimStartupNotices().then((claimed) => {
          if (!claimed) return;
          if (result.plugins_restored > 0) {
            messageApi.success(t('app.sessionRestored', { count: result.plugins_restored }), 4);
          } else if (!result.audio_restored) {
            // Nothing saved yet: truly the first time — show the setup modal.
            setTimeout(() => setShowFirstTimeAudio(true), 600);
          }
        });
      } catch (error) {
        console.error('Failed to restore session:', error);
        usePluginStore.getState().setRestoring(false);
        usePluginStore.getState().setRestoreTargetCount(null);
        void usePluginStore.getState().fetchChain();
        setTimeout(() => setShowFirstTimeAudio(true), 600);
      } finally {
        // Settings/autosave files that failed to parse were moved aside by
        // the backend (some only during the session restore, hence here).
        claimStartupNotices()
          .then((claimed) => (claimed ? invoke<string[]>('get_unreadable_file_backups') : []))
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
        const elapsed = Date.now() - bootStartRef.current;
        const minBootMs = watchedStartup ? 700 : 0;
        const delay = Math.max(0, minBootMs - elapsed);
        setTimeout(() => setIsBooting(false), delay);
      }
    };

    if (!restoreSessionStarted) {
      restoreSessionStarted = true;
      restoreSession();
    }
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // ── Auto-check for updates on startup ─────────────────────────────────────
  useEffect(() => {
    if (updateCheckRef.current) return;
    updateCheckRef.current = true;

    const checkForUpdate = async () => {
      try {
        if (!(await claimStartupNotices())) return;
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
  // see crash_marker.rs on the Rust side. The session restore brings such a
  // plugin back bypassed (safe mode); this tells the user why and offers to
  // re-enable it (the tray menu has the same action).
  useEffect(() => {
    const checkCrashWarning = async () => {
      try {
        if (!(await claimStartupNotices())) return;
        const paths = await invoke<string[]>('get_startup_crash_warning');
        if (paths.length === 0) return;
        const names = paths.map((p) => p.split(/[\\/]/).pop() || p);
        notificationApi.warning({
          key: 'unclean-exit-warning',
          title: t('app.uncleanExitTitle'),
          description: t('app.uncleanExitDesc', { names: names.join(', ') }),
          duration: 0,
          actions: (
            <Button
              type="primary"
              size="small"
              onClick={() => {
                invoke('reenable_safe_bypassed')
                  .then(() => notificationApi.destroy('unclean-exit-warning'))
                  .catch((e) => console.error('Failed to re-enable plugins:', e));
              }}
            >
              {t('app.reenablePlugins')}
            </Button>
          ),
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
