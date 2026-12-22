import React from 'react';
import { useThemeStore } from './host';

interface VisualStageContainerProps {
  title?: string;
  badge?: React.ReactNode;
  height?: number | string;
  children: React.ReactNode;
  className?: string;
  controls?: React.ReactNode;
}

export const VisualStageContainer: React.FC<VisualStageContainerProps> = ({
  title,
  badge,
  height = 180,
  children,
  className = '',
  controls,
}) => {
  const isDark = useThemeStore((s) => s.theme === 'dark');

  return (
    <div
      className={`rh-visual-stage relative rounded-xl overflow-hidden flex flex-col border ${className}`}
      style={{
        height,
        background: isDark
          ? 'linear-gradient(145deg, rgba(56, 43, 69, 0.78), rgba(31, 25, 40, 0.88))'
          : 'linear-gradient(145deg, rgba(255, 253, 255, 0.88), rgba(239, 232, 249, 0.78))',
        borderColor: isDark ? 'rgba(207, 186, 255, 0.16)' : 'rgba(146, 119, 201, 0.18)',
        boxShadow: isDark
          ? 'inset 0 1px 1px rgba(255, 255, 255, 0.07), 0 12px 30px rgba(7, 4, 13, 0.24)'
          : 'inset 0 1px 1px rgba(255, 255, 255, 0.9), 0 8px 22px rgba(78, 59, 113, 0.09)',
        backdropFilter: 'blur(16px) saturate(1.15)',
      }}
    >
      {/* Top Bar (Title & Mode Badges) */}
      {(title || badge || controls) && (
        <div
          className="flex items-center justify-between px-3.5 py-2 border-b select-none z-10"
          style={{
            borderColor: isDark ? 'rgba(207, 186, 255, .12)' : 'rgba(146, 119, 201, .14)',
            background: isDark ? 'rgba(233, 220, 255, .035)' : 'rgba(255, 255, 255, .4)',
          }}
        >
          <div className="flex items-center gap-2">
            {title && (
              <span
                  className={`text-[12px] font-semibold tracking-tight ${isDark ? 'text-white/80' : 'text-[#493e58]'}`}
              >
                {title}
              </span>
            )}
            {badge}
          </div>
          {controls && <div className="flex items-center gap-2">{controls}</div>}
        </div>
      )}

      {/* Main Visual Content */}
      <div className="relative flex-1 w-full h-full overflow-hidden">
        {/* Subtle Background Grid Lines */}
        <div
          className="absolute inset-0 pointer-events-none opacity-20"
          style={{
            backgroundImage: `
              linear-gradient(to right, ${isDark ? 'rgba(223, 208, 255, 0.07)' : 'rgba(118, 91, 158, 0.055)'} 1px, transparent 1px),
              linear-gradient(to bottom, ${isDark ? 'rgba(223, 208, 255, 0.07)' : 'rgba(118, 91, 158, 0.055)'} 1px, transparent 1px)
            `,
            backgroundSize: '24px 24px',
          }}
        />

        {children}
      </div>
    </div>
  );
};
export default VisualStageContainer;
