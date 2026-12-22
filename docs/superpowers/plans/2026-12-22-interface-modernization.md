# ReLightHost Lavender Glass UI Refresh

**Direction:** modern, minimal copy, pastel lavender glassmorphism. The light theme uses a 60–30–10 balance: white canvas, pale lavender surfaces, and purple accents. The dark theme keeps a deep plum canvas with lavender glass surfaces and accents. Use BD Lifeless Grotesk and Phosphor Icons with duotone weight. Keep product behavior and the current audio workflow.

**Mockup:** `docs/superpowers/mockups/relighthost-signal-chain.html` (self-contained concept for the signal chain and plugin library drawer).

## Review and design decisions

- [x] Inspect the application shell, header, signal-chain, plugin cards, settings, add-on UI, dialogs/drawers, theme tokens, and existing screenshot.
- [x] Replace the first restrained concept with the requested pastel lavender glass direction.
- [x] Use a locally bundled BD Lifeless Grotesk variable font so the app does not depend on a remote font service.
- [x] Replace Lucide with Phosphor Icons, using duotone glyphs through a shared icon facade.
- [x] Preserve both light and dark themes; tint both with lavender and use glass translucency selectively.

### Current UI issues identified

- Broad ambient gradients, glowing borders, repeated pills, and inconsistent card treatments compete visually.
- Signal-chain information and actions appear small and crowded against a large pale canvas.
- Settings, plugin library, native add-on panels, and dialogs have separate styling that needs to feel like one product.
- Copy can be reduced where device, engine, and plugin state already communicates the context.
- Focus outlines were globally removed, weakening keyboard feedback.

## Implementation checklist

### Brand foundation

- [x] Bundle `BDLifelessGrotesk_Variable.ttf` in `public/fonts` and use it as the app font.
- [x] Add `@phosphor-icons/react` and a shared `src/icons.tsx` facade. Icons use the distinctive duotone weight by default.
- [x] Replace Lucide imports throughout host, audio settings, plugin settings, chain, and built-in add-on views.
- [x] Move primary, info, success, warning, error, border, and text colors to the lavender pastel palette.
- [x] Remove the remote Google Fonts CSS import.

### Window, chain, and plugin cards

- [x] Replace the canvas tint with a restrained lilac atmosphere and glass surfaces with blur, translucent fill, fine border, and soft shadow.
- [x] Apply the palette to the app shell, header, footer, chain panel, plugin cards, endpoint controls, and empty/loading surfaces through shared tokens and styles.
- [x] Keep device endpoints, processor order, engine state, preset actions, bypass, open/settings, drag reorder, rename, parameter editing, and removal available.
- [x] Style plugin state, chain endpoints, metadata, controls, and focus treatment consistently.
- [x] Review the mockup at desktop and compact widths; keep the signal chain scrollable and the library drawer within the window.

### Modals, drawers, panels, and controls

- [x] Remove Ant Design from the dependency tree and replace its application usage with the local `src/ui` component kit.
- [x] Apply translucent lavender surfaces and shared border/shadow treatment to custom modals, drawers, popovers, dropdowns, and select/picker panels.
- [x] Apply the shared look to inputs, segmented controls, tabs, switches, buttons, tooltips, and focus rings.
- [x] Let built-in processor panels inherit the new font, tokens, modal surfaces, and shared Phosphor icon set.
- [x] Apply the shared modal/drawer/panel treatment used by plugin library, details/settings, audio/app settings, presets, parameters, and add-on dialogs.
- [x] Update add-on visual-stage surfaces and audio knobs that still carried the old charcoal/slate treatment.

### Copy and polish

- [x] Replace the first mockup with a more finished signal-chain view and settings overlay, using restrained glass surfaces, concise labels, and custom line icons.
- [x] Respect reduced-motion preferences in shared animation styling.
- [x] Keep plugin names and localized labels in existing controls, with ellipsis/wrapping already used for long values.
- [x] Add pastel lavender semantic colors in both light and dark themes and preserve active, bypassed, loading, and crashed state colors.

### Verification

- [x] Run the production frontend build/typecheck after visual changes.
- [x] Review the static mockup at desktop and compact sizes.
- [x] Update this checklist with final outcomes.

## Final verification

- `pnpm build` passed after Ant Design removal (TypeScript and Vite production build).
- `git diff --check` passed; Git only reported its existing LF-to-CRLF normalization notice for the package files.
- Ant Design is absent from `package.json`, the lockfile, `src`, and `addons`; no `.ant-*` CSS selectors remain.
- The custom font is present in `dist/fonts` and no Lucide imports remain in `src`, `addons`, or `package.json`.
- The mockup now presents the main chain behind a General settings overlay. It remains a static visual reference; the running Tauri app was not screenshot-tested.

## Notes

- Existing local edits in `ChainToolbar.tsx`, `PluginChain.tsx`, and `Layout.tsx` were retained.
- The mockup uses sample plugin/device values and is a static HTML visual reference, not an audio backend surface.
