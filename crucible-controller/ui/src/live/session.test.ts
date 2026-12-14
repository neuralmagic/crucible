import { describe, expect, it } from 'vitest';
import { parseSessionLine, parseStatus } from './session';

describe('parseSessionLine', () => {
  it('retains container execution on root and nested live tasks', () => {
    const execution = { kind: 'container', image: 'python:3.13-slim' };
    const event = parseSessionLine(JSON.stringify({ kind: 'plan_admitted', tasks: [{ name: 'build', execution }], nested: [{ name: 'block/test', execution }] }));
    expect(event).toMatchObject({ kind: 'plan_admitted', tasks: [{ name: 'build', execution }, { name: 'block/test', execution }] });
    for (const invalid of [null, { kind: 'unknown', image: 'x' }, { kind: 'container', image: 1 }]) {
      const parsed = parseSessionLine(JSON.stringify({ kind: 'plan_admitted', tasks: [{ name: 'test', execution: invalid }] }));
      if (parsed.kind !== 'plan_admitted') throw new Error('expected admitted plan');
      expect(parsed.tasks[0]?.execution).toBeUndefined();
    }
  });
  it('retains literal commands and process resource requirements in live tasks', () => {
    const command = { executable: 'tool', args: ['', 'a b', '$HOME'] };
    const execution = { kind: 'process', working_dir: 'app', resources: { requests: { cpu_millis: 500 }, limits: { memory_mib: 4096 } } };
    const parsed = parseSessionLine(JSON.stringify({ kind: 'plan_admitted', tasks: [{ name: 'run', command, execution }] }));
    expect(parsed).toMatchObject({ tasks: [{ command, execution }] });
    for (const invalid of [{ limits: { cpu_millis: 0 } }, { requests: { memory_mib: 1024 }, limits: { memory_mib: 512 } }, { limits: { memory_mib: '4096' } }]) {
      const event = parseSessionLine(JSON.stringify({ kind: 'plan_admitted', tasks: [{ name: 'run', execution: { ...execution, resources: invalid } }] }));
      if (event.kind !== 'plan_admitted') throw new Error('expected admitted plan');
      expect(event.tasks[0]?.execution).toBeUndefined();
    }
  });
  it('parses the major kinds with defaults for absent fields', () => {
    const start = parseSessionLine('{"kind":"start","goal":"g","gate":"bench","max_cost":10}');
    expect(start).toMatchObject({ kind: 'start', goal: 'g', gate: 'bench', max_cost: 10, iters_total: 0 });

    const row = parseSessionLine('{"kind":"row","row":{"iter":2,"decision":"keep","score":1.5,"phase":"deep"}}');
    expect(row).toMatchObject({ kind: 'row', row: { iter: 2, decision: 'keep', score: 1.5, phase: 'deep' } });

    const budget = parseSessionLine('{"kind":"budget","spent":1.2,"elapsed_secs":30}');
    expect(budget).toMatchObject({ kind: 'budget', spent: 1.2, elapsed_secs: 30 });
  });

  it('nests agent events and falls back per-layer on unknowns', () => {
    const tool = parseSessionLine('{"kind":"agent","event":{"kind":"tool","name":"Bash","summary":"ls"}}');
    expect(tool).toMatchObject({ kind: 'agent', event: { kind: 'tool', name: 'Bash' } });

    const unknownAgent = parseSessionLine('{"kind":"agent","event":{"kind":"novel-thing","x":1}}');
    if (unknownAgent.kind !== 'agent') throw new Error('expected agent');
    expect(unknownAgent.event.kind).toBe('unknown');
  });

  it('never throws: garbage becomes an unknown line carrying the raw text', () => {
    for (const garbage of ['not json', '', '42', '[1,2]', '{"no_kind":true}']) {
      const parsed = parseSessionLine(garbage);
      expect(parsed.kind).toBe('unknown');
    }
  });

  it('reads an epilogue task\'s stage and takes anything else as iteration', () => {
    const plan = parseSessionLine(
      '{"kind":"plan_admitted","plan_version":1,"tasks":[{"name":"publish","kind":"report","stage":"epilogue"},{"name":"old","kind":"command"}]}',
    );
    expect(plan).toMatchObject({
      tasks: [
        { name: 'publish', stage: 'epilogue' },
        { name: 'old', stage: 'iteration' },
      ],
    });
  });

  it('parses a playbook plan, its task starts and its task results', () => {
    const plan = parseSessionLine(
      '{"kind":"plan_admitted","plan_version":1,"tasks":[{"name":"build","kind":"command","depends_on":[],"needs":"any","required":true,"over":"","max_fanout":0,"when":"","keyed":[]}]}',
    );
    expect(plan).toMatchObject({
      kind: 'plan_admitted',
      plan_version: 1,
      tasks: [{ name: 'build', kind: 'command', stage: 'iteration', required: true, depends_on: [] }],
    });

    const started = parseSessionLine('{"kind":"task_started","task":"build","attempt":1}');
    expect(started).toEqual({ kind: 'task_started', task: 'build', attempt: 1 });

    const result = parseSessionLine(
      '{"kind":"task_result","task":"build","status":"pass","iter":0,"note":"","cost_usd":0,"secs":1.5,"output":{"ok":true}}',
    );
    expect(result).toMatchObject({
      kind: 'task_result',
      result: { task: 'build', status: 'pass', output: { ok: true } },
    });

    expect(parseSessionLine('{"kind":"task_result","status":"pass"}').kind).toBe('unknown');
  });
});

describe('parseStatus', () => {
  it('parses a full snapshot', () => {
    const s = parseStatus('{"phase":"deep","iter":3,"best_score":290,"spend":1.25,"paused":false,"max_cost":10}');
    expect(s).toMatchObject({ phase: 'deep', iter: 3, best_score: 290, spend: 1.25, paused: false, max_cost: 10 });
  });

  it('returns null for garbage rather than a half-filled snapshot', () => {
    expect(parseStatus('nope')).toBeNull();
    expect(parseStatus('[]')).toBeNull();
  });
});

it('preserves input selection and compound sources in live admission events', () => {
  const event = parseSessionLine(JSON.stringify({kind: 'plan_admitted', tasks: [
    {name: 'legacy'}, {name: 'empty', inputs: {}}, {name: 'read', inputs: {value: 'scan.value'}, when_sources: ['scan', 'gate']}
  ]}));
  if (event.kind !== 'plan_admitted') throw new Error('expected admitted plan');
  expect(event.tasks[0].inputs).toBeUndefined();
  expect(event.tasks[1].inputs).toEqual({});
  expect(event.tasks[2].inputs).toEqual({value: 'scan.value'});
  expect(event.tasks[2].when_sources).toEqual(['scan', 'gate']);
});
