import type { QuotaHistoryPoint, QuotaWindow } from '@/common/types/quota';

const HOUR = 3_600_000;
type Reading = { time: number; used: number };

export function isUsagePercent(value: unknown): value is number {
  return typeof value === 'number' && Number.isFinite(value) && value >= 0 && value <= 100;
}

export function isQuotaWindowExpired(window: QuotaWindow, now: number = Date.now()): boolean {
  if (window.expiredPendingRefresh === true) return true;
  if (!window.resetsAt) return false;
  const resetAt = Date.parse(window.resetsAt);
  return Number.isFinite(resetAt) && resetAt <= now;
}

/** Prefer the reference panel's main reset window, then the longest available window. */
export function selectTrendWindow(windows: QuotaWindow[], now: number = Date.now()) {
  const candidates = windows.filter(
    (window) =>
      !isQuotaWindowExpired(window, now) &&
      isUsagePercent(window.usedPercent) &&
      window.resetsAt &&
      Number.isFinite(Date.parse(window.resetsAt))
  );
  return (
    candidates.find(({ key }) => key === 'seven_day' || key === 'codex_primary') ??
    candidates.toSorted((a, b) => (b.windowSeconds ?? 0) - (a.windowSeconds ?? 0))[0]
  );
}

function fitRecentPace(points: Reading[], readAt: number) {
  const recent = points.filter(({ time }) => time >= readAt - 24 * HOUR);
  if (recent.length < 3 || recent[recent.length - 1].time - recent[0].time < 2 * HOUR) return;

  const meanTime = recent.reduce((sum, point) => sum + point.time, 0) / recent.length;
  const meanUsed = recent.reduce((sum, point) => sum + point.used, 0) / recent.length;
  const variance = recent.reduce((sum, point) => sum + (point.time - meanTime) ** 2, 0);
  const covariance = recent.reduce((sum, point) => sum + (point.time - meanTime) * (point.used - meanUsed), 0);
  return Math.max(0, covariance / variance);
}

/** Build a trend from real readings in the current window, anchored at the actual read time. */
export function getQuotaTrend(
  window: QuotaWindow,
  history: QuotaHistoryPoint[],
  readAt: number,
  now: number = Date.now()
) {
  if (isQuotaWindowExpired(window, now)) return;
  const used = window.usedPercent;
  const end = Date.parse(window.resetsAt ?? '');
  if (!isUsagePercent(used) || !Number.isFinite(readAt) || !(end > readAt)) return;

  const historyReadings = history
    .flatMap(({ t, v }): Reading[] => {
      const percent = v[window.key];
      return Number.isFinite(t) && t < readAt && isUsagePercent(percent) ? [{ time: t, used: percent }] : [];
    })
    .toSorted((a, b) => a.time - b.time);
  const duration = window.windowSeconds ?? 0;
  const hasDuration = Number.isFinite(duration) && duration > 0;
  const rawStart = hasDuration ? end - duration * 1000 : Math.min(historyReadings[0]?.time ?? readAt, readAt - HOUR);
  const start = hasDuration ? Math.min(rawStart, readAt) : rawStart;
  if (readAt < start) return;

  let readings = [...historyReadings.filter(({ time }) => time >= start), { time: readAt, used }];
  for (let index = readings.length - 1; index > 0; index -= 1) {
    if (readings[index].used + 1 < readings[index - 1].used) {
      readings = readings.slice(index);
      break;
    }
  }

  const elapsed = readAt - start;
  const pace = fitRecentPace(readings, readAt) ?? (hasDuration && elapsed > HOUR / 6 ? used / elapsed : undefined);
  const projected = pace === undefined ? undefined : used + pace * (end - readAt);
  const runOutAt = pace && projected !== undefined && projected > 100 ? readAt + (100 - used) / pace : undefined;
  return { start, end, readings, projected, runOutAt, hasDuration };
}
