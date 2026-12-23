import React from 'react';
import { useTranslation } from 'react-i18next';
import useSWR from 'swr';
import { resolveAgentAvatar, useAgentLogos } from '@renderer/utils/model/agentLogo';
import ThemedLogo from '@/renderer/components/agent/ThemedLogo';
import { usePresetAssistantInfo } from '@renderer/hooks/agent/usePresetAssistantInfo';
import { getConversationOrNull } from '@/renderer/pages/conversation/utils/conversationCache';
import { Robot } from '@icon-park/react';

type Props = {
  assistant_name: string;
  assistant_backend: string;
  icon?: string;
  /** When provided, enables preset-aware avatar (emoji / custom svg) via the agent's conversation extras. */
  conversation_id?: string;
  isLeader?: boolean;
  isDeputy?: boolean;
  className?: string;
  logoClassName?: string;
  /** Used for emoji presets (text-based avatar) and the first-letter fallback circle. */
  avatarClassName?: string;
  nameClassName?: string;
  nameStyle?: React.CSSProperties;
  nameTestId?: string;
  crownClassName?: string;
  deputyBadgeClassName?: string;
  /** 叠加在头像右下角的节点（如状态点）。传入时头像外层为 relative 定位容器。 */
  avatarOverlay?: React.ReactNode;
};

const TeamAgentIdentity: React.FC<Props> = ({
  assistant_name,
  assistant_backend,
  icon,
  conversation_id,
  isLeader = false,
  isDeputy = false,
  className,
  logoClassName,
  avatarClassName,
  nameClassName,
  nameStyle,
  nameTestId,
  crownClassName,
  deputyBadgeClassName,
  avatarOverlay,
}) => {
  const { t } = useTranslation();
  const logos = useAgentLogos();
  // Share the SWR key with AgentChatSlot / TeamChatEmptyState so this hits cache instead of firing a fetch
  const { data: conversation } = useSWR(conversation_id ? ['team-conversation', conversation_id] : null, () =>
    getConversationOrNull(conversation_id!)
  );
  const { info: presetInfo } = usePresetAssistantInfo(conversation ?? undefined);
  const displayName = assistant_name || presetInfo?.name || 'Assistant';
  const agentAvatar = resolveAgentAvatar(logos, { icon, backend: assistant_backend });

  const defaultLogoClassName = 'w-16px h-16px object-contain rounded-2px opacity-80 shrink-0';
  const resolvedLogoClassName = logoClassName ?? defaultLogoClassName;
  const defaultAvatarClassName =
    'w-16px h-16px rounded-2px flex items-center justify-center text-12px leading-none bg-fill-2 shrink-0';
  const resolvedAvatarClassName = avatarClassName ?? defaultAvatarClassName;

  const renderAvatar = () => {
    if (presetInfo) {
      if (presetInfo.isFallback) {
        return (
          <span className={resolvedAvatarClassName}>
            <Robot theme='outline' size={12} />
          </span>
        );
      }
      if (presetInfo.isEmoji) {
        return <span className={resolvedAvatarClassName}>{presetInfo.logo}</span>;
      }
      return <ThemedLogo src={presetInfo.logo} alt={displayName} className={resolvedLogoClassName} />;
    }
    if (agentAvatar.kind === 'image') {
      return <ThemedLogo src={agentAvatar.value} alt={displayName} className={resolvedLogoClassName} />;
    }
    if (agentAvatar.kind === 'emoji') {
      return <span className={resolvedAvatarClassName}>{agentAvatar.value}</span>;
    }
    return (
      <span className={resolvedAvatarClassName}>
        <Robot theme='outline' size={12} />
      </span>
    );
  };

  const crownIcon = (
    <svg
      data-testid='team-leader-crown-icon'
      width='15'
      height='15'
      viewBox='0 0 16 16'
      fill='none'
      aria-hidden='true'
      className='block'
    >
      <path
        d='M2.3 13L1.2 4.7L4.8 6.5L8 2.1L11.2 6.5L14.8 4.7L13.7 13H2.3Z'
        strokeWidth='1.25'
        strokeLinejoin='round'
        style={{ fill: 'var(--warning)', stroke: 'var(--text-primary)' }}
      />
      <path d='M5 10.1H11' strokeWidth='1.1' strokeLinecap='round' style={{ stroke: 'var(--text-primary)' }} />
    </svg>
  );

  return (
    <div className={['flex items-center gap-8px min-w-0 overflow-hidden', className].filter(Boolean).join(' ')}>
      {avatarOverlay ? (
        <span className='relative shrink-0 inline-flex'>
          {renderAvatar()}
          {avatarOverlay}
        </span>
      ) : (
        renderAvatar()
      )}
      <span
        data-testid={nameTestId}
        className={['min-w-0 flex-1 truncate', nameClassName].filter(Boolean).join(' ')}
        style={nameStyle}
      >
        {displayName}
      </span>
      {isLeader && (
        <span
          data-testid='team-leader-crown'
          className={['shrink-0 leading-none drop-shadow-sm', crownClassName].filter(Boolean).join(' ')}
        >
          {crownIcon}
        </span>
      )}
      {!isLeader && isDeputy && (
        <span
          data-testid='team-deputy-badge'
          title={t('team.deputy.badgeTooltip', { defaultValue: 'Deputy Leader' })}
          aria-label={t('team.deputy.badgeTooltip', { defaultValue: 'Deputy Leader' })}
          className={[
            'shrink-0 inline-flex items-center h-16px px-5px rounded-4px text-10px font-600 leading-none whitespace-nowrap select-none border border-solid',
            deputyBadgeClassName,
          ]
            .filter(Boolean)
            .join(' ')}
          style={{
            color: 'var(--brand)',
            backgroundColor: 'color-mix(in srgb, var(--brand) 12%, transparent)',
            borderColor: 'color-mix(in srgb, var(--brand) 30%, transparent)',
          }}
        >
          {t('team.deputy.badge', { defaultValue: 'Deputy' })}
        </span>
      )}
    </div>
  );
};

export default TeamAgentIdentity;
