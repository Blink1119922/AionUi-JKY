/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { ipcBridge } from '@/common';
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import React, { useState } from 'react';
import { describe, expect, it, vi } from 'vitest';

const { layoutState } = vi.hoisted(() => ({
  layoutState: { isMobile: false },
}));

vi.mock('react-i18next', () => ({
  useTranslation: () => ({
    t: (key: string, options?: { defaultValue?: string }) => options?.defaultValue ?? key,
  }),
}));

vi.mock('@/common', () => ({
  ipcBridge: {
    team: { get: { invoke: vi.fn() } },
    conversation: { get: { invoke: vi.fn() } },
    fs: {
      listAvailableSkills: { invoke: vi.fn().mockResolvedValue([]) },
      listWorkspaceFiles: { invoke: vi.fn().mockResolvedValue([]) },
    },
  },
}));

vi.mock('@/renderer/hooks/chat/useInputFocusRing', () => ({
  useInputFocusRing: () => ({
    activeBorderColor: 'var(--color-primary-6)',
    inactiveBorderColor: 'var(--color-border-2)',
    activeShadow: 'none',
  }),
}));

vi.mock('@/renderer/hooks/context/ConversationContext', () => ({
  useConversationContextSafe: () => ({
    conversation_id: 'sendbox-prefill-conversation',
    type: 'acp',
  }),
}));

vi.mock('@/renderer/hooks/context/LayoutContext', () => ({
  useLayoutContext: () => ({ isMobile: layoutState.isMobile }),
}));

vi.mock('@/renderer/pages/conversation/Preview', () => ({
  usePreviewContext: () => ({
    setSendBoxHandler: vi.fn(),
    domSnippets: [],
    removeDomSnippet: vi.fn(),
    clearDomSnippets: vi.fn(),
  }),
}));

vi.mock('@/renderer/pages/conversation/Messages/hooks', () => ({
  useMessageList: () => [],
  useMessagePaginationState: () => ({
    hasMoreBefore: false,
    hasMoreAfter: false,
    isLoadingBefore: false,
    isLoadingAnchor: false,
  }),
}));

vi.mock('@/renderer/hooks/file/useConversationExport', () => ({
  useConversationExport: () => ({
    isOpen: false,
    showMenu: false,
    step: 'menu',
    filename: '',
    pathPreview: '',
    menuItems: [],
    activeIndex: 0,
    loading: false,
    openExportFlow: vi.fn(),
    closeExportFlow: vi.fn(),
    handleKeyDown: vi.fn(),
    onSelectMenuItem: vi.fn(),
    setActiveIndex: vi.fn(),
    setFilename: vi.fn(),
    submitFilename: vi.fn(),
  }),
}));

vi.mock('@/renderer/components/chat/BtwOverlay/useBtwCommand', () => ({
  useBtwCommand: () => ({
    answer: '',
    question: '',
    isLoading: false,
    isOpen: false,
    ask: vi.fn(),
    dismiss: vi.fn(),
  }),
}));

vi.mock('@/renderer/hooks/file/useDragUpload', () => ({
  useDragUpload: () => ({ isFileDragging: false, dragHandlers: {} }),
}));

vi.mock('@/renderer/hooks/file/usePasteService', () => ({
  usePasteService: ({ onTextPaste }: { onTextPaste: (text: string) => void }) => ({
    onPaste: (event: React.ClipboardEvent) => onTextPaste(event.clipboardData.getData('text/plain')),
    onFocus: vi.fn(),
  }),
}));

vi.mock('@/renderer/hooks/file/useUploadState', () => ({
  useUploadState: () => ({ isUploading: false }),
}));

vi.mock('@/renderer/hooks/file/useAbortUploadsOnConversationChange', () => ({
  useAbortUploadsOnConversationChange: vi.fn(),
}));

vi.mock('@/renderer/hooks/system/useLiveTranscriptInsertion', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/renderer/hooks/system/useLiveTranscriptInsertion')>();
  return {
    ...actual,
    useLiveTranscriptInsertion: () => ({ handleLiveTranscript: vi.fn() }),
  };
});

vi.mock('@/renderer/utils/emitter', () => ({
  emitter: { emit: vi.fn() },
  useAddEventListener: vi.fn(),
}));

vi.mock('@/renderer/components/chat/BtwOverlay', () => ({ default: () => null }));
vi.mock('@/renderer/components/chat/SpeechInputButton', () => ({ default: () => null }));
vi.mock('@/renderer/components/media/UploadProgressBar', () => ({ default: () => null }));

import SendBox from '@/renderer/components/chat/SendBox';
import { requestConversationSendBoxPrefill } from '@/renderer/hooks/chat/useSendBoxDraft';

const SendBoxHarness = () => {
  const [value, setValue] = useState('Existing draft');
  return <SendBox value={value} onChange={setValue} onSend={vi.fn().mockResolvedValue(undefined)} />;
};

describe('SendBox scheduled-task prefill', () => {
  it('preserves the draft, focuses the mounted desktop input, and moves the caret to the end', async () => {
    layoutState.isMobile = false;
    render(
      <div>
        <button type='button'>Outside focus target</button>
        <SendBoxHarness />
      </div>
    );

    const textarea = screen.getByTestId('sendbox-input') as HTMLTextAreaElement;
    screen.getByRole('button', { name: 'Outside focus target' }).focus();
    expect(textarea).not.toHaveFocus();

    act(() => {
      requestConversationSendBoxPrefill('sendbox-prefill-conversation', 'Create with /cron in AionUi');
    });

    await waitFor(() => expect(textarea).toHaveValue('Existing draft\nCreate with /cron in AionUi'));
    await waitFor(() => expect(textarea).toHaveFocus());
    expect(textarea.selectionStart).toBe(textarea.value.length);
    expect(textarea.selectionEnd).toBe(textarea.value.length);
  });

  it('does not force focus on mobile', async () => {
    layoutState.isMobile = true;
    render(
      <div>
        <button type='button'>Mobile outside target</button>
        <SendBoxHarness />
      </div>
    );

    const textarea = screen.getByTestId('sendbox-input') as HTMLTextAreaElement;
    screen.getByRole('button', { name: 'Mobile outside target' }).focus();

    act(() => {
      requestConversationSendBoxPrefill('sendbox-prefill-conversation', 'Create with /cron in AionUi');
    });

    await waitFor(() => expect(textarea).toHaveValue('Existing draft\nCreate with /cron in AionUi'));
    expect(textarea).not.toHaveFocus();
  });

  it('chains consecutive requests before the controlled value rerenders', async () => {
    layoutState.isMobile = false;
    render(<SendBoxHarness />);
    const textarea = screen.getByTestId('sendbox-input') as HTMLTextAreaElement;

    act(() => {
      requestConversationSendBoxPrefill('sendbox-prefill-conversation', 'First /cron prompt');
      requestConversationSendBoxPrefill('sendbox-prefill-conversation', 'Second /cron prompt');
    });

    await waitFor(() => expect(textarea).toHaveValue('Existing draft\nFirst /cron prompt\nSecond /cron prompt'));
    expect(textarea).toHaveFocus();
    expect(textarea.selectionStart).toBe(textarea.value.length);
  });

  it('keeps the prefill when the textarea cannot be focused', async () => {
    layoutState.isMobile = false;
    render(<SendBoxHarness />);
    const textarea = screen.getByTestId('sendbox-input') as HTMLTextAreaElement;
    const outsideTarget = document.createElement('button');
    document.body.append(outsideTarget);
    outsideTarget.focus();

    const originalQuerySelector = Element.prototype.querySelector;
    const querySelectorSpy = vi.spyOn(Element.prototype, 'querySelector').mockImplementation(function (selector) {
      if (selector === 'textarea' && (this as Element).classList.contains('sendbox-panel')) return null;
      return originalQuerySelector.call(this, selector);
    });

    act(() => {
      requestConversationSendBoxPrefill('sendbox-prefill-conversation', 'Create with /cron in AionUi');
    });

    await waitFor(() => expect(textarea).toHaveValue('Existing draft\nCreate with /cron in AionUi'));
    expect(outsideTarget).toHaveFocus();

    querySelectorSpy.mockRestore();
    outsideTarget.remove();
  });
});

const teamUrl = 'aionui://navigate?route=%2Fteam%2Ftwo';
const chatUrl = 'aionui://navigate?route=%2Fconversation%2Fone';
const webUrl = location.origin + location.pathname + '#/team/two';
const send = vi.fn().mockResolvedValue(undefined);
function LinkedDraft({ initial = '', team = false }: { initial?: string; team?: boolean }) {
  const [value, setValue] = useState(initial);
  return (
    <>
      <SendBox value={value} onChange={setValue} onSend={send} isTeamConversation={team} />
      <output data-testid='wire'>{value}</output>
    </>
  );
}
function paste(textarea: HTMLTextAreaElement, text: string) {
  textarea.focus();
  fireEvent.paste(textarea, { clipboardData: { files: [], getData: () => text } });
}
describe('linked drafts', () => {
  it.each([true, false])('pastes both kinds and sends canonical Markdown in team=%s', async (team) => {
    vi.mocked(ipcBridge.team.get.invoke).mockResolvedValue({ id: 'two', name: 'A[1]*' } as never);
    vi.mocked(ipcBridge.conversation.get.invoke).mockResolvedValue({ id: 'one', name: 'A[1]*' } as never);
    render(<LinkedDraft team={team} />);
    const box = screen.getByTestId('sendbox-input') as HTMLTextAreaElement;
    paste(box, chatUrl + ' and ' + webUrl);
    await waitFor(() => expect(box.value).toBe('A[1]* and A[1]*'));
    fireEvent.click(screen.getByTestId('sendbox-send-btn'));
    expect(send).toHaveBeenLastCalledWith('[A\\[1\\]\\*](' + chatUrl + ') and [A\\[1\\]\\*](' + teamUrl + ')');
  });
  it('rehydrates same-name links, keeps the correct ID after deletion and undo, and drops edited labels', () => {
    const first = '[same](' + chatUrl + ')';
    const second = '[same](' + teamUrl + ')';
    render(<LinkedDraft initial={first + second} />);
    const box = screen.getByTestId('sendbox-input') as HTMLTextAreaElement;
    const wire = () => screen.getByTestId('wire').textContent;
    expect(box.value).toBe('samesame');
    fireEvent.change(box, { target: { value: 'same', selectionStart: 0, selectionEnd: 0 } });
    expect(wire()).toBe(second);
    fireEvent.keyDown(box, { key: 'z', ctrlKey: true });
    expect(wire()).toBe(first + second);
    fireEvent.change(box, { target: { value: 'same!same', selectionStart: 5, selectionEnd: 5 } });
    expect(wire()).toBe(first + '!' + second);
    fireEvent.change(box, { target: { value: 'sXame!same', selectionStart: 2, selectionEnd: 2 } });
    expect(wire()).toBe('sXame!' + second);
  });
  it.each([
    ['请看 [项目规划](' + teamUrl + ')', '重新整理项目规划'],
    ['[项目规划](' + teamUrl + ') 详情', '项目规划总结'],
  ])('removes selected links when pasting over %s', (initial, replacement) => {
    render(<LinkedDraft initial={initial} />);
    const box = screen.getByTestId('sendbox-input') as HTMLTextAreaElement;
    box.focus();
    box.select();
    paste(box, replacement);
    const wire = () => screen.getByTestId('wire').textContent;
    expect(wire()).toBe(replacement);
    fireEvent.keyDown(box, { key: 'z', ctrlKey: true });
    expect(wire()).toBe(initial);
    fireEvent.keyDown(box, { key: 'y', ctrlKey: true });
    expect(wire()).toBe(replacement);
  });
  it('drops a matching suffix on full IME replacement', () => {
    render(<LinkedDraft initial={'请看 [项目规划](' + teamUrl + ')'} />);
    const box = screen.getByTestId('sendbox-input') as HTMLTextAreaElement;
    box.focus();
    box.select();
    fireEvent.compositionStart(box);
    const data = '重新整理项目规划';
    fireEvent.input(box, { target: { value: data }, isComposing: true });
    fireEvent.compositionEnd(box, { data });
    expect(screen.getByTestId('wire').textContent).toBe(data);
  });
  it.each([
    [0, 4, '项目规划表'],
    [0, 6, '新项目规划'],
  ] as const)('drops a selected title on IME commit at %i:%i', (start, end, data) => {
    const other = '[项目规划](' + chatUrl + ')';
    render(<LinkedDraft initial={'[项目规划](' + teamUrl + ')详情' + other} />);
    const box = screen.getByTestId('sendbox-input') as HTMLTextAreaElement;
    box.focus();
    box.setSelectionRange(start, end);
    fireEvent.select(box);
    fireEvent.compositionStart(box);
    const suffix = end === 4 ? '详情' : '';
    fireEvent.input(box, {
      target: { value: data + suffix + '项目规划', selectionStart: data.length, selectionEnd: data.length },
      isComposing: true,
    });
    fireEvent.compositionEnd(box, { data });
    expect(screen.getByTestId('wire').textContent).toBe(data + suffix + other);
  });
  it('keeps parentheses literal and escapes Markdown punctuation in pasted titles', async () => {
    vi.mocked(ipcBridge.team.get.invoke).mockResolvedValue({ id: 'two', name: '费用($100)[032]' } as never);
    render(<LinkedDraft />);
    const box = screen.getByTestId('sendbox-input') as HTMLTextAreaElement;
    paste(box, teamUrl);
    await waitFor(() => expect(box.value).toBe('费用($100)[032]'));
    expect(screen.getByTestId('wire').textContent).toBe('[费用(\\$100)\\[032\\]](' + teamUrl + ')');
  });
  it('never executes a link title as a slash command', () => {
    const value = '[/btw surprise](' + teamUrl + ')';
    render(<SendBox enableBtw value={value} onSend={send} />);
    fireEvent.click(screen.getByTestId('sendbox-send-btn'));
    expect(send).toHaveBeenLastCalledWith(value);
  });
  it('keeps typing after a pending URL while its title resolves', async () => {
    let release!: () => void;
    vi.mocked(ipcBridge.team.get.invoke).mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          release = () => resolve({ id: 'two', name: 'Late' } as never);
        })
    );
    render(<LinkedDraft />);
    const box = screen.getByTestId('sendbox-input') as HTMLTextAreaElement;
    paste(box, teamUrl);
    fireEvent.change(box, { target: { value: teamUrl + ' next' } });
    await act(async () => release());
    expect(box.value).toBe('Late next');
    expect(screen.getByTestId('wire').textContent).toBe('[Late](' + teamUrl + ') next');
    fireEvent.keyDown(box, { key: 'z', ctrlKey: true });
    expect(box.value).toBe('Late');
  });
  it('preserves both references when two pastes resolve in order', async () => {
    let one!: () => void, two!: () => void;
    vi.mocked(ipcBridge.conversation.get.invoke).mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          one = () => resolve({ id: 'one', name: 'First' } as never);
        })
    );
    vi.mocked(ipcBridge.team.get.invoke).mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          two = () => resolve({ id: 'two', name: 'Second' } as never);
        })
    );
    render(<LinkedDraft />);
    const box = screen.getByTestId('sendbox-input') as HTMLTextAreaElement;
    paste(box, chatUrl + ' ');
    box.setSelectionRange(box.value.length, box.value.length);
    paste(box, teamUrl);
    await act(async () => one());
    await act(async () => two());
    expect(box.value).toBe('First Second');
    expect(screen.getByTestId('wire').textContent).toBe('[First](' + chatUrl + ') [Second](' + teamUrl + ')');
  });
  it('does not overwrite edits when a title arrives late', async () => {
    let release!: () => void;
    vi.mocked(ipcBridge.team.get.invoke).mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          release = () => resolve({ id: 'two', name: 'Late' } as never);
        })
    );
    render(<LinkedDraft />);
    const box = screen.getByTestId('sendbox-input') as HTMLTextAreaElement;
    paste(box, teamUrl);
    fireEvent.change(box, { target: { value: 'replacement' } });
    await act(async () => release());
    expect(box.value).toBe('replacement');
  });
  it('retains the pasted URL when lookup fails', async () => {
    vi.mocked(ipcBridge.team.get.invoke).mockRejectedValueOnce(new Error('offline'));
    render(<LinkedDraft />);
    const box = screen.getByTestId('sendbox-input') as HTMLTextAreaElement;
    paste(box, webUrl);
    await waitFor(() => expect(box.value).toBe(webUrl));
  });
});
