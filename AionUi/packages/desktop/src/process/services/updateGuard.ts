/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

/**
 * Static compile-time guard paired with LOCAL_SAFE_BUILD_UPDATES_DISABLED.
 * Always true in production builds with no runtime override; isolated in its own
 * module solely so offline unit tests can mock it via Vitest to exercise upstream
 * quitAndInstall cleanup lifecycle paths without altering production behavior.
 */
export const LOCAL_SAFE_BUILD_UPDATE_GUARD_ACTIVE = true;
