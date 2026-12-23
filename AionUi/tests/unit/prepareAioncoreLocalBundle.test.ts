/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { afterEach, describe, expect, it } from 'vitest';

// eslint-disable-next-line @typescript-eslint/no-require-imports
const { copyDirectorySafe, prepareAioncore } = require('../../packages/shared-scripts/src/prepare-aioncore.js') as {
  copyDirectorySafe: (sourcePath: string, targetPath: string) => void;
  prepareAioncore: (opts: { projectRoot: string; platform: NodeJS.Platform; arch: string; version: string }) => {
    prepared: boolean;
    dir: string;
    sourceType: string;
  };
};

describe('prepareAioncore local bundle provenance and overlap guards (#5, #9)', () => {
  const tempDirs: string[] = [];
  const origLocalEnv = process.env.AIONUI_BACKEND_LOCAL_BUNDLE_DIR;

  const makeTemp = (prefix: string) => {
    const d = mkdtempSync(path.join(tmpdir(), prefix));
    tempDirs.push(d);
    return d;
  };

  afterEach(() => {
    if (origLocalEnv === undefined) {
      delete process.env.AIONUI_BACKEND_LOCAL_BUNDLE_DIR;
    } else {
      process.env.AIONUI_BACKEND_LOCAL_BUNDLE_DIR = origLocalEnv;
    }
    for (const d of tempDirs.splice(0)) {
      rmSync(d, { recursive: true, force: true });
    }
  });

  it('rejects AIONUI_BACKEND_LOCAL_BUNDLE_DIR overlapping worktree bundled-aioncore or out BEFORE deleting target (#9)', () => {
    const fakeProject = makeTemp('aioncore-prep-proj-');
    const inTreeTarget = path.join(fakeProject, 'resources', 'bundled-aioncore', 'win32-x64');
    mkdirSync(inTreeTarget, { recursive: true });
    const sentinel = path.join(inTreeTarget, 'keep-existing.txt');
    writeFileSync(sentinel, 'must-not-be-wiped', 'utf8');

    process.env.AIONUI_BACKEND_LOCAL_BUNDLE_DIR = inTreeTarget;
    expect(() =>
      prepareAioncore({
        projectRoot: fakeProject,
        platform: 'win32',
        arch: 'x64',
        version: '0.2.2',
      })
    ).toThrow(/must not overlap worktree bundled-aioncore or out directory/);

    // Verify target was NOT deleted before the overlap check threw
    expect(existsSync(sentinel)).toBe(true);

    const outOverlap = path.join(fakeProject, 'out', 'win-unpacked', 'resources', 'bundled-aioncore', 'win32-x64');
    process.env.AIONUI_BACKEND_LOCAL_BUNDLE_DIR = outOverlap;
    expect(() =>
      prepareAioncore({
        projectRoot: fakeProject,
        platform: 'win32',
        arch: 'x64',
        version: '0.2.2',
      })
    ).toThrow(/must not overlap worktree bundled-aioncore or out directory/);

    // Round-3 #8: Physical ancestor junction inside worktree resources/bundled-aioncore pointing at external source
    // must be rejected BEFORE removeDirectorySafe wipes the external source!
    const externalBundle = makeTemp('aioncore-ext-src-');
    const externalKeep = path.join(externalBundle, 'win32-x64', 'do-not-delete.txt');
    mkdirSync(path.dirname(externalKeep), { recursive: true });
    writeFileSync(externalKeep, 'precious-source-bytes', 'utf8');

    const juncProject = makeTemp('aioncore-junc-proj-');
    mkdirSync(path.join(juncProject, 'resources'), { recursive: true });
    symlinkSync(
      externalBundle,
      path.join(juncProject, 'resources', 'bundled-aioncore'),
      process.platform === 'win32' ? 'junction' : 'dir'
    );
    process.env.AIONUI_BACKEND_LOCAL_BUNDLE_DIR = path.join(externalBundle, 'win32-x64');
    expect(() =>
      prepareAioncore({
        projectRoot: juncProject,
        platform: 'win32',
        arch: 'x64',
        version: '0.2.2',
      })
    ).toThrow(/Refusing symlink or junction|escapes projectRoot|must not overlap/);
    expect(existsSync(externalKeep)).toBe(true);
  });

  it('throws loudly instead of falling back to GitHub download when explicit local bundle is incomplete (#9)', () => {
    const fakeProject = makeTemp('aioncore-prep-incomplete-');
    const missingSource = path.join(makeTemp('aioncore-src-missing-'), 'does-not-exist');
    process.env.AIONUI_BACKEND_LOCAL_BUNDLE_DIR = missingSource;

    expect(() =>
      prepareAioncore({
        projectRoot: fakeProject,
        platform: 'win32',
        arch: 'x64',
        version: '0.2.2',
      })
    ).toThrow(/incomplete or missing \(refusing to fall back to remote download\)/);
  });

  it('preserves coreCommit and SHA-256 provenance fields when copying a valid local bundle (#5)', () => {
    const fakeProject = makeTemp('aioncore-prep-ok-proj-');
    const srcBundle = makeTemp('aioncore-prep-ok-src-');
    const nodeDir = path.join(srcBundle, 'managed-resources', 'node', 'node-v24-win-x64');
    mkdirSync(path.join(srcBundle, 'managed-resources', 'builtin-skills', 'demo'), { recursive: true });
    mkdirSync(path.join(srcBundle, 'managed-resources', 'builtin-assistants'), { recursive: true });
    mkdirSync(nodeDir, { recursive: true });

    writeFileSync(path.join(srcBundle, 'aioncore.exe'), 'fake-core-bin', 'utf8');
    writeFileSync(path.join(nodeDir, 'node.exe'), 'fake-node-bin', 'utf8');
    writeFileSync(path.join(srcBundle, 'managed-resources', 'builtin-skills', 'demo', 'SKILL.md'), '# skill\n', 'utf8');
    writeFileSync(path.join(srcBundle, 'managed-resources', 'builtin-assistants', 'default.json'), '{}', 'utf8');
    writeFileSync(
      path.join(srcBundle, 'managed-resources', 'manifest.json'),
      JSON.stringify({
        schemaVersion: 2,
        runtimeKey: 'win32-x64',
        node: {
          version: '24.11.0',
          root: 'node/node-v24-win-x64',
          executable: 'node.exe',
        },
        clis: [],
      }),
      'utf8'
    );

    const customCommit = 'cdcc71da8c948be83fb46820e1b767ade4e88be7';
    const customExeSha = 'A'.repeat(64);
    const customMgdSha = 'B'.repeat(64);
    const customTreeSha = 'C'.repeat(64);
    writeFileSync(
      path.join(srcBundle, 'manifest.json'),
      JSON.stringify({
        platform: 'win32',
        arch: 'x64',
        version: 'v0.2.2-local-19',
        coreCommit: customCommit,
        aioncoreExeSha256: customExeSha,
        managedManifestSha256: customMgdSha,
        managedTreeSha256: customTreeSha,
        managedFileCount: 4,
      }),
      'utf8'
    );

    process.env.AIONUI_BACKEND_LOCAL_BUNDLE_DIR = srcBundle;
    const res = prepareAioncore({
      projectRoot: fakeProject,
      platform: 'win32',
      arch: 'x64',
      version: '0.2.2',
    });

    expect(res.prepared).toBe(true);
    expect(res.sourceType).toBe('local-bundle');

    const writtenManifest = JSON.parse(readFileSync(path.join(res.dir, 'manifest.json'), 'utf8')) as Record<
      string,
      unknown
    >;
    expect(writtenManifest.sourceType).toBe('local-bundle');
    expect(writtenManifest.version).toBe('v0.2.2-local-19');
    expect(writtenManifest.coreCommit).toBe(customCommit);
    expect(writtenManifest.aioncoreExeSha256).toBe(customExeSha);
    expect(writtenManifest.managedManifestSha256).toBe(customMgdSha);
    expect(writtenManifest.managedTreeSha256).toBe(customTreeSha);
    expect(writtenManifest.managedFileCount).toBe(4);
    expect(writtenManifest.sourceManifestSha256).toMatch(/^[0-9A-F]{64}$/);
  });

  it('copies local bundle across non-ASCII UTF-8 paths without corruption and rejects symlinks in copyDirectorySafe', () => {
    const baseRoot = makeTemp('aioncore-utf8-guard-');
    const srcBundle = path.join(baseRoot, 'AIONUI修复', 'tmp', 'bundles', 'AionCore-PlanA-Final');
    const fakeProject = path.join(baseRoot, 'AionUi-06A-安全构建');
    const nodeDir = path.join(srcBundle, 'managed-resources', 'node', 'node-v24-win-x64');
    const skillDir = path.join(srcBundle, 'managed-resources', 'builtin-skills', '中文技能');

    mkdirSync(nodeDir, { recursive: true });
    mkdirSync(skillDir, { recursive: true });
    mkdirSync(fakeProject, { recursive: true });

    writeFileSync(path.join(srcBundle, 'aioncore.exe'), 'utf8-core-binary-payload', 'utf8');
    writeFileSync(path.join(nodeDir, 'node.exe'), 'utf8-node-binary-payload', 'utf8');
    writeFileSync(path.join(skillDir, 'SKILL.md'), '# 中文技能守卫\n', 'utf8');
    writeFileSync(
      path.join(srcBundle, 'managed-resources', 'manifest.json'),
      JSON.stringify({
        schemaVersion: 2,
        runtimeKey: 'win32-x64',
        node: {
          version: '24.11.0',
          root: 'node/node-v24-win-x64',
          executable: 'node.exe',
        },
        clis: [],
      }),
      'utf8'
    );
    writeFileSync(
      path.join(srcBundle, 'manifest.json'),
      JSON.stringify({
        platform: 'win32',
        arch: 'x64',
        version: 'v0.2.2-plan-a-final',
        coreCommit: '6722ed6f1e82c1533cb0fa29a7d0535ab5be4c3e',
        aioncoreExeSha256: '1'.repeat(64),
        managedManifestSha256: '2'.repeat(64),
        managedTreeSha256: '3'.repeat(64),
        managedFileCount: 3,
      }),
      'utf8'
    );

    process.env.AIONUI_BACKEND_LOCAL_BUNDLE_DIR = srcBundle;
    const res = prepareAioncore({
      projectRoot: fakeProject,
      platform: 'win32',
      arch: 'x64',
      version: '0.2.2',
    });

    expect(res.prepared).toBe(true);
    expect(res.sourceType).toBe('local-bundle');
    expect(readFileSync(path.join(res.dir, 'aioncore.exe'), 'utf8')).toBe('utf8-core-binary-payload');
    expect(
      readFileSync(path.join(res.dir, 'managed-resources', 'builtin-skills', '中文技能', 'SKILL.md'), 'utf8')
    ).toBe('# 中文技能守卫\n');
    expect(readdirSync(baseRoot).toSorted()).toEqual(['AIONUI修复', 'AionUi-06A-安全构建'].toSorted());

    const symlinkSrc = path.join(baseRoot, 'symlink-copy-src');
    const symlinkDst = path.join(baseRoot, 'symlink-copy-dst');
    mkdirSync(symlinkSrc, { recursive: true });
    symlinkSync(nodeDir, path.join(symlinkSrc, 'linked-node'), process.platform === 'win32' ? 'junction' : 'dir');
    expect(() => copyDirectorySafe(symlinkSrc, symlinkDst)).toThrow(/Refusing symlink or junction/);
  });
});
