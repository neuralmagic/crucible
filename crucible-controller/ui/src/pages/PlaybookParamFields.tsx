import { useState, type ReactNode } from 'react';
import { Mono } from '../ui';
import { CheckField, CheckGroupField, FormGrid, SelectField, TextAreaField, TextField } from './formControls';
import {
  boundValues,
  confirmation,
  inEffect,
  listEntries,
  offeredChoices,
  paramBlocks,
  placeholderFor,
  spellingOf,
  type ParamBlock,
  type ParamFieldSpec,
} from './playbookLaunchForm';

/// The select entry that switches an open choice to a typed value. Not a value any choice can
/// take: the form never submits it.
const OTHER = '\u0000other';

export interface PlaybookParamFieldsProps {
  idPrefix: string;
  specs: readonly ParamFieldSpec[];
  values: Readonly<Record<string, string>>;
  errors: ReadonlyMap<string, string>;
  onChange: (name: string, value: string) => void;
  onBlur: (name: string) => void;
}

/// The pack's declared params, one input each. Page-independent because the schedule form and the
/// ask forms render the same document. A param that gates other fields heads a group of the fields
/// it gates, a boolean as a checkbox.
export function PlaybookParamFields({
  idPrefix,
  specs,
  values,
  errors,
  onChange,
  onBlur,
}: PlaybookParamFieldsProps) {
  const first = specs[0]?.name;
  const [typing, setTyping] = useState<ReadonlySet<string>>(new Set());
  const setTypingFor = (name: string, on: boolean) => {
    setTyping((current) => {
      const next = new Set(current);
      if (on) next.add(name);
      else next.delete(name);
      return next;
    });
  };
  const taken = inEffect(specs, values);
  const bound = boundValues(specs, values, taken);
  const input = (spec: ParamFieldSpec) => {
    const field = {
      id: `${idPrefix}-param-${spec.name}`,
      label: <Mono size="label">{spec.name}</Mono>,
      required: spec.required,
      disabled: !taken.has(spec.name),
      mono: true,
      autoFocus: spec.name === first,
      value: values[spec.name] ?? '',
      onChange: (value: string) => {
        onChange(spec.name, value);
      },
      onBlur: () => {
        onBlur(spec.name);
      },
      error: errors.get(spec.name) ?? null,
      hint:
        spec.description ??
        (spec.pattern !== null ? `Must match ${spec.pattern}` : (spellingOf(spec.valueType) ?? undefined)),
    };
    const confirm = confirmation(spec, bound);
    if (confirm?.kind === 'hidden') return null;
    if (confirm !== null) {
      return (
        <CheckField
          key={spec.name}
          id={field.id}
          label={field.label}
          required={confirm.kind === 'needed'}
          checked={field.value.trim().toLowerCase() === 'true'}
          onChange={(checked) => {
            onChange(spec.name, checked ? 'true' : 'false');
          }}
          description={confirm.kind === 'needed' ? confirm.message : (spec.description ?? undefined)}
          error={field.error}
        />
      );
    }
    const offered = offeredChoices(spec, bound);
    const placeholder = placeholderFor(spec, bound) ?? undefined;
    if (offered !== null && spec.valueType === 'list') {
      const text = field.value.trim();
      const checked = text === '' ? [] : listEntries(text);
      return (
        <CheckGroupField
          key={spec.name}
          id={field.id}
          label={field.label}
          required={field.required}
          disabled={field.disabled}
          hint={spec.description ?? undefined}
          error={field.error}
          options={offered}
          checked={checked}
          onToggle={(choice, on) => {
            const next = on ? [...checked, choice] : checked.filter((entry) => entry !== choice);
            onChange(spec.name, JSON.stringify(offered.filter((entry) => next.includes(entry))));
          }}
        />
      );
    }
    if (offered !== null) {
      const value = field.value;
      const listed = offered.includes(value);
      const other = spec.allowOther && (typing.has(spec.name) || (value !== '' && !listed));
      const blank = spec.required && spec.defaultValue !== null && listed ? [] : [{ value: '', label: spec.required ? 'Select…' : placeholder || '—' }];
      const stale = !listed && value !== '' && !spec.allowOther ? [{ value, label: `${value} (not offered)` }] : [];
      const options = [
        ...blank,
        ...offered.map((choice) => ({ value: choice, label: choice })),
        ...stale,
        ...(spec.allowOther ? [{ value: OTHER, label: 'Other…' }] : []),
      ];
      return (
        <div key={spec.name} className="grid gap-2">
          <SelectField
            {...field}
            value={other ? OTHER : value}
            options={options}
            onChange={(picked) => {
              setTypingFor(spec.name, picked === OTHER);
              onChange(spec.name, picked === OTHER ? '' : picked);
            }}
          />
          {other ? (
            <TextField
              {...field}
              id={`${field.id}-other`}
              label={<Mono size="label">{spec.name} (other)</Mono>}
              autoFocus={typing.has(spec.name)}
              placeholder={placeholder}
              hint={undefined}
            />
          ) : null}
        </div>
      );
    }
    return spec.multiline ? (
      <TextAreaField key={spec.name} rows={8} {...field} />
    ) : (
      <TextField key={spec.name} {...field} placeholder={placeholder} />
    );
  };
  const render = (block: ParamBlock): ReactNode =>
    block.kind === 'field' ? (
      input(block.spec)
    ) : (
      <fieldset key={block.gate.name} className="m-0 grid gap-4 border border-rule-hard p-3">
        {block.gate.valueType === 'boolean' ? (
          <CheckField
            id={`${idPrefix}-param-${block.gate.name}`}
            label={<Mono size="label">{block.gate.name}</Mono>}
            checked={(values[block.gate.name] ?? '').trim().toLowerCase() === 'true'}
            disabled={!taken.has(block.gate.name)}
            onChange={(checked) => {
              onChange(block.gate.name, checked ? 'true' : 'false');
            }}
            description={block.gate.description ?? undefined}
          />
        ) : (
          input(block.gate)
        )}
        {block.blocks.map(render)}
      </fieldset>
    );
  return <FormGrid>{paramBlocks(specs).map(render)}</FormGrid>;
}
