/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import {
  formatMessageTimestamp,
  formatStepDuration,
  formatStepTimeRange,
  resolveValidTimestampMs,
} from '@/renderer/utils/chat/messageTime';
import classNames from 'classnames';
import React, { useEffect, useState } from 'react';
import { useTranslation } from 'react-i18next';

export interface StepTimingBadgeProps {
  startedAt?: number;
  completedAt?: number;
  durationMs?: number;
  isRunning?: boolean;
  /** 'point': "HH:mm:ss · 4s"; 'range': "HH:mm:ss – HH:mm:ss · 7s"; 'timestamp': "HH:mm:ss" only. */
  mode?: 'point' | 'range' | 'timestamp';
  className?: string;
  testId?: string;
}

const StepTimingBadge: React.FC<StepTimingBadgeProps> = ({
  startedAt,
  completedAt,
  durationMs,
  isRunning = false,
  mode = 'point',
  className,
  testId = 'step-timing-badge',
}) => {
  const { t } = useTranslation();

  const validStart = resolveValidTimestampMs(startedAt);
  const validEnd = resolveValidTimestampMs(completedAt);
  const explicitDuration =
    typeof durationMs === 'number' && Number.isFinite(durationMs) && durationMs >= 0 ? durationMs : undefined;

  const shouldTick =
    mode !== 'timestamp' &&
    Boolean(isRunning) &&
    validStart !== undefined &&
    validEnd === undefined &&
    explicitDuration === undefined;

  const [nowMs, setNowMs] = useState<number>(() => Date.now());

  useEffect(() => {
    if (!shouldTick) {
      return;
    }
    setNowMs(Date.now());
    const timer = window.setInterval(() => {
      setNowMs(Date.now());
    }, 1000);
    return () => {
      window.clearInterval(timer);
    };
  }, [shouldTick, validStart]);

  if (validStart === undefined && (mode === 'timestamp' || explicitDuration === undefined)) {
    return null;
  }

  const referenceNow = shouldTick ? nowMs : Date.now();
  const timeLabel =
    validStart !== undefined
      ? mode === 'range' && validEnd !== undefined
        ? formatStepTimeRange(validStart, validEnd, referenceNow)
        : formatMessageTimestamp(validStart, referenceNow)
      : '';

  let resolvedDurationMs: number | undefined;
  if (mode !== 'timestamp') {
    if (shouldTick && validStart !== undefined) {
      resolvedDurationMs = Math.max(0, nowMs - validStart);
    } else if (validStart !== undefined && validEnd !== undefined) {
      resolvedDurationMs = Math.max(0, validEnd - validStart);
    } else if (explicitDuration !== undefined) {
      resolvedDurationMs = explicitDuration;
    }
  }

  const durationLabel = resolvedDurationMs !== undefined ? formatStepDuration(resolvedDurationMs, t) : '';
  const text = timeLabel && durationLabel ? `${timeLabel} · ${durationLabel}` : timeLabel || durationLabel;

  if (!text) {
    return null;
  }

  return (
    <span
      className={classNames(
        'text-12px text-t-secondary opacity-75 tabular-nums whitespace-nowrap select-none shrink-0',
        className
      )}
      data-testid={testId}
    >
      {text}
    </span>
  );
};

export default React.memo(StepTimingBadge);
