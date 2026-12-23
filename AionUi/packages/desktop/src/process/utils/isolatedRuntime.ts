/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import * as fs from 'node:fs';
import os from 'node:os';
import * as path from 'node:path';

const ISOLATED_AUTH_NAMESPACE_PATTERN = /^isolated-/i;
const WINDOWS_PROD_APPDATA_AIONUI_PATTERN =
  /^[a-zA-Z]:[\\/]Users[\\/][^\\/]+[\\/]AppData[\\/](?:Roaming|Local)[\\/](?:Programs[\\/])?AionUi(?:-dev|-Dev|-Dev-2)?(?:$|[\\/])/i;
const WINDOWS_HOST_USER_ROOT_OR_APPDATA_PATTERN =
  /^[a-zA-Z]:[\\/](?:Users(?:[\\/][^\\/]+(?:[\\/]AppData(?:[\\/](?:Roaming|Local)(?:[\\/]Programs)?)?)?)?|Program Files(?: \(x86\))?)[\\/]?$/i;

export function stripSurroundingQuotes(value: string): string {
  const trimmed = value.trim();
  if (
    trimmed.length >= 2 &&
    ((trimmed.startsWith('"') && trimmed.endsWith('"')) || (trimmed.startsWith("'") && trimmed.endsWith("'")))
  ) {
    return trimmed.slice(1, -1).trim();
  }
  return trimmed;
}

function normalizeComparisonPath(targetPath: string, platform: NodeJS.Platform = process.platform): string {
  const resolved = platform === 'win32' ? path.win32.resolve(targetPath) : path.resolve(targetPath);
  const trimmed = resolved.replace(/[\\/]+$/, '');
  if (platform === 'win32') {
    return (/^[a-zA-Z]:$/.test(trimmed) ? `${trimmed}\\` : trimmed).toLowerCase();
  }
  return trimmed || '/';
}

function isFilesystemRootPath(resolvedPath: string, platform: NodeJS.Platform): boolean {
  if (platform === 'win32') {
    return /^[a-zA-Z]:[\\/]?$/.test(resolvedPath.trim());
  }
  return resolvedPath.replace(/\/+$/, '') === '';
}

export function isPathWithinDirectory(
  candidatePath: string,
  parentDir: string,
  platform: NodeJS.Platform = process.platform
): boolean {
  const normCandidate = normalizeComparisonPath(candidatePath, platform);
  const normParent = normalizeComparisonPath(parentDir, platform);
  if (normCandidate === normParent) return true;
  const sep = platform === 'win32' ? '\\' : '/';
  const prefix = normParent.endsWith(sep) ? normParent : `${normParent}${sep}`;
  return normCandidate.startsWith(prefix);
}

export function isStrictlyWithinDirectory(
  candidatePath: string,
  parentDir: string,
  platform: NodeJS.Platform = process.platform
): boolean {
  const normCandidate = normalizeComparisonPath(candidatePath, platform);
  const normParent = normalizeComparisonPath(parentDir, platform);
  if (normCandidate === normParent) return false;
  const sep = platform === 'win32' ? '\\' : '/';
  const prefix = normParent.endsWith(sep) ? normParent : `${normParent}${sep}`;
  return normCandidate.startsWith(prefix);
}

function pathsOverlap(a: string, b: string, platform: NodeJS.Platform = process.platform): boolean {
  return isPathWithinDirectory(a, b, platform) || isPathWithinDirectory(b, a, platform);
}

/**
 * Walk every existing path segment from the filesystem root down to `rawPath`:
 * - Rejects relative paths, bare filesystem roots, and Windows UNC/device paths.
 * - Rejects any symlink or junction (`lstatSync().isSymbolicLink()`) along existing segments.
 * - Never swallows non-ENOENT `lstatSync` or `realpathSync` errors.
 * - Resolves the deepest existing ancestor via `realpathSync.native` so mount points / junctions
 *   cannot redirect non-existent child directories outside the verified root (closes #2).
 */
export function resolveCanonicalTargetPath(
  rawPath: string,
  options: { platform?: NodeJS.Platform; label?: string; inspectFs?: boolean } = {}
): { resolved: string; canonical: string } {
  const platform = options.platform ?? process.platform;
  const label = options.label ?? 'path';
  const inspectFs = options.inspectFs ?? platform === process.platform;

  const cleaned = stripSurroundingQuotes(rawPath);
  if (!cleaned) {
    throw new Error(`[Isolation] ${label} must not be empty`);
  }

  if (platform === 'win32') {
    if (cleaned.startsWith('\\\\') || !/^[a-zA-Z]:[\\/]/.test(cleaned) || cleaned.slice(2).includes(':')) {
      throw new Error(`[Isolation] ${label} must be a local Windows drive absolute path: ${cleaned}`);
    }
  } else if (!path.posix.isAbsolute(cleaned)) {
    throw new Error(`[Isolation] ${label} must be an absolute path: ${cleaned}`);
  }

  const pathApi = platform === 'win32' ? path.win32 : path.posix;
  const resolved = pathApi.resolve(cleaned);
  if (isFilesystemRootPath(resolved, platform)) {
    throw new Error(`[Isolation] ${label} must not be a bare filesystem root: ${resolved}`);
  }

  if (!inspectFs) {
    return { resolved, canonical: resolved };
  }

  const parsed = pathApi.parse(resolved);
  const root = parsed.root;
  const relFromRoot = resolved.slice(root.length);
  const segments = relFromRoot.split(/[\\/]+/).filter((seg) => seg.length > 0);

  let current = root;
  let deepestExisting = root;
  let missingStartIndex = segments.length;

  for (let index = 0; index < segments.length; index += 1) {
    current = pathApi.join(current, segments[index]!);
    let stat: fs.Stats;
    try {
      stat = fs.lstatSync(current);
    } catch (error) {
      const code = (error as NodeJS.ErrnoException)?.code;
      if (code === 'ENOENT') {
        missingStartIndex = index;
        break;
      }
      throw new Error(
        `[Isolation] Failed to inspect path segment for ${label} (${current}): ${error instanceof Error ? error.message : String(error)}`,
        { cause: error }
      );
    }

    if (stat.isSymbolicLink()) {
      throw new Error(`[Isolation] Refusing symlink or junction in ${label}: ${current}`);
    }
    if (stat.isFile() && stat.nlink > 1) {
      throw new Error(`[Isolation] Refusing hard-linked file (nlink=${stat.nlink}) in ${label}: ${current}`);
    }
    deepestExisting = current;
  }

  const realpathFn = typeof fs.realpathSync.native === 'function' ? fs.realpathSync.native : fs.realpathSync;
  let realDeepest: string;
  try {
    realDeepest = realpathFn(deepestExisting);
  } catch (error) {
    throw new Error(
      `[Isolation] Failed to resolve physical realpath for ${label} (${deepestExisting}): ${error instanceof Error ? error.message : String(error)}`,
      { cause: error }
    );
  }

  const missingSegments = segments.slice(missingStartIndex);
  const canonical =
    missingSegments.length > 0 ? pathApi.join(realDeepest, ...missingSegments) : pathApi.resolve(realDeepest);

  return { resolved, canonical };
}

/**
 * Extract an explicit `--user-data-dir` path from CLI arguments when present.
 * Supports both `--user-data-dir=<path>` and `--user-data-dir <path>`.
 */
export function extractExplicitUserDataDirFromArgv(argv: readonly string[] = process.argv): string | undefined {
  for (let index = 0; index < argv.length; index += 1) {
    const rawArg = argv[index];
    if (typeof rawArg !== 'string') continue;

    if (rawArg.startsWith('--user-data-dir=')) {
      const candidate = stripSurroundingQuotes(rawArg.slice('--user-data-dir='.length));
      if (candidate.length > 0) return candidate;
      continue;
    }

    if (rawArg === '--user-data-dir') {
      const nextArg = argv[index + 1];
      if (typeof nextArg === 'string' && !nextArg.startsWith('--')) {
        const candidate = stripSurroundingQuotes(nextArg);
        if (candidate.length > 0) return candidate;
      }
    }
  }

  return undefined;
}

export function extractExplicitE2EUserDataDir(env: NodeJS.ProcessEnv = process.env): string | undefined {
  if (typeof env.AIONUI_E2E_USER_DATA_DIR !== 'string') return undefined;
  const cleaned = stripSurroundingQuotes(env.AIONUI_E2E_USER_DATA_DIR);
  return cleaned.length > 0 ? cleaned : undefined;
}

export function isIsolatedAuthNamespace(env: NodeJS.ProcessEnv = process.env): boolean {
  const namespace = env.AIONUI_AUTH_STORAGE_NAMESPACE;
  return typeof namespace === 'string' && ISOLATED_AUTH_NAMESPACE_PATTERN.test(namespace.trim());
}

/**
 * True when ANY isolated test/verification signal is present
 * (`AIONUI_E2E_TEST=1`, `AIONUI_E2E_USER_DATA_DIR`, `AIONUI_AUTH_STORAGE_NAMESPACE=isolated-*`, or `--user-data-dir`).
 */
export function isIsolatedDesktopRuntime(
  env: NodeJS.ProcessEnv = process.env,
  argv: readonly string[] = process.argv
): boolean {
  if (env.AIONUI_E2E_TEST === '1') return true;
  if (extractExplicitE2EUserDataDir(env)) return true;
  if (isIsolatedAuthNamespace(env)) return true;
  return Boolean(extractExplicitUserDataDirFromArgv(argv));
}

function resolveTrustedOsAccountHomeDir(): string | undefined {
  try {
    const info = os.userInfo();
    if (info?.homedir && info.homedir.trim().length > 0) {
      return stripSurroundingQuotes(info.homedir);
    }
  } catch {
    // Ignore when OS user info is unavailable.
  }
  return undefined;
}

function isConfirmed04RedirectedSubdir(
  targetDir: string,
  options: {
    candidateResolved: string;
    candidateCanonical: string;
    env?: NodeJS.ProcessEnv;
    trustedHostHomeDir?: string;
    platform: NodeJS.Platform;
  }
): boolean {
  const hostHome = options.trustedHostHomeDir;
  const cleanHostHome = hostHome && hostHome.trim().length > 0 ? stripSurroundingQuotes(hostHome) : undefined;
  // Round-4 #2 & Round-3 #2: Never exempt when the independent OS account host home is unknown,
  // or when candidate userData overlaps host home (e.g., C:\Users or C:\Users\blink).
  if (!cleanHostHome) return false;

  const cleanTarget = stripSurroundingQuotes(targetDir);
  if (!cleanTarget) return false;

  const { platform } = options;
  if (
    pathsOverlap(options.candidateCanonical, cleanHostHome, platform) ||
    pathsOverlap(options.candidateResolved, cleanHostHome, platform) ||
    pathsOverlap(cleanTarget, cleanHostHome, platform)
  ) {
    return false;
  }

  const pathApi = platform === 'win32' ? path.win32 : path.posix;
  const cleanEnvVar = (key: string): string | undefined => {
    const raw = options.env?.[key];
    return typeof raw === 'string' && raw.trim().length > 0 ? stripSurroundingQuotes(raw) : undefined;
  };

  const envAppData = cleanEnvVar('APPDATA');
  const envLocalAppData = cleanEnvVar('LOCALAPPDATA');
  const envUserProfile = cleanEnvVar('USERPROFILE') ?? cleanEnvVar('HOME');
  const envTemp = cleanEnvVar('TEMP') ?? cleanEnvVar('TMP');

  const candidateBases =
    normalizeComparisonPath(options.candidateCanonical, platform) ===
    normalizeComparisonPath(options.candidateResolved, platform)
      ? [options.candidateCanonical]
      : [options.candidateCanonical, options.candidateResolved];

  for (const base of candidateBases) {
    if (!isStrictlyWithinDirectory(cleanTarget, base, platform)) {
      continue;
    }

    const expectedRoaming = pathApi.join(base, 'RoamingAppData');
    if (
      envAppData &&
      normalizeComparisonPath(envAppData, platform) === normalizeComparisonPath(expectedRoaming, platform) &&
      isPathWithinDirectory(cleanTarget, expectedRoaming, platform)
    ) {
      return true;
    }

    const expectedLocal = pathApi.join(base, 'LocalAppData');
    if (
      envLocalAppData &&
      normalizeComparisonPath(envLocalAppData, platform) === normalizeComparisonPath(expectedLocal, platform) &&
      isPathWithinDirectory(cleanTarget, expectedLocal, platform)
    ) {
      return true;
    }

    const expectedTemp = pathApi.join(base, 'Temp');
    if (
      envTemp &&
      normalizeComparisonPath(envTemp, platform) === normalizeComparisonPath(expectedTemp, platform) &&
      isPathWithinDirectory(cleanTarget, expectedTemp, platform)
    ) {
      return true;
    }

    const expectedUserProfile = pathApi.join(base, 'UserProfile');
    if (
      envUserProfile &&
      normalizeComparisonPath(envUserProfile, platform) === normalizeComparisonPath(expectedUserProfile, platform) &&
      isPathWithinDirectory(cleanTarget, expectedUserProfile, platform)
    ) {
      return true;
    }
  }

  return false;
}

/**
 * Collect ONLY trusted host production directories (closes #1, Round-3 #2, Round-4 #2 & M2-2 Electron 37):
 * - Always retains fixed installation roots (`L:\AionUi`, etc.) and production roots derived from
 *   the independent OS account `trustedHostHomeDir` (`C:\Users\blink\AppData\Roaming\AionUi`, etc.).
 * - Exempts runtime-queried `appData` / `home` / `localAppData` / `temp` ONLY when `trustedHostHomeDir`
 *   is positively known, completely non-overlapping with `<candidate>`, and the directory is confirmed
 *   to lie inside `04`'s controlled `<candidate>\{RoamingAppData,LocalAppData,UserProfile,Temp}` layout
 *   (including real Windows Electron 37 `app.getPath('appData') === <candidate>\UserProfile\AppData\Roaming`).
 */
function collectProtectedProductionRoots(options: {
  candidateResolved: string;
  candidateCanonical: string;
  env?: NodeJS.ProcessEnv;
  realAppDataDir?: string;
  realHomeDir?: string;
  trustedHostHomeDir?: string;
  platform: NodeJS.Platform;
}): string[] {
  const pathApi = options.platform === 'win32' ? path.win32 : path.posix;
  const roots: string[] = [];

  if (options.platform === 'win32') {
    roots.push(
      'L:\\AionUi',
      'L:\\Antigravity',
      'L:\\magpie',
      'C:\\Program Files\\AionUi',
      'C:\\Program Files (x86)\\AionUi'
    );
  }

  const hostHome = options.trustedHostHomeDir;
  const cleanHostHome = hostHome && hostHome.trim().length > 0 ? stripSurroundingQuotes(hostHome) : undefined;
  const pushHomeProductionRoots = (homeRoot: string) => {
    if (options.platform === 'win32') {
      roots.push(
        path.win32.join(homeRoot, 'AppData', 'Roaming', 'AionUi'),
        path.win32.join(homeRoot, 'AppData', 'Roaming', 'AionUi-dev'),
        path.win32.join(homeRoot, 'AppData', 'Roaming', 'AionUi-Dev'),
        path.win32.join(homeRoot, 'AppData', 'Roaming', 'AionUi-Dev-2'),
        path.win32.join(homeRoot, 'AppData', 'Local', 'Programs', 'AionUi'),
        path.win32.join(homeRoot, 'AppData', 'Local', 'AionUi')
      );
    } else if (options.platform === 'darwin') {
      roots.push(path.posix.join(homeRoot, 'Library', 'Application Support', 'AionUi'));
    } else {
      roots.push(path.posix.join(homeRoot, '.config', 'AionUi'));
    }
  };

  if (cleanHostHome) {
    pushHomeProductionRoots(cleanHostHome);
  }

  if (options.realHomeDir && options.realHomeDir.trim().length > 0) {
    const cleanRealHome = stripSurroundingQuotes(options.realHomeDir);
    if (
      cleanRealHome &&
      (!cleanHostHome ||
        normalizeComparisonPath(cleanRealHome, options.platform) !==
          normalizeComparisonPath(cleanHostHome, options.platform)) &&
      !isConfirmed04RedirectedSubdir(cleanRealHome, options)
    ) {
      pushHomeProductionRoots(cleanRealHome);
    }
  }

  if (options.realAppDataDir && options.realAppDataDir.trim().length > 0) {
    const cleanAppData = stripSurroundingQuotes(options.realAppDataDir);
    if (!isConfirmed04RedirectedSubdir(cleanAppData, options)) {
      roots.push(
        pathApi.join(cleanAppData, 'AionUi'),
        pathApi.join(cleanAppData, 'AionUi-dev'),
        pathApi.join(cleanAppData, 'AionUi-Dev'),
        pathApi.join(cleanAppData, 'AionUi-Dev-2')
      );
      if (options.platform === 'win32' && path.win32.basename(cleanAppData).toLowerCase() === 'roaming') {
        const hostAppDataRoot = path.win32.dirname(cleanAppData);
        roots.push(
          path.win32.join(hostAppDataRoot, 'Local', 'Programs', 'AionUi'),
          path.win32.join(hostAppDataRoot, 'Local', 'AionUi')
        );
      }
    }
  }

  if (options.platform === 'win32') {
    const rawLocalAppData = options.env?.LOCALAPPDATA;
    if (typeof rawLocalAppData === 'string' && rawLocalAppData.trim().length > 0) {
      const cleanLocalAppData = stripSurroundingQuotes(rawLocalAppData);
      if (path.win32.isAbsolute(cleanLocalAppData) && !isConfirmed04RedirectedSubdir(cleanLocalAppData, options)) {
        roots.push(
          path.win32.join(cleanLocalAppData, 'Programs', 'AionUi'),
          path.win32.join(cleanLocalAppData, 'AionUi')
        );
      }
    }
  }

  return roots;
}

function assertNotProtectedProductionPath(
  candidateResolved: string,
  candidateCanonical: string,
  options: {
    env?: NodeJS.ProcessEnv;
    realAppDataDir?: string;
    realHomeDir?: string;
    trustedHostHomeDir?: string;
    platform: NodeJS.Platform;
  }
): void {
  for (const checkPath of [candidateResolved, candidateCanonical]) {
    if (options.platform === 'win32') {
      if (WINDOWS_PROD_APPDATA_AIONUI_PATTERN.test(checkPath)) {
        throw new Error(
          `[Isolation] Refusing isolated userData path inside Windows production AppData AionUi directory: ${checkPath}`
        );
      }
      if (WINDOWS_HOST_USER_ROOT_OR_APPDATA_PATTERN.test(checkPath)) {
        throw new Error(
          `[Isolation] Refusing isolated userData path equal to Windows host user profile or AppData root: ${checkPath}`
        );
      }
    }
  }

  const protectedRoots = collectProtectedProductionRoots({
    candidateResolved,
    candidateCanonical,
    env: options.env,
    realAppDataDir: options.realAppDataDir,
    realHomeDir: options.realHomeDir,
    trustedHostHomeDir: options.trustedHostHomeDir,
    platform: options.platform,
  });

  for (const prot of protectedRoots) {
    if (
      pathsOverlap(candidateResolved, prot, options.platform) ||
      pathsOverlap(candidateCanonical, prot, options.platform)
    ) {
      throw new Error(
        `[Isolation] Refusing isolated userData path overlapping protected directory (${prot}): ${candidateCanonical}`
      );
    }
  }
}

function assertRedirectedIsolatedDirsSafe(
  env: NodeJS.ProcessEnv,
  runtimeDirs: ReadonlyArray<{ label: string; value?: string }>,
  verifiedCanonicalRoot: string,
  platform: NodeJS.Platform,
  inspectFs: boolean
): void {
  const pathApi = platform === 'win32' ? path.win32 : path.posix;
  const entries: Array<{ label: string; rawVal: string }> = [];
  const envKeys = ['USERPROFILE', 'HOME', 'APPDATA', 'LOCALAPPDATA', 'TEMP', 'TMP'] as const;
  for (const key of envKeys) {
    const rawVal = env[key];
    if (typeof rawVal === 'string' && rawVal.trim().length > 0) {
      entries.push({ label: `env.${key}`, rawVal });
    }
  }
  for (const rt of runtimeDirs) {
    if (typeof rt.value === 'string' && rt.value.trim().length > 0) {
      entries.push({ label: rt.label, rawVal: rt.value });
    }
  }

  for (const { label, rawVal } of entries) {
    const cleaned = stripSurroundingQuotes(rawVal);
    if (!pathApi.isAbsolute(cleaned)) continue;
    const literalResolved = pathApi.resolve(cleaned);
    // When an isolated launcher or Chromium places USERPROFILE/APPDATA/LOCALAPPDATA/TEMP inside userData,
    // verify its physical ancestor chain has no symlinks/junctions escaping verifiedCanonicalRoot.
    if (isPathWithinDirectory(literalResolved, verifiedCanonicalRoot, platform)) {
      const { canonical } = resolveCanonicalTargetPath(cleaned, {
        platform,
        label,
        inspectFs,
      });
      if (!isPathWithinDirectory(canonical, verifiedCanonicalRoot, platform)) {
        throw new Error(
          `[Isolation] Redirected ${label} escapes verified isolated userData root (${verifiedCanonicalRoot}): ${canonical}`
        );
      }
    }
  }
}

export type ResolveIsolatedUserDataOptions = {
  env?: NodeJS.ProcessEnv;
  argv?: readonly string[];
  realAppDataDir?: string;
  realHomeDir?: string;
  realTempDir?: string;
  trustedHostHomeDir?: string;
  platform?: NodeJS.Platform;
};

/**
 * Single authoritative resolver for isolated `userData` (closes B1, #1, #2).
 * - Never falls back to `app.getPath('userData')`.
 * - Requires an explicit absolute `--user-data-dir` or `AIONUI_E2E_USER_DATA_DIR` whenever any isolation flag is active.
 * - Rejects conflicting dual paths, symlinks/junctions along existing ancestors, and any overlap with host production roots.
 * - Supports `04`'s nested isolated `USERPROFILE=<userData>\UserProfile` layout (including real Electron 37
 *   `app.getPath('appData') === <userData>\UserProfile\AppData\Roaming`) without false-positive self-overlap.
 * - Returns the canonical physical target path for downstream `mkdirSync` / `app.setPath` / persistence callers.
 */
export function resolveVerifiedIsolatedUserDataDir(options: ResolveIsolatedUserDataOptions = {}): string {
  const env = options.env ?? process.env;
  const argv = options.argv ?? process.argv;
  const platform = options.platform ?? process.platform;
  const inspectFs = platform === process.platform;

  if (!isIsolatedDesktopRuntime(env, argv)) {
    throw new Error('[Isolation] Desktop runtime is not in isolated mode');
  }

  const e2eRaw = extractExplicitE2EUserDataDir(env);
  const cliRaw = extractExplicitUserDataDirFromArgv(argv);

  if (!e2eRaw && !cliRaw) {
    throw new Error(
      '[Isolation] Isolated desktop runtime requires an explicit --user-data-dir or AIONUI_E2E_USER_DATA_DIR; refusing to fall back to default userData.'
    );
  }

  let effectiveRealAppDataDir = options.realAppDataDir;
  let effectiveRealHomeDir = options.realHomeDir;
  let effectiveRealTempDir = options.realTempDir;
  if (process.versions?.electron && (process as NodeJS.Process & { type?: string }).type === 'browser') {
    try {
      // eslint-disable-next-line @typescript-eslint/no-require-imports
      const { app } = require('electron') as typeof import('electron');
      if (effectiveRealAppDataDir === undefined) {
        try {
          effectiveRealAppDataDir = app.getPath('appData');
        } catch {
          effectiveRealAppDataDir = undefined;
        }
      }
      if (effectiveRealHomeDir === undefined) {
        try {
          effectiveRealHomeDir = app.getPath('home');
        } catch {
          effectiveRealHomeDir = undefined;
        }
      }
      if (effectiveRealTempDir === undefined) {
        try {
          effectiveRealTempDir = app.getPath('temp');
        } catch {
          effectiveRealTempDir = undefined;
        }
      }
    } catch {
      // Ignore if electron module cannot be loaded in unit-test environment.
    }
  }

  const effectiveHostHome = options.trustedHostHomeDir ?? (inspectFs ? resolveTrustedOsAccountHomeDir() : undefined);

  // Reject literal production/ancestor paths BEFORE touching the filesystem with lstatSync/realpathSync.
  const e2eLiteral = e2eRaw
    ? resolveCanonicalTargetPath(e2eRaw, { platform, label: 'AIONUI_E2E_USER_DATA_DIR', inspectFs: false })
    : undefined;
  const cliLiteral = cliRaw
    ? resolveCanonicalTargetPath(cliRaw, { platform, label: '--user-data-dir', inspectFs: false })
    : undefined;
  for (const lit of [e2eLiteral, cliLiteral]) {
    if (lit) {
      assertNotProtectedProductionPath(lit.resolved, lit.canonical, {
        env,
        realAppDataDir: effectiveRealAppDataDir,
        realHomeDir: effectiveRealHomeDir,
        trustedHostHomeDir: effectiveHostHome,
        platform,
      });
    }
  }

  const e2eResolved = e2eRaw
    ? resolveCanonicalTargetPath(e2eRaw, { platform, label: 'AIONUI_E2E_USER_DATA_DIR', inspectFs })
    : undefined;
  const cliResolved = cliRaw
    ? resolveCanonicalTargetPath(cliRaw, { platform, label: '--user-data-dir', inspectFs })
    : undefined;

  if (
    e2eResolved &&
    cliResolved &&
    normalizeComparisonPath(e2eResolved.canonical, platform) !==
      normalizeComparisonPath(cliResolved.canonical, platform)
  ) {
    throw new Error(
      `[Isolation] Conflicting isolated userData directories: AIONUI_E2E_USER_DATA_DIR=${e2eResolved.canonical} vs --user-data-dir=${cliResolved.canonical}`
    );
  }

  const chosen = (e2eResolved ?? cliResolved)!;

  assertNotProtectedProductionPath(chosen.resolved, chosen.canonical, {
    env,
    realAppDataDir: effectiveRealAppDataDir,
    realHomeDir: effectiveRealHomeDir,
    trustedHostHomeDir: effectiveHostHome,
    platform,
  });

  assertRedirectedIsolatedDirsSafe(
    env,
    [
      { label: 'app.getPath(appData)', value: effectiveRealAppDataDir },
      { label: 'app.getPath(home)', value: effectiveRealHomeDir },
      { label: 'app.getPath(temp)', value: effectiveRealTempDir },
    ],
    chosen.canonical,
    platform,
    inspectFs
  );

  return chosen.canonical;
}

/**
 * Verifies every existing ancestor segment (including leaf) of `targetPath` for symlinks/junctions
 * and physical containment inside `verifiedIsolatedRoot` before `mkdir`, file read/write, or Electron APIs (closes Round-3 #3).
 */
export function resolveVerifiedIsolatedSubpath(
  verifiedIsolatedRoot: string,
  targetPath: string,
  options: { platform?: NodeJS.Platform; label?: string; inspectFs?: boolean } = {}
): string {
  const platform = options.platform ?? process.platform;
  const inspectFs = options.inspectFs ?? platform === process.platform;
  const label = options.label ?? 'isolatedSubpath';
  const { canonical: canonicalRoot } = resolveCanonicalTargetPath(verifiedIsolatedRoot, {
    platform,
    label: 'isolatedRoot',
    inspectFs,
  });
  const { resolved, canonical } = resolveCanonicalTargetPath(targetPath, {
    platform,
    label,
    inspectFs,
  });
  if (
    !isPathWithinDirectory(resolved, canonicalRoot, platform) ||
    !isPathWithinDirectory(canonical, canonicalRoot, platform)
  ) {
    throw new Error(`[Isolation] ${label} escapes verified isolated userData root (${canonicalRoot}): ${canonical}`);
  }
  return canonical;
}

type IsolatedFileOptions = { label?: string };
type IsolatedFileWriteOptions = IsolatedFileOptions & { mode?: number };
type IsolatedFileUnlinkOptions = IsolatedFileOptions & {
  allowMissing?: boolean;
  expectedDev?: number;
  expectedIno?: number;
};
type IsolatedFileIdentity = { path: string; dev: number; ino: number };

function isMissingFile(error: unknown): boolean {
  return (error as NodeJS.ErrnoException)?.code === 'ENOENT';
}

function resolveIsolatedFilePath(canonicalRoot: string, targetPath: string, label: string): string {
  const { resolved } = resolveCanonicalTargetPath(targetPath, { label, inspectFs: false });
  if (!isStrictlyWithinDirectory(resolved, canonicalRoot)) {
    throw new Error(`[Isolation] ${label} escapes verified isolated userData root (${canonicalRoot}): ${resolved}`);
  }
  return resolveVerifiedIsolatedSubpath(canonicalRoot, resolved, { label });
}

function assertSingleLinkRegularFile(stat: fs.Stats, filePath: string, label: string): void {
  if (stat.isSymbolicLink() || !stat.isFile()) {
    throw new Error(`[Isolation] Refusing non-regular file for ${label}: ${filePath}`);
  }
  if (stat.nlink !== 1) {
    throw new Error(`[Isolation] Refusing file without a single link (nlink=${stat.nlink}) for ${label}: ${filePath}`);
  }
}

// Also guard before open so an existing special file is rejected without opening it.
function inspectIsolatedFileBeforeOpen(canonicalRoot: string, targetPath: string, label: string): string {
  const safePath = resolveIsolatedFilePath(canonicalRoot, targetPath, label);
  try {
    assertSingleLinkRegularFile(fs.lstatSync(safePath), safePath, label);
  } catch (error) {
    if (!isMissingFile(error)) throw error;
    resolveIsolatedFilePath(canonicalRoot, safePath, label);
  }
  return safePath;
}

function identifyVerifiedIsolatedFile(
  canonicalRoot: string,
  safePath: string,
  label: string
): IsolatedFileIdentity | null {
  const checkedPath = resolveIsolatedFilePath(canonicalRoot, safePath, label);
  try {
    const realpathFn = typeof fs.realpathSync.native === 'function' ? fs.realpathSync.native : fs.realpathSync;
    const realPath = realpathFn(checkedPath);
    if (!isStrictlyWithinDirectory(realPath, canonicalRoot)) {
      throw new Error(`[Isolation] ${label} escapes verified isolated userData root (${canonicalRoot}): ${realPath}`);
    }
    const stat = fs.lstatSync(realPath);
    assertSingleLinkRegularFile(stat, realPath, label);
    return { path: realPath, dev: stat.dev, ino: stat.ino };
  } catch (error) {
    if (!isMissingFile(error)) throw error;
    // A missing leaf is safe only if its remaining ancestors still pass the guard.
    resolveIsolatedFilePath(canonicalRoot, safePath, label);
    return null;
  }
}

function verifyIsolatedFileHandle(
  canonicalRoot: string,
  safePath: string,
  fdStat: fs.Stats,
  label: string
): IsolatedFileIdentity {
  assertSingleLinkRegularFile(fdStat, safePath, label);
  // Inspect the original path again after open. Comparing with lstat on the
  // original path alone also matches a handle reached through a swapped junction.
  const file = identifyVerifiedIsolatedFile(canonicalRoot, safePath, label);
  if (!file || file.dev !== fdStat.dev || file.ino !== fdStat.ino) {
    throw new Error(`[Isolation] File identity mismatch on handle verification for ${label}: ${safePath}`);
  }
  return file;
}

/** Read an isolated regular file through a verified handle. Returns null for safe absence. */
export function readVerifiedIsolatedFileSync(
  verifiedIsolatedRoot: string,
  targetPath: string,
  options: IsolatedFileOptions = {}
): Buffer | null {
  const label = options.label ?? 'isolatedFile';
  const { canonical: canonicalRoot } = resolveCanonicalTargetPath(verifiedIsolatedRoot, { label: 'isolatedRoot' });
  const safePath = inspectIsolatedFileBeforeOpen(canonicalRoot, targetPath, label);
  let fd: number;
  try {
    fd = fs.openSync(safePath, fs.constants.O_RDONLY);
  } catch (error) {
    if (!isMissingFile(error)) throw error;
    resolveIsolatedFilePath(canonicalRoot, safePath, label);
    return null;
  }
  try {
    verifyIsolatedFileHandle(canonicalRoot, safePath, fs.fstatSync(fd), label);
    const chunks: Buffer[] = [];
    const chunk = Buffer.allocUnsafe(16 * 1024);
    let bytesRead = fs.readSync(fd, chunk, 0, chunk.length, null);
    while (bytesRead > 0) {
      chunks.push(Buffer.from(chunk.subarray(0, bytesRead)));
      bytesRead = fs.readSync(fd, chunk, 0, chunk.length, null);
    }
    return Buffer.concat(chunks);
  } finally {
    fs.closeSync(fd);
  }
}

/** Read an isolated file and return the verified identity for later operations. */
export async function readVerifiedIsolatedFile(
  verifiedIsolatedRoot: string,
  targetPath: string,
  options: IsolatedFileOptions = {}
): Promise<(IsolatedFileIdentity & { data: Buffer }) | null> {
  const label = options.label ?? 'isolatedFile';
  const { canonical: canonicalRoot } = resolveCanonicalTargetPath(verifiedIsolatedRoot, { label: 'isolatedRoot' });
  const safePath = inspectIsolatedFileBeforeOpen(canonicalRoot, targetPath, label);
  let fh: Awaited<ReturnType<typeof fs.promises.open>>;
  try {
    fh = await fs.promises.open(safePath, fs.constants.O_RDONLY);
  } catch (error) {
    if (!isMissingFile(error)) throw error;
    resolveIsolatedFilePath(canonicalRoot, safePath, label);
    return null;
  }
  try {
    const identity = verifyIsolatedFileHandle(canonicalRoot, safePath, await fh.stat(), label);
    return { ...identity, data: await fh.readFile() };
  } finally {
    await fh.close();
  }
}

/** Write through a verified handle, checking containment and identity before truncating. */
export function writeVerifiedIsolatedFileSync(
  verifiedIsolatedRoot: string,
  targetPath: string,
  data: string | Uint8Array,
  options: IsolatedFileWriteOptions = {}
): string {
  const label = options.label ?? 'isolatedFile';
  const { canonical: canonicalRoot } = resolveCanonicalTargetPath(verifiedIsolatedRoot, { label: 'isolatedRoot' });
  const target = resolveIsolatedFilePath(canonicalRoot, targetPath, label);
  fs.mkdirSync(path.dirname(target), { recursive: true });
  const safePath = inspectIsolatedFileBeforeOpen(canonicalRoot, target, label);
  const fd = fs.openSync(safePath, fs.constants.O_CREAT | fs.constants.O_RDWR, options.mode ?? 0o666);
  try {
    verifyIsolatedFileHandle(canonicalRoot, safePath, fs.fstatSync(fd), label);
    const payload = typeof data === 'string' ? Buffer.from(data, 'utf8') : data;
    fs.ftruncateSync(fd, 0);
    let written = 0;
    while (written < payload.length) {
      const count = fs.writeSync(fd, payload, written, payload.length - written, written);
      if (count === 0) throw new Error(`[Isolation] Incomplete write for ${label}: ${safePath}`);
      written += count;
    }
  } finally {
    fs.closeSync(fd);
  }
  return safePath;
}

/** Asynchronously write through a verified handle and return the checked path. */
export async function writeVerifiedIsolatedFile(
  verifiedIsolatedRoot: string,
  targetPath: string,
  data: string | Uint8Array,
  options: IsolatedFileWriteOptions = {}
): Promise<string> {
  const identity = await writeVerifiedIsolatedFileWithIdentity(verifiedIsolatedRoot, targetPath, data, options);
  return identity.path;
}

/** Write through a verified handle and return its identity for a subsequent rename. */
export async function writeVerifiedIsolatedFileWithIdentity(
  verifiedIsolatedRoot: string,
  targetPath: string,
  data: string | Uint8Array,
  options: IsolatedFileWriteOptions = {}
): Promise<IsolatedFileIdentity> {
  const label = options.label ?? 'isolatedFile';
  const { canonical: canonicalRoot } = resolveCanonicalTargetPath(verifiedIsolatedRoot, { label: 'isolatedRoot' });
  const target = resolveIsolatedFilePath(canonicalRoot, targetPath, label);
  await fs.promises.mkdir(path.dirname(target), { recursive: true });
  const safePath = inspectIsolatedFileBeforeOpen(canonicalRoot, target, label);
  const fh = await fs.promises.open(safePath, fs.constants.O_CREAT | fs.constants.O_RDWR, options.mode ?? 0o666);
  try {
    const identity = verifyIsolatedFileHandle(canonicalRoot, safePath, await fh.stat(), label);
    const payload = typeof data === 'string' ? Buffer.from(data, 'utf8') : data;
    await fh.truncate(0);
    await fh.writeFile(payload);
    return identity;
  } finally {
    await fh.close();
  }
}

/** Rename a verified source identity onto a safe destination. */
export async function renameVerifiedIsolatedFile(
  verifiedIsolatedRoot: string,
  sourcePath: string,
  destPath: string,
  options: IsolatedFileOptions & { expectedSourceDev: number; expectedSourceIno: number }
): Promise<string> {
  const label = options.label ?? 'isolatedFileRename';
  const { canonical: canonicalRoot } = resolveCanonicalTargetPath(verifiedIsolatedRoot, { label: 'isolatedRoot' });
  const destLabel = `${label}:destination`;
  const safeDest = resolveIsolatedFilePath(canonicalRoot, destPath, destLabel);
  const dest = identifyVerifiedIsolatedFile(canonicalRoot, safeDest, destLabel)?.path ?? safeDest;
  const source = identifyVerifiedIsolatedFile(canonicalRoot, sourcePath, `${label}:source`);
  if (!source || source.dev !== options.expectedSourceDev || source.ino !== options.expectedSourceIno) {
    throw new Error(`[Isolation] Rename source identity changed for ${label}: ${sourcePath}`);
  }
  await fs.promises.rename(source.path, dest);
  return dest;
}

function verifyIsolatedUnlinkTarget(
  canonicalRoot: string,
  targetPath: string,
  label: string,
  options: IsolatedFileUnlinkOptions
): IsolatedFileIdentity | null {
  const target = identifyVerifiedIsolatedFile(canonicalRoot, targetPath, label);
  if (!target) {
    if (options.allowMissing) return null;
    throw new Error(`[Isolation] File missing before removal for ${label}: ${targetPath}`);
  }
  if (
    (options.expectedDev !== undefined && target.dev !== options.expectedDev) ||
    (options.expectedIno !== undefined && target.ino !== options.expectedIno)
  ) {
    throw new Error(`[Isolation] File identity changed before removal for ${label}: ${targetPath}`);
  }
  return target;
}

/** Unlink a verified regular file, optionally requiring a previous identity. */
export function unlinkVerifiedIsolatedFileSync(
  verifiedIsolatedRoot: string,
  targetPath: string,
  options: IsolatedFileUnlinkOptions = {}
): boolean {
  const label = options.label ?? 'isolatedFileUnlink';
  const { canonical: canonicalRoot } = resolveCanonicalTargetPath(verifiedIsolatedRoot, { label: 'isolatedRoot' });
  const target = verifyIsolatedUnlinkTarget(canonicalRoot, targetPath, label, options);
  if (!target) return false;
  try {
    fs.unlinkSync(target.path);
    return true;
  } catch (error) {
    if (!options.allowMissing || !isMissingFile(error)) throw error;
    resolveIsolatedFilePath(canonicalRoot, target.path, label);
    return false;
  }
}

/** Asynchronously unlink a verified regular file, optionally requiring a previous identity. */
export async function unlinkVerifiedIsolatedFile(
  verifiedIsolatedRoot: string,
  targetPath: string,
  options: IsolatedFileUnlinkOptions = {}
): Promise<boolean> {
  const label = options.label ?? 'isolatedFileUnlink';
  const { canonical: canonicalRoot } = resolveCanonicalTargetPath(verifiedIsolatedRoot, { label: 'isolatedRoot' });
  const target = verifyIsolatedUnlinkTarget(canonicalRoot, targetPath, label, options);
  if (!target) return false;
  try {
    await fs.promises.unlink(target.path);
    return true;
  } catch (error) {
    if (!options.allowMissing || !isMissingFile(error)) throw error;
    resolveIsolatedFilePath(canonicalRoot, target.path, label);
    return false;
  }
}

export function tryResolveVerifiedIsolatedUserDataDir(options: ResolveIsolatedUserDataOptions = {}): string | null {
  const env = options.env ?? process.env;
  const argv = options.argv ?? process.argv;
  if (!isIsolatedDesktopRuntime(env, argv)) {
    return null;
  }
  return resolveVerifiedIsolatedUserDataDir(options);
}

/**
 * Validates and canonicalizes persisted `.aionui-env` directories (`cacheDir`, `workDir`, `logDir`)
 * so every existing ancestor is checked for symlinks/junctions and physical containment inside
 * `verifiedIsolatedRoot` (closes B2 & #2). Returns canonical paths for actual directory operations.
 */
export function sanitizeIsolatedDirConfigWithinRoot(
  dirConfig: { cacheDir?: string; workDir?: string; logDir?: string } | null | undefined,
  verifiedIsolatedRoot: string,
  platform: NodeJS.Platform = process.platform
): { cacheDir?: string; workDir?: string; logDir?: string } {
  const inspectFs = platform === process.platform;
  const { canonical: canonicalRoot } = resolveCanonicalTargetPath(verifiedIsolatedRoot, {
    platform,
    label: 'isolatedRoot',
    inspectFs,
  });

  if (!dirConfig || typeof dirConfig !== 'object') {
    return {};
  }

  const result: { cacheDir?: string; workDir?: string; logDir?: string } = {};
  const entries: Array<['cacheDir' | 'workDir' | 'logDir', string | undefined]> = [
    ['cacheDir', dirConfig.cacheDir],
    ['workDir', dirConfig.workDir],
    ['logDir', dirConfig.logDir],
  ];

  for (const [key, rawVal] of entries) {
    if (typeof rawVal !== 'string' || rawVal.trim().length === 0) continue;
    const { resolved, canonical } = resolveCanonicalTargetPath(rawVal, {
      platform,
      label: `aionui.dir.${key}`,
      inspectFs,
    });
    if (
      !isPathWithinDirectory(resolved, canonicalRoot, platform) ||
      !isPathWithinDirectory(canonical, canonicalRoot, platform)
    ) {
      throw new Error(
        `[Isolation] Persisted aionui.dir.${key} escapes verified isolated userData root (${canonicalRoot}): ${canonical}`
      );
    }
    result[key] = canonical;
  }

  return result;
}

export function assertIsolatedDirConfigWithinRoot(
  dirConfig: { cacheDir?: string; workDir?: string; logDir?: string } | null | undefined,
  verifiedIsolatedRoot: string,
  platform: NodeJS.Platform = process.platform
): void {
  sanitizeIsolatedDirConfigWithinRoot(dirConfig, verifiedIsolatedRoot, platform);
}

export function clampIsolatedAllowRemote(
  requestedAllowRemote: boolean | undefined,
  env: NodeJS.ProcessEnv = process.env,
  argv: readonly string[] = process.argv
): boolean {
  if (isIsolatedDesktopRuntime(env, argv)) {
    return false;
  }
  return requestedAllowRemote === true;
}

export function resolveLegacyCdpRegistryFilePath(options: {
  homeDir?: string;
  realAppDataDir?: string;
  trustedHostHomeDir?: string;
  env?: NodeJS.ProcessEnv;
  argv?: readonly string[];
  platform?: NodeJS.Platform;
}): string {
  const env = options.env ?? process.env;
  const argv = options.argv ?? process.argv;

  if (isIsolatedDesktopRuntime(env, argv)) {
    const verifiedIsolatedDir = resolveVerifiedIsolatedUserDataDir({
      env,
      argv,
      realAppDataDir: options.realAppDataDir,
      trustedHostHomeDir: options.trustedHostHomeDir,
      platform: options.platform,
    });
    const pathApi = (options.platform ?? process.platform) === 'win32' ? path.win32 : path.posix;
    return resolveVerifiedIsolatedSubpath(
      verifiedIsolatedDir,
      pathApi.join(verifiedIsolatedDir, '.aionui-cdp-registry.json'),
      {
        platform: options.platform,
        label: 'legacyCdpRegistryFile',
      }
    );
  }

  const homeDir = options.homeDir ?? os.homedir();
  return homeDir ? path.join(homeDir, '.aionui-cdp-registry.json') : '';
}

export function cleanupLegacyCdpRegistryFile(options: {
  homeDir?: string;
  realAppDataDir?: string;
  trustedHostHomeDir?: string;
  env?: NodeJS.ProcessEnv;
  argv?: readonly string[];
  platform?: NodeJS.Platform;
}): void {
  const env = options.env ?? process.env;
  const argv = options.argv ?? process.argv;
  const verifiedRoot = tryResolveVerifiedIsolatedUserDataDir({ ...options, env, argv });
  try {
    const legacyRegistry = resolveLegacyCdpRegistryFilePath({ ...options, env, argv });
    if (verifiedRoot) {
      unlinkVerifiedIsolatedFileSync(verifiedRoot, legacyRegistry, {
        label: 'legacyCdpRegistryFile',
        allowMissing: true,
      });
    } else if (legacyRegistry && fs.existsSync(legacyRegistry)) {
      fs.unlinkSync(legacyRegistry);
    }
  } catch {
    // Best-effort file removal only.
  }
}
