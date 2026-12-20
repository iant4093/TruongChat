import React, { useEffect, useRef } from 'react';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../../lib/escapeStack';

export interface ConfirmDialogProps {
  open: boolean;
  title: string;
  description: string;
  confirmLabel?: string;
  cancelLabel?: string;
  danger?: boolean;
  hint?: string;
  onConfirm: () => void;
  onCancel: () => void;
}

export const ConfirmDialog: React.FC<ConfirmDialogProps> = ({
  open,
  title,
  description,
  confirmLabel = 'Confirm',
  cancelLabel = 'Cancel',
  danger = true,
  hint,
  onConfirm,
  onCancel,
}) => {
  const confirmBtnRef = useRef<HTMLButtonElement>(null);

  useEffect(() => {
    if (!open) return;
    const prevFocused =
      document.activeElement instanceof HTMLElement ? document.activeElement : null;
    confirmBtnRef.current?.focus();
    const token = pushEscapeLayer();
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape' && isTopEscapeLayer(token)) {
        e.preventDefault();
        e.stopPropagation();
        onCancel();
      }
    };
    document.addEventListener('keydown', onKey, true);
    return () => {
      document.removeEventListener('keydown', onKey, true);
      popEscapeLayer(token);
      if (prevFocused && prevFocused.isConnected) {
        prevFocused.focus();
      }
    };
  }, [open, onCancel]);

  if (!open) return null;

  return (
    <div className="modal-backdrop chat-confirm-backdrop" onClick={onCancel}>
      <div
        className="panel chat-modal chat-confirm-modal"
        role="dialog"
        aria-modal="true"
        aria-label={title}
        onClick={(e) => e.stopPropagation()}
      >
        <div className="chat-confirm-body">
          <h3 className="chat-confirm-title">{title}</h3>
          <p className="chat-confirm-description muted">{description}</p>
          {hint && <p className="chat-confirm-hint muted">{hint}</p>}
        </div>

        <div className="chat-confirm-actions">
          <button type="button" className="button button-quiet" onClick={onCancel}>
            {cancelLabel}
          </button>
          <button
            ref={confirmBtnRef}
            type="button"
            className={`button${danger ? ' button-danger' : ' button-primary'}`}
            onClick={onConfirm}
          >
            {confirmLabel}
          </button>
        </div>
      </div>
    </div>
  );
};
