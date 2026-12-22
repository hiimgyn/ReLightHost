import { usePluginStore } from '../../stores/pluginStore';
import { useTranslation } from '../../i18n';

// Fixed pseudo-random sky, so it does not reshuffle on every render.
const STARS = Array.from({ length: 46 }, (_, i) => {
  const r = (n: number) => (Math.sin((i + 1) * n) * 43758.5453) % 1;
  const f = (n: number) => Math.abs(r(n));
  return { left: `${f(12.9898) * 100}%`, top: `${f(78.233) * 68}%`, size: 1 + f(37.719) * 2.2, delay: `${-f(4.581) * 6}s`, duration: `${2.4 + f(9.173) * 3.6}s` };
});
const SKYLINE = Array.from({ length: 64 }, (_, i) => ({
  height: `${18 + Math.abs(Math.sin(i * 0.55) * Math.sin(i * 0.17 + 1)) * 82}%`,
  delay: `${-(Math.abs(Math.sin(i * 7.13)) * 2.4)}s`,
  duration: `${1.6 + Math.abs(Math.sin(i * 3.31)) * 1.8}s`,
}));

/** Full moon: a pearl disc with soft grey seas, a few shallow craters, fine grain and gentle limb shading. */
function Moon() {
  const craters = [[131, 60, 9], [80, 122, 6.5], [142, 131, 5], [60, 72, 4], [108, 152, 3.5], [153, 95, 3], [97, 42, 2.8], [47, 110, 2.4]];
  return (
    <div className="rh-moon">
      <svg viewBox="0 0 200 200">
        <defs>
          <radialGradient id="rh-moon-base" cx="42%" cy="36%" r="72%"><stop offset="0" stopColor="#ffffff" /><stop offset=".5" stopColor="#f7f3e6" /><stop offset="1" stopColor="#e3dcc8" /></radialGradient>
          <radialGradient id="rh-moon-limb" cx="44%" cy="40%" r="62%"><stop offset=".7" stopColor="#8f86b8" stopOpacity="0" /><stop offset="1" stopColor="#8f86b8" stopOpacity=".38" /></radialGradient>
          <radialGradient id="rh-crater"><stop offset="0" stopColor="#bdb6c6" stopOpacity=".5" /><stop offset=".72" stopColor="#cfc9d2" stopOpacity=".3" /><stop offset=".9" stopColor="#ffffff" stopOpacity=".75" /><stop offset="1" stopColor="#ffffff" stopOpacity="0" /></radialGradient>
          <filter id="rh-moon-grain"><feTurbulence type="fractalNoise" baseFrequency="1.1" numOctaves="2" seed="7" /><feColorMatrix values="0 0 0 0 .5  0 0 0 0 .47  0 0 0 0 .56  1.1 0 0 0 -.46" /></filter>
          <filter id="rh-moon-soft" x="-20%" y="-20%" width="140%" height="140%"><feGaussianBlur stdDeviation="5" /></filter>
        </defs>
        <rect width="200" height="200" fill="url(#rh-moon-base)" />
        <g fill="#aaa4be" opacity=".4" filter="url(#rh-moon-soft)">
          <path d="M54 50c18-14 44-10 52 6s-6 30-26 34-38-8-38-22 4-12 12-18z" />
          <path d="M112 84c16-6 38 2 42 18s-10 28-28 28-30-12-28-26 4-16 14-20z" />
          <path d="M60 124c12-6 28 0 30 12s-10 22-24 20-18-12-16-20 4-9 10-12z" />
          <ellipse cx="150" cy="56" rx="15" ry="10" />
        </g>
        <rect width="200" height="200" filter="url(#rh-moon-grain)" />
        {craters.map(([cx, cy, r], i) => <circle key={i} cx={cx} cy={cy} r={r} fill="url(#rh-crater)" />)}
        <rect width="200" height="200" fill="url(#rh-moon-limb)" />
      </svg>
    </div>
  );
}

/** Sun: a glowing core inside two crowns of soft light beams that turn slowly against each other. */
function Sun() {
  return (
    <div className="rh-sun">
      <i className="rh-sun-rays" />
      <i className="rh-sun-rays rh-sun-rays--fine" />
      <i className="rh-sun-core" />
      <i className="rh-sun-flare" /><i className="rh-sun-flare rh-sun-flare--small" />
    </div>
  );
}

/** Boot screen: a sky with drifting clouds over a skyline of level meters. Dark theme: moon and stars; light theme: sun on blue. */
export default function LoadingScreen() {
  const { pluginChain, restoreTargetCount, restoreProgressCount, isChainInitializing } = usePluginStore();
  const { t } = useTranslation();

  const target = restoreTargetCount ?? 0;
  // See Header.tsx's restoredCount comment: pluginChain.length alone stays
  // at 0 for the whole restore, so it's combined with the live per-plugin
  // backend event count instead.
  const restored = restoreTargetCount == null
    ? pluginChain.length
    : Math.min(Math.max(pluginChain.length, restoreProgressCount), restoreTargetCount);
  const statusLine = isChainInitializing ? t('app.restoringSession') : t('app.startingEngine');
  const progressLine = target > 0 ? t('app.loadingPlugins', { count: restored, total: target }) : t('app.preparingGraph');

  return (
    <div className="rh-loading-screen" aria-live="polite" aria-busy="true">
      <div className="rh-sky" aria-hidden="true">
        {STARS.map((s, i) => (
          <i key={i} className="rh-star" style={{ left: s.left, top: s.top, width: s.size, height: s.size, animationDelay: s.delay, animationDuration: s.duration }} />
        ))}
        <i className="rh-shooting-star" />
        <i className="rh-shooting-star rh-shooting-star--late" />
        {/* Displaces the cloud puffs' edges so they read as vapour, not as circles. */}
        <svg width="0" height="0" style={{ position: 'absolute' }}>
          <filter id="rh-fluff" x="-25%" y="-35%" width="150%" height="170%">
            <feTurbulence type="fractalNoise" baseFrequency=".011 .019" numOctaves="4" seed="11" />
            <feDisplacementMap in="SourceGraphic" scale="46" />
            <feGaussianBlur stdDeviation="5" />
          </filter>
        </svg>
        <Moon />
        <Sun />
        <div className="rh-cloud rh-cloud--far" style={{ top: '14%', animationDuration: '150s', animationDelay: '-40s' }} />
        <div className="rh-cloud rh-cloud--far rh-cloud--flip" style={{ top: '34%', animationDuration: '180s', animationDelay: '-125s' }} />
        <div className="rh-cloud" style={{ top: '20%', animationDuration: '95s', animationDelay: '-62s' }} />
        <div className="rh-cloud rh-cloud--flip" style={{ top: '40%', animationDuration: '110s', animationDelay: '-20s' }} />
        <div className="rh-cloud rh-cloud--near" style={{ top: '4%', animationDuration: '70s', animationDelay: '-12s' }} />
        <div className="rh-cloud rh-cloud--near rh-cloud--flip" style={{ top: '48%', animationDuration: '80s', animationDelay: '-50s' }} />
        <div className="rh-skyline">
          {SKYLINE.map((b, i) => <i key={i} style={{ height: b.height, animationDelay: b.delay, animationDuration: b.duration }} />)}
        </div>
      </div>

      <div className="rh-loading-card">
        <div className="rh-loading-brand">
          <img className="rh-loading-logo" src="/logo.png" alt="" />
          <div className="rh-loading-title">ReLight<span>Host</span></div>
        </div>
        <div className="rh-loading-status">
          <div className="rh-loading-line">{statusLine}…</div>
          <div className="rh-loading-sub">{progressLine}</div>
        </div>
        <div
          className={`rh-loading-progress${target > 0 ? '' : ' is-indeterminate'}`}
          role="progressbar"
          aria-valuemin={0}
          aria-valuemax={target || undefined}
          aria-valuenow={target > 0 ? restored : undefined}
        >
          <i style={target > 0 ? { transform: `scaleX(${Math.max(0.04, restored / target)})` } : undefined} />
        </div>
      </div>
    </div>
  );
}
