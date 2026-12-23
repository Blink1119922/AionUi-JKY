/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

export type SkillTier = 'core' | 'role' | 'dormant';

export type AssistantRoleId = 'controller' | 'executor' | 'scout' | 'specialist';

export type SkillGovernanceSyncMode = 'preserve_overrides' | 'reset_to_template';

export interface SkillGovernanceSettings {
  observationDays: number;
}

export interface SkillPromptCost {
  rawDescriptionChars: number;
  injectedDescriptionChars: number;
  indexLineChars: number;
  truncated: boolean;
}

export interface SkillUsage30d {
  status: string;
  runtimeSessions: number;
  runtimeShowCount: number;
  runtimeCatCount: number;
  memorySessions: number;
  observedActiveDays: number;
  lastUsedAt: number | null;
  ageDays: number;
  observationDays: number;
  silentReadsUnobserved: boolean;
}

export interface SkillGovernanceSkillItem {
  name: string;
  description: string;
  source: 'builtin' | 'custom' | 'cron' | 'extension' | string;
  isBuiltin: boolean;
  isAutoInject: boolean;
  tier: SkillTier;
  tierSource: string;
  promptCost: SkillPromptCost;
  usage30d: SkillUsage30d;
  usedByAssistantIds: string[];
  usedByDisabledAssistantCount: number;
  canArchiveToExtra: boolean;
  archiveBlockers: string[];
}

export interface SkillRoleTemplate {
  skills: string[];
  disabledAutoInjectSkills: string[];
}

export type SkillRoleTemplatesMap = Record<AssistantRoleId, SkillRoleTemplate>;

export interface SkillAssistantTemplateDiff {
  added: string[];
  removed: string[];
}

export interface SkillGovernanceAssistantItem {
  assistantId: string;
  name: string;
  source: 'builtin' | 'generated' | 'user' | string;
  enabled: boolean;
  role: AssistantRoleId | null;
  skillsMode: 'auto' | 'fixed' | string;
  effectiveSkills: string[];
  templateDiff: SkillAssistantTemplateDiff;
}

export interface SkillAuditCoverage {
  runtimeLedger: boolean;
  memoryComplete: boolean;
  gaps: string[];
}

export interface SkillGovernanceSuggestion {
  id: string;
  skillName: string;
  action: string;
  reason: string;
  estimatedSavedChars: number;
  affectedAssistantIds: string[];
  canSuggestArchive: boolean;
}

export interface SkillAuditSnapshot {
  runId: string;
  generatedAt: string;
  stale: boolean;
  coverage: SkillAuditCoverage;
  suggestions: SkillGovernanceSuggestion[];
}

export interface SkillGovernanceBackupSummary {
  backupId: string;
  createdAt: number;
  summary: string;
  canRollback: boolean;
}

export interface SkillDormantExtraItem {
  skillName: string;
  description: string | null;
  archivedAt: number;
  extraPath: string;
  rowId?: string;
}

export interface SkillGovernanceOverview {
  revision: number;
  settings: SkillGovernanceSettings;
  indexFixedChars: number;
  skills: SkillGovernanceSkillItem[];
  roleTemplates: SkillRoleTemplatesMap;
  assistants: SkillGovernanceAssistantItem[];
  auditSnapshot: SkillAuditSnapshot | null;
  lastBackup: SkillGovernanceBackupSummary | null;
  dormantExtras: SkillDormantExtraItem[];
}

export interface SkillGovernanceAssistantOperation {
  assistantId: string;
  mode: 'delta' | 'set' | 'align_role';
  addSkills?: string[];
  removeSkills?: string[];
  skills?: string[];
  disabledAutoInjectSkills?: string[];
}

export type SkillGovernanceAction =
  | {
      type: 'set_config';
      skillTiers?: Record<string, SkillTier>;
      assistantRoles?: Record<string, AssistantRoleId | null>;
      observationDays?: number;
    }
  | {
      type: 'sync_role';
      role: AssistantRoleId;
      skills: string[];
      disabledAutoInjectSkills: string[];
      syncMode: SkillGovernanceSyncMode;
    }
  | {
      type: 'update_assistants';
      operations: SkillGovernanceAssistantOperation[];
    }
  | {
      type: 'apply_suggestions';
      suggestionIds: string[];
    };

export interface SkillGovernanceActionRequest {
  expectedRevision: number;
  action: SkillGovernanceAction;
}

export interface SkillGovernanceAffectedAssistant {
  assistantId: string;
  name: string;
  isBuiltin: boolean;
  willCreateClone: boolean;
  modeChange?: string | null;
  beforeCount: number;
  afterCount: number;
  added: string[];
  removed: string[];
  preservedOverrides: string[];
  charDelta: number;
}

export interface SkillGovernanceSkippedSuggestion {
  id?: string;
  skillName?: string;
  reason?: string;
  [key: string]: unknown;
}

export interface SkillGovernancePreviewResponse {
  revision: number;
  planDigest: string;
  affectedAssistants: SkillGovernanceAffectedAssistant[];
  skippedSuggestions: Array<string | SkillGovernanceSkippedSuggestion>;
  warnings: string[];
  totalCharDelta: number;
}

export interface SkillGovernanceApplyResponse {
  revision: number;
  operationId: string;
  backupId: string | null;
  updatedAssistantIds: string[];
  skippedSuggestions: Array<string | SkillGovernanceSkippedSuggestion>;
  warnings: string[];
}

export interface SkillGovernanceRollbackRequest {
  expectedRevision: number;
  force?: boolean;
}

export interface SkillGovernanceRollbackConflict {
  assistantId: string;
  name?: string;
  reason?: string;
  [key: string]: unknown;
}

export interface SkillGovernanceRollbackResponse {
  revision: number;
  restoredAssistantIds: string[];
  skippedDeletedAssistants: string[];
  conflicts: Array<string | SkillGovernanceRollbackConflict>;
}

export type SkillGovernanceRefreshStatus = 'ingested' | 'already_latest' | 'no_staging_file' | 'isolated_disabled';

export interface SkillGovernanceRefreshSuggestionsResponse {
  status: SkillGovernanceRefreshStatus;
  auditSnapshot: SkillAuditSnapshot | null;
}

export interface SkillGovernanceColdStandbyRequest {
  expectedRevision: number;
  action: 'archive' | 'restore';
  skillName: string;
  dryRun?: boolean;
}

export interface SkillGovernanceCliTargetStatus {
  name: string;
  targetPath: string;
  action: string;
  status: string;
}

export interface SkillGovernanceColdStandbyResponse {
  dryRun: boolean;
  revision: number;
  skillName: string;
  location: 'primary' | 'extra';
  blockers: string[];
  cliTargets: SkillGovernanceCliTargetStatus[];
}
