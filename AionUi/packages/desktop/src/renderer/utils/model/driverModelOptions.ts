/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import type { IProvider } from '@/common/config/storage';
import { SUPPORTED_ASSISTANT_DRIVERS, type SupportedAssistantDriverId } from '@/common/types/agent/assistantTypes';
import type { TeamDriverOption } from '@/common/types/team/teamTypes';
import type { ManagedAgent } from './agentTypes';
import { buildAgentRuntimeModelInfo } from './agentRuntimeCatalog';

export type DriverModelSelectOption = {
  key: string;
  value: string;
  label: string;
  description?: string;
  disabled?: boolean;
  fromCliCatalog?: boolean;
};

export const ASSISTANT_DEFAULT_DRIVER_VALUE = '__ASSISTANT_DEFAULT__';

export const IN_PLACE_SWITCH_SUPPORTED_DRIVERS = new Set<string>(['codex', 'antigravity', 'claude']);

export const DRIVER_DISPLAY_LABELS: Record<string, string> = {
  codex: 'Codex',
  antigravity: 'Antigravity',
  claude: 'Claude',
  aionrs: 'AionRS',
};

export function normalizeDriverId(driverId: string | null | undefined): string {
  return (driverId ?? '').trim().toLowerCase();
}

export function formatDriverLabel(driverId: string | null | undefined): string {
  const normalized = normalizeDriverId(driverId);
  if (!normalized) return '';
  return DRIVER_DISPLAY_LABELS[normalized] ?? driverId!.trim();
}

export function isInPlaceSwitchSupportedDriver(backend: string | null | undefined): boolean {
  return IN_PLACE_SWITCH_SUPPORTED_DRIVERS.has(normalizeDriverId(backend));
}

export function buildFallbackTeamDriverOptions(assistantBackend?: string): TeamDriverOption[] {
  const normalizedDefault = normalizeDriverId(assistantBackend);
  return SUPPORTED_ASSISTANT_DRIVERS.map(
    (driverId): TeamDriverOption => ({
      driverId,
      backend: driverId,
      label: formatDriverLabel(driverId),
      teamSupported: true,
      inPlaceSwitchSupported: isInPlaceSwitchSupportedDriver(driverId),
      isAssistantDefault: normalizedDefault === driverId,
      hasCustomRule: false,
      defaultModelMode: 'auto',
      defaultModelValue: null,
    })
  );
}

export type DefaultTeamDriverSelection = {
  /** Select value: matched override backend ID, or ASSISTANT_DEFAULT_DRIVER_VALUE when assistant uses another driver (e.g. qwen). */
  selectedValue: string;
  /** Matched option from GET /api/teams/driver-options when the assistant's default driver is one of the 4 override drivers. */
  matchedOption?: TeamDriverOption;
  /** True when the assistant's default driver is already represented in `options`. */
  isOverrideSupportedDefault: boolean;
};

/**
 * Resolve the initial runtime driver selection for an assistant without ever
 * falling back to `options[0]` (which would silently rewrite non-4-driver
 * assistants such as `qwen` into `codex`).
 */
export function resolveDefaultTeamDriverSelection(
  options: TeamDriverOption[],
  assistantBackend?: string
): DefaultTeamDriverSelection {
  const normalizedBackend = normalizeDriverId(assistantBackend);
  const matchedOption =
    options.find((item) => item.isAssistantDefault) ??
    (normalizedBackend ? options.find((item) => normalizeDriverId(item.backend) === normalizedBackend) : undefined);

  if (matchedOption) {
    return {
      selectedValue: matchedOption.backend,
      matchedOption,
      isOverrideSupportedDefault: true,
    };
  }

  return {
    selectedValue: ASSISTANT_DEFAULT_DRIVER_VALUE,
    matchedOption: undefined,
    isOverrideSupportedDefault: false,
  };
}

/**
 * Return the explicit `backend` override to send in create/add-agent payloads,
 * or `undefined` when keeping the assistant's default driver.
 */
export function resolveTeamBackendOverride(params: {
  selectedDriverValue?: string;
  driverOptions?: TeamDriverOption[];
  assistantBackend?: string;
}): string | undefined {
  const selected = params.selectedDriverValue?.trim();
  if (!selected || selected === ASSISTANT_DEFAULT_DRIVER_VALUE) {
    return undefined;
  }
  const matched = params.driverOptions?.find((item) => item.backend === selected);
  if (matched?.isAssistantDefault) {
    return undefined;
  }
  const normalizedAssistant = normalizeDriverId(params.assistantBackend);
  if (normalizedAssistant && normalizeDriverId(selected) === normalizedAssistant) {
    return undefined;
  }
  return selected;
}

/**
 * Resolve the driver ID used for looking up model catalog options in the UI.
 */
export function resolveTeamModelDriverId(params: { selectedDriverValue?: string; assistantBackend?: string }): string {
  const selected = params.selectedDriverValue?.trim();
  if (!selected || selected === ASSISTANT_DEFAULT_DRIVER_VALUE) {
    return params.assistantBackend?.trim() ?? '';
  }
  return selected;
}

export function isSupportedAssistantDriverId(value: string): value is SupportedAssistantDriverId {
  return (SUPPORTED_ASSISTANT_DRIVERS as readonly string[]).includes(value);
}

export function allowsCustomModelCreation(options: DriverModelSelectOption[]): boolean {
  return !options.some((option) => option.fromCliCatalog);
}

export function withCliSelection(
  options: DriverModelSelectOption[],
  current: string | null | undefined,
  agent?: ManagedAgent | null
): DriverModelSelectOption[] {
  if (!options.length || agent?.agent_source !== 'builtin' || !isInPlaceSwitchSupportedDriver(agent.backend)) {
    return options;
  }
  const catalog: DriverModelSelectOption[] = options.map((option) => ({ ...option, fromCliCatalog: true }));
  const value = current?.trim();
  if (value && !catalog.some((option) => option.value === value)) {
    catalog.push({ key: `removed-${value}`, value, label: value, disabled: true });
  }
  return catalog;
}

export function resolveDriverModelOptions(params: {
  driverId: string;
  managedAgents: ManagedAgent[];
  providers: IProvider[];
  getAvailableModels: (provider: IProvider) => string[];
  fallbackModelOptions?: Array<{ value: string; label: string; description?: string }>;
  currentModelValue?: string | null;
}): DriverModelSelectOption[] {
  const { driverId, managedAgents, providers, getAvailableModels, fallbackModelOptions, currentModelValue } = params;
  const normalizedDriver = normalizeDriverId(driverId);
  const options: DriverModelSelectOption[] = [];
  const seen = new Set<string>();

  const pushUnique = (option: DriverModelSelectOption) => {
    if (!option.value || seen.has(option.value)) return;
    seen.add(option.value);
    options.push(option);
  };

  if (normalizedDriver === 'aionrs') {
    for (const provider of providers) {
      for (const modelName of getAvailableModels(provider)) {
        pushUnique({
          key: `aionrs-${provider.id}-${modelName}`,
          value: modelName,
          label: `${provider.name || provider.id} · ${modelName}`,
        });
      }
    }
  } else if (normalizedDriver) {
    const matchingAgents = managedAgents.filter((agent) => {
      const runtimeKey = normalizeDriverId(agent.backend || agent.agent_type);
      const id = normalizeDriverId(agent.id);
      return runtimeKey === normalizedDriver || id === normalizedDriver;
    });
    // Prefer an enabled/online catalog entry when multiple entries map to the same driver.
    const preferredAgent =
      matchingAgents.find((agent) => agent.enabled !== false && agent.status === 'online') ??
      matchingAgents.find((agent) => agent.enabled !== false) ??
      matchingAgents[0];

    const runtimeModelInfo = buildAgentRuntimeModelInfo(preferredAgent);
    if (runtimeModelInfo && runtimeModelInfo.available_models.length > 0) {
      for (const model of runtimeModelInfo.available_models) {
        pushUnique({
          key: `${normalizedDriver}-${model.id}`,
          value: model.id,
          label: model.label,
          description: model.description,
        });
      }
      if (preferredAgent?.agent_source === 'builtin' && isInPlaceSwitchSupportedDriver(normalizedDriver)) {
        return withCliSelection(options, currentModelValue, preferredAgent);
      }
    } else if (fallbackModelOptions && fallbackModelOptions.length > 0) {
      for (const model of fallbackModelOptions) {
        pushUnique({
          key: `${normalizedDriver}-${model.value}`,
          value: model.value,
          label: model.label,
          description: model.description,
        });
      }
    }
  }

  const trimmedCurrent = currentModelValue?.trim();
  if (trimmedCurrent && !seen.has(trimmedCurrent)) {
    pushUnique({
      key: `${normalizedDriver || 'driver'}-custom-${trimmedCurrent}`,
      value: trimmedCurrent,
      label: trimmedCurrent,
    });
  }

  return options;
}
