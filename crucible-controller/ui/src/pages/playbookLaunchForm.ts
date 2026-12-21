import type { components } from '../api/schema';
import {
  launchBoundsFromWire,
  launchBoundsWire,
  type LaunchBounds,
  type LaunchBoundsWire,
} from './launchBounds';
import { isRecord } from '../json';
import { agentPickFields, type AgentPick } from './agentPick';

type LaunchPlaybookBody = components['schemas']['LaunchPlaybookBody'];
type ScheduleBody = components['schemas']['ScheduleBody'];
type SchedulePreviewDto = components['schemas']['SchedulePreviewDto'];

/// One rendered input, narrowed out of the pack's stored JSON Schema. The subset the engine's
/// `plan params` emits is closed — a string-typed property with an optional pattern, default and
/// doc string — so this is the whole vocabulary the form speaks.
/// The declared type, which decides the spelling a value is typed in: a string as itself, an int or
/// number as its digits, a bool as true or false, a list as a JSON array or comma-separated.
export type ParamValueType = 'string' | 'integer' | 'number' | 'boolean' | 'list';

export interface ParamFieldSpec {
  name: string;
  valueType: ParamValueType;
  required: boolean;
  defaultValue: string | null;
  pattern: string | null;
  description: string | null;
  /// Typed in a text area: a string that may span lines, such as a pasted log.
  multiline: boolean;
  /// Picked from a list rather than typed: a declared choice set, or true and false for a bool.
  choices: string[] | null;
  /// The condition that must hold, with its param in effect, for this one to be supplied; greyed
  /// out and omitted otherwise.
  enabledBy: GateCondition | null;
  /// The condition that must not hold, unless its param is out of effect, for this one to be
  /// supplied; greyed out and omitted otherwise.
  disabledBy: GateCondition | null;
  /// The task output the choices come from, and the latest passing run's value of it.
  choicesFrom: ChoicesSource | null;
  choicesSnapshot: Snapshot<string[] | Record<string, string[]>> | null;
  /// The choices are suggestions; any value is accepted.
  allowOther: boolean;
  /// The task output whose value for the key param shows greyed out in the empty input.
  placeholderFrom: ChoicesSource | null;
  placeholderSnapshot: Snapshot<Record<string, string>> | null;
  /// The task output whose message for the key param's value this bool must confirm.
  confirmFrom: ChoicesSource | null;
  confirmSnapshot: Snapshot<Record<string, string>> | null;
}

/// A bool param being true (`value` null), or a string param holding `value`.
export interface GateCondition {
  param: string;
  value: string | null;
}

export interface ChoicesSource {
  task: string;
  field: string;
  /// The string param whose value selects the entry of a keyed output.
  keyedBy: string | null;
}

export interface Snapshot<T> {
  value: T;
  capturedAt: string | null;
}

/// The launch setting that runs only the tasks feeding the form's options.
export const CHOICES_REFRESH = 'choices.refresh';

/// A schema outside the closed subset renders nothing rather than a wrong form: the launch
/// endpoint validates against the same document, so a form that dropped or mistyped a field would
/// only produce refusals the launcher cannot act on.
export type ParsedParamsSchema =
  | { kind: 'form'; specs: ParamFieldSpec[] }
  | { kind: 'unrenderable'; reason: string };

function describe(value: unknown): string {
  return typeof value === 'string' ? value : JSON.stringify(value);
}

function stringField(
  property: Record<string, unknown>,
  key: string
): { ok: true; value: string | null } | { ok: false } {
  const raw = property[key];
  if (raw === undefined || raw === null) return { ok: true, value: null };
  if (typeof raw !== 'string') return { ok: false };
  return { ok: true, value: raw };
}

/// An `x-enabled-by` / `x-disabled-by`: a bool param's name, or `{"<string param>": "<choice>"}`.
function gateField(
  property: Record<string, unknown>,
  key: string
): { ok: true; value: GateCondition | null } | { ok: false } {
  const raw = property[key];
  if (raw === undefined || raw === null) return { ok: true, value: null };
  if (typeof raw === 'string') return { ok: true, value: { param: raw, value: null } };
  if (!isRecord(raw)) return { ok: false };
  const entries = Object.entries(raw);
  const [entry] = entries;
  if (entries.length !== 1 || entry === undefined || typeof entry[1] !== 'string') return { ok: false };
  return { ok: true, value: { param: entry[0], value: entry[1] } };
}

function valueTypeOf(property: Record<string, unknown>): ParamValueType | null {
  switch (property.type) {
    case undefined:
    case 'string':
      return 'string';
    case 'integer':
      return 'integer';
    case 'number':
      return 'number';
    case 'boolean':
      return 'boolean';
    case 'array': {
      const items = property.items;
      return items === undefined || (isRecord(items) && items.type === 'string') ? 'list' : null;
    }
    default:
      return null;
  }
}

function choicesSource(raw: unknown): { ok: true; value: ChoicesSource | null } | { ok: false } {
  if (raw === undefined || raw === null) return { ok: true, value: null };
  if (!isRecord(raw) || typeof raw.task !== 'string' || typeof raw.field !== 'string') return { ok: false };
  if (raw.keyed_by !== undefined && typeof raw.keyed_by !== 'string') return { ok: false };
  return { ok: true, value: { task: raw.task, field: raw.field, keyedBy: raw.keyed_by ?? null } };
}

const isStringList = (value: unknown): value is string[] =>
  Array.isArray(value) && value.every((item) => typeof item === 'string');

/// A snapshot the server attached, when its value has the shape `accepts` admits. A malformed one
/// is dropped: the launch endpoint checks the value against the snapshot it holds either way.
function snapshot<T>(raw: unknown, accepts: (value: unknown) => value is T): Snapshot<T> | null {
  if (!isRecord(raw) || !accepts(raw.value)) return null;
  return { value: raw.value, capturedAt: typeof raw.captured_at === 'string' ? raw.captured_at : null };
}

function keyedOf<T>(accepts: (value: unknown) => value is T) {
  return (value: unknown): value is Record<string, T> =>
    isRecord(value) && Object.values(value).every((entry) => accepts(entry));
}

type ChoicesValue = string[] | Record<string, string[]>;

/// The shape a choices snapshot must have: one list, or one list per value of the key param.
function choicesShape(keyed: boolean) {
  const keyedLists = keyedOf(isStringList);
  return (value: unknown): value is ChoicesValue => (keyed ? keyedLists(value) : isStringList(value));
}

const isKeyedText = keyedOf((value: unknown): value is string => typeof value === 'string');


function boolField(
  property: Record<string, unknown>,
  key: string
): { ok: true; value: boolean } | { ok: false } {
  const raw = property[key];
  if (raw === undefined) return { ok: true, value: false };
  if (typeof raw !== 'boolean') return { ok: false };
  return { ok: true, value: raw };
}

/// A declared default in the spelling the form types it in.
function defaultText(
  raw: unknown,
  valueType: ParamValueType
): { ok: true; value: string | null } | { ok: false } {
  if (raw === undefined || raw === null) return { ok: true, value: null };
  switch (valueType) {
    case 'string':
      return typeof raw === 'string' ? { ok: true, value: raw } : { ok: false };
    case 'integer':
    case 'number':
      return typeof raw === 'number' ? { ok: true, value: String(raw) } : { ok: false };
    case 'boolean':
      return typeof raw === 'boolean' ? { ok: true, value: String(raw) } : { ok: false };
    case 'list':
      return Array.isArray(raw) && raw.every((item) => typeof item === 'string')
        ? { ok: true, value: JSON.stringify(raw) }
        : { ok: false };
  }
}

/// What a value of this type is typed as, for a field hint and a refusal.
export function spellingOf(valueType: ParamValueType): string | null {
  switch (valueType) {
    case 'string':
      return null;
    case 'integer':
      return 'a whole number';
    case 'number':
      return 'a number';
    case 'boolean':
      return 'true or false';
    case 'list':
      return 'a JSON array of strings, or comma-separated';
  }
}

/// The entries a list value names, read the way the engine reads it: a JSON array, or comma-separated.
export function listEntries(text: string): string[] {
  if (!text.trimStart().startsWith('[')) return text.split(',').map((item) => item.trim());
  try {
    const parsed: unknown = JSON.parse(text);
    return isStringList(parsed) ? parsed : [];
  } catch {
    return [];
  }
}

/// Whether `text` reads as `valueType`, mirroring the engine's reader. The endpoint checks again with
/// the reader itself.
function readsAs(valueType: ParamValueType, text: string): boolean {
  switch (valueType) {
    case 'string':
      return true;
    case 'integer':
      return /^[+-]?\d+$/.test(text) && Math.abs(Number(text)) <= 2147483647;
    case 'number':
      return text.length > 0 && Number.isFinite(Number(text));
    case 'boolean':
      return ['true', 'True', 'false', 'False'].includes(text);
    case 'list':
      if (!text.trimStart().startsWith('[')) return true;
      try {
        const parsed: unknown = JSON.parse(text);
        return Array.isArray(parsed) && parsed.every((item) => typeof item === 'string');
      } catch {
        return false;
      }
  }
}

export function parseParamsSchema(schema: unknown): ParsedParamsSchema {
  if (!isRecord(schema)) return { kind: 'unrenderable', reason: 'the schema is not an object' };
  const type = schema.type;
  if (type !== undefined && type !== 'object') {
    return { kind: 'unrenderable', reason: `the schema declares type ${describe(type)}, not object` };
  }
  const properties = schema.properties;
  if (properties === undefined) return { kind: 'form', specs: [] };
  if (!isRecord(properties)) {
    return { kind: 'unrenderable', reason: 'the schema properties are not an object' };
  }
  const requiredRaw = schema.required;
  if (requiredRaw !== undefined && !(Array.isArray(requiredRaw) && requiredRaw.every((r) => typeof r === 'string'))) {
    return { kind: 'unrenderable', reason: 'the schema required list is not an array of names' };
  }
  const required = new Set<string>(requiredRaw ?? []);
  const orderRaw = schema['x-order'];
  if (orderRaw !== undefined && !(Array.isArray(orderRaw) && orderRaw.every((n) => typeof n === 'string'))) {
    return { kind: 'unrenderable', reason: 'the schema x-order is not an array of names' };
  }

  const specs: ParamFieldSpec[] = [];
  for (const [name, raw] of Object.entries(properties)) {
    if (!isRecord(raw)) {
      return { kind: 'unrenderable', reason: `param ${name} is not an object` };
    }
    const valueType = valueTypeOf(raw);
    if (valueType === null) {
      return {
        kind: 'unrenderable',
        reason: `param ${name} is typed ${describe(raw.type)}; the form renders strings, numbers, bools, and lists of strings`,
      };
    }
    const defaultValue = defaultText(raw.default, valueType);
    if (!defaultValue.ok) {
      return { kind: 'unrenderable', reason: `param ${name} has a default that is not its type` };
    }
    const pattern = stringField(raw, 'pattern');
    if (!pattern.ok) {
      return { kind: 'unrenderable', reason: `param ${name} has a non-string pattern` };
    }
    const multiline = boolField(raw, 'x-multiline');
    if (!multiline.ok) {
      return { kind: 'unrenderable', reason: `param ${name} has a non-boolean x-multiline` };
    }
    if (multiline.value && valueType !== 'string') {
      return { kind: 'unrenderable', reason: `param ${name} is multiline but not a string` };
    }
    let choices: string[] | null = valueType === 'boolean' ? ['true', 'false'] : null;
    const listed: unknown =
      valueType === 'list' ? (isRecord(raw.items) ? raw.items.enum : undefined) : (raw.enum ?? raw['x-choices']);
    if (listed !== undefined) {
      const spelled = Array.isArray(listed)
        ? listed.map((item) => defaultText(item, valueType === 'list' ? 'string' : valueType))
        : [];
      if (spelled.length === 0 || spelled.some((item) => !item.ok || item.value === null)) {
        return { kind: 'unrenderable', reason: `param ${name} has choices that are not a nonempty list of its type` };
      }
      choices = spelled.map((item) => (item.ok ? (item.value ?? '') : ''));
    }
    const enabledBy = gateField(raw, 'x-enabled-by');
    const disabledBy = gateField(raw, 'x-disabled-by');
    if (!enabledBy.ok || !disabledBy.ok) {
      return { kind: 'unrenderable', reason: `param ${name} has an x-enabled-by or x-disabled-by this form does not read` };
    }
    if (enabledBy.value !== null && disabledBy.value !== null) {
      return { kind: 'unrenderable', reason: `param ${name} is both enabled and disabled by a gate` };
    }
    for (const [verb, condition] of [['enabled', enabledBy.value], ['disabled', disabledBy.value]] as const) {
      if (condition === null) continue;
      const gate = properties[condition.param];
      if (condition.value === null && !(isRecord(gate) && gate.type === 'boolean')) {
        return { kind: 'unrenderable', reason: `param ${name} is ${verb} by ${condition.param}, which is not a declared bool` };
      }
      if (condition.value !== null && !(isRecord(gate) && valueTypeOf(gate) === 'string')) {
        return { kind: 'unrenderable', reason: `param ${name} is ${verb} by ${condition.param}, which is not a declared string` };
      }
    }
    const choicesSpec = choicesSource(raw['x-choices-from']);
    const placeholderSpec = choicesSource(raw['x-placeholder-from']);
    const confirmSpec = choicesSource(raw['x-confirm-from']);
    if (!choicesSpec.ok || !placeholderSpec.ok || !confirmSpec.ok) {
      return { kind: 'unrenderable', reason: `param ${name} names its options' task output in a shape this form does not read` };
    }
    const choicesFrom = choicesSpec.value;
    const placeholderFrom = placeholderSpec.value;
    const confirmFrom = confirmSpec.value;
    if (confirmFrom !== null && (valueType !== 'boolean' || confirmFrom.keyedBy === null)) {
      return { kind: 'unrenderable', reason: `param ${name} confirms a task output but is not a keyed bool` };
    }
    for (const source of [choicesFrom, placeholderFrom, confirmFrom]) {
      const key = source?.keyedBy;
      if (key !== undefined && key !== null && !(isRecord(properties[key]) && valueTypeOf(properties[key]) === 'string')) {
        return { kind: 'unrenderable', reason: `param ${name} is keyed by ${key}, which is not a declared string` };
      }
    }
    const allowOther = boolField(raw, 'x-allow-other');
    if (!allowOther.ok) {
      return { kind: 'unrenderable', reason: `param ${name} has a non-boolean x-allow-other` };
    }
    const keyedChoices = choicesFrom?.keyedBy !== undefined && choicesFrom.keyedBy !== null;
    const description = stringField(raw, 'description');
    specs.push({
      name,
      valueType,
      required: required.has(name),
      defaultValue: defaultValue.value,
      pattern: pattern.value,
      description: description.ok ? description.value : null,
      multiline: multiline.value,
      choices,
      enabledBy: enabledBy.value,
      disabledBy: disabledBy.value,
      choicesFrom,
      choicesSnapshot:
        choicesFrom === null ? null : snapshot(raw['x-choices-snapshot'], choicesShape(keyedChoices)),
      allowOther: allowOther.value,
      placeholderFrom,
      placeholderSnapshot: placeholderFrom === null ? null : snapshot(raw['x-placeholder-snapshot'], isKeyedText),
      confirmFrom,
      confirmSnapshot: confirmFrom === null ? null : snapshot(raw['x-confirm-snapshot'], isKeyedText),
    });
  }
  if (orderRaw !== undefined) {
    const rank = new Map<string, number>(orderRaw.map((name: string, index: number) => [name, index]));
    const last = orderRaw.length;
    specs.sort((a, b) => (rank.get(a.name) ?? last) - (rank.get(b.name) ?? last));
  }
  return { kind: 'form', specs };
}

/// The form's starting values: every declared param present, defaults filled in, and a prefill
/// (a relaunch's frozen snapshot) winning over both.
export function initialValues(
  specs: readonly ParamFieldSpec[],
  prefill?: Readonly<Record<string, string>>
): Record<string, string> {
  const values: Record<string, string> = {};
  for (const spec of specs) {
    const prefilled = prefill?.[spec.name];
    values[spec.name] = prefilled ?? spec.defaultValue ?? '';
  }
  return values;
}

/// One block of the rendered form: a lone field, or a gate with the blocks it gates.
export type ParamBlock =
  | { kind: 'field'; spec: ParamFieldSpec }
  | { kind: 'gated'; gate: ParamFieldSpec; blocks: ParamBlock[] };

interface Gate {
  condition: GateCondition;
  enables: boolean;
}

function gateOf(spec: ParamFieldSpec): Gate | null {
  if (spec.enabledBy !== null) return { condition: spec.enabledBy, enables: true };
  if (spec.disabledBy !== null) return { condition: spec.disabledBy, enables: false };
  return null;
}

/// The form's blocks in declaration order. A param another field names in enabled_by or
/// disabled_by renders once, as the head of a group at its first gated field's position, so the
/// gate sits with what it switches; a gate that is itself gated heads a group nested in its own
/// gate's group.
export function paramBlocks(specs: readonly ParamFieldSpec[]): ParamBlock[] {
  const heads = new Map(
    specs
      .filter((spec) => specs.some((other) => gateOf(other)?.condition.param === spec.name))
      .map((spec) => [spec.name, spec])
  );
  const groups = new Map<string, ParamBlock[]>();
  const blocks: ParamBlock[] = [];
  const place = (block: ParamBlock, spec: ParamFieldSpec, seen: ReadonlySet<string>): void => {
    const head = heads.get(gateOf(spec)?.condition.param ?? '');
    if (head === undefined || seen.has(head.name)) {
      blocks.push(block);
      return;
    }
    const group = groups.get(head.name);
    if (group !== undefined) {
      group.push(block);
      return;
    }
    const opened: ParamBlock[] = [block];
    groups.set(head.name, opened);
    place({ kind: 'gated', gate: head, blocks: opened }, head, new Set([...seen, head.name]));
  };
  for (const spec of specs) {
    if (!heads.has(spec.name)) place({ kind: 'field', spec }, spec, new Set([spec.name]));
  }
  for (const head of heads.values()) {
    if (!groups.has(head.name)) place({ kind: 'field', spec: head }, head, new Set([head.name]));
  }
  return blocks;
}

/// The params a launch takes: one is in effect when it is ungated, or its gate param is in effect
/// and admits it. A gate param out of effect admits a disabled_by param and excludes an
/// enabled_by one.
export function inEffect(specs: readonly ParamFieldSpec[], values: Readonly<Record<string, string>>): Set<string> {
  const byName = new Map(specs.map((spec) => [spec.name, spec]));
  const taken = new Map<string, boolean>();
  const resolve = (name: string, path: ReadonlySet<string>): boolean => {
    const known = taken.get(name);
    if (known !== undefined) return known;
    const spec = byName.get(name);
    const gate = spec === undefined ? null : gateOf(spec);
    if (gate === null) return true;
    if (path.has(name)) return false;
    const param = gate.condition.param;
    const holds =
      resolve(param, new Set([...path, name])) &&
      (gate.condition.value === null
        ? (values[param] ?? '').trim().toLowerCase() === 'true'
        : (values[param] ?? '').trim() === gate.condition.value);
    const admitted = holds === gate.enables;
    taken.set(name, admitted);
    return admitted;
  };
  return new Set(specs.map((spec) => spec.name).filter((name) => resolve(name, new Set())));
}

/// The values the form offers for this param right now: its declared choices, or the latest
/// snapshot of the task output it reads, narrowed to the key param's value when it is keyed. Null
/// when there is no list to offer, so the param is typed.
export function offeredChoices(
  spec: ParamFieldSpec,
  values: Readonly<Record<string, string>>
): string[] | null {
  if (spec.choices !== null) return spec.choices;
  const snap = spec.choicesSnapshot;
  if (snap === null) return null;
  if (Array.isArray(snap.value)) return snap.value;
  const key = spec.choicesFrom?.keyedBy;
  return key === undefined || key === null ? null : (snap.value[(values[key] ?? '').trim()] ?? []);
}

/// What the empty input shows greyed out: the pack's own pick for the key param's value.
export function placeholderFor(spec: ParamFieldSpec, values: Readonly<Record<string, string>>): string | null {
  const key = spec.placeholderFrom?.keyedBy;
  if (spec.placeholderSnapshot === null || key === undefined || key === null) return null;
  return spec.placeholderSnapshot.value[(values[key] ?? '').trim()] ?? null;
}

export type Confirmation = { kind: 'needed'; message: string } | { kind: 'hidden' } | { kind: 'optional' };

/// Whether a confirming bool is asked for: `needed`, with the message to confirm, when the snapshot
/// holds one for the key param's value; `hidden` when it does not; `optional` before the task has
/// passed. Null for any other param.
export function confirmation(spec: ParamFieldSpec, values: Readonly<Record<string, string>>): Confirmation | null {
  const key = spec.confirmFrom?.keyedBy;
  if (key === undefined || key === null) return null;
  if (spec.confirmSnapshot === null) return { kind: 'optional' };
  const message = (spec.confirmSnapshot.value[(values[key] ?? '').trim()] ?? '').trim();
  return message === '' ? { kind: 'hidden' } : { kind: 'needed', message };
}

/// Each task the form's options come from, with the capture time of its snapshot, or `passed`
/// false before it has one.
export function optionSources(specs: readonly ParamFieldSpec[]): OptionSource[] {
  const byTask = new Map<string, OptionSource>();
  const note = (from: ChoicesSource | null, snap: Snapshot<unknown> | null) => {
    if (from === null || byTask.get(from.task)?.passed === true) return;
    byTask.set(from.task, { task: from.task, passed: snap !== null, capturedAt: snap?.capturedAt ?? null });
  };
  for (const spec of specs) {
    note(spec.choicesFrom, spec.choicesSnapshot);
    note(spec.placeholderFrom, spec.placeholderSnapshot);
    note(spec.confirmFrom, spec.confirmSnapshot);
  }
  return [...byTask.values()];
}

export interface OptionSource {
  task: string;
  passed: boolean;
  capturedAt: string | null;
}

/// Whether the pack has options computed by a task, which a refresh launch recomputes.
export function refreshable(specs: readonly ParamFieldSpec[]): boolean {
  return specs.some((spec) => spec.choicesFrom !== null || spec.placeholderFrom !== null || spec.confirmFrom !== null);
}

/// Whether a param is in effect, so its value is taken; see [`inEffect`].
export function isEnabled(
  spec: ParamFieldSpec,
  specs: readonly ParamFieldSpec[],
  values: Readonly<Record<string, string>>
): boolean {
  return inEffect(specs, values).has(spec.name);
}

/// The values a launch binds, with a param out of effect reading as its default. Keyed options
/// read their key from these, not from what a greyed-out input still holds.
export function boundValues(
  specs: readonly ParamFieldSpec[],
  values: Readonly<Record<string, string>>
): Record<string, string> {
  const taken = inEffect(specs, values);
  const bound = { ...values };
  for (const spec of specs) {
    if (!taken.has(spec.name)) bound[spec.name] = spec.defaultValue ?? '';
  }
  return bound;
}

/// Client-side convenience only. An unanchored `new RegExp` matches JSON Schema semantics, and a
/// pattern the browser cannot compile (Rust-regex syntax the engine accepts) checks nothing here
/// rather than failing a value the endpoint would have taken.
export function validateParam(
  spec: ParamFieldSpec,
  value: string,
  values?: Readonly<Record<string, string>>,
  specs?: readonly ParamFieldSpec[]
): string | null {
  if (values !== undefined && specs !== undefined && !isEnabled(spec, specs, values)) return null;
  const confirm = values === undefined ? null : confirmation(spec, values);
  if (confirm?.kind === 'hidden') return null;
  const trimmed = value.trim();
  if (confirm?.kind === 'needed' && trimmed.toLowerCase() !== 'true') {
    return 'Check this box to launch';
  }
  if (trimmed.length === 0) {
    return spec.required ? `${spec.name} is required` : null;
  }
  if (!readsAs(spec.valueType, trimmed)) {
    return `${spec.name} must be ${spellingOf(spec.valueType) ?? 'text'}`;
  }
  const offered = spec.allowOther ? null : offeredChoices(spec, values ?? {});
  if (offered !== null && spec.valueType === 'list') {
    const entries = listEntries(trimmed);
    const outside = entries.find((entry) => !offered.includes(entry));
    if (outside !== undefined) return `${spec.name} entries must be among ${offered.join(', ')}`;
    if (new Set(entries).size !== entries.length) return `${spec.name} lists an entry twice`;
    return null;
  }
  if (offered !== null && !offered.includes(spec.valueType === 'boolean' ? trimmed.toLowerCase() : trimmed)) {
    return offered.length === 0
      ? `${spec.name} has no options for this ${spec.choicesFrom?.keyedBy ?? 'launch'}`
      : `${spec.name} must be one of ${offered.join(', ')}`;
  }
  if (spec.pattern === null) return null;
  let re: RegExp;
  try {
    re = new RegExp(spec.pattern);
  } catch {
    return null;
  }
  return re.test(trimmed) ? null : `${spec.name} must match ${spec.pattern}`;
}

export interface LaunchCeilings extends LaunchBounds {
  schemaDigest: string;
  /// The cluster to dispatch onto. Blank omits the field, which selects the controller's default.
  dispatchTarget?: string;
  agent?: AgentPick;
}

/// The declared params, trimmed. Blank optional params are omitted, not sent empty: a pack that
/// declares a pattern would refuse the empty string, and an absent optional is what "unset" means.
export function trimmedParams(
  specs: readonly ParamFieldSpec[],
  values: Readonly<Record<string, string>>
): Record<string, string> {
  const params: Record<string, string> = {};
  const bound = boundValues(specs, values);
  const taken = inEffect(specs, values);
  for (const spec of specs) {
    const value = (values[spec.name] ?? '').trim();
    const hidden = confirmation(spec, bound)?.kind === 'hidden';
    if (!taken.has(spec.name) || hidden || (value.length === 0 && !spec.required)) continue;
    params[spec.name] = value;
  }
  return params;
}

/// Build the launch POST body.
export function launchBody(
  specs: readonly ParamFieldSpec[],
  values: Readonly<Record<string, string>>,
  ceilings: LaunchCeilings
): LaunchPlaybookBody {
  return bodyOf(trimmedParams(specs, values), ceilings);
}

/// The launch POST body of a refresh: no params, only the setting that runs the option tasks.
export function refreshBody(ceilings: LaunchCeilings): LaunchPlaybookBody {
  return bodyOf({ [CHOICES_REFRESH]: 'true' }, ceilings);
}

function bodyOf(params: Record<string, string>, ceilings: LaunchCeilings): LaunchPlaybookBody {
  const target = (ceilings.dispatchTarget ?? '').trim();
  return {
    params,
    ...launchBoundsWire(ceilings),
    schema_digest: ceilings.schemaDigest,
    ...(target === '' ? {} : { dispatch_target: target }),
    ...agentPickFields(ceilings.agent),
  };
}

export interface ServerRejection {
  fieldErrors: Map<string, string>;
  general: string | null;
}

function generalOnly(message: string): ServerRejection {
  return { fieldErrors: new Map(), general: message };
}

/// Split a refused launch into the messages that belong on inputs and the ones that do not. A
/// rejection naming a field this form does not render (a digest that drifted under the launcher)
/// still reaches the launcher, in the general block.
export function mapServerRejection(err: unknown, fields: readonly string[]): ServerRejection {
  if (!isRecord(err)) {
    return generalOnly(typeof err === 'string' ? err : 'Unknown error');
  }
  const error = typeof err.error === 'string' ? err.error : null;
  const raw = err.fields;
  if (!Array.isArray(raw)) {
    return generalOnly(error ?? (err instanceof Error ? err.message : JSON.stringify(err)));
  }
  const known = new Set(fields);
  const fieldErrors = new Map<string, string>();
  const orphans: string[] = [];
  for (const entry of raw) {
    if (!isRecord(entry)) continue;
    const { field, message } = entry;
    if (typeof message !== 'string') continue;
    const name = typeof field === 'string' ? field : '';
    if (name.length > 0 && known.has(name) && !fieldErrors.has(name)) {
      fieldErrors.set(name, message);
    } else {
      orphans.push(name.length > 0 ? `${name}: ${message}` : message);
    }
  }
  const general = orphans.length > 0 ? orphans.join('\n') : fieldErrors.size > 0 ? null : error;
  return { fieldErrors, general };
}

/// Hold a ceiling inside the admin cap. The endpoint refuses anything above it, so the input
/// never offers a value that cannot be launched.
export function clampCeiling(input: number, cap: number | null): number {
  if (!Number.isFinite(input) || input <= 0) return 0;
  if (cap === null || !Number.isFinite(cap)) return input;
  return Math.min(input, cap);
}

/// The engine's duration grammar (`90s`, `30m`, `2h`, a bare count of seconds), in seconds. Null
/// for anything outside it, which is exactly what `MaxTime::parse` refuses.
export function parseMaxTime(text: string): number | null {
  const match = /^(\d+)([smh]?)$/.exec(text.trim());
  if (match === null) return null;
  const count = Number(match[1]);
  if (count <= 0) return null;
  const unit = match[2];
  const scale = unit === 'h' ? 3600 : unit === 'm' ? 60 : 1;
  return count * scale;
}

export function validateMaxTime(value: string, cap: string | null): string | null {
  const secs = parseMaxTime(value);
  if (secs === null) return 'max_time takes a duration like 90s, 30m or 2h';
  if (cap === null) return null;
  const capSecs = parseMaxTime(cap);
  if (capSecs !== null && secs > capSecs) return `max_time is above this controller's cap of ${cap}`;
  return null;
}

/// The queue limit takes the same grammar as `max_time`, and no cap: blank waits as long as it takes.
export function validateMaxQueue(value: string): string | null {
  if (value.trim() === '') return null;
  return parseMaxTime(value) === null ? 'max_queue takes a duration like 30m or 6h, or stays blank' : null;
}

/// What the form fires: one launch now, or a schedule that fires it repeatedly. The values and
/// ceilings are the same document either way.
export type LaunchMode = 'now' | 'schedule';

/// The recurring half of a scheduled launch.
export interface Recurrence {
  playbook: string;
  cronExpr: string;
  tz: string;
}

const CRON_FIELDS = 5;

/// Client-side convenience only, and only for the field count: the endpoint parses the grammar
/// (ranges, steps, lists, `L`, `#`) and answers for anything this shape check lets through.
export function validateCronExpr(expr: string): string | null {
  const fields = expr.trim().split(/\s+/).filter((field) => field.length > 0);
  if (fields.length === 0) return 'cron_expr is required';
  if (fields.length !== CRON_FIELDS) {
    return `cron_expr takes five fields (minute hour day month weekday), not ${fields.length}`;
  }
  return null;
}

/// Build the schedule POST body. Values, ceilings and digest come from the same document a
/// run-now launch posts, so a schedule cannot be authorized on anything the launch path would
/// have refused.
export function scheduleBody(
  specs: readonly ParamFieldSpec[],
  values: Readonly<Record<string, string>>,
  ceilings: LaunchCeilings,
  recurrence: Recurrence
): ScheduleBody {
  const launch = launchBody(specs, values, ceilings);
  return {
    playbook: recurrence.playbook,
    params: launch.params,
    ...launchBoundsWire(ceilings),
    schema_digest: launch.schema_digest,
    ...(launch.dispatch_target === undefined ? {} : { dispatch_target: launch.dispatch_target }),
    ...agentPickFields(ceilings.agent),
    cron_expr: recurrence.cronExpr.trim(),
    tz: recurrence.tz.trim(),
  };
}

/// Whether a preview describes the recurrence now in the form. Firings are computed server-side,
/// so one taken against a different expression or zone says nothing about what this schedule would
/// do, and the form withholds the commit until a matching preview is in hand.
export function previewMatches(
  preview: SchedulePreviewDto | null,
  recurrence: Recurrence
): boolean {
  if (preview === null) return false;
  return (
    preview.cron_expr === recurrence.cronExpr.trim() && preview.tz === recurrence.tz.trim()
  );
}

/// The zone the browser is in, as the form's starting guess. The endpoint reads the expression in
/// whatever zone is posted, so this is a default, not an interpretation.
export function browserTimeZone(): string {
  const zone = Intl.DateTimeFormat().resolvedOptions().timeZone;
  return zone.length > 0 ? zone : 'UTC';
}

/// A launch's frozen authorization, as form state.
export interface RunSnapshot extends LaunchBounds {
  /// Blank when the launch waited as long as it took.
  maxQueue: string;
  values: Record<string, string>;
  agent: AgentPick;
}

/// Read a relaunch's prefill out of a launch row. `params` is opaque JSONB on the wire, so string
/// values are narrowed out of it and anything else is dropped rather than stringified into an
/// input the relaunch would then post back as a value nobody wrote.
export function runSnapshot(
  run: LaunchBoundsWire & {
    params: unknown;
    agent_provider?: string | null;
    agent_model?: string | null;
  }
): RunSnapshot {
  const values: Record<string, string> = {};
  if (isRecord(run.params)) {
    for (const [name, value] of Object.entries(run.params)) {
      if (typeof value === 'string') values[name] = value;
    }
  }
  return {
    values,
    ...launchBoundsFromWire(run),
    agent: { provider: run.agent_provider ?? '', model: run.agent_model ?? '' },
  };
}
