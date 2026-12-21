import { describe, expect, it } from 'vitest';
import {
  boundValues,
  clampCeiling,
  initialValues,
  inEffect,
  launchBody,
  paramBlocks,
  mapServerRejection,
  confirmation,
  offeredChoices,
  optionSources,
  parseParamsSchema,
  placeholderFor,
  refreshBody,
  refreshable,
  parseMaxTime,
  previewMatches,
  runSnapshot,
  scheduleBody,
  validateCronExpr,
  validateMaxQueue,
  validateMaxTime,
  trimmedParams,
  validateParam,
  type ParamBlock,
  type ParamFieldSpec,
} from './playbookLaunchForm';

/// The shape `crucible plan params` prints for a pack: string properties, a pattern, a default and
/// doc strings, with nothing undeclared allowed through.
const FIXTURE = {
  type: 'object',
  properties: {
    topic: { type: 'string', pattern: '^[a-z ]+$', description: 'What the survey covers.' },
    depth: { type: 'string', default: 'shallow' },
    since: { type: 'string', pattern: '^\\d{4}-\\d{2}-\\d{2}$', default: '2026-01-01' },
    note: { type: 'string' },
  },
  required: ['topic'],
  additionalProperties: false,
};

function specsOf(schema: unknown): ParamFieldSpec[] {
  const parsed = parseParamsSchema(schema);
  if (parsed.kind !== 'form') throw new Error(`unrenderable: ${parsed.reason}`);
  return parsed.specs;
}

describe('parseParamsSchema', () => {
  it('narrows the closed subset into one spec per property', () => {
    expect(specsOf(FIXTURE)).toEqual([
      {
        name: 'topic',
        valueType: 'string',
        required: true,
        defaultValue: null,
        pattern: '^[a-z ]+$',
        description: 'What the survey covers.',
        multiline: false,
        choices: null,
        gate: null,
        choicesFrom: null,
        choicesSnapshot: null,
        allowOther: false,
        placeholderFrom: null,
        placeholderSnapshot: null, confirmFrom: null, confirmSnapshot: null,
      },
      { name: 'depth', valueType: 'string', required: false, defaultValue: 'shallow', pattern: null, description: null, multiline: false, choices: null, gate: null, choicesFrom: null, choicesSnapshot: null, allowOther: false, placeholderFrom: null, placeholderSnapshot: null, confirmFrom: null, confirmSnapshot: null },
      {
        name: 'since',
        valueType: 'string',
        required: false,
        defaultValue: '2026-01-01',
        pattern: '^\\d{4}-\\d{2}-\\d{2}$',
        description: null,
        multiline: false,
        choices: null,
        gate: null,
        choicesFrom: null,
        choicesSnapshot: null,
        allowOther: false,
        placeholderFrom: null,
        placeholderSnapshot: null, confirmFrom: null, confirmSnapshot: null,
      },
      { name: 'note', valueType: 'string', required: false, defaultValue: null, pattern: null, description: null, multiline: false, choices: null, gate: null, choicesFrom: null, choicesSnapshot: null, allowOther: false, placeholderFrom: null, placeholderSnapshot: null, confirmFrom: null, confirmSnapshot: null },
    ]);
  });

  it('ignores keywords outside the subset and an absent required list', () => {
    const specs = specsOf({
      type: 'object',
      $schema: 'https://json-schema.org/draft/2020-12/schema',
      properties: { topic: { type: 'string', minLength: 3, examples: ['attention'] } },
      additionalProperties: false,
    });
    expect(specs).toEqual([
      { name: 'topic', valueType: 'string', required: false, defaultValue: null, pattern: null, description: null, multiline: false, choices: null, gate: null, choicesFrom: null, choicesSnapshot: null, allowOther: false, placeholderFrom: null, placeholderSnapshot: null, confirmFrom: null, confirmSnapshot: null },
    ]);
  });

  it('reads x-multiline on a string as a text area', () => {
    const specs = specsOf({
      type: 'object',
      properties: {
        log: { type: 'string', 'x-multiline': true, description: 'The failing log.' },
        title: { type: 'string', 'x-multiline': false },
      },
      required: ['log'],
    });
    expect(specs.map((s) => [s.name, s.valueType, s.multiline])).toEqual([
      ['log', 'string', true],
      ['title', 'string', false],
    ]);
    const [log] = specs;
    if (!log) throw new Error('log spec');
    expect(validateParam(log, 'line one\nline two')).toBeNull();
  });

  it('orders fields by x-order, the declaration order a JSONB round trip loses', () => {
    const specs = specsOf({
      type: 'object',
      properties: {
        pr: { type: 'string' },
        context: { type: 'string' },
        target_branch: { type: 'string' },
        target_release: { type: 'string' },
      },
      'x-order': ['pr', 'target_release', 'target_branch', 'context'],
    });
    expect(specs.map((s) => s.name)).toEqual(['pr', 'target_release', 'target_branch', 'context']);
  });

  it('refuses an x-order that is not a list of names', () => {
    expect(parseParamsSchema({ type: 'object', properties: {}, 'x-order': 'pr' }).kind).toBe('unrenderable');
  });

  it('offers a declared choice set, and true or false for a bool, as picks', () => {
    const [release, accept, note] = specsOf({
      type: 'object',
      properties: {
        release: { type: 'string', enum: ['3.6.0 GA', '3.7 Fast-1'] },
        accept: { type: 'boolean', default: false },
        note: { type: 'string' },
      },
      required: ['release'],
    });
    if (!release || !accept || !note) throw new Error('three specs');
    expect([release.choices, accept.choices, note.choices]).toEqual([['3.6.0 GA', '3.7 Fast-1'], ['true', 'false'], null]);
    expect(validateParam(release, '3.7 Fast-1')).toBeNull();
    expect(validateParam(release, '3.7 EA')).toBe('release must be one of 3.6.0 GA, 3.7 Fast-1');
  });

  it('offers a string list with choices as checkboxes and checks each entry', () => {
    const [workloads, labels] = specsOf({
      type: 'object',
      properties: {
        workloads: {
          type: 'array',
          items: { type: 'string', enum: ['chat', 'agentic'] },
          uniqueItems: true,
          default: ['chat', 'agentic'],
        },
        labels: { type: 'array', items: { type: 'string' } },
      },
    });
    if (!workloads || !labels) throw new Error('two specs');
    expect([workloads.choices, labels.choices]).toEqual([['chat', 'agentic'], null]);
    expect(workloads.defaultValue).toBe('["chat","agentic"]');
    expect(validateParam(workloads, '["agentic"]')).toBeNull();
    expect(validateParam(workloads, '[]')).toBeNull();
    expect(validateParam(workloads, 'chat,batch')).toBe('workloads entries must be among chat, agentic');
    expect(validateParam(workloads, '["chat","chat"]')).toBe('workloads lists an entry twice');
  });

  it('refuses choices that are not a nonempty list of the param type', () => {
    for (const choices of [[], [1, 2], 'a', ['a', null]]) {
      expect(parseParamsSchema({ type: 'object', properties: { p: { type: 'string', enum: choices } } }).kind).toBe('unrenderable');
    }
  });

  it('offers a task-sourced list from its snapshot, per key value when keyed', () => {
    const [release, component, branch, untouched] = specsOf({
      type: 'object',
      properties: {
        release: {
          type: 'string',
          'x-choices-from': { task: 'options', field: 'releases' },
          'x-choices-snapshot': { value: ['3.6', '3.7'], captured_at: '2026-11-09T10:00:00Z' },
        },
        component: {
          type: 'string',
          'x-choices-from': { task: 'options', field: 'components', keyed_by: 'release' },
          'x-choices-snapshot': { value: { '3.7': ['vllm', 'flashinfer'] } },
        },
        branch: {
          type: 'string',
          'x-placeholder-from': { task: 'options', field: 'branches', keyed_by: 'release' },
          'x-placeholder-snapshot': { value: { '3.7': 'sync-v0.33.0' } },
        },
        untouched: { type: 'string', 'x-choices-from': { task: 'options', field: 'never' } },
      },
    });
    if (!release || !component || !branch || !untouched) throw new Error('four specs');
    const values = { release: '3.7', component: '', branch: '', untouched: '' };
    expect(offeredChoices(release, values)).toEqual(['3.6', '3.7']);
    expect(offeredChoices(component, values)).toEqual(['vllm', 'flashinfer']);
    expect(offeredChoices(component, { ...values, release: '3.6' })).toEqual([]);
    expect(offeredChoices(untouched, values)).toBeNull();
    expect(validateParam(release, '3.8', values)).toBe('release must be one of 3.6, 3.7');
    expect(validateParam(component, 'vllm', values)).toBeNull();
    expect(validateParam(component, 'vllm', { ...values, release: '3.6' })).toBe('component has no options for this release');
    expect(validateParam(untouched, 'anything', values)).toBeNull();
    expect(placeholderFor(branch, values)).toBe('sync-v0.33.0');
    expect(placeholderFor(branch, { ...values, release: '3.6' })).toBeNull();
  });

  it('accepts a value outside the offered list when the choices are open', () => {
    const [component] = specsOf({
      type: 'object',
      properties: {
        component: {
          type: 'string',
          'x-allow-other': true,
          'x-choices-from': { task: 'options', field: 'components' },
          'x-choices-snapshot': { value: ['vllm'] },
        },
      },
    });
    if (!component) throw new Error('one spec');
    expect(offeredChoices(component, {})).toEqual(['vllm']);
    expect(validateParam(component, 'triton', {})).toBeNull();
  });

  it('offers a written list that is open as suggestions', () => {
    const [size] = specsOf({
      type: 'object',
      properties: { size: { type: 'string', default: 's', 'x-allow-other': true, 'x-choices': ['s', 'm'] } },
    });
    if (!size) throw new Error('one spec');
    expect(size.choices).toEqual(['s', 'm']);
    expect(size.allowOther).toBe(true);
    expect(validateParam(size, 'xl', {})).toBeNull();
  });

  it('drops a snapshot of the wrong shape and refuses a key that is not a declared string', () => {
    const [flat] = specsOf({
      type: 'object',
      properties: {
        flat: {
          type: 'string',
          'x-choices-from': { task: 'options', field: 'f' },
          'x-choices-snapshot': { value: { '3.7': ['a'] } },
        },
      },
    });
    expect(flat?.choicesSnapshot).toBeNull();
    const keyedByBool = parseParamsSchema({
      type: 'object',
      properties: {
        gate: { type: 'boolean' },
        p: { type: 'string', 'x-choices-from': { task: 'o', field: 'f', keyed_by: 'gate' } },
      },
    });
    expect(keyedByBool.kind).toBe('unrenderable');
  });

  it('lists each options task once with its snapshot time', () => {
    const specs = specsOf({
      type: 'object',
      properties: {
        release: {
          type: 'string',
          'x-choices-from': { task: 'options', field: 'releases' },
          'x-choices-snapshot': { value: ['3.7'], captured_at: '2026-11-09T12:00:00Z' },
        },
        component: { type: 'string', 'x-choices-from': { task: 'options', field: 'components', keyed_by: 'release' } },
        branch: { type: 'string', 'x-placeholder-from': { task: 'branches', field: 'branch', keyed_by: 'release' } },
        pr: { type: 'string' },
      },
    });
    expect(optionSources(specs)).toEqual([
      { task: 'options', passed: true, capturedAt: '2026-11-09T12:00:00Z' },
      { task: 'branches', passed: false, capturedAt: null },
    ]);
  });

  it('asks for a confirmation only for a flagged key value, and requires it then', () => {
    const tentative = { task: 'options', field: 'tentative', keyed_by: 'release' };
    const specs = specsOf({
      type: 'object',
      properties: {
        release: { type: 'string' },
        accept: {
          type: 'boolean',
          default: false,
          'x-confirm-from': tentative,
          'x-confirm-snapshot': { value: { '3.7': 'vLLM "0.33.0?" is tentative.', '3.6': '' } },
        },
        unrun: { type: 'boolean', default: false, 'x-confirm-from': tentative },
      },
    });
    const [, accept, unrun] = specs;
    if (!accept || !unrun) throw new Error('three specs');
    const values = { release: '3.7', accept: 'false', unrun: 'false' };
    expect(confirmation(accept, values)).toEqual({ kind: 'needed', message: 'vLLM "0.33.0?" is tentative.' });
    expect(validateParam(accept, 'false', values)).toBe('Check this box to launch');
    expect(validateParam(accept, 'true', values)).toBeNull();
    const settled = { ...values, release: '3.6', accept: 'true' };
    expect(confirmation(accept, settled)).toEqual({ kind: 'hidden' });
    expect(confirmation(accept, { ...settled, release: '3.9' })).toEqual({ kind: 'hidden' });
    expect(trimmedParams(specs, settled)).toEqual({ release: '3.6', unrun: 'false' });
    expect(confirmation(unrun, values)).toEqual({ kind: 'optional' });
    expect(validateParam(unrun, 'false', values)).toBeNull();
    expect(refreshable([unrun])).toBe(true);

    const unkeyed = parseParamsSchema({
      type: 'object',
      properties: { accept: { type: 'boolean', default: false, 'x-confirm-from': { task: 'o', field: 'f' } } },
    });
    expect(unkeyed.kind).toBe('unrenderable');
  });

  it('refreshes with the refresh setting alone', () => {
    expect(refreshBody({ maxCost: 1, maxTime: ' 10m ', schemaDigest: 'sha256:x' })).toEqual({
      params: { 'choices.refresh': 'true' },
      max_cost: 1,
      max_time: '10m',
      schema_digest: 'sha256:x',
    });
  });

  it('takes a gated param only while its switch is on', () => {
    const [override, branch] = specsOf({
      type: 'object',
      properties: {
        override_branch: { type: 'boolean', default: false },
        branch: { type: 'string', default: '', pattern: '^[a-z/.0-9-]+$', 'x-enabled-by': 'override_branch' },
      },
    });
    if (!override || !branch) throw new Error('two specs');
    expect(branch.gate).toEqual({ condition: { param: 'override_branch', value: null }, enables: true });
    const specs = [override, branch];
    const off = { override_branch: 'false', branch: 'NOT A BRANCH' };
    const on = { override_branch: 'True', branch: 'main' };
    expect([inEffect(specs, off).has(branch.name), inEffect(specs, on).has(branch.name), inEffect(specs, off).has(override.name)]).toEqual([false, true, true]);
    expect(validateParam(branch, off.branch, off, inEffect(specs, off))).toBeNull();
    expect(validateParam(branch, 'NOT A BRANCH', { override_branch: 'true' }, inEffect(specs, { override_branch: 'true' }))).not.toBeNull();
    expect(trimmedParams([override, branch], off)).toEqual({ override_branch: 'false' });
    expect(trimmedParams([override, branch], on)).toEqual({ override_branch: 'True', branch: 'main' });
  });

  it('takes a disabled_by param only while its switch is off', () => {
    const [auto, release] = specsOf({
      type: 'object',
      properties: {
        auto_release: { type: 'boolean', default: true },
        target_release: { type: 'string', default: '', pattern: '^[0-9.]+$', 'x-disabled-by': 'auto_release' },
      },
    });
    if (!auto || !release) throw new Error('two specs');
    expect(release.gate).toEqual({ condition: { param: 'auto_release', value: null }, enables: false });
    const specs = [auto, release];
    const on = { auto_release: 'true', target_release: 'NOT A RELEASE' };
    const off = { auto_release: 'False', target_release: '3.4' };
    expect([inEffect(specs, on).has(release.name), inEffect(specs, off).has(release.name), inEffect(specs, on).has(auto.name)]).toEqual([false, true, true]);
    expect(validateParam(release, on.target_release, on, inEffect(specs, on))).toBeNull();
    expect(validateParam(release, 'NOT A RELEASE', { auto_release: 'false' }, inEffect(specs, { auto_release: 'false' }))).not.toBeNull();
    expect(trimmedParams([auto, release], on)).toEqual({ auto_release: 'true' });
    expect(trimmedParams([auto, release], off)).toEqual({ auto_release: 'False', target_release: '3.4' });
  });

  it('refuses a gate that is not a declared bool', () => {
    for (const key of ['x-enabled-by', 'x-disabled-by']) {
      for (const gate of ['missing', 'note', 7]) {
        const schema = { type: 'object', properties: { note: { type: 'string' }, branch: { type: 'string', [key]: gate } } };
        expect(parseParamsSchema(schema).kind).toBe('unrenderable');
      }
    }
  });

  it('greys a value-gated switch out of effect and opens the param it disables', () => {
    const specs = specsOf({
      type: 'object',
      properties: {
        change_type: { type: 'string', default: 'bugfix', enum: ['bugfix', 'feature'] },
        auto_select_releases: { type: 'boolean', default: true, 'x-enabled-by': { change_type: 'bugfix' } },
        target_release: { type: 'string', default: '3.6', 'x-disabled-by': 'auto_select_releases' },
        component: {
          type: 'string',
          'x-choices-from': { task: 'options', field: 'components', keyed_by: 'target_release' },
          'x-choices-snapshot': { value: { '3.6': ['vllm'], '3.7': ['flashinfer'] } },
        },
      },
    });
    const [kind, auto, release, component] = specs;
    if (!kind || !auto || !release || !component) throw new Error('four specs');
    expect(auto.gate).toEqual({ condition: { param: 'change_type', value: 'bugfix' }, enables: true });
    const values = (changeType: string) => ({
      change_type: changeType,
      auto_select_releases: 'true',
      target_release: '3.7',
      component: '',
    });
    const feature = values('feature');
    expect([...inEffect(specs, feature)]).toEqual(['change_type', 'target_release', 'component']);
    expect(trimmedParams(specs, feature)).toEqual({ change_type: 'feature', target_release: '3.7' });
    expect(offeredChoices(component, boundValues(specs, feature))).toEqual(['flashinfer']);
    const bugfix = values('bugfix');
    expect([...inEffect(specs, bugfix)]).toEqual(['change_type', 'auto_select_releases', 'component']);
    expect(trimmedParams(specs, bugfix)).toEqual({ change_type: 'bugfix', auto_select_releases: 'true' });
    expect(offeredChoices(component, boundValues(specs, bugfix))).toEqual(['vllm']);
  });

  it('excludes every param on or behind a disabled_by cycle', () => {
    const specs = specsOf({
      type: 'object',
      properties: {
        a: { type: 'boolean', default: false, 'x-disabled-by': 'b' },
        b: { type: 'boolean', default: false, 'x-disabled-by': 'a' },
        behind: { type: 'string', default: '', 'x-disabled-by': 'a' },
        clean: { type: 'string', default: '' },
      },
    });
    expect([...inEffect(specs, { a: 'false', b: 'false' })]).toEqual(['clean']);
  });

  it('takes a value gate only on a declared string', () => {
    const schema = (gate: unknown) => ({
      type: 'object',
      properties: { note: { type: 'string' }, flag: { type: 'boolean' }, branch: { type: 'string', 'x-enabled-by': gate } },
    });
    expect(parseParamsSchema(schema({ note: 'a' })).kind).toBe('form');
    for (const gate of [{ flag: 'x' }, { missing: 'x' }, { note: 'a', flag: 'b' }, { note: 7 }]) {
      expect(parseParamsSchema(schema(gate)).kind).toBe('unrenderable');
    }
  });

  it('refuses a param that is both enabled_by and disabled_by', () => {
    const schema = {
      type: 'object',
      properties: {
        on: { type: 'boolean' },
        off: { type: 'boolean' },
        branch: { type: 'string', 'x-enabled-by': 'on', 'x-disabled-by': 'off' },
      },
    };
    expect(parseParamsSchema(schema).kind).toBe('unrenderable');
  });

  it('reads a gated-off key as its default for the options keyed by it', () => {
    const specs = specsOf({
      type: 'object',
      properties: {
        auto_release: { type: 'boolean', default: true },
        release: { type: 'string', default: '3.6', 'x-disabled-by': 'auto_release' },
        component: {
          type: 'string',
          'x-choices-from': { task: 'options', field: 'components', keyed_by: 'release' },
          'x-choices-snapshot': { value: { '3.6': ['vllm'], '3.7': ['flashinfer'] } },
        },
        branch: {
          type: 'string',
          'x-placeholder-from': { task: 'options', field: 'branches', keyed_by: 'release' },
          'x-placeholder-snapshot': { value: { '3.6': 'rhai/3.6', '3.7': 'rhai/3.7' } },
        },
        accept: {
          type: 'boolean',
          default: false,
          'x-confirm-from': { task: 'options', field: 'tentative', keyed_by: 'release' },
          'x-confirm-snapshot': { value: { '3.7': '3.7 is tentative.' } },
        },
      },
    });
    const [, , component, branch, accept] = specs;
    if (!component || !branch || !accept) throw new Error('five specs');
    const auto = { auto_release: 'true', release: '3.7', component: '', branch: '', accept: 'false' };
    const bound = boundValues(specs, auto);
    expect(bound.release).toBe('3.6');
    expect(offeredChoices(component, bound)).toEqual(['vllm']);
    expect(placeholderFor(branch, bound)).toBe('rhai/3.6');
    expect(confirmation(accept, bound)).toEqual({ kind: 'hidden' });
    expect(trimmedParams(specs, auto)).toEqual({ auto_release: 'true' });
    const manual = boundValues(specs, { ...auto, auto_release: 'false' });
    expect(offeredChoices(component, manual)).toEqual(['flashinfer']);
    expect(placeholderFor(branch, manual)).toBe('rhai/3.7');
    expect(confirmation(accept, manual)).toEqual({ kind: 'needed', message: '3.7 is tentative.' });
  });

  it('renders an empty form for a pack that declares no params', () => {
    expect(specsOf({ type: 'object' })).toEqual([]);
  });

  it('refuses to render anything outside the subset', () => {
    for (const schema of [
      42,
      null,
      ['topic'],
      { type: 'array' },
      { type: 'object', properties: { n: { type: 'object' } } },
      { type: 'object', properties: { n: { type: 'array', items: { type: 'integer' } } } },
      { type: 'object', properties: { n: { type: 'integer', default: '3' } } },
      { type: 'object', properties: { n: { type: 'string', default: 3 } } },
      { type: 'object', properties: { n: { type: 'string', pattern: 7 } } },
      { type: 'object', properties: { n: 'string' } },
      { type: 'object', properties: { n: { type: 'string' } }, required: 'n' },
      { type: 'object', properties: { n: { type: 'string', 'x-multiline': 'yes' } } },
      { type: 'object', properties: { n: { type: 'integer', 'x-multiline': true } } },
    ]) {
      expect(parseParamsSchema(schema).kind, JSON.stringify(schema)).toBe('unrenderable');
    }
  });
});

describe('typed params', () => {
  const TYPED = {
    type: 'object',
    properties: {
      rounds: { type: 'integer', default: 3 },
      ratio: { type: 'number' },
      deep: { type: 'boolean', default: false },
      topics: { type: 'array', items: { type: 'string' }, default: ['a', 'b'] },
    },
  };

  it('renders each type with its default in the spelling the engine reads', () => {
    const specs = specsOf(TYPED);
    expect(specs.map((s) => [s.name, s.valueType, s.defaultValue])).toEqual([
      ['rounds', 'integer', '3'],
      ['ratio', 'number', null],
      ['deep', 'boolean', 'false'],
      ['topics', 'list', '["a","b"]'],
    ]);
  });

  it('refuses a value that does not read as its type', () => {
    const [rounds, ratio, deep, topics] = specsOf(TYPED);
    if (!rounds || !ratio || !deep || !topics) throw new Error('four specs');
    expect(validateParam(rounds, '7')).toBeNull();
    expect(validateParam(rounds, 'seven')).toBe('rounds must be a whole number');
    expect(validateParam(rounds, '3000000000')).toBe('rounds must be a whole number');
    expect(validateParam(ratio, '0.25')).toBeNull();
    expect(validateParam(ratio, 'inf')).toBe('ratio must be a number');
    expect(validateParam(deep, 'True')).toBeNull();
    expect(validateParam(deep, 'yes')).toBe('deep must be true or false');
    expect(validateParam(topics, 'a, b')).toBeNull();
    expect(validateParam(topics, '["a"]')).toBeNull();
    expect(validateParam(topics, '[1]')).toBe('topics must be a JSON array of strings, or comma-separated');
  });
});

describe('initialValues', () => {
  it('prefills defaults and leaves the rest empty', () => {
    expect(initialValues(specsOf(FIXTURE))).toEqual({
      topic: '',
      depth: 'shallow',
      since: '2026-01-01',
      note: '',
    });
  });

  it('lets a relaunch snapshot win over a default', () => {
    expect(initialValues(specsOf(FIXTURE), { topic: 'attention', depth: 'deep', gone: 'x' })).toEqual({
      topic: 'attention',
      depth: 'deep',
      since: '2026-01-01',
      note: '',
    });
  });
});

describe('validateParam', () => {
  const specs = specsOf(FIXTURE);
  const topic = specs[0];
  const note = specs[3];
  const since = specs[2];

  it('requires a value only where the pack does', () => {
    expect(validateParam(topic, '   ')).toBe('topic is required');
    expect(validateParam(note, '')).toBeNull();
  });

  it('checks the pattern and names it', () => {
    expect(validateParam(topic, 'ATTENTION')).toBe('topic must match ^[a-z ]+$');
    expect(validateParam(topic, 'attention kernels')).toBeNull();
    expect(validateParam(since, '2026-13')).toBe('since must match ^\\d{4}-\\d{2}-\\d{2}$');
  });

  it('skips a pattern the browser cannot compile, leaving the endpoint to enforce it', () => {
    const rustOnly: ParamFieldSpec = {
      name: 'topic',
      valueType: 'string',
      required: true,
      defaultValue: null,
      pattern: '(?P<year>\\d{4})',
      description: null,
      multiline: false,
      choices: null,
      gate: null,
      choicesFrom: null,
      choicesSnapshot: null,
      allowOther: false,
      placeholderFrom: null,
      placeholderSnapshot: null, confirmFrom: null, confirmSnapshot: null,
    };
    expect(validateParam(rustOnly, 'whatever')).toBeNull();
  });
});

describe('launchBody', () => {
  it('trims values, omits blank optionals and carries the ceilings', () => {
    const body = launchBody(
      specsOf(FIXTURE),
      { topic: '  attention  ', depth: 'deep', since: '', note: '' },
      { maxCost: 4.5, maxTime: ' 30m ', maxQueue: ' 6h ', schemaDigest: 'sha256:beef' }
    );
    expect(body).toEqual({
      params: { topic: 'attention', depth: 'deep' },
      max_cost: 4.5,
      max_time: '30m',
      max_queue: '6h',
      schema_digest: 'sha256:beef',
    });
  });

  it('leaves provider resolution to the controller when no provider is selected', () => {
    const body = launchBody(specsOf(FIXTURE), {}, {
      maxCost: 1,
      maxTime: '90s',
      schemaDigest: 'sha256:beef',
    });
    expect('provider' in body).toBe(false);
    expect('model' in body).toBe(false);
    expect('max_queue' in body, 'a blank queue limit waits as long as it takes').toBe(false);
  });

  it('pins the selected provider and model on launches and option refreshes', () => {
    const ceilings = {
      maxCost: 1,
      maxTime: '30m',
      schemaDigest: 'sha256:beef',
      agent: { provider: ' openai ', model: ' chosen-model ' },
    };
    expect(launchBody(specsOf(FIXTURE), {}, ceilings)).toMatchObject({
      provider: 'openai', model: 'chosen-model',
    });
    expect(refreshBody(ceilings)).toMatchObject({
      provider: 'openai', model: 'chosen-model',
    });
  });

  it('sends a blank required param so the endpoint answers for it', () => {
    const body = launchBody(specsOf(FIXTURE), {}, {
      maxCost: 1,
      maxTime: '90s',
      schemaDigest: 'sha256:beef',
    });
    expect(body.params).toEqual({ topic: '' });
  });
});

describe('mapServerRejection', () => {
  const fields = ['topic', 'depth', 'max_cost', 'max_time'];

  it('pins each refusal to its field', () => {
    const rejection = mapServerRejection(
      {
        error: 'the supplied parameters do not satisfy the playbook\'s schema',
        fields: [
          { field: 'topic', message: '"ATTENTION" does not match "^[a-z ]+$"' },
          { field: 'max_cost', message: 'max_cost 90 is above this controller\'s cap of 25' },
        ],
      },
      fields
    );
    expect(rejection.fieldErrors.get('topic')).toBe('"ATTENTION" does not match "^[a-z ]+$"');
    expect(rejection.fieldErrors.get('max_cost')).toBe(
      'max_cost 90 is above this controller\'s cap of 25'
    );
    expect(rejection.general).toBeNull();
  });

  it('keeps a refusal this form has no input for visible', () => {
    const rejection = mapServerRejection(
      {
        error: 'refused',
        fields: [
          { field: 'smuggled', message: 'additional properties are not allowed' },
          { field: '', message: 'the stored params schema is not a usable JSON Schema' },
        ],
      },
      fields
    );
    expect(rejection.fieldErrors.size).toBe(0);
    expect(rejection.general).toBe(
      'smuggled: additional properties are not allowed\nthe stored params schema is not a usable JSON Schema'
    );
  });

  it('falls back to the plain error bodies the rest of the API answers with', () => {
    expect(mapServerRejection({ error: 'no playbook "survey"' }, fields).general).toBe(
      'no playbook "survey"'
    );
    expect(mapServerRejection('boom', fields).general).toBe('boom');
    expect(mapServerRejection(undefined, fields).general).toBe('Unknown error');
  });
});

describe('ceilings', () => {
  it('holds a cost inside the admin cap', () => {
    expect(clampCeiling(90, 25)).toBe(25);
    expect(clampCeiling(4.5, 25)).toBe(4.5);
    expect(clampCeiling(4.5, null)).toBe(4.5);
    expect(clampCeiling(-1, 25)).toBe(0);
    expect(clampCeiling(Number.NaN, 25)).toBe(0);
  });

  it('reads the engine duration grammar and refuses the rest', () => {
    expect(parseMaxTime('90s')).toBe(90);
    expect(parseMaxTime('30m')).toBe(1800);
    expect(parseMaxTime(' 2h ')).toBe(7200);
    expect(parseMaxTime('45')).toBe(45);
    for (const bad of ['', 'garbage', '10x', '-5', '1.5h', '30 m', '0']) {
      expect(parseMaxTime(bad), bad).toBeNull();
    }
  });

  it('bounds a wall-clock ceiling by the cap', () => {
    expect(validateMaxTime('30m', '4h')).toBeNull();
    expect(validateMaxTime('6h', '4h')).toBe("max_time is above this controller's cap of 4h");
    expect(validateMaxTime('nope', '4h')).toBe('max_time takes a duration like 90s, 30m or 2h');
    expect(validateMaxTime('6h', null)).toBeNull();
  });

  it('takes a queue limit in the same grammar, with no cap', () => {
    expect(validateMaxQueue(' ')).toBeNull();
    expect(validateMaxQueue('48h')).toBeNull();
    expect(validateMaxQueue('soon')).toBe('max_queue takes a duration like 30m or 6h, or stays blank');
  });
});

describe('validateCronExpr', () => {
  it('takes the five-field shape and counts what it got', () => {
    expect(validateCronExpr('  0 6 * * MON-FRI ')).toBeNull();
    expect(validateCronExpr('*/15 * * * *')).toBeNull();
    expect(validateCronExpr('')).toBe('cron_expr is required');
    expect(validateCronExpr('0 6 * *')).toBe(
      'cron_expr takes five fields (minute hour day month weekday), not 4'
    );
    expect(validateCronExpr('0 0 6 * * *')).toBe(
      'cron_expr takes five fields (minute hour day month weekday), not 6'
    );
  });

  it('leaves the grammar to the endpoint', () => {
    expect(validateCronExpr('nope nope nope nope nope')).toBeNull();
  });
});

describe('scheduleBody', () => {
  it('posts the launch document plus the recurrence', () => {
    const body = scheduleBody(
      specsOf(FIXTURE),
      { topic: ' attention ', depth: 'deep', since: '', note: '' },
      {
        maxCost: 4.5,
        maxTime: '30m',
        maxQueue: '6h',
        schemaDigest: 'sha256:beef',
        dispatchTarget: 'wharf',
        agent: { provider: 'openai', model: 'chosen-model' },
      },
      { playbook: 'survey', cronExpr: ' 0 6 * * MON-FRI ', tz: ' America/New_York ' }
    );
    expect(body).toEqual({
      playbook: 'survey',
      params: { topic: 'attention', depth: 'deep' },
      max_cost: 4.5,
      max_time: '30m',
      max_queue: '6h',
      schema_digest: 'sha256:beef',
      dispatch_target: 'wharf',
      provider: 'openai',
      model: 'chosen-model',
      cron_expr: '0 6 * * MON-FRI',
      tz: 'America/New_York',
    });
  });

  it('leaves scheduled firings on configured defaults when no provider is selected', () => {
    const body = scheduleBody(
      specsOf(FIXTURE),
      { topic: 'attention' },
      { maxCost: 1, maxTime: '30m', schemaDigest: 'sha256:beef' },
      { playbook: 'survey', cronExpr: '0 6 * * MON-FRI', tz: 'UTC' }
    );
    expect('provider' in body).toBe(false);
    expect('model' in body).toBe(false);
  });

  it('omits a blank model and clears both fields when the provider is cleared', () => {
    const ceilings = { maxCost: 1, maxTime: '30m', schemaDigest: 'sha256:beef' };
    const recurrence = { playbook: 'survey', cronExpr: '0 6 * * MON-FRI', tz: 'UTC' };
    const providerOnly = scheduleBody([], {}, {
      ...ceilings, agent: { provider: 'openai', model: ' ' },
    }, recurrence);
    expect(providerOnly.provider).toBe('openai');
    expect('model' in providerOnly).toBe(false);
    const inherited = scheduleBody([], {}, {
      ...ceilings, agent: { provider: '', model: 'stale-model' },
    }, recurrence);
    expect('provider' in inherited).toBe(false);
    expect('model' in inherited).toBe(false);
  });
});

describe('previewMatches', () => {
  const recurrence = { playbook: 'survey', cronExpr: ' 0 6 * * * ', tz: ' UTC ' };
  const preview = { cron_expr: '0 6 * * *', tz: 'UTC', firings: ['2026-08-24T06:00:00Z'] };

  it('holds the commit until a preview of these inputs exists', () => {
    expect(previewMatches(null, recurrence)).toBe(false);
    expect(previewMatches(preview, recurrence)).toBe(true);
  });

  it('refuses a preview taken against a different expression or zone', () => {
    expect(previewMatches(preview, { ...recurrence, cronExpr: '0 7 * * *' })).toBe(false);
    expect(previewMatches(preview, { ...recurrence, tz: 'America/New_York' })).toBe(false);
  });

  it('counts an expression with no firing ahead as previewed', () => {
    expect(previewMatches({ ...preview, firings: [] }, recurrence)).toBe(true);
  });
});

describe('runSnapshot', () => {
  it('reads a relaunch prefill off the frozen snapshot', () => {
    expect(
      runSnapshot({
        params: { topic: 'attention', depth: 'deep' },
        max_cost: 12,
        max_time: '2h',
      })
    ).toEqual({
      values: { topic: 'attention', depth: 'deep' }, maxCost: 12, maxTime: '2h', maxQueue: '',
      agent: { provider: '', model: '' },
    });
  });

  it('drops anything that is not a string value, and survives an unusable snapshot', () => {
    expect(runSnapshot({ params: { topic: 'attention', n: 3 }, max_cost: 1, max_time: '90s' }).values).toEqual({
      topic: 'attention',
    });
    expect(runSnapshot({ params: null, max_cost: 1, max_time: '90s' }).values).toEqual({});
    expect(runSnapshot({ params: ['topic'], max_cost: 1, max_time: '90s' }).values).toEqual({});
  });

  it('feeds the form, where a snapshot value beats the pack default and an edit beats both', () => {
    const snapshot = runSnapshot({
      params: { topic: 'attention', depth: 'deep' },
      max_cost: 12,
      max_time: '2h',
      max_queue: '6h',
      agent_provider: 'openai',
      agent_model: 'chosen-model',
    });
    const values = initialValues(specsOf(FIXTURE), snapshot.values);
    expect(values).toEqual({ topic: 'attention', depth: 'deep', since: '2026-01-01', note: '' });
    expect(
      launchBody(specsOf(FIXTURE), { ...values, topic: 'kv cache' }, {
        maxCost: snapshot.maxCost,
        maxTime: snapshot.maxTime,
        maxQueue: snapshot.maxQueue,
        schemaDigest: 'sha256:beef',
        agent: snapshot.agent,
      })
    ).toEqual({
      params: { topic: 'kv cache', depth: 'deep', since: '2026-01-01' },
      max_cost: 12,
      max_time: '2h',
      max_queue: '6h',
      schema_digest: 'sha256:beef',
      provider: 'openai',
      model: 'chosen-model',
    });
  });
});

describe('paramBlocks', () => {
  const spec = (
    name: string,
    valueType: ParamFieldSpec['valueType'],
    enabledBy: string | null = null,
    disabledBy: string | null = null
  ): ParamFieldSpec => ({
    name, valueType, required: false, defaultValue: null, pattern: null, description: null, multiline: false,
    choices: valueType === 'boolean' ? ['true', 'false'] : null,
    gate:
      enabledBy !== null
        ? { condition: { param: enabledBy, value: null }, enables: true }
        : disabledBy !== null
          ? { condition: { param: disabledBy, value: null }, enables: false }
          : null,
    choicesFrom: null, choicesSnapshot: null, allowOther: false, placeholderFrom: null, placeholderSnapshot: null, confirmFrom: null, confirmSnapshot: null,
  });
  const shape = (blocks: ParamBlock[]): string[] =>
    blocks.map((b) => (b.kind === 'field' ? b.spec.name : `${b.gate.name}[${shape(b.blocks).join(',')}]`));

  it('moves a gate to the head of a group at its first gated field and leaves other booleans alone', () => {
    const specs = [
      spec('release', 'string'),
      spec('override', 'boolean'),
      spec('branch', 'string', 'override'),
      spec('tentative', 'boolean'),
      spec('remote', 'string', 'override'),
    ];
    expect(shape(paramBlocks(specs))).toEqual([
      'release',
      'override[branch,remote]',
      'tentative',
    ]);
  });

  it('nests a gated gate inside the group of the param that gates it', () => {
    const specs = [
      spec('prs', 'list'),
      { ...spec('change_type', 'string'), choices: ['bugfix', 'feature'] },
      { ...spec('auto', 'boolean'), gate: { condition: { param: 'change_type', value: 'bugfix' }, enables: true } },
      spec('release', 'string', null, 'auto'),
      spec('component', 'string', null, 'auto'),
      spec('dry_run', 'boolean'),
    ];
    expect(shape(paramBlocks(specs))).toEqual(['prs', 'change_type[auto[release,component]]', 'dry_run']);
  });

  it('groups the fields a gate disables with the ones it enables', () => {
    const specs = [
      spec('auto_release', 'boolean'),
      spec('target_release', 'string', null, 'auto_release'),
      spec('channel', 'string', 'auto_release'),
      spec('target_branch', 'string', null, 'auto_release'),
    ];
    expect(shape(paramBlocks(specs))).toEqual([
      'auto_release[target_release,channel,target_branch]',
    ]);
  });
});
