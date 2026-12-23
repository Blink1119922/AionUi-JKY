/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import ReactMarkdown, { defaultUrlTransform } from 'react-markdown';

import rehypeKatex from 'rehype-katex';
import rehypeRaw from 'rehype-raw';

// Import KaTeX CSS to make it available in the document
import 'katex/dist/katex.min.css';

import { openExternalUrl } from '@/renderer/utils/platform';
import { parseHttpUrl } from '@/renderer/utils/url';
import { useOptionalPreviewContext } from '@/renderer/pages/conversation/Preview/context/PreviewContext';
import classNames from 'classnames';
import React, { useCallback, useMemo } from 'react';
import { useTranslation } from 'react-i18next';
import { convertLatexDelimiters } from '@renderer/utils/chat/latexDelimiters';
import LocalImageView from '@renderer/components/media/LocalImageView';
import { findNavigationLinks, parseNavigationLink } from '@renderer/utils/deepLink';
import { NavigationLink } from './NavigationLink';
import CodeBlock from './CodeBlock';
import LocalFileLink from './LocalFileLink';
import ShadowView from './ShadowView';
import { MARKDOWN_REMARK_PLUGINS, MarkdownTable, MarkdownTd } from './markdownComponents';
import { resolveLocalFileLinkPath, resolveLocalFileLinkReference } from './markdownUtils';
import type { LocalFileLinkReference } from './markdownUtils';

// Link bare protocol URLs after Markdown parsing so code, math and existing links stay intact.
type HtmlRoot = Parameters<ReturnType<typeof rehypeKatex>>[0];
function rehypeNavigationLinks() {
  return function visit(parent: HtmlRoot | Extract<HtmlRoot['children'][number], { type: 'element' }>) {
    for (let i = 0; i < parent.children.length; i++) {
      const node = parent.children[i];
      if (node.type === 'element' && !['a', 'code', 'pre', 'math'].includes(node.tagName)) visit(node);
      if (node.type !== 'text' || !node.value.includes('aionui://')) continue;
      const links = findNavigationLinks(node.value);
      if (!links.length) continue;
      const parts: typeof parent.children = [];
      let offset = 0;
      for (const link of links) {
        parts.push(
          { type: 'text', value: node.value.slice(offset, link.start) },
          {
            type: 'element',
            tagName: 'a',
            properties: { href: link.url },
            children: [{ type: 'text', value: link.label }],
          }
        );
        offset = link.end;
      }
      parts.push({ type: 'text', value: node.value.slice(offset) });
      parent.children.splice(i, 1, ...parts);
      i += parts.length - 1;
    }
  };
}

const isLocalFilePath = (src: string): boolean => {
  if (src.startsWith('http://') || src.startsWith('https://')) return false;
  if (src.startsWith('data:')) return false;
  return true;
};

type MarkdownViewProps = {
  children: string;
  hiddenCodeCopyButton?: boolean;
  codeStyle?: React.CSSProperties;
  className?: string;
  onRef?: (el?: HTMLDivElement | null) => void;
  onLocalFileLink?: (path: string, reference?: LocalFileLinkReference) => void | Promise<void>;
  /** Enable raw HTML rendering in markdown content. Use with caution — only for trusted sources. */
  allowHtml?: boolean;
};

const MarkdownView: React.FC<MarkdownViewProps> = React.memo(
  ({ hiddenCodeCopyButton, codeStyle, className, onRef, onLocalFileLink, allowHtml, children: childrenProp }) => {
    const { t } = useTranslation();
    const preview = useOptionalPreviewContext();

    const normalizedChildren = useMemo(() => {
      if (typeof childrenProp === 'string') {
        const text = childrenProp.replace(/file:\/\//g, '');
        // Escaped brackets in titles are Markdown punctuation, even across adjacent links.
        let result = '',
          cursor = 0;
        for (const { start, end } of findNavigationLinks(text, window.location.href)) {
          if (text[start] !== '[') continue;
          result += convertLatexDelimiters(text.slice(cursor, start)) + text.slice(start, end);
          cursor = end;
        }
        return result + convertLatexDelimiters(text.slice(cursor));
      }
      return childrenProp;
    }, [childrenProp]);

    const handleLinkClick = useCallback(
      (e: React.MouseEvent<HTMLAnchorElement>) => {
        e.preventDefault();
        e.stopPropagation();
        const href = (e.currentTarget as HTMLAnchorElement).href;
        if (!href) return;
        // Prefer the built-in browser tab for http(s) links; fall back to the
        // system browser for other schemes or when no Preview panel is available.
        const httpUrl = parseHttpUrl(href);
        if (httpUrl && preview) {
          preview.openBrowserTab(httpUrl);
          return;
        }
        openExternalUrl(href).catch((error: unknown) => {
          console.error(t('messages.openLinkFailed'), error);
        });
      },
      [t, preview]
    );

    // Memoize components so React preserves component identity across re-renders.
    // Without this, every streaming update creates new function references → React
    // unmounts/remounts all custom components → hooks & DOM state are lost.
    const components = useMemo(
      () => ({
        span: ({ node: _node, className: cn, children: ch, ...rest }: Record<string, unknown>) => (
          <span {...(rest as React.HTMLAttributes<HTMLSpanElement>)} className={cn as string}>
            {ch as React.ReactNode}
          </span>
        ),
        code: (props: Record<string, unknown>) => (
          <CodeBlock
            {...(props as Parameters<typeof CodeBlock>[0])}
            codeStyle={codeStyle}
            hiddenCodeCopyButton={hiddenCodeCopyButton}
            diagramPanZoom
          />
        ),
        a: ({ node: _node, ...rest }: Record<string, unknown>) => {
          const anchorProps = rest as React.AnchorHTMLAttributes<HTMLAnchorElement>;
          const rawHref = typeof anchorProps.href === 'string' ? anchorProps.href : '';
          if (!rawHref) return <span>{anchorProps.children}</span>;
          const target = parseNavigationLink(rawHref, window.location.href);
          if (target) return <NavigationLink route={target.route}>{anchorProps.children}</NavigationLink>;
          const localFileReference = resolveLocalFileLinkReference(rawHref);
          if (localFileReference) {
            return (
              <LocalFileLink reference={localFileReference} onOpen={onLocalFileLink}>
                {anchorProps.children}
              </LocalFileLink>
            );
          }
          return (
            <a {...anchorProps} href={anchorProps.href} target='_blank' rel='noreferrer' onClick={handleLinkClick} />
          );
        },
        table: MarkdownTable,
        td: MarkdownTd,
        img: ({ node: _node, ...rest }: Record<string, unknown>) => {
          const imgProps = rest as React.ImgHTMLAttributes<HTMLImageElement>;
          if (isLocalFilePath(imgProps.src || '')) {
            const src = decodeURIComponent(imgProps.src || '');
            return <LocalImageView src={src} alt={imgProps.alt || ''} className={imgProps.className} />;
          }
          return <img {...imgProps} alt={imgProps.alt || ''} />;
        },
      }),
      [codeStyle, hiddenCodeCopyButton, handleLinkClick, onLocalFileLink]
    );

    const rehypePlugins = useMemo(
      () => (allowHtml ? [rehypeRaw, rehypeNavigationLinks, rehypeKatex] : [rehypeNavigationLinks, rehypeKatex]),
      [allowHtml]
    );

    return (
      <div className={classNames('relative w-full', className)}>
        <ShadowView>
          <div ref={onRef} className='markdown-shadow-body'>
            <ReactMarkdown
              remarkPlugins={MARKDOWN_REMARK_PLUGINS}
              rehypePlugins={rehypePlugins}
              components={components}
              urlTransform={(url, key) => {
                if (/^aionui:/i.test(url)) return key === 'href' && parseNavigationLink(url) ? url : '';
                return resolveLocalFileLinkPath(url) ? url : defaultUrlTransform(url);
              }}
            >
              {normalizedChildren}
            </ReactMarkdown>
          </div>
        </ShadowView>
      </div>
    );
  }
);

MarkdownView.displayName = 'MarkdownView';

export default MarkdownView;
