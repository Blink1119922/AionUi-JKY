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

function extractPlaceholders(value: string): string[] {
  return [...value.matchAll(/\{\{[^}]+\}\}/g)].map((match) => match[0]).toSorted();
}

function loadTeamJson(locale: string): {
  work?: Record<string, unknown>;
  notification?: Record<string, unknown>;
} {
  return JSON.parse(fs.readFileSync(path.join(LOCALES_DIR, locale, 'team.json'), 'utf8')) as {
    work?: Record<string, unknown>;
    notification?: Record<string, unknown>;
  };
}

describe('team lead backlog alert 13-locale i18n (06-ui)', () => {
  const i18nConfig = JSON.parse(fs.readFileSync(I18N_CONFIG_PATH, 'utf8')) as {
    supportedLanguages: string[];
  };
  const locales = fs
    .readdirSync(LOCALES_DIR, { withFileTypes: true })
    .filter((entry) => entry.isDirectory())
    .map((entry) => entry.name)
    .toSorted();

  it('covers all 13 locales with non-empty localized strings and exact placeholders', () => {
    expect(locales).toHaveLength(13);
    expect(locales).toEqual([...i18nConfig.supportedLanguages].toSorted());

    const enTeam = loadTeamJson('en-US');
    const enWorkLeadBacklog = enTeam.work?.leadBacklog as string;
    const enNotifLeadBacklog = enTeam.notification?.leadBacklog as string;
    const enNotifLeadBacklogNamed = enTeam.notification?.leadBacklogNamed as string;

    expect(extractPlaceholders(enWorkLeadBacklog)).toEqual(['{{count}}', '{{minutes}}']);
    expect(extractPlaceholders(enNotifLeadBacklog)).toEqual(['{{count}}', '{{minutes}}']);
    expect(extractPlaceholders(enNotifLeadBacklogNamed)).toEqual(['{{count}}', '{{minutes}}', '{{name}}']);

    for (const locale of locales) {
      const teamJson = loadTeamJson(locale);
      const checks: Array<{ label: string; value: unknown; enValue: string; placeholders: string[] }> = [
        {
          label: 'work.leadBacklog',
          value: teamJson.work?.leadBacklog,
          enValue: enWorkLeadBacklog,
          placeholders: ['{{count}}', '{{minutes}}'],
        },
        {
          label: 'notification.leadBacklog',
          value: teamJson.notification?.leadBacklog,
          enValue: enNotifLeadBacklog,
          placeholders: ['{{count}}', '{{minutes}}'],
        },
        {
          label: 'notification.leadBacklogNamed',
          value: teamJson.notification?.leadBacklogNamed,
          enValue: enNotifLeadBacklogNamed,
          placeholders: ['{{count}}', '{{minutes}}', '{{name}}'],
        },
      ];

      for (const check of checks) {
        expect(typeof check.value, `${locale}/team.json missing ${check.label}`).toBe('string');
        const trimmed = (check.value as string).trim();
        expect(trimmed.length, `${locale}/team.json empty ${check.label}`).toBeGreaterThan(0);
        expect(extractPlaceholders(trimmed), `${locale}/team.json placeholders mismatch on ${check.label}`).toEqual(
          check.placeholders
        );
        if (locale !== 'en-US') {
          expect(trimmed, `${locale}/team.json untranslated ${check.label}`).not.toBe(check.enValue);
        }
      }
    }
  });

  it('declares all 3 lead backlog i18n keys in i18n-keys.d.ts', () => {
    const dts = fs.readFileSync(I18N_KEYS_DTS_PATH, 'utf8');
    expect(dts).toContain("'team.work.leadBacklog'");
    expect(dts).toContain("'team.notification.leadBacklog'");
    expect(dts).toContain("'team.notification.leadBacklogNamed'");
  });
});
