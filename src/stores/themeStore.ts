import { create } from 'zustand';
import { persist } from 'zustand/middleware';
import { isDarkColor } from '../lib/color';

/** The user's own page color per theme, `#rrggbb`; absent = the theme's default. */
type Backgrounds = { light?: string; dark?: string };

interface ThemeStore {
  theme: 'light' | 'dark';
  backgrounds: Backgrounds;
  /** The user's own accent color, `#rrggbb`; absent = the theme's purple. */
  accent?: string;
  setAccent: (color: string | null) => void;
  toggleTheme: () => void;
  setTheme: (theme: 'light' | 'dark') => void;
  /**
   * Sets the page color and switches to the theme whose text is readable on
   * it; null = back to the current theme's default. `others` is where the
   * other theme's color is kept from (default: as it is now).
   */
  setBackground: (color: string | null, others?: Backgrounds) => void;
}

export const useThemeStore = create<ThemeStore>()(
  persist(
    (set, get) => ({
      theme: 'dark', // Default to dark theme
      backgrounds: {},

      setAccent: (color) => set({ accent: color ?? undefined }),

      toggleTheme: () => {
        const newTheme = get().theme === 'dark' ? 'light' : 'dark';
        set({ theme: newTheme });
        
        // Apply theme to document
        if (newTheme === 'dark') {
          document.documentElement.classList.add('dark');
        } else {
          document.documentElement.classList.remove('dark');
        }
      },

      setTheme: (theme) => {
        set({ theme });
        
        // Apply theme to document
        if (theme === 'dark') {
          document.documentElement.classList.add('dark');
        } else {
          document.documentElement.classList.remove('dark');
        }
      },

      setBackground: (color, others = get().backgrounds) => {
        const theme = color === null ? get().theme : isDarkColor(color) ? 'dark' : 'light';
        set({ backgrounds: { ...others, [theme]: color ?? undefined } });
        if (theme !== get().theme) get().setTheme(theme);
      },
    }),
    {
      name: 'theme-storage',
    }
  )
);
