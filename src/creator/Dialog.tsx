import { useRef, type ReactNode } from 'react';
import { X } from 'lucide-react';
import { useModalFocus } from '../lib/useModalFocus';
export function Dialog({
  title,
  close,
  children,
}: {
  title: string;
  close: () => void;
  children: ReactNode;
}) {
  const ref = useRef<HTMLDivElement>(null);
  useModalFocus(true, ref, close);
  return (
    <div
      className="cr-scrim"
      onClick={(e) => {
        if (e.target === e.currentTarget) close();
      }}
    >
      <div
        className="cr-dialog"
        role="dialog"
        aria-modal="true"
        aria-label={title}
        ref={ref}
        tabIndex={-1}
      >
        <div className="cr-row">
          <h3>{title}</h3>
          <button className="cr-icon" aria-label="Close" onClick={close}>
            <X size={17} />
          </button>
        </div>
        {children}
      </div>
    </div>
  );
}
