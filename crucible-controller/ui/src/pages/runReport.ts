// Pure formatting helpers for the run report pages, kept free of React so they stay unit-testable.

import { formatSecs } from './runGrid';

export function formatCost(cost: number | null | undefined): string {
  return cost === null || cost === undefined ? '—' : `$${cost.toFixed(2)}`;
}

/// The chip a run with transport losses wears on every list: tasks the engine never got to run
/// because the infrastructure under them failed, which a `done` status alone hides.
export function transportLossLabel(losses: number | null | undefined): string | null {
  if (!losses || losses <= 0) return null;
  return losses === 1 ? '1 task lost to transport' : `${losses} tasks lost to transport`;
}

/// How long the run waited for Kueue to admit its workloads, which its max_time does not count;
/// null when it never waited.
export function queuedLabel(secs: number | null | undefined, waiting: boolean): string | null {
  if (waiting) return `waiting for GPUs, queued ${formatSecs(secs ?? 0)}`;
  if (!secs) return null;
  return `queued ${formatSecs(secs)} for GPUs`;
}

/// Human file size for the artifact manifest; null/undefined (an S3 entry the controller can't
/// stat) renders as an em-dash.
export function formatBytes(size: number | null | undefined): string {
  if (size === null || size === undefined) return '—';
  if (size < 1024) return `${size} B`;
  const units = ['KiB', 'MiB', 'GiB'];
  let v = size / 1024;
  let u = 0;
  while (v >= 1024 && u < units.length - 1) {
    v /= 1024;
    u += 1;
  }
  return `${v >= 10 ? v.toFixed(0) : v.toFixed(1)} ${units[u]}`;
}

/// Client-side mirror of the server's `model.rs::run_id_created`: run ids lead with a
/// `YYYYMMDDTHHMMSSZ` stamp, returned as RFC3339. If the stamp format ever changes, both parsers
/// move together. `null` for ids without the stamp.
export function runCreatedFromId(runId: string): string | null {
  if (!/^\d{8}T\d{6}Z/.test(runId)) return null;
  const y = runId.slice(0, 4);
  const m = runId.slice(4, 6);
  const d = runId.slice(6, 8);
  const hh = runId.slice(9, 11);
  const mm = runId.slice(11, 13);
  const ss = runId.slice(13, 15);
  return `${y}-${m}-${d}T${hh}:${mm}:${ss}Z`;
}
