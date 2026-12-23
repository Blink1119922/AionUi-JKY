/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import fs from 'node:fs';
import path from 'node:path';
import { describe, expect, it } from 'vitest';

const REPO_ROOT = path.resolve(__dirname, '../../../..');
const LOCALES_DIR = path.join(REPO_ROOT, 'packages/desktop/src/renderer/services/i18n/locales');
const I18N_CONFIG_PATH = path.join(REPO_ROOT, 'packages/desktop/src/common/config/i18n-config.json');
const I18N_KEYS_DTS_PATH = path.join(REPO_ROOT, 'packages/desktop/src/renderer/services/i18n/i18n-keys.d.ts');

const ALLOW_SAME_AS_EN = new Set(['badgeTag']);
// French legitimately spells "Urgent" identically to English.
const ALLOW_SAME_AS_EN_BY_LOCALE: Record<string, Set<string>> = {
  'fr-FR': new Set(['reason.urgent']),
};

function flattenStringLeaves(obj: Record<string, unknown>, prefix = ''): Array<[string, string]> {
  const out: Array<[string, string]> = [];
  for (const [k, v] of Object.entries(obj)) {
    const key = prefix ? `${prefix}.${k}` : k;
    if (v && typeof v === 'object' && !Array.isArray(v)) {
      out.push(...flattenStringLeaves(v as Record<string, unknown>, key));
    } else if (typeof v === 'string') {
      out.push([key, v]);
    }
  }
  return out;
}

function extractPlaceholders(value: string): string[] {
  return [...value.matchAll(/\{\{[^}]+\}\}/g)].map((match) => match[0]).toSorted();
}

describe('cross-team inbox 13-locale i18n (033)', () => {
  const i18nConfig = JSON.parse(fs.readFileSync(I18N_CONFIG_PATH, 'utf8')) as {
    supportedLanguages: string[];
  };
  const locales = fs
    .readdirSync(LOCALES_DIR, { withFileTypes: true })
    .filter((entry) => entry.isDirectory())
    .map((entry) => entry.name)
    .toSorted();

  it('covers all 13 locales in team.json with translated values and matching placeholders', () => {
    expect(locales).toHaveLength(13);
    expect(locales).toEqual([...i18nConfig.supportedLanguages].toSorted());

    const enTeam = JSON.parse(fs.readFileSync(path.join(LOCALES_DIR, 'en-US', 'team.json'), 'utf8')) as {
      crossTeam?: Record<string, unknown>;
    };
    expect(enTeam.crossTeam).toBeTruthy();
    const enLeaves = flattenStringLeaves(enTeam.crossTeam!);
    expect(enLeaves.length).toBeGreaterThanOrEqual(35);

    for (const locale of locales) {
      const localeTeam = JSON.parse(fs.readFileSync(path.join(LOCALES_DIR, locale, 'team.json'), 'utf8')) as {
        crossTeam?: Record<string, unknown>;
      };
      expect(localeTeam.crossTeam, `${locale}/team.json missing crossTeam`).toBeTruthy();
      const map = new Map(flattenStringLeaves(localeTeam.crossTeam!));

      for (const [key, enVal] of enLeaves) {
        const val = map.get(key);
        expect(typeof val, `${locale}/team.json missing crossTeam.${key}`).toBe('string');
        const trimmed = (val as string).trim();
        expect(trimmed.length, `${locale}/team.json empty crossTeam.${key}`).toBeGreaterThan(0);
        expect(extractPlaceholders(trimmed), `${locale}/team.json placeholder mismatch on crossTeam.${key}`).toEqual(
          extractPlaceholders(enVal)
        );
        if (locale !== 'en-US' && !ALLOW_SAME_AS_EN.has(key) && !ALLOW_SAME_AS_EN_BY_LOCALE[locale]?.has(key)) {
          expect(trimmed, `${locale}/team.json untranslated crossTeam.${key}`).not.toBe(enVal);
        }
      }
    }
  });

  it('declares every team.crossTeam.* key in i18n-keys.d.ts', () => {
    const enTeam = JSON.parse(fs.readFileSync(path.join(LOCALES_DIR, 'en-US', 'team.json'), 'utf8')) as {
      crossTeam: Record<string, unknown>;
    };
    const dts = fs.readFileSync(I18N_KEYS_DTS_PATH, 'utf8');
    for (const [key] of flattenStringLeaves(enTeam.crossTeam)) {
      expect(dts).toContain(`'team.crossTeam.${key}'`);
    }
  });
});
