import type { TFunction } from 'i18next';
import type { I18nKey } from '@renderer/services/i18n/i18n-keys';

const diagnosticKeys = new Map<string, I18nKey>([
  ['SIGNED_OUT', 'common.quota.diagnostic.signedOut'],
  ['No supported local account is signed in.', 'common.quota.diagnostic.signedOut'],
  ['Usage endpoint returned no valid quota windows.', 'common.quota.diagnostic.noWindows'],
  ['The local sign-in expired. Open the provider CLI and refresh again.', 'common.quota.diagnostic.signInExpired'],
  ['Usage request timed out.', 'common.quota.diagnostic.timeout'],
  ['Usage response could not be read.', 'common.quota.diagnostic.unreadable'],
  ['Local account lookup is disabled in an isolated instance.', 'common.quota.diagnostic.isolated'],
  ['Local account lookup failed.', 'common.quota.diagnostic.lookupFailed'],
  ['Antigravity quota is available only on Windows.', 'common.quota.diagnostic.antigravityWindows'],
  ['Antigravity quota lookup failed.', 'common.quota.diagnostic.antigravityLookupFailed'],
  ['Claude Code · OAuth usage', 'common.quota.diagnostic.claudeSource'],
  ['Codex · wham/usage', 'common.quota.diagnostic.codexSource'],
  ['Local Codex session snapshot (account unverified)', 'common.quota.diagnostic.codexSnapshotSource'],
  ['Antigravity · fetchAvailableModels', 'common.quota.diagnostic.antigravitySource'],
  ['Antigravity · retrieveUserQuotaSummary', 'common.quota.diagnostic.antigravitySummarySource'],
]);

/** Localize the desktop quota service's diagnostics and preserve unfamiliar text. */
export function quotaDiagnostic(text: string, t: TFunction): string {
  const key = diagnosticKeys.get(text);
  if (key) return t(key);

  const status = /^Usage endpoint returned HTTP (\d{3})\.$/.exec(text)?.[1];
  return status ? t('common.quota.diagnostic.httpStatus', { status }) : text;
}
