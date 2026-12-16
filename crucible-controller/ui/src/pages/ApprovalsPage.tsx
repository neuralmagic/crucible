import { $api } from '../api/client';
import type { components } from '../api/schema';
import { useLiveEvents } from '../api/useLiveEvents';
import {
  createDataColumnHelper,
  DataTable,
  Empty,
  Identifier,
  Mono,
  PageHeader,
  QueryState,
  Section,
  SectionHeader,
  Status,
  statusTone,
  useDataTable,
} from '../ui';
import { DecisionsSection } from './DecisionsSection';

type PendingImportDto = components['schemas']['PendingImportDto'];

const importHelper = createDataColumnHelper<PendingImportDto>();

const importColumns = importHelper.columns([
  importHelper.accessor('id', {
    header: 'Import',
    enableSorting: false,
    meta: { pad: 'tight', shrink: true },
    cell: ({ getValue }) => (
      <Identifier to={`/playbooks/import/${getValue()}`} title={getValue()}>
        {getValue().slice(0, 8)}
      </Identifier>
    ),
  }),
  importHelper.accessor('repo', {
    header: 'Repo',
    enableSorting: false,
    meta: { className: 'font-mono text-data text-ink-2' },
    cell: ({ row, getValue }) =>
      row.original.path === '' ? getValue() : `${getValue()} · ${row.original.path}`,
  }),
  importHelper.accessor('rev', {
    header: 'Pinned at',
    enableSorting: false,
    meta: { shrink: true, className: 'font-mono text-data text-ink-2' },
    cell: ({ getValue }) => getValue().slice(0, 12),
  }),
  importHelper.accessor('proposed_by', {
    header: 'Proposed by',
    enableSorting: false,
    meta: { shrink: true, className: 'font-mono text-data' },
    cell: ({ getValue }) => getValue() ?? '—',
  }),
  importHelper.accessor('compiles', {
    header: 'Engine',
    enableSorting: false,
    meta: { shrink: true },
    cell: ({ row, getValue }) =>
      getValue() ? (
        <Status status="compiles" tone={statusTone('green')} />
      ) : (
        <Mono size="micro" weight="bold" uppercase tone="red" className="border border-red px-1">
          {`${String(row.original.diagnostics)} diagnostics`}
        </Mono>
      ),
  }),
]);

const EMPTY_IMPORTS: PendingImportDto[] = [];

export function ApprovalsPage() {
  useLiveEvents();

  const approvals = $api.useQuery('get', '/api/approvals');
  const imports = approvals.data?.pending_imports ?? EMPTY_IMPORTS;

  const importTable = useDataTable({
    columns: importColumns,
    data: imports,
    getRowId: (row) => row.id,
  });

  return (
    <>
      <PageHeader eyebrow="Queue" title="Approvals" description="Decisions waiting on a human and packs proposed for the registry." />

      <DecisionsSection />
      <QueryState query={approvals} noun="approvals">
        <Section>
          <SectionHeader title="Pack imports" note={`${imports.length} proposed`} />
          <DataTable
            table={importTable}
            empty={
              <Empty
                title="No pack imports proposed"
                description="Nothing is waiting to be registered into the playbook registry."
              />
            }
          />
        </Section>
      </QueryState>
    </>
  );
}
