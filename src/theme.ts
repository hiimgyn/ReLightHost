import { applySemanticCssVars, getSemanticColorMap } from './theme.semantic';
export type ThemeTokens = Record<string, any>;

export function getThemeTokens(isDark: boolean): ThemeTokens {
  const semantic = getSemanticColorMap(isDark);
  return {
    colorPrimary: semantic.brand.primary,
    colorPrimarySoft: semantic.brand.primarySoft,
    colorInfo: semantic.brand.info,
    colorLink: semantic.brand.primary,
    borderRadius: 12,
    fontFamily: '"BD Lifeless Grotesk", "Segoe UI", system-ui, sans-serif',
    colorBgLayout: isDark ? '#17131d' : '#ffffff',
    colorBgContainer: isDark ? 'rgba(35, 28, 46, 0.78)' : 'rgba(255, 255, 255, 0.90)',
    colorBgElevated: isDark ? '#2a2234' : '#f8f5fc',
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

export function applyThemeCssVars(tokens: ThemeTokens, isDark: boolean) {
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
  } catch (e) {
    // ignore in environments without DOM
  }
}
