/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

const DOM_DELTA_LINE = 1;
const DOM_DELTA_PAGE = 2;
const DEFAULT_WHEEL_LINE_PX = 16;
const GEOMETRY_EPSILON = 1;

export function isRtlScrollContainer(container: HTMLElement | null | undefined): boolean {
  if (!container) return false;
  const directDir = container.dir?.toLowerCase();
  if (directDir === 'rtl') return true;
  if (directDir === 'ltr') return false;

  if (typeof window !== 'undefined' && typeof window.getComputedStyle === 'function') {
    if (window.getComputedStyle(container).direction === 'rtl') {
      const explicitDirHost = container.closest('[dir]');
      if (
        explicitDirHost &&
        explicitDirHost !== document.documentElement &&
        explicitDirHost.getAttribute('dir')?.toLowerCase() === 'ltr'
      ) {
        return false;
      }
      return true;
    }
  }

  const nearestDir = container.closest('[dir]')?.getAttribute('dir')?.toLowerCase();
  if (nearestDir === 'rtl') return true;
  if (nearestDir === 'ltr') return false;

  return typeof document !== 'undefined' && document.documentElement?.dir?.toLowerCase() === 'rtl';
}

function clampHorizontalScrollLeft(value: number, maxScrollExtent: number, isRtl: boolean): number {
  if (isRtl) {
    return Math.min(0, Math.max(-maxScrollExtent, value));
  }
  return Math.min(maxScrollExtent, Math.max(0, value));
}

export function getHorizontalScrollOverflow(
  container: HTMLElement,
  threshold = 10
): {
  hasOverflow: boolean;
  canScrollLeft: boolean;
  canScrollRight: boolean;
  isRtl: boolean;
} {
  const maxScrollExtent = Math.max(0, container.scrollWidth - container.clientWidth);
  const hasOverflow = maxScrollExtent > GEOMETRY_EPSILON;
  const isRtl = isRtlScrollContainer(container);

  if (!hasOverflow) {
    return { hasOverflow: false, canScrollLeft: false, canScrollRight: false, isRtl };
  }

  if (isRtl) {
    return {
      hasOverflow: true,
      canScrollLeft: container.scrollLeft > -(maxScrollExtent - threshold),
      canScrollRight: container.scrollLeft < -threshold,
      isRtl: true,
    };
  }

  return {
    hasOverflow: true,
    canScrollLeft: container.scrollLeft > threshold,
    canScrollRight: container.scrollLeft < maxScrollExtent - threshold,
    isRtl: false,
  };
}

export function resolveWheelDeltaPx(delta: number, deltaMode: number, container: HTMLElement): number {
  if (deltaMode === DOM_DELTA_LINE) {
    const computedLineHeight = Number.parseFloat(window.getComputedStyle(container).lineHeight);
    const linePx =
      Number.isFinite(computedLineHeight) && computedLineHeight > 0 ? computedLineHeight : DEFAULT_WHEEL_LINE_PX;
    return delta * linePx;
  }
  if (deltaMode === DOM_DELTA_PAGE) {
    const pagePx = container.clientWidth > 0 ? container.clientWidth : DEFAULT_WHEEL_LINE_PX * 10;
    return delta * pagePx;
  }
  return delta;
}

export function handleHorizontalWheelEvent(
  event: WheelEvent,
  scrollContainer: HTMLElement | null,
  options?: {
    shouldIgnore?: (event: WheelEvent) => boolean;
    onScrolled?: () => void;
  }
): boolean {
  if (options?.shouldIgnore?.(event)) return false;
  if (event.shiftKey || event.ctrlKey || event.altKey || event.metaKey) return false;
  if (!scrollContainer) return false;

  const maxScrollLeft = scrollContainer.scrollWidth - scrollContainer.clientWidth;
  if (maxScrollLeft <= 0) return false;

  const { deltaX, deltaY, deltaMode } = event;
  if (!Number.isFinite(deltaX) || !Number.isFinite(deltaY)) return false;
  if (Math.abs(deltaY) <= Math.abs(deltaX)) return false;

  event.preventDefault();

  const isRtl = isRtlScrollContainer(scrollContainer);
  const deltaPx = resolveWheelDeltaPx(deltaY, deltaMode, scrollContainer);
  const signedDelta = isRtl ? -deltaPx : deltaPx;
  const nextScrollLeft = clampHorizontalScrollLeft(scrollContainer.scrollLeft + signedDelta, maxScrollLeft, isRtl);
  if (nextScrollLeft !== scrollContainer.scrollLeft) {
    scrollContainer.scrollLeft = nextScrollLeft;
    options?.onScrolled?.();
  }
  return true;
}

export function attachHorizontalWheelScroller(
  wheelTarget: HTMLElement,
  options: {
    getScrollContainer: () => HTMLElement | null;
    shouldIgnore?: (event: WheelEvent) => boolean;
    onScrolled?: () => void;
  }
): () => void {
  const handleWheel = (event: WheelEvent) => {
    handleHorizontalWheelEvent(event, options.getScrollContainer(), options);
  };
  wheelTarget.addEventListener('wheel', handleWheel, { passive: false });
  return () => {
    wheelTarget.removeEventListener('wheel', handleWheel);
  };
}

export function computeMinimalRevealScrollLeft(metrics: {
  containerScrollLeft: number;
  containerClientWidth: number;
  containerScrollWidth: number;
  containerRectLeft: number;
  itemRectLeft: number;
  itemRectWidth: number;
  isRtl?: boolean;
}): number {
  const {
    containerScrollLeft,
    containerClientWidth,
    containerScrollWidth,
    containerRectLeft,
    itemRectLeft,
    itemRectWidth,
  } = metrics;
  const maxScrollLeft = Math.max(0, containerScrollWidth - containerClientWidth);
  if (maxScrollLeft <= 0 || containerClientWidth <= 0 || itemRectWidth <= 0) {
    return containerScrollLeft;
  }

  const rtl = metrics.isRtl ?? containerScrollLeft < 0;
  const relativeLeft = itemRectLeft - containerRectLeft;
  const relativeRight = relativeLeft + itemRectWidth;

  // Already completely visible inside the horizontal viewport -> zero displacement
  if (relativeLeft >= -GEOMETRY_EPSILON && relativeRight <= containerClientWidth + GEOMETRY_EPSILON) {
    return containerScrollLeft;
  }

  // Item is wider than the entire viewport -> align inline-start edge (right in RTL, left in LTR)
  if (itemRectWidth >= containerClientWidth) {
    return rtl
      ? clampHorizontalScrollLeft(containerScrollLeft + (relativeRight - containerClientWidth), maxScrollLeft, true)
      : clampHorizontalScrollLeft(containerScrollLeft + relativeLeft, maxScrollLeft, false);
  }

  // Clipped/offscreen on physical left -> shift left minimally until left edge enters viewport
  if (relativeLeft < 0) {
    return clampHorizontalScrollLeft(containerScrollLeft + relativeLeft, maxScrollLeft, rtl);
  }

  // Clipped/offscreen on physical right -> shift right minimally until right edge enters viewport
  return clampHorizontalScrollLeft(containerScrollLeft + (relativeRight - containerClientWidth), maxScrollLeft, rtl);
}

export function computeArrowStepScrollLeft(
  direction: 'prev' | 'next',
  metrics: {
    containerScrollLeft: number;
    containerClientWidth: number;
    containerScrollWidth: number;
    containerRectLeft: number;
    itemRects: Array<{ left: number; width: number }>;
    isRtl?: boolean;
  }
): number {
  const { containerScrollLeft, containerClientWidth, containerScrollWidth, containerRectLeft, itemRects } = metrics;
  const maxScrollLeft = Math.max(0, containerScrollWidth - containerClientWidth);
  if (maxScrollLeft <= 0 || containerClientWidth <= 0) {
    return containerScrollLeft;
  }

  const rtl = metrics.isRtl ?? containerScrollLeft < 0;
  const fallbackStep = Math.max(1, Math.round(containerClientWidth * 0.8));

  if (rtl) {
    const containerRectRight = containerRectLeft + containerClientWidth;
    if (direction === 'next') {
      for (const item of itemRects) {
        if (item.width <= 0) continue;
        const relativeRightEdge = item.left + item.width - containerRectRight;
        if (relativeRightEdge < -GEOMETRY_EPSILON) {
          const candidate = clampHorizontalScrollLeft(containerScrollLeft + relativeRightEdge, maxScrollLeft, true);
          if (candidate < containerScrollLeft - 0.5) {
            return candidate;
          }
        }
      }
      return clampHorizontalScrollLeft(containerScrollLeft - fallbackStep, maxScrollLeft, true);
    }

    for (let i = itemRects.length - 1; i >= 0; i -= 1) {
      const item = itemRects[i]!;
      if (item.width <= 0) continue;
      const relativeRightEdge = item.left + item.width - containerRectRight;
      if (relativeRightEdge > GEOMETRY_EPSILON) {
        const candidate = clampHorizontalScrollLeft(containerScrollLeft + relativeRightEdge, maxScrollLeft, true);
        if (candidate > containerScrollLeft + 0.5) {
          return candidate;
        }
      }
    }
    return clampHorizontalScrollLeft(containerScrollLeft + fallbackStep, maxScrollLeft, true);
  }

  if (direction === 'next') {
    for (const item of itemRects) {
      if (item.width <= 0) continue;
      const relativeLeft = item.left - containerRectLeft;
      if (relativeLeft > GEOMETRY_EPSILON) {
        const candidate = clampHorizontalScrollLeft(containerScrollLeft + relativeLeft, maxScrollLeft, false);
        if (candidate > containerScrollLeft + 0.5) {
          return candidate;
        }
      }
    }
    return clampHorizontalScrollLeft(containerScrollLeft + fallbackStep, maxScrollLeft, false);
  }

  for (let i = itemRects.length - 1; i >= 0; i -= 1) {
    const item = itemRects[i]!;
    if (item.width <= 0) continue;
    const relativeLeft = item.left - containerRectLeft;
    if (relativeLeft < -GEOMETRY_EPSILON) {
      const candidate = clampHorizontalScrollLeft(containerScrollLeft + relativeLeft, maxScrollLeft, false);
      if (candidate < containerScrollLeft - 0.5) {
        return candidate;
      }
    }
  }
  return clampHorizontalScrollLeft(containerScrollLeft - fallbackStep, maxScrollLeft, false);
}

export function scrollContainerToLeft(
  container: HTMLElement,
  nextScrollLeft: number,
  behavior: ScrollBehavior = 'smooth'
): boolean {
  if (!Number.isFinite(nextScrollLeft)) return false;
  if (Math.abs(nextScrollLeft - container.scrollLeft) < 0.5) return false;

  if (typeof container.scrollTo === 'function') {
    container.scrollTo({ left: nextScrollLeft, behavior });
    if (behavior !== 'smooth' || (typeof navigator !== 'undefined' && /jsdom/i.test(navigator.userAgent))) {
      if (container.scrollLeft !== nextScrollLeft) {
        container.scrollLeft = nextScrollLeft;
      }
    }
  } else {
    container.scrollLeft = nextScrollLeft;
  }
  return true;
}
