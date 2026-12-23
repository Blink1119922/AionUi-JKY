/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { describe, expect, it } from 'vitest';
import {
  buildLeaderIdleResetGlobalPolicyBody,
  buildTeamLeaderIdleResetPolicyBody,
  fromBackendAssistant,
  fromBackendTeam,
  isLeaderIdleResetSupportedBackend,
  normalizeLeaderAutoIdleResetReceipt,
  normalizeLeaderIdleResetGlobalPolicy,
  normalizeTeamLeaderIdleResetPolicy,
  normalizeTeamStatus,
  toBackendAssistant,
} from '@/common/adapter/teamMapper';

const contextResetReady = {
  context_reset: { supported: true, availability: 'ready' },
} as const;

describe('teamMapper', () => {
  describe('normalizeTeamStatus', () => {
    it.each([
      ['pending', 'pending'],
      ['idle', 'idle'],
      ['working', 'active'],
      ['thinking', 'active'],
      ['tool_use', 'active'],
      ['completed', 'completed'],
      ['error', 'failed'],
      ['dormant', 'dormant'],
      ['unknown', 'idle'],
      [undefined, 'idle'],
    ] as const)('maps backend status %s to UI status %s', (raw, expected) => {
      expect(normalizeTeamStatus(raw)).toBe(expected);
    });

    it('passes dormant through without collapsing to idle', () => {
      expect(normalizeTeamStatus('dormant')).toBe('dormant');
      expect(normalizeTeamStatus('idle')).toBe('idle');
    });
  });

  it('uses normalized status when mapping backend agents', () => {
    const assistant = fromBackendAssistant({
      ...contextResetReady,
      slot_id: 'slot-1',
      conversation_id: 'conversation-1',
      role: 'teammate',
      backend: 'claude',
      name: 'Worker',
      status: 'thinking',
    });

    expect(assistant.status).toBe('active');
  });

  it('maps backend agent fields into assistant-first frontend runtime fields', () => {
    const assistant = fromBackendAssistant({
      ...contextResetReady,
      slot_id: 'slot-1',
      conversation_id: 'conversation-1',
      role: 'teammate',
      assistant_backend: 'codex',
      backend: 'claude',
      assistant_name: 'Writer',
      agent_type: 'claude',
      agent_name: 'Worker',
      status: 'idle',
    });

    expect(assistant.assistant_backend).toBe('codex');
    expect(assistant.assistant_name).toBe('Writer');
    expect(assistant).not.toHaveProperty('agent_type');
    expect(assistant).not.toHaveProperty('agent_name');
  });

  it('prefers assistant-first team response fields while keeping legacy aliases hydrated', () => {
    const team = fromBackendTeam({
      id: 'team-1',
      name: 'Alpha',
      workspace: '/tmp/ws',
      workspace_mode: 'shared',
      leader_assistant_id: 'slot-lead',
      assistants: [
        {
          ...contextResetReady,
          slot_id: 'slot-lead',
          conversation_id: 'conv-1',
          role: 'leader',
          assistant_backend: 'codex',
          assistant_name: 'Lead',
          status: 'idle',
        },
      ],
      created_at: 1,
      updated_at: 2,
    });

    expect(team.leader_assistant_id).toBe('slot-lead');
    expect(team.leader_agent_id).toBe('slot-lead');
    expect(team.assistants).toHaveLength(1);
    expect(team.agents).toHaveLength(1);
  });

  it('prefers the concrete backend over generic agent_type when hydrating assistant runtime fields', () => {
    const assistant = fromBackendAssistant({
      ...contextResetReady,
      slot_id: 'slot-1',
      conversation_id: 'conversation-1',
      role: 'teammate',
      backend: 'claude',
      agent_type: 'acp',
      agent_name: 'Worker',
      status: 'idle',
    });

    expect(assistant.assistant_backend).toBe('claude');
    expect(assistant).not.toHaveProperty('conversation_type');
  });

  it('hydrates assistant identity from assistant_id', () => {
    expect(
      fromBackendAssistant({
        ...contextResetReady,
        slot_id: 'slot-1',
        conversation_id: 'conversation-1',
        role: 'teammate',
        backend: 'aionrs',
        name: 'Worker',
        assistant_id: 'assistant-1',
      }).assistant_id
    ).toBe('assistant-1');
  });

  it('ignores legacy custom_agent_id when assistant_id is absent from the backend payload', () => {
    expect(
      fromBackendAssistant({
        ...contextResetReady,
        slot_id: 'slot-2',
        conversation_id: 'conversation-2',
        role: 'teammate',
        backend: 'aionrs',
        name: 'Worker',
        custom_agent_id: 'assistant-legacy',
      }).assistant_id
    ).toBeUndefined();
  });

  it('preserves assistant identity when serializing agents back to the backend payload', () => {
    expect(
      toBackendAssistant({
        role: 'leader',
        assistant_backend: 'aionrs',
        assistant_name: 'Aion CLI',
        status: 'pending',
        assistant_id: 'assistant-1',
      })
    ).toMatchObject({
      name: 'Aion CLI',
      role: 'lead',
      assistant_id: 'assistant-1',
    });
  });

  it('rejects a backend payload that omits the required context-reset capability', () => {
    expect(() =>
      fromBackendAssistant({
        slot_id: 'slot-1',
        conversation_id: 'conversation-1',
        role: 'teammate',
        backend: 'claude',
        name: 'Worker',
      })
    ).toThrow('Invalid team context-reset capability');
  });

  it('omits backend and empty/auto model for assistant-led payloads so Core resolves them via C2 priority chain', () => {
    const withExplicitModel = toBackendAssistant({
      role: 'teammate',
      assistant_backend: 'codex',
      assistant_name: 'Writer',
      status: 'pending',
      assistant_id: 'assistant-writer',
      model: 'gpt-5',
    });
    expect(withExplicitModel).not.toHaveProperty('backend');
    expect(withExplicitModel.model).toBe('gpt-5');

    const withAutoModel = toBackendAssistant({
      role: 'teammate',
      assistant_name: 'Qwen Worker',
      assistant_id: 'assistant-qwen',
    });
    expect(withAutoModel).not.toHaveProperty('backend');
    expect(withAutoModel).not.toHaveProperty('model');
  });

  it('rejects new team payloads without assistant identity', () => {
    expect(() =>
      toBackendAssistant({
        role: 'teammate',
        assistant_backend: 'acp',
        assistant_name: 'Legacy Worker',
        status: 'pending',
        model: 'claude',
      })
    ).toThrow('assistant_id is required');
  });

  describe('leader_context_reset and context_reset_state mapping (Ticket 14)', () => {
    it('hydrates leader_context_reset for Antigravity leader while preserving context_reset as leader_not_targetable', () => {
      const leader = fromBackendAssistant({
        slot_id: 'slot-lead',
        conversation_id: 'conv-lead',
        role: 'lead',
        assistant_backend: 'antigravity',
        assistant_name: 'AGY Lead',
        status: 'dormant',
        context_reset: { supported: false, availability: 'leader_not_targetable' },
        leader_context_reset: { supported: true, availability: 'dormant' },
        context_reset_state: {
          binding_state: 'backend_bound',
          new_backend_session_id: 'ses_lead_1',
          handoff_state: 'version_read',
          boot_generation: 7,
          state_version: 2,
        },
      });

      expect(leader.role).toBe('leader');
      expect(leader.context_reset).toEqual({ supported: false, availability: 'leader_not_targetable' });
      expect(leader.leader_context_reset).toEqual({ supported: true, availability: 'dormant' });
      expect(leader.context_reset_state).toMatchObject({
        binding_state: 'backend_bound',
        new_backend_session_id: 'ses_lead_1',
        handoff_state: 'version_read',
        boot_generation: 7,
        state_version: 2,
      });
    });

    it('unlocks Antigravity, Codex, and Claude leaders case-insensitively while rejecting unsupported backends and non-leaders (007)', () => {
      for (const backend of ['antigravity', 'Antigravity', 'codex', 'Codex', 'claude', 'CLAUDE'] as const) {
        const leader = fromBackendAssistant({
          slot_id: `slot-${backend}`,
          conversation_id: `conv-${backend}`,
          role: 'lead',
          assistant_backend: backend,
          assistant_name: `${backend} Lead`,
          status: 'idle',
          context_reset: { supported: false, availability: 'leader_not_targetable' },
          leader_context_reset: { supported: true, availability: 'ready' },
        });

        expect(leader.leader_context_reset).toEqual({ supported: true, availability: 'ready' });
      }

      for (const unsupportedBackend of ['aionrs', 'AIONRS', 'qwen', 'gemini', 'custom-acp'] as const) {
        const leader = fromBackendAssistant({
          slot_id: `slot-${unsupportedBackend}`,
          conversation_id: `conv-${unsupportedBackend}`,
          role: 'lead',
          assistant_backend: unsupportedBackend,
          assistant_name: `${unsupportedBackend} Lead`,
          status: 'idle',
          context_reset: { supported: false, availability: 'leader_not_targetable' },
          leader_context_reset: { supported: true, availability: 'ready' },
        });

        expect(leader.leader_context_reset).toEqual({ supported: false, availability: 'unsupported' });
      }

      const nonLeader = fromBackendAssistant({
        slot_id: 'slot-teammate',
        conversation_id: 'conv-teammate',
        role: 'teammate',
        assistant_backend: 'codex',
        assistant_name: 'Codex Worker',
        status: 'idle',
        context_reset: { supported: true, availability: 'ready' },
        leader_context_reset: { supported: true, availability: 'ready' },
      });
      expect(nonLeader.leader_context_reset).toEqual({ supported: false, availability: 'leader_not_targetable' });
    });

    it('rejects malformed leader_context_reset or context_reset_state payloads', () => {
      expect(() =>
        fromBackendAssistant({
          ...contextResetReady,
          slot_id: 'slot-lead',
          conversation_id: 'conv-lead',
          role: 'lead',
          assistant_backend: 'antigravity',
          assistant_name: 'AGY Lead',
          leader_context_reset: { supported: 'yes', availability: 'ready' },
        })
      ).toThrow('Invalid team leader context-reset capability');

      expect(() =>
        fromBackendAssistant({
          ...contextResetReady,
          slot_id: 'slot-1',
          conversation_id: 'conv-1',
          role: 'teammate',
          assistant_backend: 'antigravity',
          assistant_name: 'Worker',
          context_reset_state: { binding_state: 'invalid', handoff_state: 'none' },
        })
      ).toThrow('Invalid context-reset state');
    });
  });

  describe('context governance wire fields (Ticket 03)', () => {
    it('maps populated context governance fields from backend agent response', () => {
      const assistant = fromBackendAssistant({
        ...contextResetReady,
        slot_id: 'slot-worker',
        conversation_id: 'conv-worker',
        role: 'teammate',
        assistant_backend: 'aionrs',
        assistant_name: 'Worker',
        status: 'idle',
        awaiting_context_reset: true,
        compaction_count: 2,
        context_warning: 'yellow',
        completed_module_task_id: 'task-42',
        completed_module_subject: '  Auth API module  ',
        context_reset_epoch: 3,
      });

      expect(assistant.awaiting_context_reset).toBe(true);
      expect(assistant.compaction_count).toBe(2);
      expect(assistant.context_warning).toBe('yellow');
      expect(assistant.completed_module_task_id).toBe('task-42');
      expect(assistant.completed_module_subject).toBe('Auth API module');
      expect(assistant.context_reset_epoch).toBe(3);
    });

    it('falls back to safe governance defaults when fields are absent or invalid', () => {
      const omitted = fromBackendAssistant({
        ...contextResetReady,
        slot_id: 'slot-default',
        conversation_id: 'conv-default',
        role: 'teammate',
        assistant_backend: 'claude',
        assistant_name: 'Claude Worker',
        status: 'idle',
      });

      expect(omitted.awaiting_context_reset).toBe(false);
      expect(omitted.compaction_count).toBe(0);
      expect(omitted.context_warning).toBe('none');
      expect(omitted.completed_module_task_id).toBeNull();
      expect(omitted.completed_module_subject).toBeNull();
      expect(omitted.context_reset_epoch).toBe(0);

      const malformed = fromBackendAssistant({
        ...contextResetReady,
        slot_id: 'slot-invalid',
        conversation_id: 'conv-invalid',
        role: 'teammate',
        assistant_backend: 'codex',
        assistant_name: 'Codex Worker',
        status: 'idle',
        awaiting_context_reset: 'yes',
        compaction_count: -4,
        context_warning: 'red',
        completed_module_task_id: '',
        completed_module_subject: '   ',
        context_reset_epoch: Number.NaN,
      });

      expect(malformed.awaiting_context_reset).toBe(false);
      expect(malformed.compaction_count).toBe(0);
      expect(malformed.context_warning).toBe('none');
      expect(malformed.completed_module_task_id).toBeNull();
      expect(malformed.completed_module_subject).toBeNull();
      expect(malformed.context_reset_epoch).toBe(0);
      expect(malformed.auto_reset_attempted_epoch).toBeNull();
      expect(malformed.auto_reset_blocked_reason).toBeNull();
      expect(malformed.auto_reset_candidate_paths).toEqual([]);
    });

    it('maps auto-reset governance block fields and candidate paths (002)', () => {
      for (const [rawReason, expectedReason] of [
        ['missing_path', 'missing_path'],
        ['ambiguous_paths', 'ambiguous_paths'],
        ['unreadable_file', 'unreadable_file'],
        ['MissingPath', 'missing_path'],
        ['AmbiguousPaths', 'ambiguous_paths'],
        ['UnreadableFile', 'unreadable_file'],
      ] as const) {
        const blocked = fromBackendAssistant({
          ...contextResetReady,
          slot_id: 'slot-blocked',
          conversation_id: 'conv-blocked',
          role: 'teammate',
          assistant_backend: 'codex',
          assistant_name: 'Worker',
          status: 'idle',
          awaiting_context_reset: true,
          context_reset_epoch: 4,
          auto_reset_attempted_epoch: 4,
          auto_reset_blocked_reason: rawReason,
          auto_reset_candidate_paths: [' .scratch/handoff-a.md ', '', '  ', '.scratch/handoff-b.md', 42],
        });

        expect(blocked.auto_reset_attempted_epoch).toBe(4);
        expect(blocked.auto_reset_blocked_reason).toBe(expectedReason);
        expect(blocked.auto_reset_candidate_paths).toEqual(['.scratch/handoff-a.md', '.scratch/handoff-b.md']);
      }

      const unknownReason = fromBackendAssistant({
        ...contextResetReady,
        slot_id: 'slot-unknown',
        conversation_id: 'conv-unknown',
        role: 'teammate',
        assistant_backend: 'claude',
        assistant_name: 'Worker',
        status: 'idle',
        auto_reset_attempted_epoch: -1,
        auto_reset_blocked_reason: 'other_reason',
        auto_reset_candidate_paths: 'not-an-array',
      });
      expect(unknownReason.auto_reset_attempted_epoch).toBeNull();
      expect(unknownReason.auto_reset_blocked_reason).toBeNull();
      expect(unknownReason.auto_reset_candidate_paths).toEqual([]);
    });
  });

  describe('deputy leader field mapping (022)', () => {
    it('maps deputy=true on teammates while keeping TeammateRole strictly teammate and defaulting omitted/malformed values to false', () => {
      const deputy = fromBackendAssistant({
        ...contextResetReady,
        slot_id: 'slot-deputy',
        conversation_id: 'conv-deputy',
        role: 'teammate',
        deputy: true,
        assistant_backend: 'codex',
        assistant_name: 'Deputy Worker',
        status: 'idle',
      });
      expect(deputy.role).toBe('teammate');
      expect(deputy.deputy).toBe(true);

      const regular = fromBackendAssistant({
        ...contextResetReady,
        slot_id: 'slot-regular',
        conversation_id: 'conv-regular',
        role: 'teammate',
        assistant_backend: 'claude',
        assistant_name: 'Regular Worker',
        status: 'idle',
      });
      expect(regular.deputy).toBe(false);

      const malformed = fromBackendAssistant({
        ...contextResetReady,
        slot_id: 'slot-malformed',
        conversation_id: 'conv-malformed',
        role: 'teammate',
        deputy: 'yes',
        assistant_backend: 'aionrs',
        assistant_name: 'AionRS Worker',
        status: 'idle',
      });
      expect(malformed.deputy).toBe(false);

      // Defense-in-depth: main leader can never carry deputy=true even if backend payload is corrupted.
      const leadWithCorruptDeputy = fromBackendAssistant({
        ...contextResetReady,
        slot_id: 'slot-lead',
        conversation_id: 'conv-lead',
        role: 'lead',
        deputy: true,
        assistant_backend: 'antigravity',
        assistant_name: 'Lead',
        status: 'idle',
      });
      expect(leadWithCorruptDeputy.role).toBe('leader');
      expect(leadWithCorruptDeputy.deputy).toBe(false);
    });
  });

  describe('leader idle auto-reset receipt and policy mapping (028)', () => {
    it('hydrates valid last_auto_idle_reset on leaders and explicitly sets null when omitted, malformed, or on teammates', () => {
      const leaderWithReceipt = fromBackendAssistant({
        ...contextResetReady,
        slot_id: 'slot-lead',
        conversation_id: 'conv-lead',
        role: 'lead',
        assistant_backend: 'antigravity',
        assistant_name: 'AGY Lead',
        status: 'dormant',
        last_auto_idle_reset: {
          reset_at_ms: 1_760_000_000_000,
          idle_hours: 12,
          reason: 'idle_timeout',
        },
      });
      expect(leaderWithReceipt.last_auto_idle_reset).toEqual({
        reset_at_ms: 1_760_000_000_000,
        idle_hours: 12,
        reason: 'idle_timeout',
      });

      const leaderAfterManualReset = fromBackendAssistant({
        ...contextResetReady,
        slot_id: 'slot-lead',
        conversation_id: 'conv-lead',
        role: 'lead',
        assistant_backend: 'antigravity',
        assistant_name: 'AGY Lead',
        status: 'idle',
      });
      expect(leaderAfterManualReset.last_auto_idle_reset).toBeNull();

      const teammateWithCorruptReceipt = fromBackendAssistant({
        ...contextResetReady,
        slot_id: 'slot-worker',
        conversation_id: 'conv-worker',
        role: 'teammate',
        assistant_backend: 'codex',
        assistant_name: 'Worker',
        status: 'idle',
        last_auto_idle_reset: {
          reset_at_ms: 1_760_000_000_000,
          idle_hours: 12,
          reason: 'idle_timeout',
        },
      });
      expect(teammateWithCorruptReceipt.last_auto_idle_reset).toBeNull();

      expect(normalizeLeaderAutoIdleResetReceipt(undefined)).toBeNull();
      expect(normalizeLeaderAutoIdleResetReceipt(null)).toBeNull();
      expect(
        normalizeLeaderAutoIdleResetReceipt({ reset_at_ms: 0, idle_hours: 12, reason: 'idle_timeout' })
      ).toBeNull();
      expect(
        normalizeLeaderAutoIdleResetReceipt({ reset_at_ms: 1000, idle_hours: 0, reason: 'idle_timeout' })
      ).toBeNull();
      expect(
        normalizeLeaderAutoIdleResetReceipt({ reset_at_ms: 1000, idle_hours: 721, reason: 'idle_timeout' })
      ).toBeNull();
      expect(
        normalizeLeaderAutoIdleResetReceipt({ reset_at_ms: 1000, idle_hours: 12.5, reason: 'idle_timeout' })
      ).toBeNull();
      expect(normalizeLeaderAutoIdleResetReceipt({ reset_at_ms: 1000, idle_hours: 12, reason: 'manual' })).toBeNull();
    });

    it('normalizes and builds global/team idle reset policies and backend whitelist accurately', () => {
      expect(normalizeLeaderIdleResetGlobalPolicy(undefined)).toEqual({
        enabled: false,
        idle_hours: 12,
        require_no_active_tasks: true,
      });
      expect(
        buildLeaderIdleResetGlobalPolicyBody({
          enabled: true,
          idle_hours: 900,
          require_no_active_tasks: false,
        })
      ).toEqual({
        enabled: true,
        idle_hours: 720,
        require_no_active_tasks: false,
      });

      expect(normalizeTeamLeaderIdleResetPolicy(undefined)).toEqual({ mode: 'inherit' });
      expect(normalizeTeamLeaderIdleResetPolicy({ mode: 'disabled' })).toEqual({ mode: 'disabled' });
      expect(
        normalizeTeamLeaderIdleResetPolicy({ mode: 'custom', idle_hours: 48, require_no_active_tasks: false })
      ).toEqual({
        mode: 'custom',
        idle_hours: 48,
        require_no_active_tasks: false,
      });
      expect(buildTeamLeaderIdleResetPolicyBody({ mode: 'inherit' })).toEqual({ mode: 'inherit' });
      expect(buildTeamLeaderIdleResetPolicyBody({ mode: 'disabled' })).toEqual({ mode: 'disabled' });
      expect(
        buildTeamLeaderIdleResetPolicyBody({ mode: 'custom', idle_hours: -5, require_no_active_tasks: true })
      ).toEqual({
        mode: 'custom',
        idle_hours: 1,
        require_no_active_tasks: true,
      });

      expect(isLeaderIdleResetSupportedBackend('antigravity')).toBe(true);
      expect(isLeaderIdleResetSupportedBackend('Codex')).toBe(true);
      expect(isLeaderIdleResetSupportedBackend('CLAUDE')).toBe(true);
      expect(isLeaderIdleResetSupportedBackend('aionrs')).toBe(false);
      expect(isLeaderIdleResetSupportedBackend('qwen')).toBe(false);
      expect(isLeaderIdleResetSupportedBackend(undefined)).toBe(false);
    });
  });
});
