import { describe, expect, it } from 'vitest';
import { executionPath, withinExecution } from './executionPath';

describe('execution paths', () => {
  const blocks = new Set(['outer', 'outer/inner']);
  it('preserves every outer round and item including slashes inside keys', () => {
    expect(executionPath('outer[round-2]/inner[a/b]/leaf[x/y]', blocks)).toEqual({ template: 'outer/inner/leaf', parent: 'outer[round-2]/inner[a/b]' });
    expect(executionPath('outer[round-1]/inner[round-1]/leaf', blocks)?.parent).not.toBe(executionPath('outer[round-2]/inner[round-1]/leaf', blocks)?.parent);
  });
  it('refuses malformed block paths and matches scope boundaries', () => {
    expect(executionPath('outer[a[b]/leaf', blocks)).toBeNull();
    expect(executionPath('outer[a]extra/leaf', blocks)).toBeNull();
    expect(withinExecution('outer[a/b]/leaf', 'outer[a/b]')).toBe(true);
    expect(withinExecution('outer[a/b]/leaf', 'outer[a]')).toBe(false);
  });
});
