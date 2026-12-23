/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { useLayoutContext } from '@/renderer/hooks/context/LayoutContext';
import { Dropdown, Menu, Tooltip } from '@arco-design/web-react';
import { MoreOne, Pushpin } from '@icon-park/react';
import classNames from 'classnames';
import React, { useState } from 'react';

export type SiderMenuItem = {
  key: string;
  icon: React.ReactNode;
  label: string;
  danger?: boolean;
};

export type SiderItemProps = {
  icon: React.ReactNode;
  name: string;
  selected?: boolean;
  pinned?: boolean;
  leadingStatus?: React.ReactNode;
  trailingBadge?: React.ReactNode;
  menuItems?: SiderMenuItem[];
  onMenuAction?: (key: string) => void;
  onClick?: () => void;
  onContextMenu?: (e: React.MouseEvent) => void;
};

const SiderItem: React.FC<SiderItemProps> = ({
  icon,
  name,
  selected,
  pinned,
  leadingStatus,
  trailingBadge,
  menuItems,
  onMenuAction,
  onClick,
  onContextMenu,
}) => {
  const [menuVisible, setMenuVisible] = useState(false);
  const layout = useLayoutContext();
  const isMobile = layout?.isMobile ?? false;

  const hasMenu = Boolean(menuItems && menuItems.length > 0);
  const hasLeadingStatus = leadingStatus !== undefined;
  const hasTrailingBadge = trailingBadge !== null && trailingBadge !== undefined && trailingBadge !== false;

  return (
    <Tooltip
      content={name}
      disabled={!name}
      trigger='hover'
      popupVisible={name ? undefined : false}
      unmountOnExit
      popupHoverStay={false}
      position='top'
    >
      <div
        className={classNames(
          'h-34px rd-8px flex items-center pe-8px cursor-pointer relative overflow-hidden shrink-0 group min-w-0 transition-colors',
          hasLeadingStatus ? 'gap-6px ps-6px' : 'gap-8px ps-10px',
          {
            'hover:bg-fill-3': !selected,
            '!bg-fill-3': selected,
          }
        )}
        onClick={onClick}
        onContextMenu={onContextMenu}
      >
        {/* Optional leading status slot — stays visible on hover and never interferes with pushpin overlay */}
        {hasLeadingStatus && (
          <span
            data-testid='sider-item-leading-status'
            className='w-12px shrink-0 flex items-center justify-center pointer-events-none'
          >
            {leadingStatus}
          </span>
        )}

        {/* Leading icon — pushpin overlays this slot on hover when row is pinned */}
        <span className='size-22px flex items-center justify-center shrink-0 line-height-0 text-t-primary relative'>
          <span
            className={classNames('flex items-center justify-center', {
              'group-hover:opacity-0 transition-opacity': hasMenu && pinned,
            })}
          >
            {icon}
          </span>
          {hasMenu && pinned && (
            <span
              className='absolute inset-0 flex-center text-t-secondary pointer-events-none opacity-0 group-hover:opacity-100 transition-opacity'
              style={{ lineHeight: 0 }}
            >
              <Pushpin theme='outline' size='14' />
            </span>
          )}
        </span>

        {/* Name with truncation — shrinks cleanly in flex flow alongside trailing badge or hover three-dot menu */}
        <div className='h-24px min-w-0 flex-1 overflow-hidden'>
          <div className='overflow-hidden text-ellipsis block w-full text-14px font-[500] lh-24px whitespace-nowrap min-w-0 text-t-primary'>
            <span className='block overflow-hidden text-ellipsis whitespace-nowrap'>{name}</span>
          </div>
        </div>

        {/* Trailing badge in normal flow — yields to three-dot menu on hover/open/mobile */}
        {hasTrailingBadge && (
          <span
            data-testid='sider-item-trailing-badge'
            className={classNames('shrink-0 items-center gap-4px pointer-events-none', {
              flex: !hasMenu,
              hidden: hasMenu && (isMobile || menuVisible),
              'flex group-hover:hidden': hasMenu && !isMobile && !menuVisible,
            })}
          >
            {trailingBadge}
          </span>
        )}

        {/* Hover/active actions: three-dot menu in normal flow */}
        {hasMenu && (
          <div
            data-testid='sider-item-menu-container'
            className={classNames('shrink-0 items-center justify-end', {
              flex: isMobile || menuVisible,
              'hidden group-hover:flex': !isMobile && !menuVisible,
            })}
            onClick={(e) => e.stopPropagation()}
          >
            <Dropdown
              droplist={
                <Menu
                  onClickMenuItem={(key, event) => {
                    event?.stopPropagation();
                    setMenuVisible(false);
                    onMenuAction?.(key);
                  }}
                >
                  {menuItems!.map((item) => (
                    <Menu.Item key={item.key}>
                      <div
                        className={classNames('flex items-center gap-8px', {
                          'text-warning-6': item.danger,
                        })}
                      >
                        {item.icon}
                        <span>{item.label}</span>
                      </div>
                    </Menu.Item>
                  ))}
                </Menu>
              }
              trigger='click'
              position='br'
              popupVisible={menuVisible}
              onVisibleChange={setMenuVisible}
              getPopupContainer={() => document.body}
              unmountOnExit={false}
            >
              <span
                data-testid='sider-item-menu-trigger'
                className='flex-center cursor-pointer transition-colors text-t-secondary hover:text-t-primary size-20px rd-4px sider-action-btn'
                onClick={(e) => {
                  e.stopPropagation();
                  setMenuVisible(true);
                }}
              >
                <MoreOne theme='outline' size='14' fill='currentColor' className='block leading-none' />
              </span>
            </Dropdown>
          </div>
        )}
      </div>
    </Tooltip>
  );
};

export default SiderItem;
