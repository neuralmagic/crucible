export function withinExecution(name: string, scope: string): boolean {
  return name === scope || name.startsWith(`${scope}/`) || name.startsWith(`${scope}[`);
}

export function executionPath(raw: string, blocks: ReadonlySet<string>): { template: string; parent: string | null } | null {
  let offset = 0;
  let template = '';
  let parent: string | null = null;
  while (offset < raw.length) {
    const rest = raw.slice(offset);
    const end = [rest.indexOf('['), rest.indexOf('/')].filter((i) => i >= 0).reduce((a, b) => Math.min(a, b), rest.length);
    const name = rest.slice(0, end);
    if (name === '') return null;
    template = template === '' ? name : `${template}/${name}`;
    if (!blocks.has(template)) {
      const open = rest.indexOf('[');
      if (open < 0) return rest.includes('/') ? null : { template, parent };
      if (!rest.endsWith(']') || rest.slice(0, open).includes('/') || open + 2 === rest.length) return null;
      return { template, parent };
    }
    offset += end;
    if (raw[offset] === '[') {
      const close = raw.indexOf(']', offset + 1);
      if (close <= offset + 1 || raw.slice(offset + 1, close).includes('[')) return null;
      offset = close + 1;
    }
    if (offset === raw.length) return { template, parent };
    if (raw[offset] !== '/') return null;
    parent = raw.slice(0, offset);
    offset += 1;
  }
  return null;
}
