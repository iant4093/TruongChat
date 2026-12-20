import React, { useEffect, useRef, useState } from 'react';
import { Eye, EyeOff, Lock, ShieldCheck } from 'lucide-react';
import { useChatStore } from '../../store/useChatStore';

export const LockScreen: React.FC = () => {
  const [passcode, setPasscode] = useState('');
  const [showPasscode, setShowPasscode] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [submitting, setSubmitting] = useState(false);
  const [cooldownEndMs, setCooldownEndMs] = useState(0);
  const [nowMs, setNowMs] = useState(() => Date.now());

  const inputRef = useRef<HTMLInputElement>(null);
  const submittingRef = useRef(false);
  const lockStatus = useChatStore((s) => s.lockStatus);
  const unlockApp = useChatStore((s) => s.unlockApp);

  useEffect(() => {
    inputRef.current?.focus();
  }, []);

  useEffect(() => {
    if (lockStatus.retry_after_ms > 0) {
      const now = Date.now();
      setCooldownEndMs(now + lockStatus.retry_after_ms);
      setNowMs(now);
    } else {
      setCooldownEndMs(0);
    }
  }, [lockStatus.retry_after_ms, lockStatus.failed_attempts]);

  const remainingMs = Math.max(0, cooldownEndMs - nowMs);
  const remainingSec = Math.ceil(remainingMs / 1000);
  const isCoolingDown = remainingSec > 0;

  useEffect(() => {
    if (!isCoolingDown) return;
    const timer = window.setInterval(() => {
      setNowMs(Date.now());
    }, 250);
    return () => window.clearInterval(timer);
  }, [isCoolingDown]);

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    if (submittingRef.current || submitting || isCoolingDown) return;
    if (!passcode.trim()) {
      setError('Enter your passcode to unlock.');
      inputRef.current?.focus();
      return;
    }

    submittingRef.current = true;
    setSubmitting(true);
    setError(null);
    try {
      const res = await unlockApp(passcode);
      if (res.ok) {
        setPasscode('');
        setShowPasscode(false);
        setError(null);
        return;
      }

      setError(res.error ?? 'Incorrect passcode.');
      setPasscode('');
      inputRef.current?.focus();
    } finally {
      submittingRef.current = false;
      setSubmitting(false);
    }
  };

  return (
    <div
      className="chat-lock-screen"
      role="dialog"
      aria-modal="true"
      aria-label="TruongChat is Locked"
      data-testid="lock-screen"
    >
      <div className="panel chat-lock-card">
        <div className="chat-lock-emblem" aria-hidden="true">
          <ShieldCheck size={28} strokeWidth={1.75} className="chat-lock-shield" />
          <span className="chat-lock-emblem-badge">
            <Lock size={12} strokeWidth={2.2} />
          </span>
        </div>

        <h1 className="chat-lock-title">TruongChat is Locked</h1>
        <p className="chat-lock-subtitle muted">
          Enter your passcode to unlock your encrypted chats.
        </p>

        <form className="chat-lock-form" onSubmit={(e) => void handleSubmit(e)}>
          <div className="chat-lock-input-wrap">
            <input
              ref={inputRef}
              type={showPasscode ? 'text' : 'password'}
              className="text-input chat-lock-input"
              aria-label="Passcode"
              placeholder="Passcode"
              autoComplete="current-password"
              value={passcode}
              disabled={submitting || isCoolingDown}
              onChange={(e) => {
                setPasscode(e.target.value);
                if (error) setError(null);
              }}
            />
            <button
              type="button"
              className="icon-button chat-lock-eye-btn"
              aria-label={showPasscode ? 'Hide passcode' : 'Show passcode'}
              aria-pressed={showPasscode}
              onClick={() => {
                setShowPasscode((v) => !v);
                inputRef.current?.focus();
              }}
            >
              {showPasscode ? <EyeOff size={15} /> : <Eye size={15} />}
            </button>
          </div>

          {isCoolingDown ? (
            <div className="chat-lock-error" role="alert">
              Too many tries. Try again in {remainingSec} s.
            </div>
          ) : error ? (
            <div className="chat-lock-error" role="alert">
              {error}
            </div>
          ) : null}

          <button
            type="submit"
            className="button button-primary chat-lock-submit"
            disabled={submitting || isCoolingDown || passcode.trim().length === 0}
          >
            {submitting ? 'Unlocking…' : 'Unlock'}
          </button>
        </form>
      </div>
    </div>
  );
};
