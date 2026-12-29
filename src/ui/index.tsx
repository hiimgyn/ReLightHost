import React, { Children, cloneElement, createContext, isValidElement, useContext, useEffect, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore } from 'react';
import { createPortal } from 'react-dom';
import { getThemeTokens } from '../theme';
import { AlertTriangle, CheckCircle2, Info, Sparkles, Trash2, X } from '../icons';
import { getTranslation } from '../i18n';
import { useLocaleStore } from '../stores/localeStore';
import { useThemeStore } from '../stores/themeStore';

/** Default labels of the kit's own buttons, in the app's current language. */
const tr = (key: string) => getTranslation(useLocaleStore.getState().locale, key);

export interface GlobalToken { [key: string]: any }
export type MessageInstance = { success: (content: React.ReactNode, duration?: number) => void; error: (content: React.ReactNode, duration?: number) => void; info: (content: React.ReactNode, duration?: number) => void; warning: (content: React.ReactNode, duration?: number) => void };
export type InputRef = HTMLInputElement;
export type MenuProps = { items?: any[] };

const ThemeContext = createContext({ token: getThemeTokens(false) as GlobalToken });
export const theme = { useToken: () => useContext(ThemeContext) };
const AppContext = createContext<any>(null);
const FormContext = createContext<any>(null);

type Toast = { key: string; kind: string; title?: React.ReactNode; content?: React.ReactNode; description?: React.ReactNode; actions?: React.ReactNode; duration?: number };
// Held here, not in ToastHost: a toast published before the host mounts (startup warnings) must still show.
let toastItems: Toast[] = [];
const toastListeners = new Set<() => void>();
const subscribeToasts = (listener: () => void) => { toastListeners.add(listener); return () => { toastListeners.delete(listener); }; };
const publishToast = (entry: Toast | { key: string }) => {
  if (entry.key === '*') toastItems = [];
  else {
    toastItems = toastItems.filter((item) => item.key !== entry.key);
    if ('kind' in entry) toastItems = toastItems.concat(entry).slice(-5);
  }
  toastListeners.forEach((listener) => listener());
};
let toastCounter = 0;
const makeMessage = (): MessageInstance => ({
  success: (content, duration) => publishToast({ key: `message-${++toastCounter}`, kind: 'success', content, duration }),
  error: (content, duration) => publishToast({ key: `message-${++toastCounter}`, kind: 'error', content, duration }),
  info: (content, duration) => publishToast({ key: `message-${++toastCounter}`, kind: 'info', content, duration }),
  warning: (content, duration) => publishToast({ key: `message-${++toastCounter}`, kind: 'warning', content, duration }),
});
const makeNotification = () => ({
  open: (options: any) => publishToast({ key: options.key ?? `notice-${++toastCounter}`, kind: 'notice', ...options }),
  warning: (options: any) => publishToast({ key: options.key ?? `notice-${++toastCounter}`, kind: 'warning', ...options }),
  error: (options: any) => publishToast({ key: options.key ?? `notice-${++toastCounter}`, kind: 'error', ...options }),
  destroy: (key?: string) => publishToast({ key: key ?? '*' }),
});

const TOAST_ICON: Record<string, React.ReactNode> = { success: <CheckCircle2 size={18} weight="fill" />, error: <AlertTriangle size={18} weight="fill" />, warning: <AlertTriangle size={18} weight="fill" />, info: <Info size={18} weight="fill" />, notice: <Sparkles size={18} weight="fill" /> };
/** One toast. Its countdown is the CSS animation of the timer bar: hovering pauses it, its end dismisses the toast. */
function ToastCard({ item, snack }: { item: Toast; snack?: boolean }) {
  const close = () => publishToast({ key: item.key });
  return <div className={`${snack ? 'ui-snack' : 'ui-toast'} ui-toast-${item.kind}`} role={item.kind === 'error' || item.kind === 'warning' ? 'alert' : 'status'}>
    <span className="ui-toast-mark" aria-hidden="true">{TOAST_ICON[item.kind] ?? TOAST_ICON.info}</span>
    <div className="ui-toast-copy">{item.title && <strong>{item.title}</strong>}{item.content && <div>{item.content}</div>}{item.description && <div className="ui-toast-description">{item.description}</div>}{item.actions && <div className="ui-toast-actions">{item.actions}</div>}</div>
    {!snack && <button className="ui-toast-close" onClick={close} aria-label={tr('common.close')}><X size={13} weight="bold" /></button>}
    {item.duration !== 0 && <i className="ui-toast-timer" style={{ animationDuration: `${Math.max(1.8, item.duration ?? 4)}s` }} onAnimationEnd={close} />}
  </div>;
}
function ToastHost() {
  const items = useSyncExternalStore(subscribeToasts, () => toastItems);
  if (!items.length || typeof document === 'undefined') return null;
  // Short feedback ("Saved", "Engine started") is a pill at the bottom; notices with a title or actions are cards at the top right.
  const isSnack = (item: Toast) => !item.title && !item.actions && !item.description;
  return createPortal(<>
    <div className="ui-toast-stack">{items.filter((item) => !isSnack(item)).map((item) => <ToastCard key={item.key} item={item} />)}</div>
    <div className="ui-snack-stack">{items.filter(isSnack).slice(-3).map((item) => <ToastCard key={item.key} item={item} snack />)}</div>
  </>, document.body);
}

// Escape closes the topmost open overlay only (modal, drawer, menu).
const overlays: { close: () => void }[] = [];
if (typeof window !== 'undefined') window.addEventListener('keydown', (e) => { if (e.key === 'Escape' && !e.defaultPrevented) overlays[overlays.length - 1]?.close(); });
function useOverlay(open: boolean, close?: () => void) {
  const latest = useRef(close);
  latest.current = close;
  useEffect(() => {
    if (!open) return;
    const entry = { close: () => latest.current?.() };
    overlays.push(entry);
    return () => { overlays.splice(overlays.indexOf(entry), 1); };
  }, [open]);
}

/** A menu/popover panel in a portal, placed next to `anchor`: never clipped by a card or a scrolling modal body. */
function Floating({ anchor, onClose, className = '', placement = 'bottom', matchWidth, children }: { anchor: React.RefObject<HTMLElement | null>; onClose: () => void; className?: string; placement?: string; matchWidth?: boolean; children: React.ReactNode }) {
  const panel = useRef<HTMLDivElement>(null);
  const [pos, setPos] = useState<React.CSSProperties>({ visibility: 'hidden' });
  useOverlay(true, onClose);
  useLayoutEffect(() => {
    const place = () => {
      const a = anchor.current?.getBoundingClientRect();
      const el = panel.current;
      if (!a || !el) return;
      const gap = 6, edge = 8;
      const below = window.innerHeight - a.bottom - gap - edge;
      const above = a.top - gap - edge;
      const up = below < Math.min(el.scrollHeight, 220) && above > below;
      const width = Math.max(el.offsetWidth, matchWidth ? a.width : 0);
      const left = placement.endsWith('Left') ? a.left : a.right - width;
      setPos({
        ...(up ? { bottom: window.innerHeight - a.top + gap } : { top: a.bottom + gap }),
        left: Math.max(edge, Math.min(left, window.innerWidth - width - edge)),
        minWidth: matchWidth ? a.width : undefined,
        maxHeight: Math.max(120, Math.min(420, up ? above : below)),
      });
    };
    place();
    window.addEventListener('resize', place);
    window.addEventListener('scroll', place, true);
    return () => { window.removeEventListener('resize', place); window.removeEventListener('scroll', place, true); };
  }, [anchor, placement, matchWidth]);
  return createPortal(<><button type="button" className="ui-float-dismiss" tabIndex={-1} aria-label={tr('common.close')} onClick={onClose} /><div ref={panel} className={`ui-float ${className}`} style={pos}>{children}</div></>, document.body);
}

function ConfigProvider({ children }: any) {
  const isDark = document.documentElement.classList.contains('dark');
  const background = useThemeStore((s) => s.backgrounds[isDark ? 'dark' : 'light']);
  const accent = useThemeStore((s) => s.accent);
  const value = useMemo(() => ({ token: getThemeTokens(isDark, background, accent) as GlobalToken }), [isDark, background, accent]);
  const [version, setVersion] = useState(0);
  useEffect(() => {
    const observer = new MutationObserver(() => setVersion((v) => v + 1));
    observer.observe(document.documentElement, { attributes: true, attributeFilter: ['class'] });
    return () => observer.disconnect();
  }, []);
  void version;
  const [confirm, setConfirm] = useState<any>(null);
  const appValue = useMemo(() => ({ message: sharedMessage, notification: sharedNotification, modal: { confirm: setConfirm } }), []);
  const closeConfirm = () => { setConfirm(null); confirm?.onCancel?.(); };
  return <ThemeContext.Provider value={value}><AppContext.Provider value={appValue}>
    {children}<ToastHost />
    {confirm && (() => {
      const danger = confirm.okType === 'danger' || confirm.okButtonProps?.danger;
      // A question, not a form: no header bar; icon, title and the two answers.
      return <Modal open zIndex={1600} width={380} closable={false} className={`ui-confirm${danger ? ' is-danger' : ''}`} onCancel={closeConfirm} footer={null}>
        <span className="ui-confirm-mark" aria-hidden="true">{danger ? <Trash2 size={24} weight="fill" /> : <Info size={24} weight="fill" />}</span>
        <div className="ui-confirm-title">{confirm.title}</div>
        {confirm.content && <div className="ui-confirm-text">{confirm.content}</div>}
        <div className="ui-confirm-actions">
          <Button onClick={closeConfirm}>{confirm.cancelText ?? tr('common.cancel')}</Button>
          <Button type="primary" autoFocus danger={danger} onClick={() => { setConfirm(null); void confirm.onOk?.(); }}>{confirm.okText ?? tr('common.confirm')}</Button>
        </div>
      </Modal>;
    })()}
  </AppContext.Provider></ThemeContext.Provider>;
}
const App = { useApp: () => useContext(AppContext) };
export { App, ConfigProvider };

type ButtonProps = Omit<React.ButtonHTMLAttributes<HTMLButtonElement>, 'type'> & { children?: React.ReactNode; type?: 'primary' | 'default' | 'dashed' | 'text' | 'link'; size?: 'small' | 'middle' | 'large'; icon?: React.ReactNode; loading?: boolean; danger?: boolean; block?: boolean; htmlType?: 'button' | 'submit' | 'reset' };
function ButtonBase({ children, type = 'default', size = 'middle', icon, loading, disabled, danger, className = '', block, htmlType, onClick, ...props }: ButtonProps) {
  return <button {...props} type={htmlType ?? 'button'} onClick={onClick} disabled={disabled || loading} className={`ui-button ui-button-${type} ui-button-${size}${danger ? ' ui-button-danger' : ''}${block ? ' ui-button-block' : ''} ${className}`.trim()}>
    {loading ? <span className="ui-spinner" /> : icon && <span className="ui-button-icon">{icon}</span>}{children}
  </button>;
}
const Button: React.FC<ButtonProps> = ButtonBase;

function SpaceBase({ children, size = 8, direction, orientation, align = 'center', wrap = false, className = '', style, split }: any) {
  const vertical = direction === 'vertical' || orientation === 'vertical';
  const gap = typeof size === 'number' ? `${size}px` : Array.isArray(size) ? `${size[1]}px ${size[0]}px` : size;
  const items = Children.toArray(children);
  return <span className={`ui-space${vertical ? ' ui-space-vertical' : ''} ${className}`} style={{ display: 'inline-flex', flexDirection: vertical ? 'column' : 'row', alignItems: vertical ? undefined : align === 'start' ? 'flex-start' : align === 'end' ? 'flex-end' : align, gap, flexWrap: wrap ? 'wrap' : undefined, ...style }}>{items.map((child, index) => <React.Fragment key={index}>{index > 0 && split}{child}</React.Fragment>)}</span>;
}
const Space: any = SpaceBase;
Space.Compact = ({ children, className = '', style }: any) => <span className={`ui-space-compact ${className}`} style={style}>{children}</span>;

function Tooltip({ children, title, ...triggerProps }: any) {
  if (isValidElement(children)) return cloneElement(children as any, { ...triggerProps, title: (children.props as any).title ?? (typeof title === 'string' ? title : undefined) });
  return <span {...triggerProps} title={typeof title === 'string' ? title : undefined}>{children}</span>;
}

function Text({ children, strong, type, code, ellipsis, className = '', style, ...props }: any) {
  const Tag = code ? 'code' : strong ? 'strong' : 'span';
  const tone = type ? ` ui-text-${type}` : '';
  const clamp = ellipsis ? { overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap', display: 'inline-block', maxWidth: '100%' } : {};
  return <Tag {...props} className={`ui-text${tone}${className ? ` ${className}` : ''}`} style={{ ...clamp, ...style }}>{children}</Tag>;
}
function Title({ children, level = 1, className = '', ...props }: any) { const Tag = `h${Math.max(1, Math.min(6, level))}` as any; return <Tag {...props} className={`ui-title ${className}`}>{children}</Tag>; }
function Paragraph({ children, type, className = '', ...props }: any) { return <p {...props} className={`ui-paragraph${type ? ` ui-text-${type}` : ''} ${className}`}>{children}</p>; }
function Link({ children, ...props }: any) { return <a {...props}>{children}</a>; }
export const Typography = { Text, Title, Paragraph, Link };

type InputProps = Omit<React.InputHTMLAttributes<HTMLInputElement>, 'size' | 'prefix'> & { allowClear?: boolean; size?: 'small' | 'middle' | 'large'; status?: string; prefix?: React.ReactNode; suffix?: React.ReactNode; className?: string; onPressEnter?: () => void };
function InputBase({ size, status, prefix, suffix, className = '', style, onPressEnter, onKeyDown, allowClear, ...props }: InputProps) {
  return <span className={`ui-input-wrap${size ? ` ui-input-${size}` : ''}${status ? ` ui-input-${status}` : ''} ${className}`} style={style}>
    {prefix && <span className="ui-input-prefix">{prefix}</span>}<input {...props} style={{ fontSize: style?.fontSize, fontWeight: style?.fontWeight, fontFamily: style?.fontFamily, color: style?.color, textAlign: style?.textAlign }} onKeyDown={(event) => { onKeyDown?.(event); if (event.key === 'Enter' && !event.defaultPrevented) onPressEnter?.(); }} className="ui-input" />{allowClear && props.value ? <button type="button" className="ui-input-clear" aria-label={tr('common.delete')} onClick={() => props.onChange?.({ target: { value: '' } } as React.ChangeEvent<HTMLInputElement>)}>×</button> : null}{suffix && <span className="ui-input-suffix">{suffix}</span>}
  </span>;
}
const Input: React.FC<any> = InputBase;

function InputNumber({ value, defaultValue, onChange, onPressEnter, styles, min, max, step = 1, size, variant: _variant, controls: _controls, precision: _precision, ...props }: any) {
  return <input {...props} className={`ui-number ui-input-${size ?? 'middle'}`} type="number" min={min} max={max} step={step} value={value ?? ''} defaultValue={defaultValue} onChange={(e) => onChange?.(e.target.value === '' ? null : Number(e.target.value))} onKeyDown={(e) => { if (e.key === 'Enter') onPressEnter?.(Number((e.target as HTMLInputElement).value)); }} style={styles?.input} />;
}

const Option = (_: any) => null;
function SelectBase({ children, options, value, defaultValue, onChange, placeholder, disabled, allowClear, showSearch, optionFilterProp, optionLabelProp, onOpenChange, style, className = '', size, ...props }: { children?: React.ReactNode; options?: any[]; value?: any; defaultValue?: any; onChange?: (value: any, option?: any) => void; placeholder?: string; disabled?: boolean; allowClear?: boolean; showSearch?: boolean; optionFilterProp?: string; optionLabelProp?: string; onOpenChange?: (open: boolean) => void; style?: React.CSSProperties; className?: string; size?: string; [key: string]: any }) {
  value ??= defaultValue;
  const [open, setOpen] = useState(false); const [query, setQuery] = useState(''); const anchor = useRef<HTMLSpanElement>(null);
  const childOptions = Children.toArray(children).filter(isValidElement).map((child: any) => ({ value: child.props.value, label: child.props.label ?? child.props.children, content: child.props.children }));
  const list = options ?? childOptions; const selected = list.find((item: any) => item.value === value); const selectedLabel = optionLabelProp ? selected?.[optionLabelProp] : selected?.content; const shown = list.filter((item: any) => !showSearch || String(item.label ?? item.value).toLowerCase().includes(query.toLowerCase()));
  const toggle = (next: boolean) => { setOpen(next); setQuery(''); onOpenChange?.(next); };
  return <span ref={anchor} className={`ui-select${open ? ' is-open' : ''}${size ? ` ui-select-${size}` : ''} ${className}`} style={style}>
    <button type="button" className="ui-select-trigger" disabled={disabled} aria-haspopup="listbox" aria-expanded={open} onClick={() => toggle(!open)} {...props}><span className="ui-select-value">{selectedLabel ?? selected?.label ?? selected?.value ?? placeholder ?? ''}</span>{allowClear && value != null && value !== '' && <span className="ui-select-clear" onClick={(e) => { e.stopPropagation(); onChange?.(undefined); }}>×</span>}<span className="ui-select-chevron">⌄</span></button>
    {open && <Floating anchor={anchor} onClose={() => toggle(false)} className="ui-select-menu" placement="bottomLeft" matchWidth>{showSearch && <input className="ui-select-search" autoFocus value={query} onChange={(e) => setQuery(e.target.value)} placeholder={tr('common.search')} />}{shown.map((item: any, i: number) => <button type="button" key={`${item.value}-${i}`} className={`ui-select-option${item.value === value ? ' is-selected' : ''}`} onClick={() => { onChange?.(item.value, item); toggle(false); }}>{item.content ?? item.label ?? item.value}</button>)}</Floating>}
  </span>;
}
const Select: any = Object.assign(SelectBase, { Option });
Select.Option = Option;

type SwitchProps = { checked?: boolean; defaultChecked?: boolean; onChange?: (checked: boolean) => void; disabled?: boolean; loading?: boolean; size?: 'small' | 'default'; className?: string; style?: React.CSSProperties };
function SwitchBase({ checked, defaultChecked, onChange, disabled, loading, size, ...props }: SwitchProps) { const active = checked ?? defaultChecked ?? false; return <button {...props} type="button" role="switch" aria-checked={active} disabled={disabled || loading} onClick={() => onChange?.(!active)} className={`ui-switch${active ? ' is-on' : ''}${size === 'small' ? ' ui-switch-small' : ''}`}><span /></button>; }
const Switch: React.FC<SwitchProps> = SwitchBase;
function Tag({ children, color, icon, className = '', style, ...props }: any) { return <span {...props} className={`ui-tag${color ? ` ui-tag-${color}` : ''} ${className}`} style={style}>{icon}{children}</span>; }
function Badge({ status, color, count, children, style }: any) { if (children) return <span className="ui-badge-wrap">{children}<i className="ui-badge-dot" style={{ background: color }} /></span>; return <span className="ui-badge" style={{ ...style, background: color ?? `var(--ui-${status ?? 'default'})` }}>{count ?? ''}</span>; }
function Alert({ message, title, description, type = 'info', icon, showIcon = false, ...props }: any) { return <div {...props} className={`ui-alert ui-alert-${type}`}>{showIcon && <span>{icon ?? '✦'}</span>}<div>{(message ?? title) && <strong>{message ?? title}</strong>}{description && <div>{description}</div>}</div></div>; }
function Spin({ size, tip }: any) { return <span className="ui-spin-wrap"><i className={`ui-spinner${size === 'large' ? ' ui-spinner-large' : ''}`} />{tip}</span>; }
const Empty: any = ({ description, image, children }: any) => <div className="ui-empty"><div className="ui-empty-mark">{isValidElement(image) ? image : image === 'simple' ? '◌' : '⌁'}</div><div>{description}</div>{children}</div>;
Empty.PRESENTED_IMAGE_SIMPLE = 'simple';

function Modal({ open, onCancel, onOk, okText, cancelText, okButtonProps, title, children, footer, width = 520, centered = true, className = '', style, styles, closable = true, maskClosable = true, zIndex }: any) {
  const dialog = useRef<HTMLElement>(null);
  useOverlay(!!open, onCancel);
  // Keyboard users land inside the dialog (unless an autoFocus field already took focus).
  useEffect(() => { if (open && dialog.current && !dialog.current.contains(document.activeElement)) dialog.current.focus(); }, [open]);
  if (!open || typeof document === 'undefined') return null;
  const foot = footer !== undefined ? footer : onOk ? <><Button onClick={onCancel}>{cancelText ?? tr('common.cancel')}</Button><Button type="primary" {...okButtonProps} onClick={onOk}>{okText ?? tr('common.ok')}</Button></> : null;
  const hasBody = children != null && children !== false;
  return createPortal(<div className={`ui-modal-mask${centered ? ' is-centered' : ''}`} style={zIndex ? { zIndex } : undefined} onMouseDown={(e) => { if (maskClosable && e.target === e.currentTarget) onCancel?.(); }}><section ref={dialog} tabIndex={-1} className={`ui-modal ${className}`} style={{ width: typeof width === 'number' ? `${width}px` : width, ...style }} role="dialog" aria-modal="true">
    {(title || closable) && <header className="ui-modal-header"><div className="ui-modal-title">{title}</div>{closable && <button className="ui-modal-close" onClick={onCancel} aria-label={tr('common.close')}><X size={14} weight="bold" /></button>}</header>}{hasBody && <div className="ui-modal-body" style={styles?.body}>{children}</div>}{foot != null && <footer className="ui-modal-footer">{foot}</footer>}
  </section></div>, document.body);
}
function Drawer({ open, onClose, title, children, footer, placement = 'right', width = 420, className = '', styles, extra, closable = true }: any) {
  useOverlay(!!open, onClose);
  if (!open || typeof document === 'undefined') return null;
  return createPortal(<div className="ui-drawer-mask" onMouseDown={(e) => { if (e.target === e.currentTarget) onClose?.(); }}><aside className={`ui-drawer ui-drawer-${placement} ${className}`} style={{ width: typeof width === 'number' ? `${width}px` : width, ...styles?.wrapper }}><header className="ui-drawer-header"><div className="ui-drawer-title">{title}</div>{extra}{closable && <button className="ui-modal-close" onClick={onClose} aria-label={tr('common.close')}><X size={14} weight="bold" /></button>}</header><div className="ui-drawer-body" style={styles?.body}>{children}</div>{footer != null && <footer className="ui-drawer-footer" style={styles?.footer}>{footer}</footer>}</aside></div>, document.body);
}

function Tabs({ items = [], defaultActiveKey, activeKey, onChange, className = '', ...props }: { items?: any[]; defaultActiveKey?: string; activeKey?: string; onChange?: (key: string) => void; className?: string; [key: string]: any }) {
  const [local, setLocal] = useState(defaultActiveKey ?? items[0]?.key); const current = activeKey ?? local; const active = items.find((item: any) => item.key === current) ?? items[0];
  return <div className={`ui-tabs ${className}`} {...props}><div className="ui-tabs-nav" role="tablist">{items.map((item: any) => <button type="button" role="tab" aria-selected={item.key === current} className={`ui-tab${item.key === current ? ' is-active' : ''}`} key={item.key} onClick={() => { setLocal(item.key); onChange?.(item.key); }}>{item.label}</button>)}</div><div className="ui-tabs-panel">{active?.children}</div></div>;
}
function Slider({ value = 0, defaultValue = 0, min = 0, max = 100, step = 1, onChange, onChangeComplete, disabled, style }: { value?: number; defaultValue?: number; min?: number; max?: number; step?: number; onChange?: (value: number) => void; onChangeComplete?: (value: number) => void; disabled?: boolean; tooltip?: any; style?: React.CSSProperties }) { return <input className="ui-slider" type="range" min={min} max={max} step={step} value={value ?? defaultValue} disabled={disabled} style={style} onChange={(e) => onChange?.(Number(e.target.value))} onMouseUp={(e) => onChangeComplete?.(Number((e.target as HTMLInputElement).value))} onKeyUp={(e) => onChangeComplete?.(Number((e.target as HTMLInputElement).value))} onTouchEnd={(e) => onChangeComplete?.(Number((e.target as HTMLInputElement).value))} />; }
function Pagination({ current = 1, pageSize = 10, total = 0, onChange }: any) { const count = Math.max(1, Math.ceil(total / pageSize)); return <nav className="ui-pagination"><Button disabled={current <= 1} onClick={() => onChange?.(current - 1)}>‹</Button><span>{current} / {count}</span><Button disabled={current >= count} onClick={() => onChange?.(current + 1)}>›</Button></nav>; }
function Segmented({ options = [], value, onChange, size }: any) { return <div className={`ui-segmented${size === 'small' ? ' ui-segmented-small' : ''}`}>{options.map((item: any) => { const v = typeof item === 'string' ? item : item.value; const label = typeof item === 'string' ? item : item.label; return <button type="button" key={v} className={value === v ? 'is-active' : ''} onClick={() => onChange?.(v)}>{label}</button>; })}</div>; }
function Divider({ orientation, style }: any) { return <span className={`ui-divider${orientation === 'vertical' ? ' ui-divider-vertical' : ''}`} style={style} />; }
function Card({ children, className = '', styles, ...props }: any) { return <section {...props} className={`ui-card ${className}`}><div className="ui-card-body" style={styles?.body}>{children}</div></section>; }

function Popover({ children, content, title, open: controlled, onOpenChange, trigger = 'click', placement = 'bottom', className = '' }: { children: React.ReactNode; content?: React.ReactNode; title?: React.ReactNode; open?: boolean; onOpenChange?: (open: boolean) => void; trigger?: string; placement?: string; className?: string }) {
  const [local, setLocal] = useState(false); const open = controlled ?? local; const anchor = useRef<HTMLSpanElement>(null);
  const set = (next: boolean) => { setLocal(next); onOpenChange?.(next); };
  const child = isValidElement(children) ? cloneElement(children as any, { onClick: (e: any) => { (children as any).props.onClick?.(e); if (trigger === 'click') set(!open); } }) : children;
  return <span ref={anchor} className={`ui-popover-wrap ${className}`}>{child}{open && <Floating anchor={anchor} onClose={() => set(false)} className="ui-popover" placement={placement}>{title && <strong>{title}</strong>}{content}</Floating>}</span>;
}
function Dropdown({ children, menu, disabled, onOpenChange }: any) {
  const [open, setOpen] = useState(false); const anchor = useRef<HTMLSpanElement>(null);
  const set = (next: boolean) => { if (next && disabled) return; setOpen(next); onOpenChange?.(next); };
  // Rows are not <button>s: a row's label may hold its own button (e.g. delete).
  return <span ref={anchor} className="ui-dropdown-wrap"><span onClick={() => set(!open)}>{children}</span>{open && <Floating anchor={anchor} onClose={() => set(false)} className="ui-dropdown-menu">{menu?.items?.map((item: any, i: number) => item?.type === 'divider' ? <hr key={item.key ?? i} /> : <div role="menuitem" key={item.key ?? i} className="ui-dropdown-item" tabIndex={item.disabled ? -1 : 0} aria-disabled={item.disabled || undefined} onClick={() => { if (item.disabled) return; set(false); item.onClick?.(); }} onKeyDown={(e) => { if (e.key === 'Enter' && e.target === e.currentTarget) e.currentTarget.click(); }}>{item.icon}<span className="ui-dropdown-label">{item.label}</span></div>)}</Floating>}</span>;
}
function Popconfirm({ children, title, onConfirm, onCancel, okText, cancelText, disabled }: any) {
  const [open, setOpen] = useState(false); const anchor = useRef<HTMLSpanElement>(null);
  const cancel = () => { setOpen(false); onCancel?.(); };
  return <span ref={anchor} className="ui-popconfirm-wrap"><span onClick={() => !disabled && setOpen(true)}>{children}</span>{open && <Floating anchor={anchor} onClose={cancel} className="ui-popconfirm"><strong>{title}</strong><div><Button size="small" onClick={cancel}>{cancelText ?? tr('common.cancel')}</Button><Button size="small" type="primary" danger onClick={() => { setOpen(false); onConfirm?.(); }}>{okText ?? tr('common.confirm')}</Button></div></Floating>}</span>;
}

const formInstances = new WeakMap<object, any>();
type FormApi = { setFieldsValue: (values: any) => void; getFieldValue: (name: string) => any; validateFields: () => Promise<any> };
function useForm(): [FormApi] { const [, rerender] = useState(0); const state = React.useRef<any>({}); const api = useMemo<FormApi>(() => ({ setFieldsValue: (values) => { Object.assign(state.current, values); rerender((v) => v + 1); }, getFieldValue: (name) => state.current[name], validateFields: async () => ({ ...state.current }) }), []); formInstances.set(api as any, state); return [api]; }
function FormBase({ children, form, initialValues, layout = 'vertical', onFinish, className = '', ...props }: any) {
  const [internal] = useForm(); const api = form ?? internal; const state = formInstances.get(api as any); if (initialValues && state && !state.current.__init) { Object.assign(state.current, initialValues); state.current.__init = true; }
  const context = { form: api, values: state?.current ?? {} };
  return <FormContext.Provider value={context}><form {...props} className={`ui-form ui-form-${layout} ${className}`} onSubmit={(e) => { e.preventDefault(); void api.validateFields().then((values: any) => onFinish?.(values)); }}>{children}</form></FormContext.Provider>;
}
function FormItem({ children, label, name, valuePropName = 'value', extra, style, className = '' }: any) {
  const context = useContext(FormContext); const child = Children.only(children); let control = child;
  if (name && context && isValidElement(child)) control = cloneElement(child as any, { [valuePropName]: context.values[name], onChange: (value: any, ...rest: any[]) => { context.form.setFieldsValue({ [name]: value?.target ? value.target[valuePropName === 'checked' ? 'checked' : 'value'] : value }); (child as any).props.onChange?.(value, ...rest); } });
  return <label className={`ui-form-item ${className}`} style={style}>{label && <span className="ui-form-label">{label}</span>}{control}{extra && <span className="ui-form-extra">{extra}</span>}</label>;
}
const Form: any = Object.assign(FormBase, { Item: FormItem, useForm, useFormInstance: () => useContext(FormContext)?.form, useWatch: <T = any,>(name: string) => useContext(FormContext)?.values[name] as T });
function Checkbox({ checked, defaultChecked, onChange, children, disabled }: any) { const [local, setLocal] = useState(defaultChecked ?? false); const active = checked ?? local; return <label className={`ui-checkbox${disabled ? ' is-disabled' : ''}`}><input type="checkbox" checked={active} disabled={disabled} onChange={(e) => { setLocal(e.target.checked); onChange?.(e.target.checked); }} /><span>{children}</span></label>; }

const Descriptions: any = ({ children, column = 2 }: any) => <dl className="ui-descriptions" style={{ gridTemplateColumns: `repeat(${column}, minmax(0, 1fr))` }}>{Children.toArray(children).filter(isValidElement).map((child: any, i) => <div className="ui-description-item" style={{ gridColumn: child.props.span ? `span ${child.props.span}` : undefined }} key={i}><dt>{child.props.label}</dt><dd>{child.props.children}</dd></div>)}</dl>;
Descriptions.Item = (_: any) => null;
function GridBreakpoint() { const [md, setMd] = useState(typeof window !== 'undefined' && window.matchMedia('(min-width: 768px)').matches); useEffect(() => { const mq = window.matchMedia('(min-width: 768px)'); const change = () => setMd(mq.matches); mq.addEventListener('change', change); return () => mq.removeEventListener('change', change); }, []); return { md, sm: md, xs: !md }; }
const Grid = { useBreakpoint: GridBreakpoint };

// One instance each: stable identities for hook dependency lists.
const sharedMessage = makeMessage();
const sharedNotification = makeNotification();
const message = Object.assign(sharedMessage, { useMessage: () => [sharedMessage, null] as const });
const notification = { useNotification: () => [sharedNotification, null] as const };
export { Button, Space, Tooltip, Input, InputNumber, Select, Switch, Tag, Badge, Alert, Spin, Empty, Modal, Drawer, Tabs, Slider, Pagination, Segmented, Divider, Card, Popover, Dropdown, Popconfirm, Form, Checkbox, Descriptions, Grid, message, notification };
