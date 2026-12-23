import { Message } from '@arco-design/web-react';
import { useTranslation } from 'react-i18next';
import { buildNavigationLink, type NavigationTarget } from '@renderer/utils/deepLink';
import { copyText } from '@renderer/utils/ui/clipboard';
import { isElectronDesktop } from '@renderer/utils/platform';

export function useCopyDeepLink() {
  const { t } = useTranslation();
  return async (type: NavigationTarget['type'], id: string) => {
    try {
      await copyText(buildNavigationLink(type, id, isElectronDesktop() ? undefined : window.location.href));
      Message.success(t('common.copySuccess'));
    } catch {
      Message.error(t('common.copyFailed'));
    }
  };
}
