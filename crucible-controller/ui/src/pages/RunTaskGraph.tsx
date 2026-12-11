import { useMemo } from 'react';
import type { components } from '../api/schema';
import { $api } from '../api/client';
import { FoldSection, Section, SectionBody, SectionHeader } from '../ui';
import type { PlaybookLive } from '../live/useLiveSession';
import { runGraphView, targetLabel } from './taskGraph';
import type { OutputNode } from './taskGraph';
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
  const query = $api.useQuery(
    'get',
    '/api/runs/{run_id}/graph',
    { params: { path: { run_id: runId } } },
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
    const tasks = live.plan.map((task) => ({
      name: task.name,
      kind: task.kind,
      stage: task.stage,
      depends_on: task.depends_on,
      session: task.session,
      needs: task.needs,
      required: task.required,
      over: task.over,
      max_fanout: task.max_fanout,
      when: task.when,
      keyed: task.keyed,
      loop: task.loop,
      again: task.again,
      loop_rounds: task.loop_rounds,
      loop_duration: task.loop_duration,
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
    return { plan_version: live.planVersion, tasks, results, fanout: [], decisions: [] };
  }, [live]);
  const liveOnly = query.data === undefined && liveGraph !== null;
  const graph: RunGraph | undefined = query.data ?? liveGraph ?? undefined;
  const view = useMemo(
    () =>
      graph === undefined
        ? null
        : runGraphView({
            tasks: graph.tasks,
            results: graph.results,
            outputs: graph.outputs ?? null,
            fanout: graph.fanout,
            decisions: graph.decisions,
            running,
            started: liveOnly ? live?.started : undefined,
          }),
    [graph, running, liveOnly, live],
  );

  if (!graph || view === null || graph.tasks.length === 0) return null;
  return (
    <>
      <Section>
        <SectionHeader title="Task graph" note={`plan v${graph.plan_version}`} />
        <SectionBody>
          <WorkflowGraph
            graph={view.graph}
            runtime={view.runtime}
            runId={runId}
            outputs={view.outputs}
            fanoutState={view.fanout}
            links={view.links}
            decisions={view.decisions}
          />
        </SectionBody>
      </Section>
      {engineBounds && <EngineDefaults bounds={view.engineDefaults} />}
    </>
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
