/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

export type ResolveEffectiveSentryDsnOptions = {
  /** Override for the build-time injected DSN (defaults to Vite-defined `process.env.SENTRY_DSN`). */
  buildTimeDsn?: string;
  /** Runtime environment map to fall back to when no build-time DSN is baked in. */
  runtimeEnv?: NodeJS.ProcessEnv;
};

const SENTRY_DSN_ENV_KEY = 'SENTRY_DSN';

/**
 * Single source of truth for resolving the effective main-process Sentry DSN.
 *
 * `electron.vite.config.ts` statically replaces literal `process.env.SENTRY_DSN`
 * at build time, while reading `runtimeEnv[SENTRY_DSN_ENV_KEY]` via dynamic key
 * lookup observes runtime OS environment overrides. Sharing this helper between
 * `sentry.ts` and `rendererCrashDiagnostics.ts` guarantees that Sentry and the
 * local offline `crashReporter` never disagree when build-time and runtime
 * `SENTRY_DSN` values differ.
 */
export function resolveEffectiveSentryDsn(options: ResolveEffectiveSentryDsnOptions = {}): string | undefined {
  const buildTimeCandidate = options.buildTimeDsn !== undefined ? options.buildTimeDsn : process.env.SENTRY_DSN;
  const trimmedBuildTime = typeof buildTimeCandidate === 'string' ? buildTimeCandidate.trim() : '';
  if (trimmedBuildTime) {
    return trimmedBuildTime;
  }

  const runtimeEnv = options.runtimeEnv ?? process.env;
  const runtimeCandidate = runtimeEnv[SENTRY_DSN_ENV_KEY];
  const trimmedRuntime = typeof runtimeCandidate === 'string' ? runtimeCandidate.trim() : '';
  return trimmedRuntime || undefined;
}
