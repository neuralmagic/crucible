import { describe, expect, it } from 'vitest';
import type { components } from '../api/schema.d';
import {
  KNOB_KINDS,
  currentOverrideSet,
  formatKnobValue,
  isControlPlaneEvent,
  isKnobKey,
  withKnobValue,
  type ConfigKnob,
  type KnobKey,
} from './adminConfig';

type OverrideSet = components['schemas']['OverrideSet'];
type EventDto = components['schemas']['EventDto'];

const knob = (name: string, value: unknown, source: ConfigKnob['source']): ConfigKnob => ({
  name,
  value,
  source,
});

const EMPTY: OverrideSet = {
  allow_draft_head_schedules: null,
  discovery_secs: null,
  max_concurrent_pods: null,
  daily_cost_ceiling: null,
  run_iterations: null,
  run_max_cost: null,
  failed_pod_keep: null,
};

describe('KNOB_KINDS', () => {
  it('classifies every OverrideSet knob (the record is the exhaustiveness guard)', () => {
    // Compile-time exhaustiveness is the real check; at runtime just pin the closed set so a
    // schema regen that adds a knob shows up here too.
    expect(Object.keys(KNOB_KINDS).sort()).toEqual(Object.keys(EMPTY).sort());
  });

  it('isKnobKey narrows known names and rejects unknown ones', () => {
    expect(isKnobKey('allow_draft_head_schedules')).toBe(true);
    expect(isKnobKey('discovery_secs')).toBe(true);
    expect(isKnobKey('not_a_knob')).toBe(false);
  });
});

describe('formatKnobValue', () => {
  it('renders scalars and null', () => {
    expect(formatKnobValue(true)).toBe('true');
    expect(formatKnobValue(3.5)).toBe('3.5');
    expect(formatKnobValue(null)).toBe('—');
  });
});

describe('currentOverrideSet', () => {
  it('pins only source=override knobs; env/default stay null', () => {
    const set = currentOverrideSet([
      knob('max_concurrent_pods', 4, 'override'),
      knob('daily_cost_ceiling', 100, 'env'),
      knob('allow_draft_head_schedules', true, 'default'),
      knob('failed_pod_keep', 3, 'override'),
    ]);
    expect(set.max_concurrent_pods).toBe(4);
    expect(set.failed_pod_keep).toBe(3);
    expect(set.daily_cost_ceiling).toBeNull();
    expect(set.allow_draft_head_schedules).toBeNull();
  });

  it('drops an override whose value has the wrong runtime shape', () => {
    const set = currentOverrideSet([
      knob('allow_draft_head_schedules', 'yes', 'override'),
      knob('failed_pod_keep', 'ten', 'override'),
    ]);
    expect(set.allow_draft_head_schedules).toBeNull();
    expect(set.failed_pod_keep).toBeNull();
  });
});

describe('withKnobValue', () => {
  it('sets exactly the one knob and leaves the rest untouched', () => {
    const next = withKnobValue({ ...EMPTY, discovery_secs: 60 }, 'failed_pod_keep', 5);
    expect(next.failed_pod_keep).toBe(5);
    expect(next.discovery_secs).toBe(60);
    expect(next.allow_draft_head_schedules).toBeNull();
  });

  it('nulls a knob handed a mismatched value shape instead of writing garbage', () => {
    expect(withKnobValue(EMPTY, 'allow_draft_head_schedules', 7).allow_draft_head_schedules).toBeNull();
    expect(withKnobValue(EMPTY, 'max_concurrent_pods', true).max_concurrent_pods).toBeNull();
  });

  it('round-trips every knob kind through its natural value', () => {
    const cases: Array<[KnobKey, number | boolean]> = [
      ['discovery_secs', 30],
      ['daily_cost_ceiling', 0.25],
      ['allow_draft_head_schedules', true],
      ['failed_pod_keep', 7],
      ['run_max_cost', 12.5],
    ];
    for (const [key, value] of cases) {
      expect(withKnobValue(EMPTY, key, value)[key]).toEqual(value);
    }
  });
});

describe('isControlPlaneEvent', () => {
  const event = (over: Partial<EventDto>): EventDto => ({
    ts: '2026-07-04T00:00:00Z',
    key: 'o/r#1',
    from: 'new',
    to: 'scoped',
    reason: null,
    actor: null,
    evidence: null,
    ...over,
  });

  it('keeps config and autopilot pseudo-key events', () => {
    expect(isControlPlaneEvent(event({ key: 'config', from: 'config', to: 'config' }))).toBe(true);
    expect(isControlPlaneEvent(event({ key: 'autopilot', from: 'enabled', to: 'disabled' }))).toBe(true);
  });

  it('keeps repo watch-set transitions (add/pause/resume/unwatch)', () => {
    expect(isControlPlaneEvent(event({ key: 'o/r', from: 'unwatched', to: 'watched' }))).toBe(true);
    expect(isControlPlaneEvent(event({ key: 'o/r', from: 'watching', to: 'paused' }))).toBe(true);
    expect(isControlPlaneEvent(event({ key: 'o/r', from: 'paused', to: 'watching' }))).toBe(true);
    expect(isControlPlaneEvent(event({ key: 'o/r', from: 'watched', to: 'unwatched' }))).toBe(true);
  });

  it('keeps actor-tagged (human) issue events, drops machine reconcile', () => {
    expect(isControlPlaneEvent(event({ actor: 'wren' }))).toBe(true);
    expect(isControlPlaneEvent(event({}))).toBe(false);
    expect(isControlPlaneEvent(event({ actor: '  ' }))).toBe(false);
  });
});
