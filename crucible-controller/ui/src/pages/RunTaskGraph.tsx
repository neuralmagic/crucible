import { useMemo, useState } from 'react';
import type { components } from '../api/schema';
import { $api } from '../api/client';
import { FoldSection, Section, SectionBody, SectionHeader } from '../ui';
import type { PlaybookLive } from '../live/useLiveSession';
import { runGraphView, targetLabel } from './taskGraph';
import type { OutputNode } from './taskGraph';
import { executionPath, withinExecution } from './executionPath';
import { WorkflowGraph } from './WorkflowGraph';

export type RunGraph = components['schemas']['RunGraphDto'];

/// The run's admitted work graph on the shared flow surface. The endpoint 404s for a run that never
/// admitted a plan (every run from before the work-graph executor) and for one still running, whose
/// plan and results are ingested at completion; the live stream's own admission stands in until the
/// stored graph lands.
export function RunTaskGraph({
  runId,
  engineBounds = false,
  live,
  running: liveRunning,
}: {
  runId: string;
  engineBounds?: boolean;
  live?: PlaybookLive;
  running?: boolean;
}) {
  const [selectedScope, selectScope] = useState<{ runId: string; value: string | null }>({ runId, value: null });
  const scope = selectedScope.runId === runId ? selectedScope.value : null;
  const setScope = (value: string | null) => selectScope({ runId, value });
  const query = $api.useQuery(
    'get',
    '/api/runs/{run_id}/graph',
    { params: { path: { run_id: runId }, query: { include_outputs: false } } },
    { retry: 2 },
  );
  const detail = $api.useQuery('get', '/api/runs/{run_id}', {
    params: { path: { run_id: runId } },
  });
  // Until the run's status is in, a task with no result is one the run has not reached yet: a
  // request still in flight is no reason to tell a reader the task will never run.
  const running = liveRunning ?? (detail.data === undefined || detail.data.run.status === 'running');
  const liveGraph = useMemo<RunGraph | null>(() => {
    if (live?.plan === null || live?.plan === undefined || live.plan.length === 0) return null;
    const tasks = live.plan.filter((task) => !task.parent).map((task) => ({
      name: task.name,
      execution: task.execution,
      command: task.command,
      kind: task.kind,
      stage: task.stage,
      depends_on: task.depends_on,
      session: task.session,
      needs: task.needs,
      required: task.required,
      over: task.over,
      max_fanout: task.max_fanout,
      when: task.when,
      when_sources: task.when_sources,
      inputs: task.inputs,
      keyed: task.keyed,
    }));
    const results = [...live.results.values()].map((result) => ({
      iter: result.iter,
      task: result.task,
      status: result.status,
      note: result.note,
      cost_usd: result.cost_usd,
      secs: result.secs,
      blocked: null,
      links: [],
      agent: null,
      repairs: [],
      output: result.output,
    }));
    return {
      plan_version: live.planVersion,
      tasks,
      nested: live.plan.flatMap((task) => task.parent
        ? [{ ...task, parent: task.parent, section: task.section ?? 'task' }] : []),
      shapes: live.plan
        .filter((task) => task.kind === 'block' || (task.over_items?.length ?? 0) > 0 || task.repeat !== undefined)
        .map((task) => ({
          task: task.name,
          block: task.kind === 'block',
          exports: task.exports ?? {},
          result: task.result || null,
          loop: task.loop_again ? {
            again: task.loop_again,
            rounds: task.loop_rounds ?? null,
            duration: task.loop_duration || null,
          } : null,
          over_items: task.over_items ?? [],
          repeat: task.repeat ?? null,
        })),
      results,
      fanout: [],
      decisions: [],
    };
  }, [live]);
  const liveOnly = query.data === undefined && liveGraph !== null;
  const graph: RunGraph | undefined = query.data ?? liveGraph ?? undefined;
  const view = useMemo(
    () =>
      graph === undefined
        ? null
        : runGraphView({
            tasks: graph.tasks,
            nested: graph.nested,
            shapes: graph.shapes,
            loopStops: new Map([...(graph.loop_stops ?? []).map((stop): [string, typeof stop.reason] => [stop.task, stop.reason]), ...(live?.loopStops ?? [])]),
            results: graph.results,
            outputs: graph.outputs ?? null,
            fanout: graph.fanout,
            decisions: graph.decisions,
            running,
            started: liveOnly ? live?.started : undefined,
          }),
    [graph, running, liveOnly, live],
  );

  const scoped = useMemo(() => {
    if (view === null || scope === null) return view?.graph;
    const blocks = new Set(view.graph.nodes.filter((node) => node.kind === "block").map((node) => node.name));
    const nodes = view.graph.nodes.filter((node) => withinExecution(node.name, scope) || withinExecution(executionPath(node.name, blocks)?.template ?? node.name, scope));
    const names = new Set(nodes.map((node) => node.name));
    return { ...view.graph, nodes, edges: view.graph.edges.filter((edge) => names.has(edge.from) && names.has(edge.to)) };
  }, [view, scope]);
  if (!graph || view === null || graph.tasks.length === 0) return null;
  const blocks = new Set([...graph.tasks, ...(graph.nested ?? [])].filter((task) => task.kind === 'block').map((task) => task.name));
  const choices = [...new Set([...blocks, ...graph.results.map((result) => result.task), ...(live?.started ?? [])])].filter((name) => blocks.has(executionPath(name, blocks)?.template ?? ''));
  const compared = graph.results.filter((result) => scope === null || withinExecution(result.task, scope) || withinExecution(executionPath(result.task, blocks)?.template ?? result.task, scope));
  return (
    <>
      <Section>
        <SectionHeader title="Task graph" note={`plan v${graph.plan_version}`} />
        <SectionBody>
          <nav aria-label="Execution scope" className="mb-3 flex flex-wrap items-center gap-2 text-data">
            <button type="button" className="rounded border border-line px-2 py-1" onClick={() => setScope(null)}>All executions</button>
            <span aria-live="polite">{scope ?? 'Entire run'}</span>
            <label>Inspect block <select className="ml-2 rounded bg-surface px-2 py-1" value={scope ?? ''} onChange={(event) => setScope(event.target.value || null)}>
              <option value="">Entire run</option>
              {choices.map((name) => <option key={name} value={name}>{name}</option>)}
            </select></label>
          </nav>
          <WorkflowGraph
            viewportKey={`${runId}:${scope ?? ''}`}
            graph={scoped ?? view.graph}
            runtime={view.runtime}
            runId={runId}
            outputs={view.outputs}
            fanoutState={view.fanout}
            links={view.links}
            decisions={view.decisions}
          />
          <ExecutionComparison key={scope ?? 'all'} results={compared} runId={runId} />
        </SectionBody>
      </Section>
      {engineBounds && <EngineDefaults bounds={view.engineDefaults} />}
    </>
  );
}

function ExecutionComparison({ results, runId }: { results: RunGraph['results']; runId: string }) {
  const [page, setPage] = useState(0);
  const [open, setOpen] = useState(false);
  const full = $api.useQuery(
    'get',
    '/api/runs/{run_id}/graph',
    { params: { path: { run_id: runId }, query: { include_outputs: true } } },
    { enabled: open },
  );
  const outputs = useMemo(
    () => new Map((full.data?.results ?? []).map((result) => [`${result.task}:${result.iter}`, result.output])),
    [full.data],
  );
  const size = 50;
  const last = Math.max(0, Math.ceil(results.length / size) - 1);
  const current = Math.min(page, last);
  return (
    <details className="mt-3" onToggle={(event) => setOpen(event.currentTarget.open)}>
      <summary className="cursor-pointer text-data">Compare executions ({results.length})</summary>
      <div className="max-h-96 overflow-auto">
        <table className="w-full text-left font-mono text-data">
          <thead><tr><th>Execution</th><th>Status</th><th>Time</th><th>Spend</th><th>Output</th></tr></thead>
          <tbody>
            {results.slice(current * size, (current + 1) * size).map((result, index) => (
              <tr key={`${result.task}:${result.iter}:${index}`}>
                <td>{result.task}</td>
                <td>{result.status}</td>
                <td>{typeof result.secs !== 'number' ? '—' : `${result.secs.toFixed(2)}s`}</td>
                <td>{typeof result.cost_usd !== 'number' ? '—' : `$${result.cost_usd.toFixed(4)}`}</td>
                <td><pre className="max-w-lg overflow-auto whitespace-pre-wrap">{open && full.data === undefined ? 'loading…' : JSON.stringify(outputs.get(`${result.task}:${result.iter}`))}</pre></td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
      {last > 0 && <nav aria-label="Execution comparison pages" className="flex gap-3 text-data">
        <button type="button" disabled={current === 0} onClick={() => setPage(current - 1)}>Previous</button>
        <span>{current + 1} / {last + 1}</span>
        <button type="button" disabled={current === last} onClick={() => setPage(current + 1)}>Next</button>
      </nav>}
    </details>
  );
}

/// The bounds the engine filled in for kinds the pack never declared, folded away: a reader
/// checking what a pack may write sees the declared outputs in the graph and can open this to see
/// the ceiling on everything else.
function EngineDefaults({ bounds }: { bounds: OutputNode[] }) {
  if (bounds.length === 0) return null;
  return (
    <FoldSection title="Engine bounds" note={`${bounds.length} undeclared ${bounds.length === 1 ? 'kind' : 'kinds'}`}>
      <SectionBody>
        <ul className="m-0 grid list-none gap-0.5 p-0 font-mono text-data text-ink-2">
          {bounds.map((b) => (
            <li key={b.kind}>
              {b.kind} {'\u00d7'}
              {b.count}
              {targetLabel(b.target) !== null && ` -> ${targetLabel(b.target)}`}
            </li>
          ))}
        </ul>
      </SectionBody>
    </FoldSection>
  );
}
