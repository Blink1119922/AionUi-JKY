/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { ipcBridge } from '@/common';
import type { IProvider } from '@/common/config/storage';
import { MANAGED_AGENTS_SWR_KEY, type ManagedAgent } from '@/renderer/utils/model/agentTypes';
import { hasSpecificModelCapability } from '@/renderer/utils/model/modelCapabilities';
import { useCallback, useMemo } from 'react';
import useSWR from 'swr';
import { PROVIDERS_SWR_KEY } from './useModelProviderList';

export type DriverModelCatalogResult = {
  managedAgents: ManagedAgent[];
  providers: IProvider[];
  getAvailableModels: (provider: IProvider) => string[];
};

/**
 * Shared read-only model catalog for driver selectors (team create, add member,
 * and in-place driver switch). Reuses the canonical SWR keys while guarding
 * against partial test mocks that omit unrelated `ipcBridge` namespaces.
 */
export function useDriverModelCatalog(enabled = true): DriverModelCatalogResult {
  const canLoadAgents = enabled && Boolean(ipcBridge.acpConversation?.getManagedAgents?.invoke);
  const canLoadProviders = enabled && Boolean(ipcBridge.mode?.listProviders?.invoke);

  const { data: managedAgents } = useSWR<ManagedAgent[]>(
    canLoadAgents ? MANAGED_AGENTS_SWR_KEY : null,
    async () => (await ipcBridge.acpConversation.getManagedAgents.invoke()) ?? [],
    { revalidateOnFocus: false, shouldRetryOnError: false }
  );

  const { data: rawProviders } = useSWR<IProvider[]>(
    canLoadProviders ? PROVIDERS_SWR_KEY : null,
    async () => (await ipcBridge.mode.listProviders.invoke()) ?? [],
    { revalidateOnFocus: false, shouldRetryOnError: false }
  );

  const getAvailableModels = useCallback((provider: IProvider): string[] => {
    const result: string[] = [];
    for (const modelName of provider.models || []) {
      if (provider.model_enabled?.[modelName] === false) continue;
      const functionCalling = hasSpecificModelCapability(provider, modelName, 'function_calling');
      const excluded = hasSpecificModelCapability(provider, modelName, 'excludeFromPrimary');
      if ((functionCalling === true || functionCalling === undefined) && excluded !== true) {
        result.push(modelName);
      }
    }
    return result;
  }, []);

  const providers = useMemo(() => {
    const list = Array.isArray(rawProviders) ? rawProviders : [];
    return list.filter((provider) => provider.enabled !== false && getAvailableModels(provider).length > 0);
  }, [getAvailableModels, rawProviders]);

  return {
    managedAgents: Array.isArray(managedAgents) ? managedAgents : [],
    providers,
    getAvailableModels,
  };
}
