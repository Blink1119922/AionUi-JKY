/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import type { IMessageThinking } from '@/common/chat/chatLib';
import { formatStepDuration, getThinkingMessageTiming } from '@/renderer/utils/chat/messageTime';
import { Spin } from '@arco-design/web-react';
import { Brain, Right } from '@icon-park/react';
import React, { useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import StepTimingBadge from './StepTimingBadge';
import styles from './MessageThinking.module.css';

const MessageThinking: React.FC<{ message: IMessageThinking }> = ({ message }) => {
  const { t } = useTranslation();

  const { content: text, status, subject } = message.content;
  const timing = getThinkingMessageTiming(message);
  const isDone = status === 'done';
  const [expanded, setExpanded] = useState(!isDone);
  const [elapsedMs, setElapsedMs] = useState(() => {
    const initialStartedAt = timing.startedAt ?? Date.now();
    return isDone ? 0 : Math.max(0, Date.now() - initialStartedAt);
  });
  const startTimeRef = useRef<number>(timing.startedAt ?? Date.now());
  const bodyRef = useRef<HTMLDivElement>(null);

  // Auto-collapse when status changes to done
  useEffect(() => {
    if (isDone) {
      setExpanded(false);
    }
  }, [isDone]);

  // Elapsed timer for active thinking
  useEffect(() => {
    if (isDone) return;

    startTimeRef.current = timing.startedAt ?? Date.now();
    setElapsedMs(Math.max(0, Date.now() - startTimeRef.current));
    const timer = window.setInterval(() => {
      setElapsedMs(Math.max(0, Date.now() - startTimeRef.current));
    }, 1000);

    return () => window.clearInterval(timer);
  }, [isDone, timing.startedAt, message.msg_id]);

  // Auto-scroll to bottom during streaming
  useEffect(() => {
    if (!isDone && expanded && bodyRef.current) {
      bodyRef.current.scrollTop = bodyRef.current.scrollHeight;
    }
  }, [text, isDone, expanded]);

  const completeLabel = t('conversation.thinking.complete', { defaultValue: 'Thought complete' });
  const thinkingLabel = subject || t('conversation.thinking.label', { defaultValue: 'Thinking...' });
  const summaryText = isDone
    ? timing.durationMs !== undefined
      ? `${completeLabel} · ${formatStepDuration(timing.durationMs, t)}`
      : completeLabel
    : `${thinkingLabel} · ${formatStepDuration(elapsedMs, t)}`;

  return (
    <div className={styles.container}>
      <div className='flex items-center gap-8px flex-wrap'>
        <div className={styles.header} onClick={() => setExpanded((v) => !v)}>
          <span className={styles.headerIcon}>
            {!isDone ? <Spin size={12} /> : <Brain theme='outline' size='14' />}
          </span>
          <span className={styles.summary}>{summaryText}</span>
          <span className={`${styles.arrow} ${expanded ? styles.arrowExpanded : ''}`}>
            <Right theme='outline' size='12' />
          </span>
        </div>
        <StepTimingBadge startedAt={timing.startedAt} mode='timestamp' testId='thinking-timestamp' />
      </div>
      <div ref={bodyRef} className={`${styles.body} ${!expanded ? styles.collapsed : ''}`}>
        {text}
      </div>
    </div>
  );
};

export default MessageThinking;
