import { afterEach, describe, expect, it, vi } from 'vitest';
import { absoluteTime, relativeTime } from './time';

describe('relativeTime / absoluteTime', () => {
  afterEach(() => vi.useRealTimers());

  it('returns null for a missing or garbage stamp', () => {
    expect(relativeTime(null)).toBeNull();
    expect(relativeTime(undefined)).toBeNull();
    expect(relativeTime('not-a-date')).toBeNull();
    expect(absoluteTime(null)).toBeNull();
    expect(absoluteTime('nope')).toBeNull();
  });

  it('buckets deltas into s/m/h/d', () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date('2026-07-04T12:00:00Z'));
    expect(relativeTime('2026-07-04T11:59:30Z')).toBe('30s ago');
    expect(relativeTime('2026-07-04T11:30:00Z')).toBe('30m ago');
    expect(relativeTime('2026-07-04T09:00:00Z')).toBe('3h ago');
    expect(relativeTime('2026-07-01T12:00:00Z')).toBe('3d ago');
    expect(relativeTime('2026-07-04T12:00:05Z')).toBe('just now');
  });

  it('absoluteTime produces a non-empty local string for a valid stamp', () => {
    expect(absoluteTime('2026-07-04T12:00:00Z')).not.toBeNull();
  });
});
