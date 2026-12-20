import React, { useEffect, useState } from 'react';
import { AlertTriangle, Check, Copy, Shield, ShieldCheck, X } from 'lucide-react';
import type { PeerId, PeerSafetyNumber } from '../../types/ipc';
import { daemonRequest, hasVariant } from '../../lib/daemonClient';
import { copyText } from '../../lib/clipboard';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../../lib/escapeStack';
import { toast } from '../../store/feedback';
import { useChatStore } from '../../store/useChatStore';
import {
  deleteSessionVerifiedFingerprint,
  getSessionVerifiedFingerprint,
  setSessionVerifiedFingerprint,
} from '../../lib/safetySession';

export interface SafetyNumberModalProps {
  peerId: PeerId | null;
  peerName: string;
  onClose: () => void;
}

export const SafetyNumberModal: React.FC<SafetyNumberModalProps> = ({
  peerId,
  peerName,
  onClose,
}) => {
  const [safety, setSafety] = useState<PeerSafetyNumber | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [copied, setCopied] = useState(false);
  const [toggling, setToggling] = useState(false);
  const [keyChanged, setKeyChanged] = useState(false);

  const setPeerVerified = useChatStore((s) => s.setPeerVerified);
  const setPeerVerifiedCached = useChatStore((s) => s.setPeerVerifiedCached);

  useEffect(() => {
    if (!peerId) return;
    const prevFocused =
      document.activeElement instanceof HTMLElement ? document.activeElement : null;
    const token = pushEscapeLayer();
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape' && isTopEscapeLayer(token)) {
        e.preventDefault();
        e.stopPropagation();
        onClose();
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
  }, [peerId, onClose]);

  useEffect(() => {
    if (!peerId) {
      setSafety(null);
      setError(null);
      setCopied(false);
      setKeyChanged(false);
      return;
    }
    let cancelled = false;
    setLoading(true);
    setError(null);
    setCopied(false);
    setKeyChanged(false);
    void daemonRequest({ GetPeerSafetyNumber: { peer_id: peerId } })
      .then((res) => {
        if (cancelled) return;
        if (hasVariant(res, 'PeerSafetyNumber')) {
          const next = res.PeerSafetyNumber;
          const prevFingerprint = getSessionVerifiedFingerprint(peerId);
          if (prevFingerprint && prevFingerprint !== next.fingerprint) {
            setKeyChanged(true);
          } else {
            setKeyChanged(false);
            if (next.verified) {
              setSessionVerifiedFingerprint(peerId, next.fingerprint);
            }
          }
          setSafety(next);
          setPeerVerifiedCached(peerId, next.verified);
        } else if (hasVariant(res, 'Error')) {
          setError(res.Error.message);
        } else {
          setError('Could not load safety number.');
        }
      })
      .catch((err) => {
        if (cancelled) return;
        setError(err instanceof Error ? err.message : 'Could not load safety number.');
      })
      .finally(() => {
        if (!cancelled) setLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [peerId, setPeerVerifiedCached]);

  if (!peerId) return null;

  const formattedText = safety ? safety.formatted_groups.join(' ') : '';

  const handleCopy = async () => {
    if (!formattedText) return;
    const ok = await copyText(formattedText);
    if (ok) {
      setCopied(true);
      toast.success('Safety number copied');
      window.setTimeout(() => setCopied(false), 2000);
    }
  };

  const handleToggleVerify = async () => {
    if (!safety || toggling) return;
    const nextVerified = !safety.verified;
    setToggling(true);
    const res = await setPeerVerified(peerId, nextVerified);
    setToggling(false);
    if (!res.ok) {
      toast.error(res.error ?? 'Could not update verification status.');
      return;
    }
    if (nextVerified) {
      setSessionVerifiedFingerprint(peerId, safety.fingerprint);
    } else {
      deleteSessionVerifiedFingerprint(peerId);
    }
    setKeyChanged(false);
    setSafety({
      ...safety,
      verified: nextVerified,
      verified_at_ms: nextVerified ? Date.now() : null,
    });
    toast.success(nextVerified ? `${peerName} marked as verified` : `Removed verification for ${peerName}`);
  };

  return (
    <div className="modal-backdrop" onClick={onClose}>
      <div
        className="panel chat-modal chat-safety-modal"
        role="dialog"
        aria-modal="true"
        aria-label={`Safety Number for ${peerName}`}
        onClick={(e) => e.stopPropagation()}
      >
        <div className="chat-modal-header">
          <div className="row" style={{ gap: 8 }}>
            {safety?.verified ? (
              <ShieldCheck size={18} className="chat-verified-icon" />
            ) : (
              <Shield size={18} className="muted" />
            )}
            <h3>Verify Safety Number</h3>
          </div>
          <button
            type="button"
            className="icon-button"
            aria-label="Close safety number"
            onClick={onClose}
          >
            <X size={16} />
          </button>
        </div>

        <div className="chat-safety-body">
          <p className="muted chat-safety-copy">
            Compare these numbers with <strong>{peerName}</strong> in person or on a call. If they
            match, your connection is verified private with no middleman.
          </p>

          {loading ? (
            <div className="chat-safety-loading muted">Loading safety number…</div>
          ) : error ? (
            <div className="chat-lock-error" role="alert">
              {error}
            </div>
          ) : safety ? (
            <>
              {keyChanged && (
                <div
                  className="chat-safety-warning"
                  role="alert"
                  data-testid="safety-key-change-warning"
                >
                  <AlertTriangle size={15} className="chat-safety-warning-icon" />
                  <span>
                    Safety number changed for <strong>{peerName}</strong>. Verify these digits
                    out-of-band before sharing sensitive details.
                  </span>
                </div>
              )}

              <div className="chat-safety-status">
                {safety.verified ? (
                  <span className="badge badge-ok chat-security-badge">
                    <ShieldCheck size={12} /> Verified
                  </span>
                ) : (
                  <span className="badge">Not yet verified</span>
                )}
              </div>

              <div
                className="chat-safety-grid mono selectable"
                data-testid="safety-number-grid"
                aria-label="Safety number digits"
              >
                {safety.formatted_groups.map((group, idx) => (
                  <span key={`${idx}-${group}`} className="chat-safety-cell tabular">
                    {group}
                  </span>
                ))}
              </div>

              <div className="chat-safety-actions">
                <button
                  type="button"
                  className="button"
                  onClick={() => void handleCopy()}
                >
                  {copied ? <Check size={14} /> : <Copy size={14} />}
                  <span>{copied ? 'Copied' : 'Copy'}</span>
                </button>
                <button
                  type="button"
                  className={`button${safety.verified ? '' : ' button-primary'}`}
                  disabled={toggling}
                  onClick={() => void handleToggleVerify()}
                >
                  {safety.verified ? (
                    'Remove Verification'
                  ) : (
                    <>
                      <ShieldCheck size={14} />
                      <span>Mark as Verified</span>
                    </>
                  )}
                </button>
              </div>
            </>
          ) : null}
        </div>
      </div>
    </div>
  );
};
