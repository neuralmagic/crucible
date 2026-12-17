import { $api } from '../api/client';
import { formatSecs } from './runGrid';

/** How long a launch ran; nothing while it runs. */
export function LaunchWallTime({ launchKey }: { launchKey: string }) {
  const detail = $api.useQuery('get', '/api/playbook-runs/{key}', { params: { path: { key: launchKey } } });
  const secs = detail.data?.wall_secs;
  if (secs === null || secs === undefined) return null;
  return <span data-testid="wall-time">ran {formatSecs(secs)}</span>;
}
