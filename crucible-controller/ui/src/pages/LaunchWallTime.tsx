import { formatSecs } from './runGrid';

/** How long a launch ran; nothing while it runs. */
export function LaunchWallTime({ secs }: { secs: number | null | undefined }) {
  if (secs === null || secs === undefined) return null;
  return <span data-testid="wall-time">ran {formatSecs(secs)}</span>;
}
