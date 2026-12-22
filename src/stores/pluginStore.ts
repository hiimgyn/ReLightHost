import { create } from 'zustand';
import type { PluginInfo, PluginInstanceInfo, PluginStatus } from '../lib/types';
import * as tauri from '../lib/tauri';

let scanPluginsInFlight: Promise<void> | null = null;

function crashStatusMapsEqual(
  a: Record<string, PluginStatus>,
  b: Record<string, PluginStatus>,
): boolean {
  const aKeys = Object.keys(a);
  const bKeys = Object.keys(b);
  if (aKeys.length !== bKeys.length) return false;
  for (const key of aKeys) {
    if (!(key in b)) return false;
    if (JSON.stringify(a[key]) !== JSON.stringify(b[key])) return false;
  }
  return true;
}

interface PluginStore {
  // State
  availablePlugins: PluginInfo[];
  pluginChain: PluginInstanceInfo[];
  crashStatusByInstanceId: Record<string, PluginStatus>;
  isScanning: boolean;
  isChainInitializing: boolean;
  restoreTargetCount: number | null;
  /// Live count of `restore_progress` backend events seen since
  /// `setRestoreTargetCount` was last called — see that action's comment.
  restoreProgressCount: number;
  hasFetchedChainOnce: boolean;
  /** True while restore_session runs on the backend: the chain there is
   *  still being rebuilt, so an early fetchChain must not end the
   *  "initializing" state (restore is async — the UI stays responsive). */
  isRestoring: boolean;
  mutationCount: number;
  isMutating: boolean;

  // Actions
  scanPlugins: (force?: boolean) => Promise<void>;
  addToChain: (plugin: PluginInfo) => Promise<void>;
  removeFromChain: (instanceId: string) => Promise<void>;
  toggleBypass: (instanceId: string) => Promise<void>;
  reorderChain: (fromIndex: number, toIndex: number) => Promise<void>;
  swapChain: (firstIndex: number, secondIndex: number) => Promise<void>;
  fetchChain: () => Promise<void>;
  fetchCrashStatuses: () => Promise<void>;
  setRestoreTargetCount: (count: number | null) => void;
  bumpRestoreProgress: () => void;
  setRestoring: (restoring: boolean) => void;
}

export const usePluginStore = create<PluginStore>((set, get) => ({
  availablePlugins: [],
  pluginChain: [],
  crashStatusByInstanceId: {},
  isScanning: false,
  isChainInitializing: true,
  restoreTargetCount: null,
  restoreProgressCount: 0,
  hasFetchedChainOnce: false,
  isRestoring: false,
  mutationCount: 0,
  isMutating: false,

  scanPlugins: async (force) => {
    if (scanPluginsInFlight) {
      return scanPluginsInFlight;
    }

    const task = (async () => {
      if (get().isScanning) {
        return;
      }

      set({ isScanning: true });
      try {
        const plugins = await tauri.scanPlugins(force === true);
        set({ availablePlugins: plugins });
      } catch (error) {
        console.error('Failed to scan plugins:', error);
      } finally {
        set({ isScanning: false });
      }
    })();

    scanPluginsInFlight = task.finally(() => {
      scanPluginsInFlight = null;
    });

    return scanPluginsInFlight;
  },

  addToChain: async (plugin: PluginInfo) => {
    set((state) => {
      const next = state.mutationCount + 1;
      return { mutationCount: next, isMutating: next > 0 };
    });
    try {
      await tauri.loadPlugin(plugin);
      await get().fetchChain();
    } catch (error) {
      console.error('Failed to add plugin to chain:', error);
      throw error;
    } finally {
      set((state) => {
        const next = Math.max(0, state.mutationCount - 1);
        return { mutationCount: next, isMutating: next > 0 };
      });
    }
  },

  removeFromChain: async (instanceId: string) => {
    set((state) => {
      const next = state.mutationCount + 1;
      return { mutationCount: next, isMutating: next > 0 };
    });
    try {
      await tauri.removePlugin(instanceId);
      await get().fetchChain();
    } catch (error) {
      console.error('Failed to remove plugin from chain:', error);
      throw error;
    } finally {
      set((state) => {
        const next = Math.max(0, state.mutationCount - 1);
        return { mutationCount: next, isMutating: next > 0 };
      });
    }
  },

  toggleBypass: async (instanceId: string) => {
    const instance = get().pluginChain.find(p => p.instance_id === instanceId);
    if (!instance) return;
    try {
      await tauri.setPluginBypass(instanceId, !instance.bypassed);
      await get().fetchChain();
    } catch (error) {
      console.error('Failed to toggle bypass:', error);
      throw error;
    }
  },

  reorderChain: async (fromIndex: number, toIndex: number) => {
    const current = get().pluginChain;
    const len = current.length;
    if (fromIndex < 0 || toIndex < 0 || fromIndex >= len || toIndex >= len || fromIndex === toIndex) {
      return;
    }

    const next = [...current];
    const [item] = next.splice(fromIndex, 1);
    if (!item) return;
    next.splice(toIndex, 0, item);

    // Optimistic UI reorder for smooth drag/drop feel.
    set({ pluginChain: next });

    set((state) => {
      const count = state.mutationCount + 1;
      return { mutationCount: count, isMutating: count > 0 };
    });

    try {
      await tauri.reorderPluginChain(item.instance_id, toIndex);
    } catch (error) {
      // Revert immediately on failure, then resync with backend snapshot.
      set({ pluginChain: current });
      await get().fetchChain();
      throw error;
    } finally {
      set((state) => {
        const count = Math.max(0, state.mutationCount - 1);
        return { mutationCount: count, isMutating: count > 0 };
      });
    }
  },

  swapChain: async (firstIndex: number, secondIndex: number) => {
    const current = get().pluginChain;
    const len = current.length;
    if (
      firstIndex < 0 ||
      secondIndex < 0 ||
      firstIndex >= len ||
      secondIndex >= len ||
      firstIndex === secondIndex
    ) {
      return;
    }

    // Ids, not indices: the backend resolves them against its live chain,
    // so a chain change in between can't move the wrong plugin.
    const firstId = current[firstIndex].instance_id;
    const secondId = current[secondIndex].instance_id;
    const next = [...current];
    const temp = next[firstIndex];
    next[firstIndex] = next[secondIndex];
    next[secondIndex] = temp;

    set({ pluginChain: next });

    set((state) => {
      const count = state.mutationCount + 1;
      return { mutationCount: count, isMutating: count > 0 };
    });

    try {
      await tauri.swapPluginChain(firstId, secondId);
    } catch (error) {
      set({ pluginChain: current });
      await get().fetchChain();
      throw error;
    } finally {
      set((state) => {
        const count = Math.max(0, state.mutationCount - 1);
        return { mutationCount: count, isMutating: count > 0 };
      });
    }
  },

  fetchChain: async () => {
    try {
      const chain = await tauri.getPluginChain();
      set((state) => ({
        pluginChain: chain,
        isChainInitializing: state.isRestoring,
        hasFetchedChainOnce: true,
      }));
    } catch (error) {
      console.error('Failed to fetch plugin chain:', error);
      // Do not keep the UI permanently locked when initial fetch fails.
      set((state) => ({
        isChainInitializing: state.isRestoring,
        hasFetchedChainOnce: true,
      }));
    }
  },

  fetchCrashStatuses: async () => {
    try {
      const statuses = await tauri.getPluginCrashStatuses();
      const next: Record<string, PluginStatus> = {};
      for (const item of statuses) {
        next[item.instance_id] = item.status;
      }
      // Avoid triggering a re-render across every subscriber when nothing changed
      // (this runs on a 10s poll regardless of whether any status actually differs).
      const prev = get().crashStatusByInstanceId;
      if (!crashStatusMapsEqual(prev, next)) {
        set({ crashStatusByInstanceId: next });
      }
    } catch (error) {
      console.error('Failed to fetch plugin crash statuses:', error);
    }
  },

  setRestoreTargetCount: (count: number | null) => {
    set({ restoreTargetCount: count, restoreProgressCount: 0 });
  },

  // Backend plugins are appended to the chain as one batch once restore
  // fully finishes, so `pluginChain.length` can't show live progress during
  // the load itself — this counts the backend's per-plugin `restore_progress`
  // events instead, which fire as each plugin finishes loading.
  bumpRestoreProgress: () => {
    set((state) => ({ restoreProgressCount: state.restoreProgressCount + 1 }));
  },

  setRestoring: (restoring: boolean) => {
    set(restoring ? { isRestoring: true, isChainInitializing: true } : { isRestoring: false });
  },

}));
