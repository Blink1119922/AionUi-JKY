/**
 * @vitest-environment node
 */

import { describe, expect, it } from 'vitest';
import { BackendHttpError } from '@/common/adapter/httpBridge';
import {
  buildContextResetRequestBody,
  buildHandoffSkipRequestBody,
  capturePendingResetKeyBaseline,
  createEmptyContextResetSnapshot,
  evaluatePendingResetKeyAgainstObservedState,
  extractContextResetStateFromOutcome,
  fromOptionalContextResetState,
  isConfirmedBusyPreClearRejection,
  isConfirmedPreClearRejection,
  mergeContextResetSnapshot,
  mergeContextResetState,
  parseContextResetState,
  resolveHonestBindingView,
} from '@/common/types/contextReset';

describe('contextReset shared state & monotonic merger', () => {
  describe('resolveHonestBindingView', () => {
    it('returns bound view only when binding_state is backend_bound AND new_backend_session_id is non-empty', () => {
      expect(
        resolveHonestBindingView({
          binding_state: 'backend_bound',
          new_backend_session_id: '  ses_acp_001  ',
        })
      ).toEqual({
        kind: 'bound',
        sessionId: 'ses_acp_001',
      });
    });

    it('never fakes bound when new_backend_session_id is null, undefined, or blank', () => {
      expect(
        resolveHonestBindingView({
          binding_state: 'anchor_cleared_awaiting_first_turn',
          new_backend_session_id: null,
        })
      ).toEqual({ kind: 'awaiting_first_turn' });

      expect(
        resolveHonestBindingView({
          binding_state: 'backend_bound',
          new_backend_session_id: '',
        })
      ).toEqual({ kind: 'awaiting_first_turn' });

      expect(
        resolveHonestBindingView({
          binding_state: 'backend_bound',
          new_backend_session_id: '   ',
        })
      ).toEqual({ kind: 'awaiting_first_turn' });

      expect(
        resolveHonestBindingView({
          binding_state: 'backend_bound',
          new_backend_session_id: undefined,
        })
      ).toEqual({ kind: 'awaiting_first_turn' });
    });
  });

  describe('parseContextResetState & extractors', () => {
    it('validates all binding and handoff states and normalizes failure_reason aliases', () => {
      const parsed = parseContextResetState({
        binding_state: 'backend_bound',
        new_backend_session_id: 'ses_123',
        handoff_state: 'failed_awaiting_retry',
        handoff_path: '.scratch/handoff.md',
        preserved_unread_count: 3,
        request_id: 'req-1',
        boot_generation: 42,
        state_version: 5,
        error: 'Permission denied reading handoff file',
      });

      expect(parsed).toMatchObject({
        binding_state: 'backend_bound',
        new_backend_session_id: 'ses_123',
        handoff_state: 'failed_awaiting_retry',
        handoff_path: '.scratch/handoff.md',
        preserved_unread_count: 3,
        request_id: 'req-1',
        boot_generation: 42,
        state_version: 5,
        failure_reason: 'Permission denied reading handoff file',
      });

      const dormantParsed = parseContextResetState({
        reset_status: 'completed',
        runtime_status: 'dormant',
        binding_state: 'anchor_cleared_awaiting_first_turn',
        new_backend_session_id: null,
        handoff_state: 'none',
        preserved_unread_count: 2,
        request_id: 'req-dormant',
        boot_generation: '42',
        state_version: 1,
      });
      expect(dormantParsed.runtime_status).toBe('dormant');
      expect(dormantParsed.binding_state).toBe('anchor_cleared_awaiting_first_turn');
      expect(dormantParsed.preserved_unread_count).toBe(2);
    });

    it('rejects malformed binding_state or handoff_state', () => {
      expect(() =>
        parseContextResetState({
          binding_state: 'unknown_state',
          handoff_state: 'none',
        })
      ).toThrow('Invalid context-reset state');

      expect(() =>
        parseContextResetState({
          binding_state: 'backend_bound',
          handoff_state: 'bogus_handoff',
        })
      ).toThrow('Invalid context-reset state');
    });

    it('returns null for legacy-only or not_applied outcomes', () => {
      expect(
        extractContextResetStateFromOutcome({
          reset_status: 'completed',
          runtime_status: 'ready',
          preserved_unread_count: 1,
        })
      ).toBeNull();

      expect(
        extractContextResetStateFromOutcome({
          reset_status: 'not_applied',
          binding_state: 'backend_bound',
          handoff_state: 'none',
        })
      ).toBeNull();

      expect(fromOptionalContextResetState(null)).toBeNull();
      expect(fromOptionalContextResetState({ context_reset_state: null })).toBeNull();
    });
  });

  describe('monotonic (boot_generation, state_version) merging', () => {
    it('ignores out-of-order lower state_version within the same boot_generation', () => {
      const v3 = parseContextResetState({
        binding_state: 'backend_bound',
        new_backend_session_id: 'ses_v3',
        handoff_state: 'version_read',
        boot_generation: 10,
        state_version: 3,
      });
      const staleV2 = parseContextResetState({
        binding_state: 'backend_bound',
        new_backend_session_id: 'ses_v3',
        handoff_state: 'dispatched',
        boot_generation: 10,
        state_version: 2,
      });

      expect(mergeContextResetState(v3, staleV2)).toBe(v3);
    });

    it('accepts reset state_version when numeric boot_generation increases after backend restart and blocks old generation', () => {
      let snap = createEmptyContextResetSnapshot(
        parseContextResetState({
          binding_state: 'backend_bound',
          new_backend_session_id: 'ses_old',
          handoff_state: 'dispatched',
          boot_generation: 100,
          state_version: 9,
        })
      );

      const restartedV1 = parseContextResetState({
        binding_state: 'backend_bound',
        new_backend_session_id: 'ses_restarted',
        handoff_state: 'failed_awaiting_retry',
        boot_generation: 101,
        state_version: 1,
      });
      snap = mergeContextResetSnapshot(snap, restartedV1);
      expect(snap.state).toEqual(restartedV1);
      expect(snap.supersededGenerations).toContain('100');

      const lateOldGenerationV10 = parseContextResetState({
        binding_state: 'backend_bound',
        new_backend_session_id: 'ses_old',
        handoff_state: 'version_read',
        boot_generation: 100,
        state_version: 10,
      });
      const afterLate = mergeContextResetSnapshot(snap, lateOldGenerationV10);
      expect(afterLate.state).toEqual(restartedV1);
    });

    it('handles opaque UUID boot_generation across reconnects without allowing superseded generations to revert state', () => {
      let snap = createEmptyContextResetSnapshot(
        parseContextResetState({
          binding_state: 'backend_bound',
          new_backend_session_id: 'ses_uuid_1',
          handoff_state: 'dispatched',
          boot_generation: 'boot-uuid-alpha',
          state_version: 7,
        })
      );

      const postReconnect = parseContextResetState({
        binding_state: 'backend_bound',
        new_backend_session_id: 'ses_uuid_1',
        handoff_state: 'pending_probe_confirmation',
        boot_generation: 'boot-uuid-beta',
        state_version: 1,
      });

      // Blocked when generation switch is disallowed (in-flight pre-reconnect poll)
      expect(mergeContextResetSnapshot(snap, postReconnect, { allowGenerationChange: false }).state).toEqual(
        snap.state
      );

      // Accepted on reconnect refresh
      snap = mergeContextResetSnapshot(snap, postReconnect, { allowGenerationChange: true });
      expect(snap.state).toEqual(postReconnect);
      expect(snap.supersededGenerations).toContain('boot-uuid-alpha');

      // Late response from superseded 'boot-uuid-alpha' is rejected even with allowGenerationChange: true
      const lateAlpha = parseContextResetState({
        binding_state: 'backend_bound',
        new_backend_session_id: 'ses_uuid_1',
        handoff_state: 'version_read',
        boot_generation: 'boot-uuid-alpha',
        state_version: 99,
      });
      expect(mergeContextResetSnapshot(snap, lateAlpha, { allowGenerationChange: true }).state).toEqual(postReconnect);
    });
  });

  describe('request body builders', () => {
    it('strips route ids and preserves explicit handoff_path & idempotency_key', () => {
      const body = buildContextResetRequestBody({
        handoff_path: '  .scratch/handoff.md  ',
        idempotency_key: '  idem-fixed-1  ',
      });
      expect(body).toEqual({
        handoff_path: '.scratch/handoff.md',
        idempotency_key: 'idem-fixed-1',
      });

      const emptyBody = buildContextResetRequestBody({ handoff_path: '   ' });
      expect(emptyBody).not.toHaveProperty('handoff_path');
      expect(emptyBody.idempotency_key).toMatch(/^ctxreset-/);

      const skipBody = buildHandoffSkipRequestBody({ idempotency_key: 'skip-key-1' });
      expect(skipBody).toEqual({ idempotency_key: 'skip-key-1' });
    });
  });

  describe('isConfirmedPreClearRejection & requestSeq ordering (Round 2 regressions)', () => {
    it('classifies deterministic pre-clear 4xx diagnostics as true and uncertain network/5xx/CAS errors as false', () => {
      expect(isConfirmedPreClearRejection(new TypeError('Failed to fetch'))).toBe(false);
      expect(
        isConfirmedPreClearRejection(
          new BackendHttpError({
            method: 'POST',
            path: '/api/conversations/c1/context/reset',
            status: 502,
            body: { code: 'BAD_GATEWAY', error: 'Proxy timeout' },
          })
        )
      ).toBe(false);
      expect(
        isConfirmedPreClearRejection(
          new BackendHttpError({
            method: 'POST',
            path: '/api/conversations/c1/context/reset',
            status: 503,
            body: { code: 'UPSTREAM_BUSY', error: 'Upstream busy' },
          })
        )
      ).toBe(false);
      expect(
        isConfirmedBusyPreClearRejection(
          new BackendHttpError({
            method: 'POST',
            path: '/api/conversations/c1/context/reset',
            status: 503,
            body: { code: 'UPSTREAM_BUSY', error: 'Upstream busy' },
          })
        )
      ).toBe(false);
      expect(
        isConfirmedPreClearRejection(
          new BackendHttpError({
            method: 'POST',
            path: '/api/conversations/c1/context/reset',
            status: 409,
            body: { code: 'IDEMPOTENCY_IN_FLIGHT_BUSY', error: 'Still executing' },
          })
        )
      ).toBe(false);
      expect(
        isConfirmedBusyPreClearRejection(
          new BackendHttpError({
            method: 'POST',
            path: '/api/conversations/c1/context/reset',
            status: 409,
            body: { code: 'IDEMPOTENCY_IN_FLIGHT_BUSY', error: 'Still executing' },
          })
        )
      ).toBe(false);
      expect(
        isConfirmedPreClearRejection(
          new BackendHttpError({
            method: 'POST',
            path: '/api/conversations/c1/context/reset',
            status: 409,
            body: { code: 'anchor_cas_conflict', error: 'CAS conflict' },
          })
        )
      ).toBe(false);
      expect(
        isConfirmedPreClearRejection(
          new BackendHttpError({
            method: 'POST',
            path: '/api/conversations/c1/context/reset',
            status: 409,
            body: { code: '', error: 'Unknown conflict' },
          })
        )
      ).toBe(false);

      expect(
        isConfirmedPreClearRejection(
          new BackendHttpError({
            method: 'POST',
            path: '/api/conversations/c1/context/reset',
            status: 422,
            body: { code: 'handoff_path_outside_allowed_roots', error: 'Invalid path' },
          })
        )
      ).toBe(true);
      expect(
        isConfirmedPreClearRejection(
          new BackendHttpError({
            method: 'POST',
            path: '/api/conversations/c1/context/reset',
            status: 409,
            body: { code: 'TEAM_MEMBER_BUSY', error: 'Member busy' },
          })
        )
      ).toBe(true);
      expect(
        isConfirmedBusyPreClearRejection(
          new BackendHttpError({
            method: 'POST',
            path: '/api/conversations/c1/context/reset',
            status: 409,
            body: { code: 'CONVERSATION_BUSY', error: 'Conversation busy' },
          })
        )
      ).toBe(true);
      expect(
        isConfirmedPreClearRejection(
          new BackendHttpError({
            method: 'POST',
            path: '/api/conversations/c1/context/reset',
            status: 404,
            body: { code: 'NOT_FOUND', error: 'Not found' },
          })
        )
      ).toBe(true);
    });

    it('prevents an older out-of-order request carrying an unseen string generation from overwriting a newer generation while allowing new resets after clearOnNull on the same generation', () => {
      let snap = createEmptyContextResetSnapshot(null);

      // Reconnect #2 (requestSeq: 2) finishes first with new generation v1
      const newGenV1 = parseContextResetState({
        binding_state: 'backend_bound',
        new_backend_session_id: 'ses_new',
        handoff_state: 'dispatched',
        boot_generation: 'boot-gen-new',
        state_version: 1,
      });
      snap = mergeContextResetSnapshot(snap, newGenV1, { allowGenerationChange: true, requestSeq: 2 });
      expect(snap.state).toEqual(newGenV1);

      // Reconnect #1 (requestSeq: 1) arrives late with an unseen old string generation v9
      const lateOldGenV9 = parseContextResetState({
        binding_state: 'backend_bound',
        new_backend_session_id: 'ses_old',
        handoff_state: 'failed_awaiting_retry',
        boot_generation: 'boot-gen-old-unseen',
        state_version: 9,
      });
      snap = mergeContextResetSnapshot(snap, lateOldGenV9, { allowGenerationChange: true, requestSeq: 1 });
      expect(snap.state).toEqual(newGenV1);
      expect(snap.supersededGenerations).not.toContain('boot-gen-old-unseen');

      // Subsequent update on new generation v2 (requestSeq: 3) succeeds cleanly
      const newGenV2 = parseContextResetState({
        binding_state: 'backend_bound',
        new_backend_session_id: 'ses_new',
        handoff_state: 'version_read',
        boot_generation: 'boot-gen-new',
        state_version: 2,
      });
      snap = mergeContextResetSnapshot(snap, newGenV2, { allowGenerationChange: false, requestSeq: 3 });
      expect(snap.state).toEqual(newGenV2);

      // Stale null (requestSeq: 1) is ignored, whereas newer reconnect null (requestSeq: 5) clears state
      expect(mergeContextResetSnapshot(snap, null, { clearOnNull: true, requestSeq: 1 }).state).toEqual(newGenV2);
      snap = mergeContextResetSnapshot(snap, null, { clearOnNull: true, requestSeq: 5 });
      expect(snap.state).toBeNull();
      expect(snap.supersededGenerations).not.toContain('boot-gen-new');

      // Pre-clear stale response (requestSeq: 4) is still blocked after clearOnNull
      expect(
        mergeContextResetSnapshot(snap, newGenV2, { allowGenerationChange: true, requestSeq: 4 }).state
      ).toBeNull();

      // A brand-new reset receipt on the SAME backend generation ('boot-gen-new'), with or without requestSeq, is visible!
      const freshSameGenReceipt = parseContextResetState({
        request_id: 'req-fresh-same-gen',
        binding_state: 'backend_bound',
        new_backend_session_id: 'ses_new_after_clear',
        handoff_state: 'failed_awaiting_retry',
        boot_generation: 'boot-gen-new',
        state_version: 1,
      });
      expect(mergeContextResetSnapshot(snap, freshSameGenReceipt).state).toEqual(freshSameGenReceipt);
      expect(mergeContextResetSnapshot(snap, freshSameGenReceipt, { requestSeq: 6 }).state).toEqual(
        freshSameGenReceipt
      );
    });

    it('keeps pending idempotency key when an old request advances its own handoff or hydrates late, rotating only when a new reset takes effect', () => {
      const oldDispatched = parseContextResetState({
        request_id: 'req-old-0',
        binding_state: 'backend_bound',
        new_backend_session_id: 'ses_old_0',
        handoff_state: 'dispatched',
        boot_generation: 'G1',
        state_version: 1,
      });
      const oldVersionRead = parseContextResetState({
        request_id: 'req-old-0',
        binding_state: 'backend_bound',
        new_backend_session_id: 'ses_old_0',
        handoff_state: 'version_read',
        boot_generation: 'G1',
        state_version: 2,
      });
      const newResetReceipt = parseContextResetState({
        request_id: 'req-new-1',
        binding_state: 'backend_bound',
        new_backend_session_id: 'ses_new_1',
        handoff_state: 'none',
        boot_generation: 'G1',
        state_version: 3,
      });

      // 1. Hydrated baseline on oldDispatched -> oldVersionRead keeps pending key ('unchanged'), newResetReceipt rotates ('confirmed')
      const hydratedBase = capturePendingResetKeyBaseline(oldDispatched, true);
      expect(evaluatePendingResetKeyAgainstObservedState(hydratedBase, 'ctxreset-k1', oldVersionRead, true)).toBe(
        'unchanged'
      );
      expect(evaluatePendingResetKeyAgainstObservedState(hydratedBase, 'ctxreset-k1', newResetReceipt, true)).toBe(
        'confirmed'
      );

      // 2. Unhydrated baseline (submitted before mount GET finished) -> first glimpse of oldDispatched returns 'hydrate_baseline' (NOT 'confirmed')
      const unhydratedBase = capturePendingResetKeyBaseline(null, false);
      expect(evaluatePendingResetKeyAgainstObservedState(unhydratedBase, 'ctxreset-k1', oldDispatched, true)).toBe(
        'hydrate_baseline'
      );
    });

    it('preserves dormant runtime_status across POST receipt, same-version GET auto-refresh, and re-entry GET hydration', () => {
      const postReceipt = extractContextResetStateFromOutcome({
        reset_status: 'completed',
        runtime_status: 'dormant',
        request_id: 'req-dormant-1',
        binding_state: 'anchor_cleared_awaiting_first_turn',
        new_backend_session_id: null,
        handoff_state: 'none',
        preserved_unread_count: 0,
        boot_generation: 'boot-dormant-1',
        state_version: 1,
      });
      expect(postReceipt?.runtime_status).toBe('dormant');

      let snap = createEmptyContextResetSnapshot(null);
      snap = mergeContextResetSnapshot(snap, postReceipt, { allowGenerationChange: true, requestSeq: 1 });
      expect(snap.state?.runtime_status).toBe('dormant');

      // Core GET /api/teams/{id} carrying runtime_status: 'dormant' keeps the dormant banner intact.
      const getReceiptWithRuntimeStatus = parseContextResetState({
        runtime_status: 'dormant',
        request_id: 'req-dormant-1',
        binding_state: 'anchor_cleared_awaiting_first_turn',
        new_backend_session_id: null,
        handoff_state: 'none',
        preserved_unread_count: 0,
        boot_generation: 'boot-dormant-1',
        state_version: 1,
      });
      snap = mergeContextResetSnapshot(snap, getReceiptWithRuntimeStatus, {
        allowGenerationChange: false,
        requestSeq: 2,
      });
      expect(snap.state?.runtime_status).toBe('dormant');

      // Even if a legacy GET snapshot at the same (boot_generation, state_version) omits runtime_status,
      // merge retains the known dormant status instead of downgrading the banner.
      const legacyGetWithoutRuntimeStatus = parseContextResetState({
        request_id: 'req-dormant-1',
        binding_state: 'anchor_cleared_awaiting_first_turn',
        new_backend_session_id: null,
        handoff_state: 'none',
        preserved_unread_count: 0,
        boot_generation: 'boot-dormant-1',
        state_version: 1,
      });
      snap = mergeContextResetSnapshot(snap, legacyGetWithoutRuntimeStatus, {
        allowGenerationChange: false,
        requestSeq: 3,
      });
      expect(snap.state?.runtime_status).toBe('dormant');

      // Re-entry from cold state using GET payload preserves runtime_status directly.
      const coldSnap = mergeContextResetSnapshot(createEmptyContextResetSnapshot(null), getReceiptWithRuntimeStatus, {
        allowGenerationChange: true,
        requestSeq: 1,
      });
      expect(coldSnap.state?.runtime_status).toBe('dormant');
    });
  });
});
