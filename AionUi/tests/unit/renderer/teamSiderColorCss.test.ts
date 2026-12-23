/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

/**
 * Guards the sidebar & team indicator colours at the layer that actually breaks in
 * Chromium: **the compiled UnoCSS output combined with Arco Design's real CSS
 * variable definitions**.
 *
 * Root cause this guards against:
 * Arco defines its colour-scale tokens as comma-separated RGB triplets
 * (e.g. `--primary-6: var(--arcoblue-6)` → `22,93,255`). Writing an arbitrary
 * UnoCSS utility like `bg-[rgb(var(--primary-6))]` causes UnoCSS to append
 * `/ var(--un-bg-opacity)`, yielding `rgb(22,93,255 / 1)` at computed-value time.
 * CSS Color 4 forbids mixing comma-separated RGB channels with `/` alpha syntax,
 * so Chromium drops the declaration as IACVT (invisible transparent dot/badge)
 * while jsdom DOM tests remain completely green.
 *
 * The custom rules in `uno.config.ts` (`bg-primary-6`, `!text-warning-6`, etc.)
 * emit clean `rgb(var(--...))` without `/ var(--un-*-opacity)`, and explicit
 * `rgba(var(--...), <alpha>)` utilities keep legacy comma syntax without `/`.
 */

import { readFileSync } from 'node:fs';
import path from 'node:path';

import { createGenerator, type UnoGenerator } from 'unocss';
import { beforeAll, describe, expect, it } from 'vitest';

import unoConfig from '../../../uno.config';

const REPO_ROOT = path.join(__dirname, '../../..');

const GUARDED_SOURCE_FILES = [
  'packages/desktop/src/renderer/components/layout/Sider/TeamSiderSection.tsx',
  'packages/desktop/src/renderer/components/layout/Sider/SiderItem.tsx',
  'packages/desktop/src/renderer/components/layout/Sider/SiderQuotaSummary.tsx',
  'packages/desktop/src/renderer/components/layout/Sider/SiderNav/SiderBackgroundTasksEntry.tsx',
  'packages/desktop/src/renderer/pages/team/activity/CrossTeamNoticeCard.tsx',
] as const;

/** Key colour/indicator utility classes relied on across the 5 guarded files. */
const CONTRACT_COLOR_CLASSES = [
  // 3A completion indicators
  'bg-#2C7FFF',
  'shadow-[0_0_0_2px_rgba(44,127,255,0.18)]',
  'bg-danger-6',
  '[box-shadow:0_0_0_2px_rgba(var(--danger-6),0.22)]',
  'border-warning-6',
  // Solid Arco scale utilities across the 5 files (including !important variants)
  'bg-primary-6',
  'bg-warning-6',
  'text-primary-6',
  'text-success-6',
  'text-warning-6',
  'text-danger-6',
  '!text-warning-6',
  '!text-danger-6',
  '!border-primary-6',
  // Valid explicit rgba(...) translucent utilities preserved across the 5 files
  'bg-[rgba(var(--danger-6),0.08)]',
  'bg-[rgba(var(--danger-6),0.14)]',
  'bg-[rgba(var(--warning-6),0.12)]',
  'bg-[rgba(var(--warning-6),0.16)]',
  'bg-[rgba(var(--warning-6),0.2)]',
  'bg-[rgba(var(--success-6),0.14)]',
  '!bg-[rgba(var(--warning-6),0.16)]',
  'border-[rgba(var(--danger-6),0.4)]',
  '!border-[rgba(var(--danger-6),0.6)]',
  '!border-[rgba(var(--warning-6),0.65)]',
] as const;

/** Forbidden arbitrary `[rgb(var(--...))]` colour utilities (with or without `!` / variants). */
const FORBIDDEN_ARBITRARY_RGB_VAR_RE = /(?:bg|text|border)-\[rgb\(var\(--/i;

/**
 * Extract every `rgb(...)` or `rgba(...)` function call from a CSS string,
 * handling nested `var(...)` parentheses accurately.
 */
function extractRgbFunctions(cssText: string): string[] {
  const results: string[] = [];
  const startRe = /rgba?\(/gi;
  let match: RegExpExecArray | null;
  while ((match = startRe.exec(cssText)) !== null) {
    const startIdx = match.index;
    let depth = 0;
    let i = startIdx + match[0].length - 1;
    for (; i < cssText.length; i += 1) {
      const ch = cssText[i];
      if (ch === '(') depth += 1;
      else if (ch === ')') {
        depth -= 1;
        if (depth === 0) {
          results.push(cssText.slice(startIdx, i + 1));
          break;
        }
      }
    }
  }
  return results;
}

/**
 * Recursively expand `var(--foo)` references inside an expression using Arco's CSS
 * custom property map. Unknown vars outside Arco (e.g. `--un-bg-opacity`) are kept
 * intact so `/` opacity syntax remains visible for validation.
 */
function expandArcoVars(expr: string, varMap: ReadonlyMap<string, string>, depth = 0): string {
  if (depth > 8) return expr;
  let changed = false;
  const next = expr.replace(/var\(--([a-z0-9-]+)\)/gi, (full, name: string) => {
    const value = varMap.get(name);
    if (value === undefined) return full;
    changed = true;
    return value;
  });
  return changed ? expandArcoVars(next, varMap, depth + 1) : next;
}

/**
 * Parse Arco's stylesheet custom property definitions for a scope.
 */
function parseArcoVarMap(arcoCss: string, scope: 'light' | 'dark'): Map<string, string> {
  const darkMarker = "body[arco-theme='dark']";
  const darkStart = arcoCss.indexOf(darkMarker);
  if (darkStart === -1) {
    throw new Error('Could not find Arco dark theme block in arco.css');
  }
  const lightSlice = arcoCss.slice(0, darkStart);
  const darkSlice = arcoCss.slice(darkStart);

  const map = new Map<string, string>();
  const collect = (chunk: string) => {
    const re = /--([a-z0-9-]+)\s*:\s*([^;{}]+);/gi;
    let m: RegExpExecArray | null;
    while ((m = re.exec(chunk)) !== null) {
      map.set(m[1], m[2].trim());
    }
  };
  // Light vars act as baseline; dark theme overrides on top.
  collect(lightSlice);
  if (scope === 'dark') {
    collect(darkSlice);
  }
  return map;
}

/**
 * Find any `rgb(...)` / `rgba(...)` call that becomes invalid CSS Color 4 after
 * Arco variable expansion — specifically comma-separated RGB triplets combined with
 * `/` alpha syntax (e.g. `rgb(22,93,255 / var(--un-bg-opacity))`).
 */
function findInvalidCommaSlashRgbCalls(cssText: string, varMap: ReadonlyMap<string, string>): string[] {
  const invalid: string[] = [];
  for (const call of extractRgbFunctions(cssText)) {
    const expanded = expandArcoVars(call, varMap);
    const inner = expanded.substring(expanded.indexOf('(') + 1, expanded.length - 1);
    if (/,/.test(inner) && /\//.test(inner)) {
      invalid.push(`${call} => ${expanded}`);
    }
  }
  return invalid;
}

/**
 * Extract the real class string for an outcome from `COMPLETION_DOT_CLASSES` in
 * `TeamSiderSection.tsx` so full-group UnoCSS tests stay coupled to production source.
 */
function extractCompletionDotClass(source: string, outcome: 'completed' | 'failed' | 'cancelled'): string {
  const blockMatch = source.match(/const\s+COMPLETION_DOT_CLASSES\b[^=]*=\s*\{([\s\S]*?)\};/);
  if (!blockMatch) {
    throw new Error('Could not locate COMPLETION_DOT_CLASSES in TeamSiderSection.tsx');
  }
  const entryMatch = blockMatch[1].match(new RegExp(`\\b${outcome}\\s*:\\s*['"]([^'"]+)['"]`));
  if (!entryMatch) {
    throw new Error(`Could not locate ${outcome} entry in COMPLETION_DOT_CLASSES`);
  }
  return entryMatch[1];
}

/**
 * Split the non-preflight utility rules layer from `uno.generate(..., { preflights: true })`.
 */
function extractDefaultLayerCss(fullCss: string): string {
  const marker = '/* layer: default */';
  const idx = fullCss.indexOf(marker);
  if (idx === -1) {
    throw new Error('UnoCSS output missing /* layer: default */ utility layer');
  }
  return fullCss.slice(idx + marker.length);
}

let uno: UnoGenerator;
let arcoLightVars: Map<string, string>;
let arcoDarkVars: Map<string, string>;

beforeAll(async () => {
  uno = await createGenerator(unoConfig);
  const arcoCss = readFileSync(path.join(REPO_ROOT, 'node_modules/@arco-design/web-react/dist/css/arco.css'), 'utf8');
  arcoLightVars = parseArcoVarMap(arcoCss, 'light');
  arcoDarkVars = parseArcoVarMap(arcoCss, 'dark');
});

describe('sidebar & team UnoCSS colour guard', () => {
  it.each(GUARDED_SOURCE_FILES)('%s contains no forbidden [rgb(var(--...))] colour utilities', (relPath) => {
    const source = readFileSync(path.join(REPO_ROOT, relPath), 'utf8');
    expect(source, `${relPath} must use valid UnoCSS colour scale classes instead of [rgb(var(--...))]`).not.toMatch(
      FORBIDDEN_ARBITRARY_RGB_VAR_RE
    );
  });

  it('self-checks that UnoCSS compiles the forbidden [rgb(var(--primary-6))] pattern into invalid comma+slash RGB', async () => {
    // Proves the real UnoCSS + Arco expansion check genuinely catches the bug rather
    // than silently passing on broken utilities.
    const { css } = await uno.generate('bg-[rgb(var(--primary-6))]', { preflights: false });
    expect(findInvalidCommaSlashRgbCalls(css, arcoLightVars).length).toBeGreaterThan(0);
    expect(findInvalidCommaSlashRgbCalls(css, arcoDarkVars).length).toBeGreaterThan(0);
  });

  it.each(GUARDED_SOURCE_FILES)(
    'real UnoCSS output for %s has zero comma-RGB + slash-opacity IACVT declarations in light & dark themes',
    async (relPath) => {
      const source = readFileSync(path.join(REPO_ROOT, relPath), 'utf8');
      const { css } = await uno.generate(source, { preflights: false });
      expect(css.length, `UnoCSS generated empty CSS for ${relPath}`).toBeGreaterThan(0);
      expect(findInvalidCommaSlashRgbCalls(css, arcoLightVars), `${relPath} (light)`).toEqual([]);
      expect(findInvalidCommaSlashRgbCalls(css, arcoDarkVars), `${relPath} (dark)`).toEqual([]);
    }
  );

  it.each(CONTRACT_COLOR_CLASSES)(
    '%s emits a real CSS declaration with valid Arco RGB expansion (no comma+slash mixing)',
    async (cls) => {
      const { css } = await uno.generate(cls, { preflights: false });
      expect(css.trim(), `UnoCSS emitted no CSS rule for ${cls}`).toBeTruthy();

      if (cls.startsWith('!')) {
        expect(css, `Expected !important modifier in compiled rule for ${cls}`).toContain('!important');
      }

      // Every referenced Arco colour-scale variable must resolve to bare R,G,B triplets
      const varRefs = [...css.matchAll(/var\(--((?:primary|success|warning|danger)-\d+)\)/gi)].map((m) => m[1]);
      for (const varName of varRefs) {
        expect(expandArcoVars(`var(--${varName})`, arcoLightVars), `light --${varName}`).toMatch(
          /^\d+\s*,\s*\d+\s*,\s*\d+$/
        );
        expect(expandArcoVars(`var(--${varName})`, arcoDarkVars), `dark --${varName}`).toMatch(
          /^\d+\s*,\s*\d+\s*,\s*\d+$/
        );
      }

      expect(findInvalidCommaSlashRgbCalls(css, arcoLightVars), `${cls} (light)`).toEqual([]);
      expect(findInvalidCommaSlashRgbCalls(css, arcoDarkVars), `${cls} (dark)`).toEqual([]);
    }
  );

  it('compiles the real cancelled indicator group into an 8px border-box 2px solid warning ring (not border-2 color)', async () => {
    const teamSiderSource = readFileSync(
      path.join(REPO_ROOT, 'packages/desktop/src/renderer/components/layout/Sider/TeamSiderSection.tsx'),
      'utf8'
    );
    const cancelledClasses = extractCompletionDotClass(teamSiderSource, 'cancelled');
    const { css } = await uno.generate(cancelledClasses, { preflights: true });

    // Confirm preflight zeroes border-width, so a real utility border-width declaration is mandatory.
    expect(css).toMatch(/border-width\s*:\s*0\s*;/);

    const utilityCss = extractDefaultLayerCss(css);
    expect(utilityCss, 'cancelled ring must preserve 8px outer width').toMatch(/\bwidth\s*:\s*8px\s*;/);
    expect(utilityCss, 'cancelled ring must preserve 8px outer height').toMatch(/\bheight\s*:\s*8px\s*;/);
    expect(
      utilityCss,
      'cancelled ring must emit real border-width:2px (uno.config.ts maps border-2 to border-color:var(--bg-2))'
    ).toMatch(/\bborder-width\s*:\s*2px\s*;/);
    expect(utilityCss, 'cancelled ring must use border-box so 2px border stays within 8px outer diameter').toMatch(
      /\bbox-sizing\s*:\s*border-box\s*;/
    );
    expect(utilityCss, 'cancelled ring must emit solid border style').toMatch(/\bborder-style\s*:\s*solid\s*;/);
    expect(utilityCss, 'cancelled ring must be circular').toMatch(/\bborder-radius\s*:\s*9999px\s*;/);
    expect(utilityCss, 'cancelled ring must emit warning-6 border color').toMatch(
      /\bborder-color\s*:\s*rgb\(var\(--warning-6\)\)\s*;/
    );
    expect(utilityCss, 'cancelled ring must not emit border-2 colour collision var(--bg-2)').not.toMatch(
      /\bborder-color\s*:\s*var\(--bg-2\)\s*;/
    );
    expect(utilityCss, 'cancelled ring must keep hollow bg-1 fill').toMatch(
      /\bbackground-color\s*:\s*var\(--bg-1\)\s*;/
    );
    expect(findInvalidCommaSlashRgbCalls(utilityCss, arcoLightVars), 'cancelled (light)').toEqual([]);
    expect(findInvalidCommaSlashRgbCalls(utilityCss, arcoDarkVars), 'cancelled (dark)').toEqual([]);
  });

  it('compiles the real failed indicator group into a rotated danger diamond with a self-contained halo shadow (no undefined --un-shadow-color)', async () => {
    const teamSiderSource = readFileSync(
      path.join(REPO_ROOT, 'packages/desktop/src/renderer/components/layout/Sider/TeamSiderSection.tsx'),
      'utf8'
    );
    const failedClasses = extractCompletionDotClass(teamSiderSource, 'failed');
    const { css } = await uno.generate(failedClasses, { preflights: true });
    const utilityCss = extractDefaultLayerCss(css);

    expect(utilityCss, 'failed diamond must preserve 8px width').toMatch(/\bwidth\s*:\s*8px\s*;/);
    expect(utilityCss, 'failed diamond must preserve 8px height').toMatch(/\bheight\s*:\s*8px\s*;/);
    expect(utilityCss, 'failed diamond must rotate 45deg').toMatch(/--un-rotate\s*:\s*45deg\s*;/);
    expect(utilityCss, 'failed diamond must keep rounded-2px corners').toMatch(/\bborder-radius\s*:\s*2px\s*;/);
    expect(utilityCss, 'failed diamond must emit danger-6 background').toMatch(
      /\bbackground-color\s*:\s*rgb\(var\(--danger-6\)\)\s*;/
    );
    expect(
      utilityCss,
      'failed diamond halo must emit direct box-shadow without relying on undefined --un-shadow-color'
    ).toMatch(/\bbox-shadow\s*:\s*0 0 0 2px rgba\(var\(--danger-6\),\s*0\.22\)\s*;/);
    expect(utilityCss, 'failed diamond halo must not reference undefined --un-shadow-color').not.toMatch(
      /var\(--un-shadow-color\)/
    );
    expect(findInvalidCommaSlashRgbCalls(utilityCss, arcoLightVars), 'failed (light)').toEqual([]);
    expect(findInvalidCommaSlashRgbCalls(utilityCss, arcoDarkVars), 'failed (dark)').toEqual([]);
  });
});
