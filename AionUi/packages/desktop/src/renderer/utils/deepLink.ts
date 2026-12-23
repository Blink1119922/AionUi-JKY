export type NavigationTarget = { type: 'team' | 'conversation'; id: string; route: string };

export const parseNavigationRoute = (path: string): NavigationTarget | null => {
  const match = /^\/(team|conversation)\/([A-Za-z0-9_-]+)$/.exec(path);
  if (!match) return null;
  const type = match[1] as NavigationTarget['type'];
  const id = match[2];
  return { type, id, route: '/' + type + '/' + id };
};

export const buildNavigationLink = (type: NavigationTarget['type'], id: string, webBase?: string): string => {
  const target = parseNavigationRoute('/' + type + '/' + id);
  if (!target) throw new Error('Invalid navigation target');
  if (!webBase) return 'aionui://navigate?route=' + encodeURIComponent(target.route);
  const base = new URL(webBase);
  return base.origin + base.pathname + '#' + target.route;
};

export const parseNavigationLink = (url: string, webBase?: string): NavigationTarget | null => {
  if (/^aionui:\/\/navigate\?route=[^&#\s]+$/.test(url)) {
    return parseNavigationRoute(new URL(url).searchParams.get('route') ?? '');
  }
  if (!webBase || !/^https?:\/\//i.test(url)) return null;
  try {
    const link = new URL(url);
    const base = new URL(webBase);
    if (link.username || link.password || link.search || link.origin !== base.origin || link.pathname !== base.pathname)
      return null;
    return parseNavigationRoute(link.hash.slice(1));
  } catch {
    return null;
  }
};

export type NavigationMatch = NavigationTarget & { start: number; end: number; label: string; url: string };

// Plain user bubbles are not Markdown. Recognize only our links, preserving code and all other syntax.
export function findNavigationLinks(text: string, webBase?: string): NavigationMatch[] {
  if (!text.includes('aionui://') && !text.includes('#/')) return [];
  const links: NavigationMatch[] = [];
  const tokens =
    /(\x60{3,}|~{3,})[^\n]*\n[\s\S]*?(?:\n\1|$)|(\x60+)[^\n]*?\2|\[((?:\\.|[^\[\]\\\n])*)\]\(((?:aionui|https?):\/\/[^\s)]+)\)|(?:aionui|https?):\/\/[^\s<>"'()\[\]\x60，。！？；、（）]+/g;
  for (const match of text.matchAll(tokens)) {
    if (match[1] || match[2]) continue;
    const url = match[4] ?? match[0].replace(/[.,;!]+$/, '');
    const target = parseNavigationLink(url, webBase);
    if (!target) continue;
    const label = match[3]?.replace(/\\([!-/:-@\[-\x60{-~])/g, '$1') || url;
    links.push({ ...target, url, label, start: match.index, end: match.index + (match[4] ? match[0] : url).length });
  }
  return links;
}
