import { useCallback, useMemo, useRef, useLayoutEffect } from 'react';
import type { ClipboardEvent, KeyboardEvent } from 'react';
import { ipcBridge } from '@/common';
import { buildNavigationLink, findNavigationLinks, type NavigationMatch } from '@renderer/utils/deepLink';

// Store Markdown in the existing controlled draft. Visible offsets are local to the textarea.
function projectDraft(raw: string) {
  const spans: { start: number; end: number; markdown: string }[] = [];
  let text = '',
    offset = 0;
  for (const link of findNavigationLinks(raw, window.location.href)) {
    if (raw[link.start] !== '[') continue;
    text += raw.slice(offset, link.start);
    spans.push({ start: text.length, end: text.length + link.label.length, markdown: raw.slice(link.start, link.end) });
    text += link.label;
    offset = link.end;
  }
  text += raw.slice(offset);
  // A partial edit converts that title to plain text. Fully untouched spans retain their exact IDs.
  function slice(start: number, end: number) {
    let cursor = start,
      value = '';
    for (const span of spans) {
      if (span.start < start || span.end > end) continue;
      value += text.slice(cursor, span.start) + span.markdown;
      cursor = span.end;
    }
    return value + text.slice(cursor, end);
  }
  function edit(next: string, caret?: number) {
    if (!spans.length) return next;
    // Anchor the unchanged suffix to the post-edit caret: identical adjacent titles are ambiguous otherwise.
    let suffix = 0;
    while (
      next.length - suffix > (caret ?? next.length) &&
      suffix < text.length &&
      next[next.length - suffix - 1] === text[text.length - suffix - 1]
    )
      suffix++;
    let prefix = 0;
    while (prefix < text.length - suffix && prefix < next.length - suffix && next[prefix] === text[prefix]) prefix++;
    if (caret === undefined) {
      while (
        suffix < Math.min(next.length, text.length) - prefix &&
        next[next.length - suffix - 1] === text[text.length - suffix - 1]
      )
        suffix++;
    }
    return slice(0, prefix) + next.slice(prefix, next.length - suffix) + slice(text.length - suffix, text.length);
  }
  // Keep mention scanner offsets stable without treating a title like @@name as an address.
  let mentionText = '',
    cursor = 0;
  for (const span of spans) {
    mentionText += text.slice(cursor, span.start) + ' '.repeat(span.end - span.start);
    cursor = span.end;
  }
  return { text, spans, slice, edit, mentionText: mentionText + text.slice(cursor) };
}

async function resolveTitle({ id, type }: NavigationMatch) {
  try {
    const target = await ipcBridge[type].get.invoke({ id });
    if (!target || target.id !== id) return null;
    const name = target.name?.replace(/[\r\n]+/g, ' ').trim();
    if (!name) return null;
    // Escape ASCII punctuation except parentheses, which are literal in a link label.
    const escaped = name.replace(/[!-\x27*-/:-@\x5b-\x60{-~]/g, '\\$&');
    return '[' + escaped + '](' + buildNavigationLink(type, id) + ')';
  } catch {
    return null;
  }
}

type Change = { before: string; after: string };
export function useNavigationDraft(raw: string, update: (value: string) => void, scope?: string) {
  const view = useMemo(() => projectDraft(raw), [raw]);
  const history = useRef<{ undo: Change[]; redo: Change[] }>({ undo: [], redo: [] });
  const latest = useRef(raw);
  const selection = useRef<{ start: number; end: number } | null>(null);
  useLayoutEffect(() => {
    selection.current = null;
  }, [raw, scope]);
  function rememberSelection(area: HTMLTextAreaElement) {
    // Arco buffers IME changes. Keep the original range until the committed change.
    if (area.value !== view.text) return;
    const { selectionStart: start, selectionEnd: end } = area;
    selection.current = start < end ? { start, end } : null;
  }
  useLayoutEffect(() => {
    history.current = { undo: [], redo: [] };
  }, [scope]);
  useLayoutEffect(() => {
    latest.current = raw;
    const { undo, redo } = history.current;
    if (undo.at(-1)?.after !== raw && redo.at(-1)?.before !== raw) history.current = { undo: [], redo: [] };
  }, [raw]);

  const commit = useCallback(
    (next: string, linked: boolean) => {
      const { undo, redo } = history.current;
      if (linked || undo.length || redo.length) {
        undo.push({ before: raw, after: next });
        if (undo.length > 100) undo.shift();
        redo.length = 0;
      }
      update(next);
    },
    [raw, update]
  );
  const replaceRange = useCallback(
    (start: number, end: number, inserted: string) => {
      commit(view.slice(0, start) + inserted + view.slice(end, view.text.length), view.spans.length > 0);
    },
    [commit, view]
  );
  function changeInput(next: string, caret?: number) {
    const range = selection.current;
    selection.current = null;
    if (range) {
      const { start, end } = range;
      const tail = view.text.slice(end);
      if (next.length >= start + tail.length && next.startsWith(view.text.slice(0, start)) && next.endsWith(tail)) {
        replaceRange(start, end, next.slice(start, next.length - tail.length));
        return;
      }
    }
    setInput(next, caret);
  }
  const setInput = useCallback(
    (next: string, caret?: number) => commit(view.edit(next, caret), view.spans.length > 0),
    [commit, view]
  );
  function undoLinkEdit(event: KeyboardEvent) {
    if (!(event.ctrlKey || event.metaKey) || event.altKey) return false;
    const key = event.key.toLowerCase();
    if (key !== 'z' && key !== 'y') return false;
    const forward = key === 'y' || event.shiftKey;
    const { undo, redo } = history.current;
    const change = (forward ? redo : undo).pop();
    if (!change) return false;
    event.preventDefault();
    (forward ? undo : redo).push(change);
    update(forward ? change.after : change.before);
    return true;
  }

  function pasteLinks(event: ClipboardEvent<HTMLTextAreaElement>) {
    if (event.clipboardData.files?.length) return false;
    const pasted = event.clipboardData.getData('text/plain').replace(/\r\n?/g, '\n');
    const links = findNavigationLinks(pasted, window.location.href);
    if (!links.length) return false;
    event.preventDefault();
    event.stopPropagation();
    const area = event.currentTarget;
    const start = area.selectionStart;
    const before = view.slice(0, start);
    const after = view.slice(area.selectionEnd, view.text.length);
    const pending = before + pasted + after;
    commit(pending, true);
    const stack = history.current;
    const change = stack.undo.at(-1);
    const position = (prefix: string) => {
      const caret = projectDraft(prefix).text.length;
      requestAnimationFrame(() => {
        if (area.isConnected && area.value === projectDraft(prefix + after).text) area.setSelectionRange(caret, caret);
      });
    };
    position(before + pasted);
    const lookups = new Map<string, Promise<string | null>>();
    for (const link of links) if (!lookups.has(link.route)) lookups.set(link.route, resolveTitle(link));
    void Promise.all(links.map((link) => lookups.get(link.route))).then((titles) => {
      if (!area.isConnected || history.current !== stack || !change) return;
      const index = stack.undo.indexOf(change);
      if (index < 0 || stack.undo.at(-1)?.after !== latest.current) return;
      // Only upgrade a paste that is still intact. Carry the upgrade through later typing
      // so that undo removes the typing without reverting the resolved title.
      const following = stack.undo.slice(index + 1);
      // An earlier paste can already have expanded to Markdown. Rebase from the
      // unchanged suffix in this paste's own snapshot, never from a title search.
      if (!change.after.endsWith(pasted + after)) return;
      const prefix = change.after.slice(0, change.after.length - after.length);
      if (following.some((step) => !step.after.startsWith(prefix))) return;
      let value = pasted;
      for (let i = links.length - 1; i >= 0; i--) {
        const { start, end } = links[i];
        if (titles[i]) value = value.slice(0, start) + titles[i] + value.slice(end);
      }
      if (value === pasted) return;
      const replacement = prefix.slice(0, -pasted.length) + value;
      const upgrade = (draft: string) => replacement + draft.slice(prefix.length);
      change.after = upgrade(change.after);
      for (const step of following) {
        step.before = upgrade(step.before);
        step.after = upgrade(step.after);
      }
      const resolved = upgrade(latest.current);
      latest.current = resolved;
      update(resolved);
      if (!following.length) position(replacement);
    });
    return true;
  }
  return {
    input: view.text,
    mentionText: view.mentionText,
    setInput,
    replaceRange,
    rememberSelection,
    changeInput,
    pasteLinks,
    undoLinkEdit,
    spans: view.spans,
  };
}
