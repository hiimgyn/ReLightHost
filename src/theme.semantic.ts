export interface SemanticColorMap {
  brand: {
    primary: string;
    primarySoft: string;
    info: string;
    success: string;
    error: string;
    warning: string;
    washLilac: string;
    washRose: string;
    ink: string;
    slate: string;
    mist: string;
  };
  surface: {
    glassBg: string;
    glassBgStrong: string;
    glassBorder: string;
    glassShadow: string;
    glassInset: string;
    minimalBg: string;
    minimalBgStrong: string;
    minimalBorder: string;
    minimalShadow: string;
    tooltipBg: string;
    tooltipSurface: string;
    tooltipBorder: string;
    tooltipShadow: string;
    tooltipText: string;
    softGradient: string;
    softBorder: string;
    softBorderStrong: string;
    mutedBg: string;
    mutedBgLight: string;
    textMuted: string;
    dividerSubtle: string;
    insetSoft: string;
  };
  interactive: {
    accent: string;
    accentGlow: string;
    active: string;
    activeGlow: string;
    dangerPastel: string;
  };
  status: {
    success: string;
    error: string;
    warning: string;
    dangerBg: string;
    dangerBorder: string;
    warningBg: string;
    warningBorder: string;
    successBg: string;
    successBorder: string;
  };
  emphasis: {
    headerShadow: string;
    footerShadow: string;
    chainToolbarShadow: string;
    chainPanelShadow: string;
    chainWellBg: string;
    chainWellBorder: string;
    chainInsertBg: string;
  };
}

const BRAND = {
  primary: '#9275d2',
  primarySoft: '#b39ce8',
  info: '#a28ad9',
  success: '#78c9a8',
  error: '#e78a9d',
  warning: '#e5b76e',
  washLilac: '#e8ddff',
  washRose: '#f7dce9',
  ink: '#292333',
  slate: '#80778f',
  mist: '#f5f1fb',
};

const LIGHT_MAP: SemanticColorMap = {
  brand: BRAND,
  surface: {
    glassBg: 'rgba(255, 255, 255, 0.80)',
    glassBgStrong: 'rgba(255, 255, 255, 0.95)',
    glassBorder: 'rgba(146, 119, 201, 0.17)',
    glassShadow: '0 18px 48px rgba(78, 59, 113, 0.08)',
    glassInset: 'inset 0 1px rgba(255,255,255,.95)',
    minimalBg: '#ffffff',
    minimalBgStrong: '#f5f1fa',
    minimalBorder: 'rgba(146, 119, 201, 0.16)',
    minimalShadow: '0 12px 32px rgba(78, 59, 113, 0.07)',
    tooltipBg: '#2d2639',
    tooltipSurface: '#2d2639',
    tooltipBorder: 'rgba(208, 191, 255, 0.24)',
    tooltipShadow: '0 14px 36px rgba(39, 29, 56, 0.24)',
    tooltipText: '#fbf9ff',
    softGradient: 'linear-gradient(135deg, rgba(255,255,255,.96), rgba(246,241,252,.80))',
    softBorder: 'rgba(146, 119, 201, 0.16)',
    softBorderStrong: 'rgba(146, 119, 201, 0.34)',
    mutedBg: 'rgba(105, 82, 149, 0.07)',
    mutedBgLight: 'rgba(105, 82, 149, 0.035)',
    textMuted: 'rgba(49, 41, 63, 0.56)',
    dividerSubtle: 'rgba(93, 76, 124, 0.11)',
    insetSoft: 'none',
  },
  interactive: {
    accent: BRAND.primary,
    accentGlow: 'rgba(146, 117, 210, 0.24)',
    active: '#78c9a8',
    activeGlow: 'rgba(120, 201, 168, 0.20)',
    dangerPastel: BRAND.washRose,
  },
  status: {
    success: BRAND.success,
    error: BRAND.error,
    warning: BRAND.warning,
    dangerBg: 'rgba(231, 138, 157, 0.13)',
    dangerBorder: 'rgba(213, 111, 139, 0.26)',
    warningBg: 'rgba(229, 183, 110, 0.15)',
    warningBorder: 'rgba(197, 150, 79, 0.28)',
    successBg: 'rgba(120, 201, 168, 0.14)',
    successBorder: 'rgba(96, 174, 141, 0.26)',
  },
  emphasis: {
    headerShadow: '0 1px 0 rgba(115, 94, 153, 0.12)',
    footerShadow: '0 -1px 0 rgba(115, 94, 153, 0.12)',
    chainToolbarShadow: 'none',
    chainPanelShadow: '0 20px 55px rgba(76, 57, 112, 0.08)',
    chainWellBg: 'linear-gradient(135deg, rgba(248,245,252,.92), rgba(255,255,255,.86))',
    chainWellBorder: 'rgba(146, 119, 201, 0.15)',
    chainInsertBg: 'rgba(167, 139, 250, 0.20)',
  },
};

const DARK_MAP: SemanticColorMap = {
  brand: {
    primary: '#b99cff',
    primarySoft: '#d0bdff',
    info: '#b6a2f5',
    success: '#86d4b1',
    error: '#ec9aa9',
    warning: '#e9c17f',
    washLilac: '#765e9a',
    washRose: '#915d78',
    ink: '#f8f4ff',
    slate: '#b0a6bf',
    mist: '#17131d',
  },
  surface: {
    glassBg: 'rgba(35, 28, 46, 0.70)',
    glassBgStrong: 'rgba(39, 31, 51, 0.90)',
    glassBorder: 'rgba(207, 186, 255, 0.16)',
    glassShadow: '0 24px 65px rgba(7, 4, 13, 0.38)',
    glassInset: 'inset 0 1px rgba(255,255,255,.07)',
    minimalBg: '#211b29',
    minimalBgStrong: '#282131',
    minimalBorder: 'rgba(207, 186, 255, 0.13)',
    minimalShadow: '0 18px 48px rgba(7, 4, 13, 0.34)',
    tooltipBg: '#eee7f8',
    tooltipSurface: '#eee7f8',
    tooltipBorder: 'rgba(207, 186, 255, 0.38)',
    tooltipShadow: '0 14px 38px rgba(7, 4, 13, 0.42)',
    tooltipText: '#282132',
    softGradient: 'linear-gradient(135deg, rgba(54,43,68,.82), rgba(34,28,44,.74))',
    softBorder: 'rgba(207, 186, 255, 0.15)',
    softBorderStrong: 'rgba(207, 186, 255, 0.30)',
    mutedBg: 'rgba(224, 210, 255, 0.07)',
    mutedBgLight: 'rgba(224, 210, 255, 0.035)',
    textMuted: 'rgba(239, 232, 249, 0.57)',
    dividerSubtle: 'rgba(222, 208, 245, 0.10)',
    insetSoft: 'none',
  },
  interactive: {
    accent: '#b99cff',
    accentGlow: 'rgba(185, 156, 255, 0.30)',
    active: '#86d4b1',
    activeGlow: 'rgba(134, 212, 177, 0.24)',
    dangerPastel: '#ec9aa9',
  },
  status: {
    success: '#86d4b1',
    error: '#ec9aa9',
    warning: '#e9c17f',
    dangerBg: 'rgba(236, 154, 169, 0.14)',
    dangerBorder: 'rgba(236, 154, 169, 0.28)',
    warningBg: 'rgba(233, 193, 127, 0.13)',
    warningBorder: 'rgba(233, 193, 127, 0.25)',
    successBg: 'rgba(134, 212, 177, 0.13)',
    successBorder: 'rgba(134, 212, 177, 0.25)',
  },
  emphasis: {
    headerShadow: '0 1px 0 rgba(222, 208, 245, 0.10)',
    footerShadow: '0 -1px 0 rgba(222, 208, 245, 0.10)',
    chainToolbarShadow: 'none',
    chainPanelShadow: '0 24px 60px rgba(7, 4, 13, 0.28)',
    chainWellBg: 'linear-gradient(140deg, rgba(43,34,56,.82), rgba(27,22,35,.78))',
    chainWellBorder: 'rgba(207, 186, 255, 0.12)',
    chainInsertBg: 'rgba(185, 156, 255, 0.22)',
  },
};

export function getSemanticColorMap(isDark: boolean): SemanticColorMap {
  return isDark ? DARK_MAP : LIGHT_MAP;
}

export function applySemanticCssVars(root: HTMLElement, map: SemanticColorMap) {
  root.style.setProperty('--rh-primary', map.brand.primary);
  root.style.setProperty('--rh-info', map.brand.info);
  root.style.setProperty('--rh-primary-soft', map.brand.primarySoft);
  root.style.setProperty('--rh-wash-lilac', map.brand.washLilac);
  root.style.setProperty('--rh-wash-rose', map.brand.washRose);
  root.style.setProperty('--rh-minimal-ink', map.brand.ink);
  root.style.setProperty('--rh-minimal-slate', map.brand.slate);
  root.style.setProperty('--rh-minimal-mist', map.brand.mist);

  root.style.setProperty('--rh-glass-bg', map.surface.glassBg);
  root.style.setProperty('--rh-glass-bg-strong', map.surface.glassBgStrong);
  root.style.setProperty('--rh-glass-border', map.surface.glassBorder);
  root.style.setProperty('--rh-glass-shadow', map.surface.glassShadow);
  root.style.setProperty('--rh-glass-inset', map.surface.glassInset);

  root.style.setProperty('--rh-minimal-bg', map.surface.minimalBg);
  root.style.setProperty('--rh-minimal-bg-strong', map.surface.minimalBgStrong);
  root.style.setProperty('--rh-minimal-border', map.surface.minimalBorder);
  root.style.setProperty('--rh-minimal-shadow', map.surface.minimalShadow);

  root.style.setProperty('--rh-tooltip-bg', map.surface.tooltipBg);
  root.style.setProperty('--rh-tooltip-surface', map.surface.tooltipSurface);
  root.style.setProperty('--rh-tooltip-border', map.surface.tooltipBorder);
  root.style.setProperty('--rh-tooltip-shadow', map.surface.tooltipShadow);
  root.style.setProperty('--rh-tooltip-text', map.surface.tooltipText);

  root.style.setProperty('--rh-surface-soft-gradient', map.surface.softGradient);
  root.style.setProperty('--rh-surface-soft-border', map.surface.softBorder);
  root.style.setProperty('--rh-surface-soft-border-strong', map.surface.softBorderStrong);
  root.style.setProperty('--rh-divider-subtle', map.surface.dividerSubtle);
  root.style.setProperty('--rh-inset-soft', map.surface.insetSoft);
  root.style.setProperty('--rh-text-muted', map.surface.textMuted);
  root.style.setProperty('--rh-muted-bg', map.surface.mutedBg);
  root.style.setProperty('--rh-muted-bg-light', map.surface.mutedBgLight);

  root.style.setProperty('--rh-accent', map.interactive.accent);
  root.style.setProperty('--rh-accent-glow', map.interactive.accentGlow);
  root.style.setProperty('--rh-active', map.interactive.active);
  root.style.setProperty('--rh-active-glow', map.interactive.activeGlow);
  root.style.setProperty('--rh-danger-pastel', map.interactive.dangerPastel);

  root.style.setProperty('--rh-success', map.status.success);
  root.style.setProperty('--rh-error', map.status.error);
  root.style.setProperty('--rh-warning', map.status.warning);
  root.style.setProperty('--rh-status-danger-bg', map.status.dangerBg);
  root.style.setProperty('--rh-status-danger-border', map.status.dangerBorder);
  root.style.setProperty('--rh-status-warning-bg', map.status.warningBg);
  root.style.setProperty('--rh-status-warning-border', map.status.warningBorder);
  root.style.setProperty('--rh-status-success-bg', map.status.successBg);
  root.style.setProperty('--rh-status-success-border', map.status.successBorder);

  root.style.setProperty('--rh-header-shadow', map.emphasis.headerShadow);
  root.style.setProperty('--rh-footer-shadow', map.emphasis.footerShadow);
  root.style.setProperty('--rh-chain-toolbar-shadow', map.emphasis.chainToolbarShadow);
  root.style.setProperty('--rh-chain-panel-shadow', map.emphasis.chainPanelShadow);
  root.style.setProperty('--rh-chain-well-bg', map.emphasis.chainWellBg);
  root.style.setProperty('--rh-chain-well-border', map.emphasis.chainWellBorder);
  root.style.setProperty('--rh-chain-insert-bg', map.emphasis.chainInsertBg);
}
