import { mutate } from 'swr';
import { MANAGED_AGENTS_SWR_KEY, fetchManagedAgents, type ManagedAgent } from './agentTypes';

// No machine-wide catalog event. Revalidate the shared read model on open.
// Keep the last successful response if the server is temporarily unavailable.
export function refreshModelPicker(visible: boolean): void {
  if (!visible) return;
  void mutate<ManagedAgent[]>(MANAGED_AGENTS_SWR_KEY, fetchManagedAgents(), {
    // The management endpoint includes missing/disabled built-ins. An empty
    // response is the IPC failure fallback, not evidence of model removal.
    populateCache: (rows, previous) => (rows.length ? rows : (previous ?? [])),
    revalidate: false,
  }).catch((): void => undefined);
}
