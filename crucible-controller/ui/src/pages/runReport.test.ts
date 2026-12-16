import { describe, expect, it } from 'vitest';
import { formatBytes, formatCost, runCreatedFromId, queuedLabel, transportLossLabel } from './runReport';

describe('formatting', () => {
  it('formats costs with em-dash absents', () => {
    expect(formatCost(12.5)).toBe('$12.50');
    expect(formatCost(undefined)).toBe('—');
  });

  it('formats byte sizes with binary units', () => {
    expect(formatBytes(null)).toBe('—');
    expect(formatBytes(undefined)).toBe('—');
    expect(formatBytes(0)).toBe('0 B');
    expect(formatBytes(512)).toBe('512 B');
    expect(formatBytes(2048)).toBe('2.0 KiB');
    expect(formatBytes(15 * 1024)).toBe('15 KiB');
    expect(formatBytes(3 * 1024 * 1024)).toBe('3.0 MiB');
    expect(formatBytes(5 * 1024 * 1024 * 1024)).toBe('5.0 GiB');
    expect(formatBytes(6000 * 1024 * 1024 * 1024)).toBe('6000 GiB');
  });
});

describe('runCreatedFromId', () => {
  it('parses a stamped run id to RFC3339', () => {
    expect(runCreatedFromId('20260812T031500Z-vllm-abc')).toBe('2026-08-12T03:15:00Z');
    expect(runCreatedFromId('20260812T031500Z')).toBe('2026-08-12T03:15:00Z');
  });

  it('rejects ids without a leading stamp', () => {
    expect(runCreatedFromId('')).toBeNull();
    expect(runCreatedFromId('20260812T03150')).toBeNull(); // too short
    expect(runCreatedFromId('20260812X031500Z')).toBeNull(); // missing T
    expect(runCreatedFromId('20260812T031500X')).toBeNull(); // missing Z
    expect(runCreatedFromId('2026o812T031500Z')).toBeNull(); // non-digit date
    expect(runCreatedFromId('20260812T03i500Z')).toBeNull(); // non-digit time
    expect(runCreatedFromId('run-20260812T031500Z')).toBeNull(); // stamp not leading
  });
});

describe('transportLossLabel', () => {
  it('is null when nothing was lost and counts otherwise', () => {
    expect(transportLossLabel(0)).toBeNull();
    expect(transportLossLabel(null)).toBeNull();
    expect(transportLossLabel(undefined)).toBeNull();
    expect(transportLossLabel(1)).toBe('1 task lost to transport');
    expect(transportLossLabel(3)).toBe('3 tasks lost to transport');
  });
});

describe('queuedLabel', () => {
  it('is null for a run that never waited and says when it still waits', () => {
    expect(queuedLabel(null, false)).toBeNull();
    expect(queuedLabel(0, false)).toBeNull();
    expect(queuedLabel(720, false)).toBe('queued 12m 0s for GPUs');
    expect(queuedLabel(720, true)).toBe('waiting for GPUs, queued 12m 0s');
  });
});
