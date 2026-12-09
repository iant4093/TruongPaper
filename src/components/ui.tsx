import React, { useState } from 'react';
import { Image as ImageIcon } from 'lucide-react';
import { toAssetUrl } from '../lib/format';

export const ViewHeader: React.FC<{ title: string; subtitle?: string; actions?: React.ReactNode }> = ({ title, subtitle, actions }) => (
  <div className="view-header"><div><h2>{title}</h2>{subtitle && <div className="view-subtitle">{subtitle}</div>}</div>{actions && <div className="view-actions">{actions}</div>}</div>
);
export const SectionTitle: React.FC<{ children: React.ReactNode }> = ({ children }) => <h3 className="section-title">{children}</h3>;
export const Badge: React.FC<{ children: React.ReactNode; tone?: 'cyan' | 'muted' | 'warn' }> = ({ children, tone }) => (
  <span className={`badge${tone === 'warn' ? ' badge-warn' : tone === 'cyan' ? ' badge-cyan' : tone === 'muted' ? ' badge-muted' : ''}`}>{children}</span>
);

/** A missing thumbnail remains neutral; changing the URL retries a failed image. */
export const Thumb: React.FC<{
  src: string | null | undefined;
  alt: string;
  height?: number | 'auto';
  contain?: boolean;
  lazy?: boolean;
}> = ({ src, alt, height = 120, contain = false, lazy = false }) => {
  const [failedUrl, setFailedUrl] = useState<string | null>(null);
  const url = toAssetUrl(src);
  return <div className={contain ? 'thumbnail thumbnail-contain' : 'thumbnail'} style={{ height }}>
    {url && failedUrl !== url
      ? <img src={url} alt={alt} decoding="async" loading={lazy ? 'lazy' : 'eager'} draggable={false} onError={() => setFailedUrl(url)} />
      : alt
        ? <div className="thumbnail-placeholder" role="img" aria-label={alt}><ImageIcon size={22} strokeWidth={1.2} /></div>
        : <div className="thumbnail-placeholder" aria-hidden="true"><ImageIcon size={22} strokeWidth={1.2} /></div>}
  </div>;
};
export const ToggleRow: React.FC<{ label: string; description?: string; checked: boolean; disabled?: boolean; onChange: (next: boolean) => void }> = ({ label, description, checked, disabled = false, onChange }) => (
  <label className="toggle-row"><span>{label}{description && <div className="toggle-description">{description}</div>}</span><input className="toggle-switch" type="checkbox" checked={checked} disabled={disabled} onChange={(e) => onChange(e.target.checked)} /></label>
);
export function SegmentedControl<T extends string>({ value, options, onChange, disabled = false }: { value: T; options: ReadonlyArray<readonly [T, string]>; onChange: (next: T) => void; disabled?: boolean }) {
  return <div className="segmented-control" role="group">{options.map(([key, label]) => <button key={key} type="button" className="button" aria-pressed={value === key} disabled={disabled} onClick={() => onChange(key)}>{label}</button>)}</div>;
}
export const cardGrid: React.CSSProperties = { display: 'grid', gridTemplateColumns: 'repeat(auto-fill, minmax(min(100%, 200px), 1fr))', gap: 16 };
