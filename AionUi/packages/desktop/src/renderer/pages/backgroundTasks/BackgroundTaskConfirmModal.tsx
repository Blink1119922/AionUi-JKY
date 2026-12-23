/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import React from 'react';
import { Alert, Modal } from '@arco-design/web-react';
import { useTranslation } from 'react-i18next';
import type { BackgroundTaskActionName, BackgroundTaskConfirmationRequiredError } from '@/common/types/backgroundTasks';
import { getActionLabelKey, sanitizeDiagnosticValue } from './backgroundTaskUtils';

export type PendingBackgroundTaskConfirmation = {
  taskId: string;
  taskName: string;
  action: BackgroundTaskActionName;
  confirmation: BackgroundTaskConfirmationRequiredError;
};

type BackgroundTaskConfirmModalProps = {
  pending: PendingBackgroundTaskConfirmation | null;
  loading: boolean;
  onConfirm: () => void;
  onCancel: () => void;
};

const BackgroundTaskConfirmModal: React.FC<BackgroundTaskConfirmModalProps> = ({
  pending,
  loading,
  onConfirm,
  onCancel,
}) => {
  const { t } = useTranslation();
  const actionLabel = pending ? t(getActionLabelKey(pending.action)) : '';
  const currentStatePreview = (() => {
    const raw = pending?.confirmation.currentState;
    if (raw === undefined || raw === null) return null;
    if (typeof raw === 'string') return raw;
    try {
      return JSON.stringify(sanitizeDiagnosticValue(raw), null, 2);
    } catch {
      return String(raw);
    }
  })();

  return (
    <Modal
      visible={Boolean(pending)}
      unmountOnExit
      title={t('backgroundTasks.confirmModal.title')}
      okText={t('backgroundTasks.confirmModal.confirmAction', { action: actionLabel })}
      cancelText={t('common.cancel')}
      confirmLoading={loading}
      onOk={onConfirm}
      onCancel={onCancel}
    >
      {pending && (
        <div data-testid='bg-task-confirm-modal-body' className='flex flex-col gap-12px text-13px text-t-primary'>
          <p className='m-0 text-t-secondary leading-20px'>
            {t('backgroundTasks.confirmModal.subtitle', {
              task: pending.taskName,
              action: actionLabel,
            })}
          </p>
          <Alert
            type='warning'
            showIcon
            content={
              <span data-testid='bg-task-confirm-warning' className='whitespace-pre-wrap break-words'>
                {pending.confirmation.warning || t('backgroundTasks.confirmModal.defaultWarning')}
              </span>
            }
          />
          {currentStatePreview && (
            <div className='flex flex-col gap-4px'>
              <span className='text-12px font-600 text-t-secondary'>
                {t('backgroundTasks.confirmModal.currentState')}
              </span>
              <pre
                data-testid='bg-task-confirm-current-state'
                className='m-0 max-h-180px overflow-auto rounded-8px bg-fill-2 p-10px text-12px leading-18px text-t-primary whitespace-pre-wrap break-words'
              >
                {currentStatePreview}
              </pre>
            </div>
          )}
        </div>
      )}
    </Modal>
  );
};

export default BackgroundTaskConfirmModal;
