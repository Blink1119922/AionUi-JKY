import fs from 'node:fs';
import path from 'node:path';
import { describe, expect, it } from 'vitest';

const REPO_ROOT = path.resolve(__dirname, '../../../..');
const LOCALES_DIR = path.join(REPO_ROOT, 'packages/desktop/src/renderer/services/i18n/locales');
const I18N_CONFIG_PATH = path.join(REPO_ROOT, 'packages/desktop/src/common/config/i18n-config.json');
const I18N_KEYS_DTS_PATH = path.join(REPO_ROOT, 'packages/desktop/src/renderer/services/i18n/i18n-keys.d.ts');

const SETTINGS_KEYS = [
  'title',
  'enabled',
  'enabledDesc',
  'idleHours',
  'idleHoursDesc',
  'hoursSuffix',
  'requireNoActiveTasks',
  'requireNoActiveTasksDesc',
  'loadFailed',
  'updateFailed',
] as const;

const TEAM_LEADER_IDLE_KEYS = [
  'menuTitle',
  'menuDescription',
  'modalTitle',
  'modalHint',
  'unsupportedNotice',
  'modeLabel',
  'modeInherit',
  'modeInheritDesc',
  'globalEnabledSummary',
  'globalDisabledSummary',
  'modeDisabled',
  'modeDisabledDesc',
  'modeCustom',
  'modeCustomDesc',
  'idleHours',
  'idleHoursHint',
  'hoursSuffix',
  'requireNoActiveTasks',
  'requireNoActiveTasksDesc',
  'save',
  'saveSuccess',
  'saveFailed',
  'loadFailed',
] as const;

// Short unit abbreviations like "h" are legitimately shared across several European locales.
const ALLOW_SAME_AS_EN = new Set(['hoursSuffix']);

function extractPlaceholders(value: string): string[] {
  return [...value.matchAll(/\{\{[^}]+\}\}/g)].map((match) => match[0]).toSorted();
}

function loadJson(locale: string, fileName: 'settings.json' | 'team.json'): Record<string, unknown> {
  return JSON.parse(fs.readFileSync(path.join(LOCALES_DIR, locale, fileName), 'utf8')) as Record<string, unknown>;
}

describe('team leader idle auto-reset 13-locale i18n (028)', () => {
  const i18nConfig = JSON.parse(fs.readFileSync(I18N_CONFIG_PATH, 'utf8')) as {
    supportedLanguages: string[];
  };
  const locales = fs
    .readdirSync(LOCALES_DIR, { withFileTypes: true })
    .filter((entry) => entry.isDirectory())
    .map((entry) => entry.name)
    .toSorted();

  it('covers all 13 locales in settings.json and team.json with matching placeholders and translations', () => {
    expect(locales).toHaveLength(13);
    expect(locales).toEqual([...i18nConfig.supportedLanguages].toSorted());

    const enSettings = (loadJson('en-US', 'settings.json').leaderIdleReset ?? {}) as Record<string, string>;
    const enTeam = loadJson('en-US', 'team.json');
    const enTeamIdle = (enTeam.leaderIdleReset ?? {}) as Record<string, string>;
    const enSystemNotice = (enTeam.systemNotice ?? {}) as Record<string, string>;
    const enContextGovernance = (enTeam.contextGovernance ?? {}) as Record<string, string>;

    for (const locale of locales) {
      const settingsSection = (loadJson(locale, 'settings.json').leaderIdleReset ?? {}) as Record<string, unknown>;
      for (const key of SETTINGS_KEYS) {
        const value = settingsSection[key];
        expect(typeof value, `${locale}/settings.json missing leaderIdleReset.${key}`).toBe('string');
        const trimmed = (value as string).trim();
        expect(trimmed.length, `${locale}/settings.json empty leaderIdleReset.${key}`).toBeGreaterThan(0);
        expect(extractPlaceholders(trimmed), `${locale}/settings.json placeholders mismatch on ${key}`).toEqual(
          extractPlaceholders(enSettings[key]!)
        );
        if (locale !== 'en-US' && !ALLOW_SAME_AS_EN.has(key)) {
          expect(trimmed, `${locale}/settings.json untranslated leaderIdleReset.${key}`).not.toBe(enSettings[key]);
        }
      }

      const teamJson = loadJson(locale, 'team.json');
      const teamIdle = (teamJson.leaderIdleReset ?? {}) as Record<string, unknown>;
      for (const key of TEAM_LEADER_IDLE_KEYS) {
        const value = teamIdle[key];
        expect(typeof value, `${locale}/team.json missing leaderIdleReset.${key}`).toBe('string');
        const trimmed = (value as string).trim();
        expect(trimmed.length, `${locale}/team.json empty leaderIdleReset.${key}`).toBeGreaterThan(0);
        expect(extractPlaceholders(trimmed), `${locale}/team.json placeholders mismatch on ${key}`).toEqual(
          extractPlaceholders(enTeamIdle[key]!)
        );
        if (locale !== 'en-US' && !ALLOW_SAME_AS_EN.has(key)) {
          expect(trimmed, `${locale}/team.json untranslated leaderIdleReset.${key}`).not.toBe(enTeamIdle[key]);
        }
      }

      const notice = ((teamJson.systemNotice ?? {}) as Record<string, unknown>).contextResetAutoIdle;
      expect(typeof notice, `${locale}/team.json missing systemNotice.contextResetAutoIdle`).toBe('string');
      expect(extractPlaceholders((notice as string).trim())).toEqual(['{{hours}}', '{{memberName}}', '{{time}}']);
      if (locale !== 'en-US') {
        expect((notice as string).trim()).not.toBe(enSystemNotice.contextResetAutoIdle);
      }

      const banner = ((teamJson.contextGovernance ?? {}) as Record<string, unknown>).leaderAutoIdleResetBanner;
      expect(typeof banner, `${locale}/team.json missing contextGovernance.leaderAutoIdleResetBanner`).toBe('string');
      expect(extractPlaceholders((banner as string).trim())).toEqual(['{{hours}}', '{{time}}']);
      if (locale !== 'en-US') {
        expect((banner as string).trim()).not.toBe(enContextGovernance.leaderAutoIdleResetBanner);
      }
    }
  });

  it('declares all new leader idle auto-reset i18n keys in i18n-keys.d.ts', () => {
    const dts = fs.readFileSync(I18N_KEYS_DTS_PATH, 'utf8');
    for (const key of SETTINGS_KEYS) {
      expect(dts).toContain(`'settings.leaderIdleReset.${key}'`);
    }
    for (const key of TEAM_LEADER_IDLE_KEYS) {
      expect(dts).toContain(`'team.leaderIdleReset.${key}'`);
    }
    expect(dts).toContain("'team.systemNotice.contextResetAutoIdle'");
    expect(dts).toContain("'team.contextGovernance.leaderAutoIdleResetBanner'");
  });
});
