/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import fs from 'node:fs';
import path from 'node:path';
import { describe, expect, it } from 'vitest';

const REPO_ROOT = path.resolve(__dirname, '../../..');
const LOCALES_DIR = path.join(REPO_ROOT, 'packages/desktop/src/renderer/services/i18n/locales');
const I18N_CONFIG_PATH = path.join(REPO_ROOT, 'packages/desktop/src/common/config/i18n-config.json');
const I18N_KEYS_DTS_PATH = path.join(REPO_ROOT, 'packages/desktop/src/renderer/services/i18n/i18n-keys.d.ts');

function extractPlaceholders(value: string): string[] {
  return [...value.matchAll(/\{\{[^}]+\}\}/g)].map((match) => match[0]).toSorted();
}

function loadSettingsJson(locale: string): Record<string, unknown> {
  return JSON.parse(fs.readFileSync(path.join(LOCALES_DIR, locale, 'settings.json'), 'utf8')) as Record<
    string,
    unknown
  >;
}

describe('skill governance 13-locale i18n (030)', () => {
  const i18nConfig = JSON.parse(fs.readFileSync(I18N_CONFIG_PATH, 'utf8')) as {
    supportedLanguages: string[];
  };
  const locales = fs
    .readdirSync(LOCALES_DIR, { withFileTypes: true })
    .filter((entry) => entry.isDirectory())
    .map((entry) => entry.name)
    .toSorted();

  const enSection = (loadSettingsJson('en-US').skillGovernance ?? {}) as Record<string, string>;
  const refKeys = Object.keys(enSection).toSorted();

  it('covers all 13 locales with complete keys, matching placeholders, and genuine translations', () => {
    expect(locales).toHaveLength(13);
    expect(locales).toEqual([...i18nConfig.supportedLanguages].toSorted());
    expect(refKeys.length).toBeGreaterThanOrEqual(100);

    for (const locale of locales) {
      const section = (loadSettingsJson(locale).skillGovernance ?? {}) as Record<string, unknown>;
      expect(Object.keys(section).toSorted(), `${locale}/settings.json key set mismatch`).toEqual(refKeys);

      for (const key of refKeys) {
        const value = section[key];
        expect(typeof value, `${locale}/settings.json missing skillGovernance.${key}`).toBe('string');
        const trimmed = (value as string).trim();
        expect(trimmed.length, `${locale}/settings.json empty skillGovernance.${key}`).toBeGreaterThan(0);
        expect(extractPlaceholders(trimmed), `${locale}/settings.json placeholder mismatch on ${key}`).toEqual(
          extractPlaceholders(enSection[key]!)
        );
        if (locale !== 'en-US') {
          expect(trimmed, `${locale}/settings.json untranslated skillGovernance.${key}`).not.toBe(enSection[key]);
        }
      }
    }
  });

  it('declares all settings.skillGovernance.* keys in i18n-keys.d.ts', () => {
    const dts = fs.readFileSync(I18N_KEYS_DTS_PATH, 'utf8');
    for (const key of refKeys) {
      expect(dts).toContain(`'settings.skillGovernance.${key}'`);
    }
  });

  it('explicitly preserves the "suggestions" qualifier on de-DE/fr-FR/pt-BR eligibility labels', () => {
    const expectedSubstrings: Record<string, RegExp> = {
      'de-DE': /vorschläge/i,
      'fr-FR': /suggestions/i,
      'pt-BR': /sugestões/i,
    };
    for (const [locale, pattern] of Object.entries(expectedSubstrings)) {
      const section = (loadSettingsJson(locale).skillGovernance ?? {}) as Record<string, string>;
      for (const key of ['eligibilityEnabled', 'eligibilityDisabled', 'eligibilityWaiting']) {
        expect(section[key], `${locale} ${key} should specify suggestions`).toMatch(pattern);
      }
    }
  });
});
