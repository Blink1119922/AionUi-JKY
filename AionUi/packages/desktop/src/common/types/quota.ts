/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

export type QuotaProvider = 'claude' | 'codex' | 'antigravity';

export const AGY_OFFICIAL_USAGE_ONLY_WARNING_CODE = 'AGY_OFFICIAL_USAGE_ONLY' as const;
export const AGY_OFFICIAL_USAGE_DOCS_URL = 'https://antigravity.google/docs/cli/commands/usage' as const;

export type QuotaWindow = {
  key: string;
  label: string;
  longLabel: string;
  usedPercent?: number;
  resetsAt?: string;
  windowSeconds?: number;
  expiredPendingRefresh?: boolean;
};

export type QuotaAccountStatus = 'ok' | 'unavailable' | 'stale';

export type QuotaExtraUsage = {
  enabled: boolean;
  used?: number;
  limit?: number;
  utilization?: number;
  currency?: string;
};

export type QuotaExtras = {
  resetCardsAvailable?: number;
  resetCardsApplicable?: number;
  creditsBalance?: string | number;
  creditsUnlimited?: boolean;
  extraUsage?: QuotaExtraUsage;
};

export type SavedQuotaAccountSummary = {
  accountKey: string;
  provider: QuotaProvider;
  displayAccount: string;
  label?: string;
  plan?: string;
  isActive: boolean;
  lastActiveAt: number;
  lastFetchedAt?: number;
  windows?: QuotaWindow[];
};

export type QuotaAccount = {
  provider: QuotaProvider;
  serviceName: string;
  status: QuotaAccountStatus;
  windows: QuotaWindow[];
  fetchedAt: number;
  failedAt?: number;
  reason?: string;
  source?: string;
  accountKey?: string;
  email?: string;
  plan?: string;
  extras?: QuotaExtras;
  savedAccounts?: SavedQuotaAccountSummary[];
  warningCode?: string;
};

export type QuotaHistoryPoint = { t: number; v: Record<string, number> };
export type QuotaHistory = Partial<Record<QuotaProvider, QuotaHistoryPoint[]>>;

export type QuotaSnapshot = {
  accounts: QuotaAccount[];
  history: QuotaHistory;
  updatedAt: number;
};

export type RefreshQuotaRequest = {
  provider?: QuotaProvider;
};

export type SwitchQuotaAccountRequest = {
  provider: QuotaProvider;
  accountKey: string;
  force?: boolean;
};

export type RemoveQuotaAccountRequest = {
  provider: QuotaProvider;
  accountKey: string;
};

export type SwitchQuotaAccountPreconditionError = {
  code: 'ACCOUNT_SWITCH_PRECONDITION';
  inFlightConversations: Array<{ id: string; title?: string; isTeam?: boolean }>;
  externalProcesses: Array<{ pid: number; name: string }>;
};
