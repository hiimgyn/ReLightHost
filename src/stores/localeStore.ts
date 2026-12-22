import { create } from 'zustand';
import { persist } from 'zustand/middleware';
import { LOCALES, type SupportedLocale } from '../i18n/types';

interface LocaleStore {
  locale: SupportedLocale;
  setLocale: (locale: SupportedLocale) => void;
}

/** First run: the system language if the app speaks it, else English. A saved choice overrides this. */
function systemLocale(): SupportedLocale {
  const lang = typeof navigator === 'undefined' ? '' : navigator.language.toLowerCase().split('-')[0];
  return LOCALES.find((l) => l.code === lang)?.code ?? 'en';
}

export const useLocaleStore = create<LocaleStore>()(
  persist(
    (set) => ({
      locale: systemLocale(),
      setLocale: (locale: SupportedLocale) => set({ locale }),
    }),
    {
      name: 'relight-locale-storage',
    }
  )
);
