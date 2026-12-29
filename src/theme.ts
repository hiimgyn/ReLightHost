import { applySemanticCssVars, getSemanticColorMap } from './theme.semantic';
import { accentVars, surfacesFor } from './lib/color';
export type ThemeTokens = Record<string, any>;

/** Page background of each theme (matches `body` in index.css, minus its glow). */
export const DEFAULT_BACKGROUND = { light: '#f3eefb', dark: '#100d15' };

/** Accent of each theme (`brand.primary` in theme.semantic.ts). */
export const DEFAULT_ACCENT = { light: '#9275d2', dark: '#b99cff' };

/**
 * `background`: the user's own page color, if any; panels are derived from it.
 * `accent`: the user's own accent, if any.
 */
export function getThemeTokens(isDark: boolean, background?: string, accent?: string): ThemeTokens {
  const semantic = getSemanticColorMap(isDark);
  const custom = background ? surfacesFor(background, isDark) : null;
  return {
    colorPrimary: accent ?? semantic.brand.primary,
    colorPrimarySoft: accent ? accentVars(accent).soft : semantic.brand.primarySoft,
    colorInfo: semantic.brand.info,
    colorLink: accent ?? semantic.brand.primary,
    borderRadius: 12,
    fontFamily: '"BD Lifeless Grotesk", "Segoe UI", system-ui, sans-serif',
    colorBgLayout: custom?.base ?? (isDark ? '#17131d' : '#ffffff'),
    colorBgContainer: custom?.container ?? (isDark ? 'rgba(35, 28, 46, 0.78)' : 'rgba(255, 255, 255, 0.90)'),
    colorBgElevated: custom?.elevated ?? (isDark ? '#2a2234' : '#f8f5fc'),
    colorBgSpotlight: isDark ? '#eee7f8' : '#30283b',
    // Border — crisp and clean with high precision
    colorBorder: isDark ? 'rgba(207, 186, 255, 0.16)' : 'rgba(146, 119, 201, 0.20)',
    colorBorderSecondary: isDark ? 'rgba(207, 186, 255, 0.10)' : 'rgba(146, 119, 201, 0.12)',
    // Text hierarchy — clear distinction between primary, secondary, and tertiary
    colorText: isDark ? 'rgba(248, 244, 255, 0.96)' : 'rgba(41, 35, 51, 0.94)',
    colorTextSecondary: isDark ? 'rgba(238, 231, 249, 0.70)' : 'rgba(57, 49, 68, 0.68)',
    colorTextTertiary: isDark ? 'rgba(225, 215, 240, 0.48)' : 'rgba(74, 64, 88, 0.49)',
    colorTextQuaternary: isDark ? 'rgba(225, 215, 240, 0.30)' : 'rgba(74, 64, 88, 0.30)',
    // Design accent colors
    colorSuccess: semantic.status.success,
    colorError: semantic.status.error,
    colorWarning: semantic.status.warning,
    colorSuccessBorder: isDark ? 'rgba(134, 212, 177, 0.36)' : 'rgba(112, 185, 149, 0.42)',
    colorErrorText: semantic.status.error,
    colorErrorBg: isDark ? 'rgba(236, 154, 169, 0.12)' : 'rgba(213, 116, 141, 0.10)',
    colorErrorBorder: isDark ? 'rgba(236, 154, 169, 0.32)' : 'rgba(213, 116, 141, 0.30)',
    colorFillQuaternary: isDark ? 'rgba(255, 255, 255, 0.05)' : 'rgba(104, 85, 139, 0.06)',
    colorTextLightSolid: '#ffffff',
    // Icon accents: one hue per kind of action, so the UI is not a single wash of purple.
    colorAccentSky: isDark ? '#6aa9d8' : '#3d97d6',
    colorAccentTeal: isDark ? '#5bbdae' : '#2a9d8f',
    colorAccentPink: isDark ? '#cf88c2' : '#cf5fb4',
    colorAccentAmber: isDark ? '#dcb066' : '#d6962a',
    // Rhythm unit for consistent spacing
    rhythm: 8,
  };
}

export function applyThemeCssVars(tokens: ThemeTokens, isDark: boolean, background?: string, accent?: string) {
  try {
    const root = document.documentElement;
    if (!root) return;
    const semantic = getSemanticColorMap(isDark);
    applySemanticCssVars(root, semantic);
    
    // Primary and accent colors
    root.style.setProperty('--rh-primary', tokens.colorPrimary ?? semantic.brand.primary);
    root.style.setProperty('--rh-info', tokens.colorInfo ?? semantic.brand.info);
    root.style.setProperty('--rh-primary-soft', tokens.colorPrimarySoft ?? semantic.brand.primarySoft);
    
    // Background colors
    root.style.setProperty('--rh-bg-layout', tokens.colorBgLayout);
    root.style.setProperty('--rh-bg-elevated', tokens.colorBgElevated ?? (isDark ? '#2a2234' : '#f8f5fc'));
    root.style.setProperty('--rh-bg-container', tokens.colorBgContainer ?? (isDark ? '#231c2e' : '#ffffff'));
    
    // Text colors
    root.style.setProperty('--rh-text', tokens.colorText ?? (isDark ? '#f8f4ff' : '#292333'));
    root.style.setProperty('--rh-text-secondary', tokens.colorTextSecondary ?? (isDark ? 'rgba(238, 231, 249, 0.70)' : 'rgba(57, 49, 68, 0.68)'));
    root.style.setProperty('--rh-text-tertiary', tokens.colorTextTertiary ?? (isDark ? 'rgba(225, 215, 240, 0.48)' : 'rgba(74, 64, 88, 0.49)'));
    
    // Borders
    root.style.setProperty('--rh-border', tokens.colorBorder ?? (isDark ? 'rgba(207, 186, 255, 0.16)' : 'rgba(146, 119, 201, 0.20)'));
    root.style.setProperty('--rh-border-secondary', tokens.colorBorderSecondary ?? (isDark ? 'rgba(207, 186, 255, 0.10)' : 'rgba(146, 119, 201, 0.12)'));
    root.style.setProperty('--rh-border-radius', String(tokens.borderRadius ?? 10) + 'px');
    
    // Studio accent glows and states
    root.style.setProperty('--rh-accent', tokens.colorPrimary ?? semantic.interactive.accent);
    
    // Status colors
    root.style.setProperty('--rh-success', tokens.colorSuccess ?? semantic.status.success);
    root.style.setProperty('--rh-error', tokens.colorError ?? semantic.status.error);

    // The user's own background, over the theme's (set again above when it is cleared).
    if (background) {
      const { base, low, container, elevated } = surfacesFor(background, isDark);
      root.style.setProperty('--rh-app-bg', base);
      root.style.setProperty('--rh-glass-bg', container);
      root.style.setProperty('--rh-glass-bg-strong', `${elevated}f2`);
      root.style.setProperty('--rh-minimal-bg', container);
      root.style.setProperty('--rh-minimal-bg-strong', elevated);
      root.style.setProperty('--rh-surface-soft-gradient', `linear-gradient(135deg, ${container}, ${low})`);
      root.style.setProperty('--rh-chain-well-bg', `linear-gradient(140deg, ${elevated}, ${container})`);
    } else {
      root.style.removeProperty('--rh-app-bg');
    }

    // The user's own accent: --rh-primary / --rh-accent already follow the
    // tokens above; these feed the gradients in index.css, whose fallbacks
    // are the theme's own purple.
    const custom = accent ? accentVars(accent) : null;
    const glow = accent ? `${accent}3d` : null;
    for (const [name, value] of [
      ['--rh-accent-from', custom?.from],
      ['--rh-accent-to', custom?.to],
      ['--rh-accent-hover-from', custom?.hoverFrom],
      ['--rh-accent-hover-to', custom?.hoverTo],
      ['--rh-on-accent', custom?.on],
      ['--rh-primary-glow', glow],
    ] as const) {
      if (value) root.style.setProperty(name, value);
      else root.style.removeProperty(name);
    }
    if (glow) root.style.setProperty('--rh-accent-glow', glow);
  } catch (e) {
    // ignore in environments without DOM
  }
}
