/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { isBackendHttpError } from '@/common/adapter/httpBridge';
import type { ChatSearchPanelOpenDetail } from '@/renderer/utils/chat/chatMinimapEvents';
import { CHAT_SEARCH_PANEL_OPEN_EVENT, dispatchChatMessageJump } from '@/renderer/utils/chat/chatMinimapEvents';
import { loadConversationTurns } from '@/renderer/utils/chat/messagePagination';
import { isPrimaryApplicationShortcut } from '@/renderer/utils/ui/keyboardShortcuts';
import type { RefInputType } from '@arco-design/web-react/es/Input/interface';
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import type { MinimapVisualStyle, TurnPreviewItem } from './minimapTypes';
import {
  defaultVisualStyle,
  HEADER_HEIGHT,
  ITEM_ROW_ESTIMATED_HEIGHT,
  PANEL_HEIGHT,
  PANEL_MARGIN,
  PANEL_MIN_HEIGHT,
  PANEL_OFFSET,
  PANEL_VISIBLE_ITEM_CAP,
} from './minimapTypes';
import {
  getPanelWidth,
  isIndexMatch,
  normalizeText,
  readPopoverVisualStyle,
  turnItemToPreviewItem,
} from './minimapUtils';

export const MINIMAP_SEARCH_DEBOUNCE_MS = 200;

type ScopedSearchResults = {
  keyword: string;
  items: TurnPreviewItem[];
};

// Return type for the useMinimapPanel hook
type UseMinimapPanelReturn = {
  visible: boolean;
  loading: boolean;
  items: TurnPreviewItem[];
  totalCount: number;
  unsupportedBackend: boolean;
  searchKeyword: string;
  isSearchMode: boolean;
  activeResultIndex: number;
  panelWidth: number;
  panelPos: { left: number; top: number };
  visualStyle: MinimapVisualStyle;
  triggerRef: React.RefObject<HTMLSpanElement | null>;
  panelRef: React.RefObject<HTMLDivElement | null>;
  searchInputRef: React.RefObject<RefInputType | null>;
  normalizedKeyword: string;
  filteredItems: TurnPreviewItem[];
  panelHeight: number;
  setSearchKeyword: (keyword: string) => void;
  setActiveResultIndex: React.Dispatch<React.SetStateAction<number>>;
  togglePanel: () => void;
  openSearchPanel: () => void;
  jumpToItem: (item?: TurnPreviewItem) => void;
  handleSearchInputBlur: () => void;
  handleSearchInputCompositionStart: () => void;
  handleSearchInputCompositionEnd: () => void;
};

/**
 * Extracts all state management and side effects for the ConversationTitleMinimap component.
 */
export const useMinimapPanel = (conversation_id?: string): UseMinimapPanelReturn => {
  const [visible, setVisible] = useState(false);
  const [initialLoading, setInitialLoading] = useState(false);
  const [searching, setSearching] = useState(false);
  const [items, setItems] = useState<TurnPreviewItem[]>([]);
  const [totalCount, setTotalCount] = useState(0);
  const [searchResults, setSearchResults] = useState<ScopedSearchResults | null>(null);
  const [unsupportedBackend, setUnsupportedBackend] = useState(false);
  const [searchKeyword, setSearchKeyword] = useState('');
  const [isSearchMode, setIsSearchMode] = useState(false);
  const [activeResultIndex, setActiveResultIndex] = useState(-1);
  const [panelWidth, setPanelWidth] = useState(getPanelWidth);
  const [panelPos, setPanelPos] = useState({ left: PANEL_MARGIN, top: PANEL_MARGIN });
  const [visualStyle, setVisualStyle] = useState<MinimapVisualStyle>(defaultVisualStyle);
  const triggerRef = useRef<HTMLSpanElement | null>(null);
  const panelRef = useRef<HTMLDivElement | null>(null);
  const searchInputRef = useRef<RefInputType | null>(null);
  const isSearchInputComposingRef = useRef(false);
  const pendingCloseAfterCompositionRef = useRef(false);
  const searchKeywordRef = useRef('');
  const activeConversationIdRef = useRef<string | undefined>(conversation_id);
  const visibleRef = useRef(false);
  const baseRequestSeqRef = useRef(0);
  const searchRequestSeqRef = useRef(0);
  const searchDebounceTimerRef = useRef<number | null>(null);

  const clearPendingSearchTimer = useCallback(() => {
    if (searchDebounceTimerRef.current !== null) {
      window.clearTimeout(searchDebounceTimerRef.current);
      searchDebounceTimerRef.current = null;
    }
  }, []);

  const invalidatePendingRequests = useCallback(() => {
    clearPendingSearchTimer();
    baseRequestSeqRef.current += 1;
    searchRequestSeqRef.current += 1;
  }, [clearPendingSearchTimer]);

  const closePanel = useCallback(() => {
    visibleRef.current = false;
    invalidatePendingRequests();
    setVisible(false);
    setIsSearchMode(false);
    setInitialLoading(false);
    setSearching(false);
    setSearchResults(null);
  }, [invalidatePendingRequests]);

  // Reset on conversation switch (and invalidate any in-flight responses on unmount)
  useEffect(() => {
    activeConversationIdRef.current = conversation_id;
    visibleRef.current = false;
    invalidatePendingRequests();
    setVisible(false);
    setInitialLoading(false);
    setSearching(false);
    setItems([]);
    setTotalCount(0);
    setSearchResults(null);
    setUnsupportedBackend(false);
    setSearchKeyword('');
    searchKeywordRef.current = '';
    setIsSearchMode(false);
    setActiveResultIndex(-1);
    isSearchInputComposingRef.current = false;
    pendingCloseAfterCompositionRef.current = false;

    return () => {
      visibleRef.current = false;
      invalidatePendingRequests();
    };
  }, [conversation_id, invalidatePendingRequests]);

  // Sync searchKeyword to ref
  useEffect(() => {
    searchKeywordRef.current = searchKeyword;
  }, [searchKeyword]);

  // Visual style theme listener
  useEffect(() => {
    const refresh = () => {
      setVisualStyle(readPopoverVisualStyle());
    };
    refresh();
    const observer = new MutationObserver(refresh);
    observer.observe(document.documentElement, {
      attributes: true,
      attributeFilter: ['data-theme', 'class'],
    });
    return () => {
      observer.disconnect();
    };
  }, []);

  // Fetch lightweight turn previews once when opening the panel
  const fetchTurnPreview = useCallback(async () => {
    if (!conversation_id) {
      setItems([]);
      setTotalCount(0);
      setSearchResults(null);
      setUnsupportedBackend(false);
      return;
    }

    const targetConversationId = conversation_id;
    const seq = ++baseRequestSeqRef.current;
    setInitialLoading(true);
    setUnsupportedBackend(false);

    try {
      const response = await loadConversationTurns(targetConversationId);
      if (
        baseRequestSeqRef.current !== seq ||
        activeConversationIdRef.current !== targetConversationId ||
        !visibleRef.current
      ) {
        return;
      }
      const previews = response.items.map(turnItemToPreviewItem);
      setItems(previews);
      setTotalCount(response.total);
    } catch (error) {
      if (
        baseRequestSeqRef.current !== seq ||
        activeConversationIdRef.current !== targetConversationId ||
        !visibleRef.current
      ) {
        return;
      }
      if (isBackendHttpError(error) && error.status === 404) {
        // Old backend without `/turns`: show version upgrade hint and never fall back
        // to full-history message pagination.
        setUnsupportedBackend(true);
        setItems([]);
        setTotalCount(0);
        setSearchResults(null);
      } else {
        console.error('[ConversationTitleMinimap] Failed to load conversation turns:', error);
        setItems([]);
        setTotalCount(0);
      }
    } finally {
      if (
        baseRequestSeqRef.current === seq &&
        activeConversationIdRef.current === targetConversationId &&
        visibleRef.current
      ) {
        setInitialLoading(false);
      }
    }
  }, [conversation_id]);

  // Derived values
  const normalizedKeyword = useMemo(() => normalizeText(searchKeyword).toLowerCase(), [searchKeyword]);

  const handleSetSearchKeyword = useCallback((keyword: string) => {
    const nextNormalized = normalizeText(keyword).toLowerCase();
    setSearchKeyword(keyword);
    setSearchResults((prev) => (prev && prev.keyword === nextNormalized ? prev : null));
  }, []);

  // Debounced server-side `/turns?q=` search for non-empty keywords
  useEffect(() => {
    clearPendingSearchTimer();

    if (!visible || !conversation_id) {
      searchRequestSeqRef.current += 1;
      setSearchResults(null);
      setSearching(false);
      return;
    }

    if (!normalizedKeyword) {
      searchRequestSeqRef.current += 1;
      setSearchResults(null);
      setSearching(false);
      return;
    }

    if (unsupportedBackend) {
      searchRequestSeqRef.current += 1;
      setSearchResults({ keyword: normalizedKeyword, items: [] });
      setSearching(false);
      return;
    }

    const targetConversationId = conversation_id;
    const targetKeyword = normalizedKeyword;
    const seq = ++searchRequestSeqRef.current;
    setSearchResults((prev) => (prev && prev.keyword === targetKeyword ? prev : null));
    setSearching(true);

    searchDebounceTimerRef.current = window.setTimeout(() => {
      searchDebounceTimerRef.current = null;
      void loadConversationTurns(targetConversationId, targetKeyword)
        .then((response) => {
          if (
            searchRequestSeqRef.current !== seq ||
            activeConversationIdRef.current !== targetConversationId ||
            !visibleRef.current
          ) {
            return;
          }
          setSearchResults({
            keyword: targetKeyword,
            items: response.items.map(turnItemToPreviewItem),
          });
          setTotalCount(response.total);
          setSearching(false);
        })
        .catch((error) => {
          if (
            searchRequestSeqRef.current !== seq ||
            activeConversationIdRef.current !== targetConversationId ||
            !visibleRef.current
          ) {
            return;
          }
          if (isBackendHttpError(error) && error.status === 404) {
            setUnsupportedBackend(true);
            setSearchResults({ keyword: targetKeyword, items: [] });
          } else {
            console.error('[ConversationTitleMinimap] Failed to search conversation turns:', error);
            setSearchResults({ keyword: targetKeyword, items: [] });
          }
          setSearching(false);
        });
    }, MINIMAP_SEARCH_DEBOUNCE_MS);

    return () => {
      clearPendingSearchTimer();
      searchRequestSeqRef.current += 1;
    };
  }, [clearPendingSearchTimer, conversation_id, normalizedKeyword, unsupportedBackend, visible]);

  const hasPendingSearch =
    visible &&
    Boolean(conversation_id) &&
    !unsupportedBackend &&
    Boolean(normalizedKeyword) &&
    (searching || searchResults?.keyword !== normalizedKeyword);
  const loading = initialLoading || hasPendingSearch;

  const filteredItems = useMemo(() => {
    if (unsupportedBackend) return [];
    if (!normalizedKeyword) return items;
    if (loading || searchResults?.keyword !== normalizedKeyword) return [];

    const mergedByIndex = new Map<number, TurnPreviewItem>();
    for (const item of items) {
      if (isIndexMatch(item.index, normalizedKeyword)) {
        mergedByIndex.set(item.index, item);
      }
    }
    for (const item of searchResults.items) {
      mergedByIndex.set(item.index, item);
    }
    return Array.from(mergedByIndex.values()).sort((a, b) => a.index - b.index);
  }, [items, loading, normalizedKeyword, searchResults, unsupportedBackend]);

  const panelHeight = useMemo(() => {
    if (loading || unsupportedBackend) return PANEL_MIN_HEIGHT;
    if (!totalCount || !filteredItems.length) return PANEL_MIN_HEIGHT;
    const visibleRows = Math.min(filteredItems.length, PANEL_VISIBLE_ITEM_CAP);
    const computed = HEADER_HEIGHT + 12 + visibleRows * ITEM_ROW_ESTIMATED_HEIGHT;
    return Math.max(PANEL_MIN_HEIGHT, Math.min(PANEL_HEIGHT, computed));
  }, [filteredItems.length, loading, totalCount, unsupportedBackend]);

  // Panel positioning — always center within the chat header area
  const updatePanelLayout = useCallback((height = PANEL_HEIGHT) => {
    if (typeof window === 'undefined') return;
    const width = getPanelWidth();

    let left: number;
    let top: number;

    const isNarrow = window.innerWidth < 768;
    const header = document.querySelector('.chat-layout-header');
    if (isNarrow) {
      // On narrow viewports, align flush with margins
      left = PANEL_MARGIN;
      top = header ? header.getBoundingClientRect().bottom + PANEL_OFFSET : 60;
    } else if (header) {
      const headerRect = header.getBoundingClientRect();
      left = headerRect.left + Math.round((headerRect.width - width) / 2);
      top = headerRect.bottom + PANEL_OFFSET;
    } else {
      left = Math.round((window.innerWidth - width) / 2);
      top = 60;
    }

    left = Math.max(PANEL_MARGIN, Math.min(left, window.innerWidth - width - PANEL_MARGIN));
    top = Math.max(PANEL_MARGIN, Math.min(top, window.innerHeight - height - PANEL_MARGIN));
    setPanelWidth(width);
    setPanelPos({ left: Math.round(left), top: Math.round(top) });
  }, []);

  // Handlers
  const openSearchPanel = useCallback(() => {
    if (!conversation_id) return;
    const wasVisible = visibleRef.current;
    visibleRef.current = true;
    updatePanelLayout(panelHeight);
    setVisualStyle(readPopoverVisualStyle());
    setVisible(true);
    setIsSearchMode(true);
    if (!wasVisible) {
      void fetchTurnPreview();
    }
  }, [conversation_id, fetchTurnPreview, panelHeight, updatePanelLayout]);

  const togglePanel = useCallback(() => {
    if (visibleRef.current) {
      closePanel();
      return;
    }
    visibleRef.current = true;
    updatePanelLayout(panelHeight);
    setVisualStyle(readPopoverVisualStyle());
    setVisible(true);
    void fetchTurnPreview();
  }, [closePanel, fetchTurnPreview, panelHeight, updatePanelLayout]);

  const collapseSearchModeIfIdle = useCallback(() => {
    if (isSearchInputComposingRef.current) return;
    if (normalizeText(searchKeywordRef.current)) return;
    if (searchInputRef.current?.dom === document.activeElement) return;
    setIsSearchMode(false);
  }, []);

  const handleSearchInputBlur = useCallback(() => {
    window.setTimeout(() => {
      collapseSearchModeIfIdle();
    }, 0);
  }, [collapseSearchModeIfIdle]);

  const handleSearchInputCompositionStart = useCallback(() => {
    isSearchInputComposingRef.current = true;
    pendingCloseAfterCompositionRef.current = false;
  }, []);

  const handleSearchInputCompositionEnd = useCallback(() => {
    isSearchInputComposingRef.current = false;
    if (pendingCloseAfterCompositionRef.current) {
      pendingCloseAfterCompositionRef.current = false;
      closePanel();
      return;
    }
    window.setTimeout(() => {
      collapseSearchModeIfIdle();
    }, 0);
  }, [closePanel, collapseSearchModeIfIdle]);

  // Panel positioning on visibility change
  useLayoutEffect(() => {
    if (!visible) return;
    updatePanelLayout(panelHeight);
    setVisualStyle(readPopoverVisualStyle());
    const handleViewportChange = () => {
      updatePanelLayout(panelHeight);
    };
    window.addEventListener('resize', handleViewportChange);
    window.addEventListener('scroll', handleViewportChange, true);
    return () => {
      window.removeEventListener('resize', handleViewportChange);
      window.removeEventListener('scroll', handleViewportChange, true);
    };
  }, [panelHeight, visible, updatePanelLayout]);

  // Click-outside to close
  useEffect(() => {
    if (!visible) return;
    const handleMouseDown = (event: MouseEvent) => {
      const target = event.target as Node;
      if (triggerRef.current?.contains(target)) return;
      if (panelRef.current?.contains(target)) return;
      if (isSearchInputComposingRef.current) {
        pendingCloseAfterCompositionRef.current = true;
        return;
      }
      closePanel();
    };
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape') {
        closePanel();
      }
    };
    document.addEventListener('mousedown', handleMouseDown, true);
    document.addEventListener('keydown', handleKeyDown);
    return () => {
      document.removeEventListener('mousedown', handleMouseDown, true);
      document.removeEventListener('keydown', handleKeyDown);
    };
  }, [closePanel, visible]);

  // Open on request from the anchor rail, which now carries the primary search
  // entry. Scoped to this conversation so a stale rail cannot open the wrong panel.
  useEffect(() => {
    if (!conversation_id) return;
    const handleOpenRequest = (event: Event) => {
      const detail = (event as CustomEvent<ChatSearchPanelOpenDetail>).detail;
      if (!detail || detail.conversation_id !== conversation_id) return;
      openSearchPanel();
    };
    window.addEventListener(CHAT_SEARCH_PANEL_OPEN_EVENT, handleOpenRequest);
    return () => {
      window.removeEventListener(CHAT_SEARCH_PANEL_OPEN_EVENT, handleOpenRequest);
    };
  }, [conversation_id, openSearchPanel]);

  // Global search shortcut (Cmd/Ctrl+F)
  useEffect(() => {
    const handleGlobalSearchShortcut = (event: KeyboardEvent) => {
      if (!isPrimaryApplicationShortcut(event, { key: 'f', targetGuard: 'embedded-editor' })) return;
      // Keep browser/native find behavior in WebUI; intercept only desktop runtime.
      if (typeof window !== 'undefined' && !window.electronAPI) return;
      if (!conversation_id) return;
      event.preventDefault();
      openSearchPanel();
    };
    document.addEventListener('keydown', handleGlobalSearchShortcut, true);
    return () => {
      document.removeEventListener('keydown', handleGlobalSearchShortcut, true);
    };
  }, [conversation_id, openSearchPanel]);

  // Search focus
  useEffect(() => {
    if (!visible || !isSearchMode) return;
    const timer = window.setTimeout(() => {
      searchInputRef.current?.focus?.();
    }, 0);
    return () => {
      window.clearTimeout(timer);
    };
  }, [isSearchMode, visible]);

  // Active result index management
  useEffect(() => {
    if (!visible || !isSearchMode || loading || !filteredItems.length) {
      setActiveResultIndex(-1);
      return;
    }
    setActiveResultIndex((prev) => {
      if (prev < 0 || prev >= filteredItems.length) return 0;
      return prev;
    });
  }, [filteredItems.length, isSearchMode, loading, visible]);

  // Scroll active result into view
  useEffect(() => {
    if (!visible || !isSearchMode) return;
    if (activeResultIndex < 0 || !filteredItems.length) return;
    const currentItem = panelRef.current?.querySelector<HTMLButtonElement>(
      `[data-minimap-item-index="${activeResultIndex}"]`
    );
    currentItem?.scrollIntoView({ block: 'nearest' });
  }, [activeResultIndex, filteredItems.length, isSearchMode, visible]);

  // Jump to item
  const jumpToItem = useCallback(
    (item?: TurnPreviewItem) => {
      if (!conversation_id || !item) return;
      dispatchChatMessageJump({
        conversation_id,
        messageId: item.messageId,
        msgId: item.msgId,
        align: 'start',
        behavior: 'smooth',
      });
      closePanel();
    },
    [closePanel, conversation_id]
  );

  // Keyboard navigation for search results
  useEffect(() => {
    if (!visible || !isSearchMode || loading) return;
    const handleResultNavigate = (event: KeyboardEvent) => {
      if (event.defaultPrevented) return;
      if ((event as unknown as { isComposing?: boolean }).isComposing) return;
      if (event.metaKey || event.ctrlKey || event.altKey) return;
      const key = event.key;
      if ((key !== 'ArrowDown' && key !== 'ArrowUp' && key !== 'Enter') || !filteredItems.length) return;

      event.preventDefault();
      if (key === 'ArrowDown') {
        setActiveResultIndex((prev) => {
          const from = prev < 0 ? 0 : prev;
          return (from + 1) % filteredItems.length;
        });
        return;
      }
      if (key === 'ArrowUp') {
        setActiveResultIndex((prev) => {
          const from = prev < 0 ? 0 : prev;
          return (from - 1 + filteredItems.length) % filteredItems.length;
        });
        return;
      }
      const targetIndex = activeResultIndex >= 0 && activeResultIndex < filteredItems.length ? activeResultIndex : 0;
      jumpToItem(filteredItems[targetIndex]);
    };
    document.addEventListener('keydown', handleResultNavigate, true);
    return () => {
      document.removeEventListener('keydown', handleResultNavigate, true);
    };
  }, [activeResultIndex, filteredItems, isSearchMode, jumpToItem, loading, visible]);

  return {
    visible,
    loading,
    items,
    totalCount,
    unsupportedBackend,
    searchKeyword,
    isSearchMode,
    activeResultIndex,
    panelWidth,
    panelPos,
    visualStyle,
    triggerRef,
    panelRef,
    searchInputRef,
    normalizedKeyword,
    filteredItems,
    panelHeight,
    setSearchKeyword: handleSetSearchKeyword,
    setActiveResultIndex,
    togglePanel,
    openSearchPanel,
    jumpToItem,
    handleSearchInputBlur,
    handleSearchInputCompositionStart,
    handleSearchInputCompositionEnd,
  };
};
