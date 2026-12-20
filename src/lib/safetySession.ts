import type { PeerId } from '../types/ipc';

// In-memory session map of peer_id -> fingerprint seen when verified.
// Cleared on app lock so no key metadata lingers in RAM.
const sessionVerifiedFingerprints = new Map<PeerId, string>();

export function getSessionVerifiedFingerprint(peerId: PeerId): string | undefined {
  return sessionVerifiedFingerprints.get(peerId);
}

export function setSessionVerifiedFingerprint(peerId: PeerId, fingerprint: string): void {
  sessionVerifiedFingerprints.set(peerId, fingerprint);
}

export function deleteSessionVerifiedFingerprint(peerId: PeerId): void {
  sessionVerifiedFingerprints.delete(peerId);
}

export function clearSessionVerifiedFingerprints(): void {
  sessionVerifiedFingerprints.clear();
}
