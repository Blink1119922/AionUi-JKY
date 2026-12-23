import fs from 'node:fs';
import path from 'node:path';
import { describe, expect, it } from 'vitest';

const REPO_ROOT = path.resolve(__dirname, '../../../..');
const LOCALES_DIR = path.join(REPO_ROOT, 'packages/desktop/src/renderer/services/i18n/locales');
const I18N_CONFIG_PATH = path.join(REPO_ROOT, 'packages/desktop/src/common/config/i18n-config.json');
const I18N_KEYS_DTS_PATH = path.join(REPO_ROOT, 'packages/desktop/src/renderer/services/i18n/i18n-keys.d.ts');

const COMPACTION_KEYS = [
  'compactionYellowBanner',
  'tabCompactionYellowTooltip',
  'compactionYellowBannerDeputy',
  'tabCompactionYellowTooltipDeputy',
  'compactionYellowBannerLeader',
  'tabCompactionYellowTooltipLeader',
] as const;

function extractPlaceholders(value: string): string[] {
  return [...value.matchAll(/\{\{[^}]+\}\}/g)].map((match) => match[0]).toSorted();
}

function loadTeamContextGovernance(locale: string): Record<string, unknown> {
  const filePath = path.join(LOCALES_DIR, locale, 'team.json');
  const parsed = JSON.parse(fs.readFileSync(filePath, 'utf8')) as {
    contextGovernance?: Record<string, unknown>;
  };
  return parsed.contextGovernance ?? {};
}

describe('team role-specific compaction yellow i18n (025)', () => {
  const i18nConfig = JSON.parse(fs.readFileSync(I18N_CONFIG_PATH, 'utf8')) as {
    supportedLanguages: string[];
  };
  const locales = fs
    .readdirSync(LOCALES_DIR, { withFileTypes: true })
    .filter((entry) => entry.isDirectory())
    .map((entry) => entry.name)
    .toSorted();

  it('covers all 13 supported locales with non-empty strings and matching {{count}} placeholders', () => {
    expect(locales).toHaveLength(13);
    expect(locales).toEqual([...i18nConfig.supportedLanguages].toSorted());

    const enGov = loadTeamContextGovernance('en-US');
    for (const key of COMPACTION_KEYS) {
      expect(typeof enGov[key], `en-US/team.json missing contextGovernance.${key}`).toBe('string');
      expect((enGov[key] as string).trim().length).toBeGreaterThan(0);
      expect(extractPlaceholders(enGov[key] as string)).toEqual(['{{count}}']);
    }

    for (const locale of locales) {
      const gov = loadTeamContextGovernance(locale);
      for (const key of COMPACTION_KEYS) {
        const value = gov[key];
        expect(typeof value, `${locale}/team.json missing contextGovernance.${key}`).toBe('string');
        const trimmed = (value as string).trim();
        expect(trimmed.length, `${locale}/team.json empty contextGovernance.${key}`).toBeGreaterThan(0);
        expect(extractPlaceholders(trimmed), `${locale}/team.json placeholder mismatch on ${key}`).toEqual([
          '{{count}}',
        ]);
        if (locale !== 'en-US') {
          expect(trimmed, `${locale}/team.json left contextGovernance.${key} untranslated`).not.toBe(enGov[key]);
        }
      }
    }
  });

  it('preserves regular teammate compaction copy unchanged and removes module-closing wording from deputy/leader copy', () => {
    const zhGov = loadTeamContextGovernance('zh-CN') as Record<string, string>;
    expect(zhGov.compactionYellowBanner).toBe(
      '已累计触发 {{count}} 次上下文压缩，请聚焦完成当前模块收尾并合入，结单后再换新上下文（不会中断当前模块协作）'
    );
    expect(zhGov.tabCompactionYellowTooltip).toBe(
      '已累计触发 {{count}} 次上下文压缩，请聚焦当前模块收尾，结单后再换新上下文'
    );
    for (const key of [
      'compactionYellowBannerDeputy',
      'tabCompactionYellowTooltipDeputy',
      'compactionYellowBannerLeader',
      'tabCompactionYellowTooltipLeader',
    ] as const) {
      expect(zhGov[key]).not.toContain('结单后再换新上下文');
      expect(zhGov[key]).not.toContain('结单后再开始新上下文');
    }

    const enGov = loadTeamContextGovernance('en-US') as Record<string, string>;
    expect(enGov.compactionYellowBanner).toBe(
      'Context auto-compaction has triggered {{count}} time(s). Focus on wrapping up and merging the current module, then start a new context after closing it (current collaboration will not be interrupted).'
    );
    expect(enGov.tabCompactionYellowTooltip).toBe(
      'Auto-compacted {{count}} time(s) — focus on wrapping up the current module, then start a new context after closing it'
    );
    for (const key of [
      'compactionYellowBannerDeputy',
      'tabCompactionYellowTooltipDeputy',
      'compactionYellowBannerLeader',
      'tabCompactionYellowTooltipLeader',
    ] as const) {
      expect(enGov[key].toLowerCase()).not.toContain('after closing it');
      expect(enGov[key].toLowerCase()).not.toContain('current module');
    }
  });

  it('declares all 4 new role-specific compaction keys in i18n-keys.d.ts', () => {
    const dts = fs.readFileSync(I18N_KEYS_DTS_PATH, 'utf8');
    for (const key of [
      'team.contextGovernance.compactionYellowBannerDeputy',
      'team.contextGovernance.tabCompactionYellowTooltipDeputy',
      'team.contextGovernance.compactionYellowBannerLeader',
      'team.contextGovernance.tabCompactionYellowTooltipLeader',
    ]) {
      expect(dts).toContain(`'${key}'`);
    }
  });
});
