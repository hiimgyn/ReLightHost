import { Modal, Input, Slider, Switch, Typography, Empty, Spin, Pagination, Tooltip } from '../../ui';
import { RotateCcw, Search } from '../../icons';
import { useEffect, useMemo, useState } from 'react';
import type { PluginInstanceInfo, PluginParameter } from '../../lib/types';
import * as tauri from '../../lib/tauri';
import { useTranslation } from '../../i18n';

const { Text } = Typography;

// Some plugins declare thousands of parameters: one page of sliders is
// rendered at a time; paging and the search box reach the rest.
const PAGE_SIZE = 50;

interface PluginParametersModalProps {
  plugin: PluginInstanceInfo;
  open: boolean;
  onClose: () => void;
}

/** The plugin's own text for the value (with its unit), or the raw number if it gives none. */
function displayValue(p: PluginParameter): string {
  if (!p.text) return p.value.toFixed(3);
  return p.unit && !p.text.endsWith(p.unit) ? `${p.text} ${p.unit}` : p.text;
}

/** Generic parameter list for a VST3 / VST2 / CLAP plugin (values in the plugin's own range). */
export default function PluginParametersModal({ plugin, open, onClose }: PluginParametersModalProps) {
  const { t } = useTranslation();
  const [params, setParams] = useState<PluginParameter[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [query, setQuery] = useState('');
  const [page, setPage] = useState(1);

  // Read on every open: the plugin's own editor changes values too.
  useEffect(() => {
    if (!open) return;
    let stale = false;
    setParams(null);
    setError(null);
    tauri.getPluginParameters(plugin.instance_id).then(
      (list) => { if (!stale) setParams(list); },
      (err) => { if (!stale) setError(String(err)); },
    );
    return () => { stale = true; };
  }, [open, plugin.instance_id]);

  const matches = useMemo(() => {
    const q = query.trim().toLowerCase();
    return (params ?? []).filter((p) => !q || p.name.toLowerCase().includes(q));
  }, [params, query]);
  const lastPage = Math.max(1, Math.ceil(matches.length / PAGE_SIZE));
  const shownPage = Math.min(page, lastPage);

  // One round trip per move: the set call answers with the plugin's text
  // for the new value. A reply for a value the slider has since left is dropped.
  const setValue = (id: number, value: number) => {
    setParams((prev) => prev && prev.map((p) => (p.id === id ? { ...p, value } : p)));
    tauri.setPluginParameterText(plugin.instance_id, id, value).then(
      (text) => setParams((prev) => prev && prev.map((p) => (p.id === id && p.value === value ? { ...p, text } : p))),
      (err) => setError(String(err)),
    );
  };

  return (
    <Modal open={open} onCancel={onClose} footer={null} title={`${plugin.name} · ${t('card.parameters')}`} width={520} destroyOnHidden>
      <Input
        allowClear
        prefix={<Search size={14} />}
        placeholder={t('card.parametersSearch')}
        value={query}
        onChange={(e: React.ChangeEvent<HTMLInputElement>) => { setQuery(e.target.value); setPage(1); }}
        style={{ marginBottom: 12 }}
      />
      {error && <Text type="danger" style={{ display: 'block', marginBottom: 8 }}>{error}</Text>}
      {params === null && !error ? (
        <div style={{ textAlign: 'center', padding: 24 }}><Spin /></div>
      ) : matches.length === 0 ? (
        <Empty image={Empty.PRESENTED_IMAGE_SIMPLE} description={t('card.parametersNone')} />
      ) : (
        <>
          <div style={{ maxHeight: 'calc(100vh - 360px)', overflowY: 'auto', paddingRight: 8 }}>
            {matches.slice((shownPage - 1) * PAGE_SIZE, shownPage * PAGE_SIZE).map((p) => {
              const range = p.max - p.min;
              const steps = p.steps ?? 0;
              return (
                <div key={p.id} style={{ marginBottom: 6 }}>
                  <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
                    <Text style={{ fontSize: 12.5, flex: 1, minWidth: 0 }} ellipsis>{p.name || `#${p.id}`}</Text>
                    <Text type="secondary" style={{ fontSize: 12, fontFamily: 'JetBrains Mono, monospace', whiteSpace: 'nowrap' }}>
                      {displayValue(p)}
                    </Text>
                    {steps === 1 && (
                      <Switch size="small" checked={p.value > p.min + range / 2} onChange={(on) => setValue(p.id, on ? p.max : p.min)} />
                    )}
                    <Tooltip title={t('common.resetToDefault')}>
                      <RotateCcw
                        size={12}
                        role="button"
                        aria-label={t('common.resetToDefault')}
                        style={{ flexShrink: 0, cursor: p.value === p.default ? 'default' : 'pointer', opacity: p.value === p.default ? 0.3 : 0.8 }}
                        onClick={() => { if (p.value !== p.default) setValue(p.id, p.default); }}
                      />
                    </Tooltip>
                  </div>
                  {steps !== 1 && (
                    <Slider
                      min={p.min}
                      max={p.max}
                      step={(steps > 0 ? range / steps : range / 1000) || 0.001}
                      value={p.value}
                      disabled={range <= 0}
                      onChange={(v) => setValue(p.id, v)}
                      tooltip={{ open: false }}
                      style={{ margin: '2px 6px 8px' }}
                    />
                  )}
                </div>
              );
            })}
          </div>
          {matches.length > PAGE_SIZE && (
            <Pagination
              size="small"
              current={shownPage}
              pageSize={PAGE_SIZE}
              total={matches.length}
              showSizeChanger={false}
              onChange={setPage}
              style={{ marginTop: 10, justifyContent: 'center' }}
            />
          )}
        </>
      )}
    </Modal>
  );
}
