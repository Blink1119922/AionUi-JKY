/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { Button, Spin } from '@arco-design/web-react';
import { Checklist, Right } from '@icon-park/react';
import React from 'react';
import { useTranslation } from 'react-i18next';
import StepTimingBadge from './StepTimingBadge';
import './MessageToolGroupSummary.css';

export type MessageTurnStepsProps = {
  stepCount: number;
  expanded: boolean;
  isRunning: boolean;
  startedAt?: number;
  completedAt?: number;
  durationMs?: number;
  isTimingRunning?: boolean;
  onToggle: () => void;
  children: React.ReactNode;
};

const MessageTurnSteps: React.FC<MessageTurnStepsProps> = ({
  stepCount,
  expanded,
  isRunning,
  startedAt,
  completedAt,
  durationMs,
  isTimingRunning,
  onToggle,
  children,
}) => {
  const { t } = useTranslation();
  const title = t('messages.viewSteps', { defaultValue: 'View Steps' });
  const timingRunning = isTimingRunning ?? (isRunning && completedAt === undefined && durationMs === undefined);

  return (
    <div
      className='tool-group-summary turn-steps-summary'
      data-testid='turn-steps-summary'
      data-expanded={String(expanded)}
    >
      <div className='flex items-center gap-8px flex-wrap'>
        <Button
          htmlType='button'
          type='text'
          size='mini'
          className='tool-group-summary__header !inline-flex !items-center !gap-6px !h-auto !px-4px !py-2px !-ms-4px !text-13px !leading-none'
          data-testid='turn-steps-toggle'
          aria-expanded={expanded}
          onClick={onToggle}
        >
          <span className='tool-group-summary__icon'>
            {isRunning ? <Spin size={12} /> : <Checklist theme='outline' size='14' />}
          </span>
          <span className='tool-group-summary__label'>
            {title} {stepCount > 0 ? `· ${stepCount}` : ''}
          </span>
          <span className={`tool-group-summary__arrow${expanded ? ' tool-group-summary__arrow--open' : ''}`}>
            <Right theme='outline' size='12' />
          </span>
        </Button>
        <StepTimingBadge
          startedAt={startedAt}
          completedAt={completedAt}
          durationMs={durationMs}
          isRunning={timingRunning}
          mode='range'
          testId='turn-steps-timing'
        />
      </div>
      {expanded && (
        <div
          className='turn-steps-summary__body flex flex-col gap-6px m-t-6px ps-12px border-s-2 border-solid border-[var(--color-border-2,#e5e6eb)]'
          data-testid='turn-steps-body'
        >
          {children}
        </div>
      )}
    </div>
  );
};

export default MessageTurnSteps;
