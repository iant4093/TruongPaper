// TruongPaper's own pieces next to the shared ui.tsx.
import React, { useState } from 'react';
import { Image as ImageIcon } from 'lucide-react';
import { toAssetUrl } from '../lib/paperFormat';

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
  return (
    <div className={contain ? 'thumbnail thumbnail-contain' : 'thumbnail'} style={{ height }}>
      {url && failedUrl !== url ? (
        <img
          src={url}
          alt={alt}
          decoding="async"
          loading={lazy ? 'lazy' : 'eager'}
          draggable={false}
          onError={() => setFailedUrl(url)}
        />
      ) : (
        <div className="thumbnail-placeholder" role="img" aria-label={alt}>
          <ImageIcon size={22} strokeWidth={1.2} />
        </div>
      )}
    </div>
  );
};

export const cardGrid: React.CSSProperties = {
  display: 'grid',
  gridTemplateColumns: 'repeat(auto-fill, minmax(min(100%, 200px), 1fr))',
  gap: 16,
};
