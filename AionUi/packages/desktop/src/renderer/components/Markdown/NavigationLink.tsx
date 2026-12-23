import React from 'react';
import { findNavigationLinks } from '@renderer/utils/deepLink';

export function NavigationLink({ route, children }: { route: string; children: React.ReactNode }) {
  return (
    <a
      href={'#' + route}
      className='text-primary hover:underline'
      onClick={(event) => {
        event.stopPropagation();
        event.preventDefault();
        window.location.hash = route;
      }}
    >
      {children}
    </a>
  );
}

export function renderNavigationText(text: string) {
  const links = findNavigationLinks(text, window.location.href);
  if (!links.length) return text;
  const parts: React.ReactNode[] = [];
  let offset = 0;
  for (const link of links) {
    parts.push(
      text.slice(offset, link.start),
      <NavigationLink key={link.start} route={link.route}>
        {link.label}
      </NavigationLink>
    );
    offset = link.end;
  }
  return [...parts, text.slice(offset)];
}
