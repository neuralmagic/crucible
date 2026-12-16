import { $api } from './client';

/// Whether this deployment gives runs agent tools; `undefined` until whoami answers.
export function useAgentTools(): boolean | undefined {
  const whoami = $api.useQuery('get', '/api/whoami');
  return whoami.data?.features.agent_tools;
}

/// Whether people link cluster identities or sign in to MCP clients here; `undefined` until whoami
/// answers.
export function useIdentities(): boolean | undefined {
  const whoami = $api.useQuery('get', '/api/whoami');
  return whoami.data?.features.identities;
}
