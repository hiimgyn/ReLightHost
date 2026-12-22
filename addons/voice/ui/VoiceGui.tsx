import { Modal } from '../../../src/ui';
import { Mic, Flame } from '../../../src/icons';
import type { PluginInstanceInfo } from '../../ui-common/host';
import { useTranslation } from '../../ui-common/host';
import { useThemeStore } from '../../ui-common/host';
import {
  AudioKnob,
  VisualStageContainer,
  PluginHeader,
  useParams,
  useMeters,
} from '../../ui-common';
import { BodePlotCanvas } from './BodePlotCanvas';

interface Props {
  plugin: PluginInstanceInfo;
  isOpen: boolean;
  onClose: () => void;
}

// Parameter IDs — must match addons/voice/src/lib.rs
const P_LOW     = 0;
const P_MID     = 1;
const P_HIGH    = 2;
const P_DRIVE   = 3;
const P_WIDTH   = 4;
const P_CEILING = 5;
const P_HPF     = 6; // 20 Hz (the minimum) = off
const P_DEESS   = 7; // 0 = off
const P_GATE    = 8; // −80 dB (the minimum) = off
const P_GATE_RANGE = 9;

const DEFAULTS = {
  [P_LOW]: 0, [P_MID]: 0, [P_HIGH]: 0, [P_DRIVE]: 0, [P_WIDTH]: 0, [P_CEILING]: 0, [P_HPF]: 20, [P_DEESS]: 0,
  [P_GATE]: -80, [P_GATE_RANGE]: 20,
};

export default function VoiceGui({ plugin, isOpen, onClose }: Props) {
  const { t } = useTranslation();
  const modalWidth = typeof window === 'undefined' ? 560 : 'clamp(520px, 52vw, 580px)';


  const { values, set, resetAll: handleResetAll } = useParams(plugin, isOpen, DEFAULTS);
  const low = values[P_LOW];
  const mid = values[P_MID];
  const high = values[P_HIGH];
  const drive = values[P_DRIVE];
  const width = values[P_WIDTH];
  const ceiling = values[P_CEILING];
  const hpf = values[P_HPF];
  const deess = values[P_DEESS];
  const gate = values[P_GATE];
  const gateRange = values[P_GATE_RANGE];
  // Block minima from the DSP: [limiter_gr_db, gate_gr_db]; empty until the first poll.
  const gateReductionDb = useMeters(plugin.instance_id, isOpen)[1] ?? 0;

  const isDark = useThemeStore((s) => s.theme === 'dark');

  return (
    <Modal
      open={isOpen}
      onCancel={onClose}
      footer={null}
      width={modalWidth}
      centered
      closable={false}
      styles={{
        body: {
          background: isDark
            ? 'linear-gradient(180deg, #131722 0%, #0b0d14 100%)'
            : 'linear-gradient(180deg, #ffffff 0%, #f5f7ff 100%)',
          border: isDark
            ? '1px solid rgba(255, 255, 255, 0.12)'
            : '1px solid rgba(0, 0, 0, 0.1)',
          boxShadow: isDark
            ? '0 24px 60px rgba(0, 0, 0, 0.75), inset 0 1px 0 rgba(255, 255, 255, 0.08)'
            : '0 20px 48px rgba(99, 102, 241, 0.08), 0 4px 12px rgba(0, 0, 0, 0.04)',
          borderRadius: 16,
          padding: '20px 22px 24px',
        },
      }}
    >
      <div className={`flex flex-col gap-4 ${isDark ? 'text-white' : 'text-slate-900'}`}>
        {/* Header */}
        <PluginHeader
          title={t('voice.title') || 'Voice Designer Pro'}
          subtitle={t('voice.subtitle')}
          badgeText={t('voice.badge')}
          badgeColor="#6366f1"
          onResetAll={handleResetAll}
          icon={<Mic size={18} className="text-indigo-400" />}
        />

        {/* Visual Stage: Interactive 3-Band Bode Plot */}
        <VisualStageContainer
          height={185}
          title={t('voice.responseTitle')}
          badge={
            <div className="flex items-center gap-2">
              <span className="text-[10px] font-mono text-cyan-400 bg-cyan-500/10 px-1.5 py-0.5 rounded border border-cyan-500/20">
                Low: {low >= 0 ? '+' : ''}{low.toFixed(1)}dB
              </span>
              <span className="text-[10px] font-mono text-amber-400 bg-amber-500/10 px-1.5 py-0.5 rounded border border-amber-500/20">
                Mid: {mid >= 0 ? '+' : ''}{mid.toFixed(1)}dB
              </span>
              <span className="text-[10px] font-mono text-purple-400 bg-purple-500/10 px-1.5 py-0.5 rounded border border-purple-500/20">
                Air: {high >= 0 ? '+' : ''}{high.toFixed(1)}dB
              </span>
            </div>
          }
        >
          <BodePlotCanvas
            lowGain={low}
            midGain={mid}
            highGain={high}
            highPass={hpf}
            onLowGainChange={(v) => {
              set(P_LOW, v);
            }}
            onMidGainChange={(v) => {
              set(P_MID, v);
            }}
            onHighGainChange={(v) => {
              set(P_HIGH, v);
            }}
            accentColor="#6366f1"
          />
        </VisualStageContainer>

        {/* Section 1: 3-Band EQ Tone Controls */}
        <div
          className={`border rounded-xl p-3 ${
            isDark ? 'bg-white/[0.03] border-white/5' : 'bg-slate-50 border-slate-200/80'
          }`}
        >
          <div className="flex items-center gap-1.5 mb-2.5 px-1">
            <span
              className={`text-[11px] font-bold tracking-wider uppercase ${
                isDark ? 'text-indigo-400' : 'text-indigo-600'
              }`}
            >
              {t('voice.tonalHeader')}
            </span>
          </div>
          <div className="flex items-center justify-around">
            <AudioKnob
              label={t('voice.highPass')}
              value={hpf}
              defaultValue={20}
              min={20}
              max={200}
              step={1}
              unit={hpf <= 20 ? '' : 'Hz'}
              size="md"
              color="#94a3b8"
              format={(v) => (v <= 20 ? t('voice.off') : Math.round(v).toString())}
              onChange={(v) => {
                set(P_HPF, v);
              }}
            />

            <AudioKnob
              label={t('voice.low') || 'Bass (200Hz)'}
              value={low}
              defaultValue={0}
              min={-12}
              max={12}
              step={0.5}
              bipolar
              unit="dB"
              size="md"
              color="#38bdf8"
              format={(v) => `${v >= 0 ? '+' : ''}${v.toFixed(1)}`}
              onChange={(v) => {
                set(P_LOW, v);
              }}
            />

            <AudioKnob
              label={t('voice.mid') || 'Presence (2kHz)'}
              value={mid}
              defaultValue={0}
              min={-12}
              max={12}
              step={0.5}
              bipolar
              unit="dB"
              size="md"
              color="#f59e0b"
              format={(v) => `${v >= 0 ? '+' : ''}${v.toFixed(1)}`}
              onChange={(v) => {
                set(P_MID, v);
              }}
            />

            <AudioKnob
              label={t('voice.high') || 'Air (8kHz)'}
              value={high}
              defaultValue={0}
              min={-12}
              max={12}
              step={0.5}
              bipolar
              unit="dB"
              size="md"
              color="#a855f7"
              format={(v) => `${v >= 0 ? '+' : ''}${v.toFixed(1)}`}
              onChange={(v) => {
                set(P_HIGH, v);
              }}
            />

            <AudioKnob
              label={t('voice.deEss')}
              value={deess}
              defaultValue={0}
              min={0}
              max={1}
              step={0.01}
              unit={deess <= 0 ? '' : '%'}
              size="md"
              color="#ec4899"
              format={(v) => (v <= 0 ? t('voice.off') : Math.round(v * 100).toString())}
              onChange={(v) => {
                set(P_DEESS, v);
              }}
            />
          </div>
        </div>

        {/* Section 2: Character, Space & Limiter */}
        <div
          className={`border rounded-xl p-3 ${
            isDark ? 'bg-white/[0.02] border-white/5' : 'bg-slate-50/80 border-slate-200/80'
          }`}
        >
          <div className="flex items-center justify-between mb-2.5 px-1">
            <span
              className={`text-[11px] font-bold tracking-wider uppercase ${
                isDark ? 'text-white/60' : 'text-slate-600'
              }`}
            >
              {t('voice.warmthHeader')}
            </span>
            {gate > -80 && (
              <span className={`text-[10px] font-mono ${gateReductionDb > 0.5 ? 'text-emerald-400' : isDark ? 'text-white/30' : 'text-slate-400'}`}>
                {t('voice.gate')} −{gateReductionDb.toFixed(1)} dB
              </span>
            )}
            {drive > 0.05 && (
              <span className="flex items-center gap-1 text-[10px] text-amber-400 font-mono">
                <Flame size={10} className="fill-amber-400 text-amber-400" />
                {t('voice.saturationActive')}
              </span>
            )}
          </div>
          <div className="flex items-center justify-around">
            <AudioKnob
              label={t('voice.gate')}
              value={gate}
              defaultValue={-80}
              min={-80}
              max={0}
              step={1}
              unit={gate <= -80 ? '' : 'dB'}
              size="md"
              color="#22c55e"
              format={(v) => (v <= -80 ? t('voice.off') : Math.round(v).toString())}
              onChange={(v) => {
                set(P_GATE, v);
              }}
            />

            <AudioKnob
              label={t('voice.gateRange')}
              value={gateRange}
              defaultValue={20}
              min={0}
              max={40}
              step={1}
              unit="dB"
              size="md"
              color="#14b8a6"
              format={(v) => Math.round(v).toString()}
              onChange={(v) => {
                set(P_GATE_RANGE, v);
              }}
            />

            <AudioKnob
              label={t('voice.drive') || 'Warmth'}
              value={drive}
              defaultValue={0}
              min={0}
              max={1}
              step={0.01}
              unit="%"
              size="md"
              color="#ef4444"
              format={(v) => Math.round(v * 100).toString()}
              onChange={(v) => {
                set(P_DRIVE, v);
              }}
            />

            <AudioKnob
              label={t('voice.width') || 'Stereo Width'}
              value={width}
              defaultValue={0}
              min={0}
              max={1}
              step={0.01}
              unit="%"
              size="md"
              color="#10b981"
              format={(v) => Math.round(v * 100).toString()}
              onChange={(v) => {
                set(P_WIDTH, v);
              }}
            />

            <AudioKnob
              label={t('voice.ceiling') || 'Limiter Ceiling'}
              value={ceiling}
              defaultValue={0}
              min={-12}
              max={0}
              step={0.5}
              unit="dB"
              size="md"
              color="#f43f5e"
              format={(v) => `${v >= 0 ? '' : ''}${v.toFixed(1)}`}
              onChange={(v) => {
                set(P_CEILING, v);
              }}
            />
          </div>
        </div>

        {/* Footer */}
        <div className="flex justify-end pt-1">
          <button
            onClick={onClose}
            className={`px-4 py-1.5 text-xs font-semibold rounded-lg transition-colors cursor-pointer border ${
              isDark
                ? 'text-white/80 hover:text-white bg-white/5 hover:bg-white/10 border-white/10'
                : 'text-slate-700 hover:text-slate-900 bg-slate-100 hover:bg-slate-200 border-slate-300'
            }`}
          >
            {t('common.close') || 'Close'}
          </button>
        </div>
      </div>
    </Modal>
  );
}
