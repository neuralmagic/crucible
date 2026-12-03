import { useCallback, useEffect, useState } from 'react';
import { Link } from 'react-router-dom';
import { $api, apiClient } from '../api/client';
import { formatError } from '../api/errors';
import type { components } from '../api/schema';
import { Button, Mono, Section, SectionBody, SectionHeader } from '../ui';
import {
  FormActions,
  FormError,
  FormGrid,
  Note,
  NumberInputField,
  TextAreaField,
  TextField,
} from './formControls';
import { clampCeiling } from './playbookLaunchForm';

export type WatchdogDto = components['schemas']['WatchdogDto'];
type WatchdogTurn = components['schemas']['WatchdogAttemptDto'];

/// How often a live watchdog refreshes its panel. The controller's sweep has its own cadence; two
/// seconds keeps a repair turn's activity feeling live without hammering the API.
const LIVE_POLL_MS = 2000;

/// The labels the state chip carries. `watching` and `authoring` are one thing to a reader: the
/// loop is live.
function stateLabel(state: string): string {
  switch (state) {
    case 'watching':
      return 'watching the run';
    case 'authoring':
      return 'repairing the playbook';
    case 'passed':
      return 'passed';
    case 'exhausted':
      return 'stopped at a cap';
    case 'stopped':
      return 'stopped';
    case 'failed':
      return 'failed';
    default:
      return state;
  }
}

function stateTone(state: string): string {
  switch (state) {
    case 'watching':
    case 'authoring':
      return 'text-ok';
    case 'passed':
      return 'text-ok';
    case 'failed':
      return 'text-bad';
    default:
      return 'text-ink-2';
  }
}

function asRecord(value: unknown): Record<string, unknown> | null {
  if (value === null || typeof value !== 'object' || Array.isArray(value)) return null;
  const record: Record<string, unknown> = {};
  for (const key of Object.keys(value)) record[key] = Reflect.get(value, key);
  return record;
}

function failedTaskSummary(value: unknown): string {
  const task = asRecord(value);
  if (task === null) return String(value);
  const name = typeof task.task === 'string' ? task.task : 'a task';
  const status = typeof task.status === 'string' ? task.status : 'failed';
  const note = typeof task.note === 'string' && task.note.length > 0 ? ` — ${task.note}` : '';
  return `${name}: ${status}${note}`;
}

function money(value: number): string {
  return `$${value.toFixed(2)}`;
}

/// One attempt: what run it repaired, what the repair said, and which version it stored.
function TurnRow({ turn }: { turn: WatchdogTurn }) {
  const failedTasks = Array.isArray(turn.failed_tasks) ? turn.failed_tasks : [];
  const changedFiles = Array.isArray(turn.changed_files) ? turn.changed_files : [];
  const diagnostics = Array.isArray(turn.compile_diagnostics) ? turn.compile_diagnostics : [];
  return (
    <div className="flex flex-col gap-1 rounded border border-rule p-2" data-testid="watchdog-turn">
      <div className="flex flex-wrap items-center gap-2">
        <Mono size="data" tone="ink-2">
          attempt {turn.attempt}
        </Mono>
        <Mono size="data" tone="ink-3">
          {turn.outcome}
        </Mono>
        {turn.run_id !== null && turn.run_id !== undefined ? (
          <Link className="underline" to={`/runs/${encodeURIComponent(turn.run_id)}`}>
            run {turn.run_id.slice(0, 12)}
          </Link>
        ) : null}
        {turn.saved_version !== null && turn.saved_version !== undefined ? (
          <Mono size="data" tone="ink-3">
            saved v{turn.saved_version}
          </Mono>
        ) : null}
        {turn.author_cost_usd !== null && turn.author_cost_usd !== undefined && turn.author_cost_usd > 0 ? (
          <Mono size="data" tone="ink-3">
            repair {money(turn.author_cost_usd)}
          </Mono>
        ) : null}
      </div>
      {turn.diagnosis.length > 0 ? (
        <div className="whitespace-pre-wrap text-data text-ink-2">{turn.diagnosis}</div>
      ) : null}
      {failedTasks.length > 0 ? (
        <ul className="flex flex-col gap-0.5 text-data text-ink-3">
          {failedTasks.slice(0, 8).map((task, index) => (
            <li key={index} className="truncate">
              {failedTaskSummary(task)}
            </li>
          ))}
          {failedTasks.length > 8 ? <li>…and {failedTasks.length - 8} more</li> : null}
        </ul>
      ) : null}
      {changedFiles.length > 0 ? (
        <div className="flex flex-wrap gap-1">
          {changedFiles.map((file) => (
            <Mono key={file} size="data" tone="ink-3">
              {file}
            </Mono>
          ))}
        </div>
      ) : null}
      {diagnostics.length > 0 ? (
        <div className="text-data text-bad">{diagnostics.join('; ')}</div>
      ) : null}
    </div>
  );
}

/// The watchdog's live view: state, attempt timeline, the repair turn's own narration, and the
/// stop button. Both surfaces (a launch's page and the draft studio) render this.
export function WatchdogPanelView({
  watchdog,
  onStop,
  stopping,
  error,
}: {
  watchdog: WatchdogDto;
  onStop: (() => void) | null;
  stopping: boolean;
  error: string | null;
}) {
  const turns = Array.isArray(watchdog.turns) ? watchdog.turns : [];
  const activity = (Array.isArray(watchdog.activity) ? watchdog.activity : []).slice(-12);
  const latest = turns.length > 0 ? turns[turns.length - 1] : null;
  const latestFailed = latest !== null && Array.isArray(latest.failed_tasks) ? latest.failed_tasks : [];

  return (
    <div className="flex flex-col gap-3" data-testid="watchdog-panel">
      <div className="flex flex-wrap items-center gap-3">
        <span className={`text-data font-medium ${stateTone(watchdog.state)}`}>
          {stateLabel(watchdog.state)}
        </span>
        <Mono size="data" tone="ink-3">
          attempt {watchdog.attempts}/{watchdog.max_attempts}
        </Mono>
        <Mono size="data" tone="ink-3">
          {money(watchdog.spent_usd)} of {money(watchdog.max_cost)}
        </Mono>
        <Mono size="data" tone="ink-3">
          until {watchdog.deadline_at}
        </Mono>
        <Link
          className="underline"
          to={`/playbooks/drafts/${encodeURIComponent(watchdog.draft_id)}`}
        >
          draft {watchdog.draft_id}
        </Link>
        {watchdog.current_run_id !== null && watchdog.current_run_id !== undefined ? (
          <Link className="underline" to={`/runs/${encodeURIComponent(watchdog.current_run_id)}`}>
            current run
          </Link>
        ) : watchdog.current_launch_key !== null && watchdog.current_launch_key !== undefined ? (
          <Link
            className="underline"
            to={`/playbook-runs/${encodeURIComponent(watchdog.current_launch_key)}`}
          >
            current launch
          </Link>
        ) : null}
        {watchdog.active && onStop !== null ? (
          <Button disabled={stopping} onClick={onStop}>
            {stopping ? 'Stopping…' : 'Stop watchdog'}
          </Button>
        ) : null}
      </div>
      {watchdog.stop_reason !== null && watchdog.stop_reason !== undefined ? (
        <Note>{watchdog.stop_reason}</Note>
      ) : null}
      {watchdog.prompt !== null && watchdog.prompt !== undefined && watchdog.prompt.trim() !== '' ? (
        <div className="flex flex-col gap-1">
          <Mono size="data" tone="ink-3">
            repair guidance
          </Mono>
          <div className="whitespace-pre-wrap text-data text-ink-2">{watchdog.prompt}</div>
        </div>
      ) : null}
      {latestFailed.length > 0 ? (
        <div className="flex flex-col gap-1">
          <Mono size="data" tone="ink-3">
            last failed nodes
          </Mono>
          <ul className="flex flex-col gap-0.5 text-data text-ink-2">
            {latestFailed.slice(0, 8).map((task, index) => (
              <li key={index} className="truncate">
                {failedTaskSummary(task)}
              </li>
            ))}
          </ul>
        </div>
      ) : null}
      {activity.length > 0 ? (
        <div className="flex flex-col gap-1">
          <Mono size="data" tone="ink-3">
            what the watchdog is doing
          </Mono>
          <div
            data-testid="watchdog-activity"
            className="max-h-56 overflow-y-auto rounded border border-rule bg-surface p-2 font-mono text-data leading-5"
          >
            {activity.map((line) => (
              <div key={line.seq} className="flex gap-2 whitespace-pre-wrap break-all">
                <span className="shrink-0 text-ink-3">{line.at.slice(11, 19)}</span>
                <span className="shrink-0 text-ink-3">{line.kind}</span>
                <span>{line.line}</span>
              </div>
            ))}
          </div>
        </div>
      ) : null}
      {turns.length > 0 ? (
        <div className="flex flex-col gap-2">
          <Mono size="data" tone="ink-3">
            attempts
          </Mono>
          {[...turns].reverse().map((turn) => (
            <TurnRow key={turn.attempt} turn={turn} />
          ))}
        </div>
      ) : null}
      {error === null ? null : <FormError>{error}</FormError>}
    </div>
  );
}

/// The watchdog panel on a draft's studio page: the latest loop of that draft, whichever launch
/// armed or attached it. Renders nothing until a draft has been watched at least once.
export function DraftWatchdogPanel({
  draftId,
  refreshKey,
}: {
  draftId: string;
  /// Bumped by the launch form after a watchdog launch, so a panel that fetched before the launch
  /// picks the new loop up without a reload.
  refreshKey: number;
}) {
  const [watchdog, setWatchdog] = useState<WatchdogDto | null>(null);
  const [loaded, setLoaded] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [stopping, setStopping] = useState(false);

  const fetchWatchdog = useCallback(async () => {
    try {
      const { data } = await apiClient.GET('/api/playbook-drafts/{id}/watchdog', {
        params: { path: { id: draftId } },
      });
      setWatchdog(data ?? null);
      setLoaded(true);
    } catch (err: unknown) {
      setError(formatError(err));
      setLoaded(true);
    }
  }, [draftId]);

  useEffect(() => {
    void fetchWatchdog();
  }, [fetchWatchdog, refreshKey]);

  useEffect(() => {
    if (watchdog === null || !watchdog.active) return;
    const timer = window.setInterval(() => {
      void fetchWatchdog();
    }, LIVE_POLL_MS);
    return () => window.clearInterval(timer);
  }, [watchdog, fetchWatchdog]);

  const handleStop = async () => {
    setStopping(true);
    setError(null);
    try {
      const { data } = await apiClient.POST('/api/playbook-drafts/{id}/watchdog/stop', {
        params: { path: { id: draftId } },
      });
      if (data !== undefined) setWatchdog(data);
    } catch (err: unknown) {
      setError(formatError(err));
    } finally {
      setStopping(false);
    }
  };

  if (!loaded || watchdog === null) return null;

  return (
    <Section>
      <SectionHeader title="Watchdog" />
      <SectionBody>
        <WatchdogPanelView
          watchdog={watchdog}
          onStop={() => void handleStop()}
          stopping={stopping}
          error={error}
        />
      </SectionBody>
    </Section>
  );
}

/// The watchdog panel on a launch's page: attach a loop to a playbook that is already running,
/// then watch it and stop it. A registry-pinned launch has no editable pack, so it offers no
/// attach; the note says why.
export function LaunchWatchdogPanel({
  launchKey,
  isDraft,
}: {
  launchKey: string;
  /// True when the launch's pack is already a draft; a registry-pinned launch gets a draft copy
  /// at attach time instead.
  isDraft: boolean;
}) {
  const caps = $api.useQuery('get', '/api/config/playbook-caps');
  const [watchdog, setWatchdog] = useState<WatchdogDto | null>(null);
  const [loaded, setLoaded] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [stopping, setStopping] = useState(false);
  const [attaching, setAttaching] = useState(false);
  const [attempts, setAttempts] = useState(3);
  const [cost, setCost] = useState(10);
  const [time, setTime] = useState('2h');
  const [prompt, setPrompt] = useState('');

  const fetchWatchdog = useCallback(async () => {
    try {
      const { data } = await apiClient.GET('/api/playbook-runs/{key}/watchdog', {
        params: { path: { key: launchKey } },
      });
      setWatchdog(data ?? null);
      setLoaded(true);
    } catch (err: unknown) {
      setError(formatError(err));
      setLoaded(true);
    }
  }, [launchKey]);

  useEffect(() => {
    void fetchWatchdog();
  }, [fetchWatchdog]);

  useEffect(() => {
    if (watchdog === null || !watchdog.active) return;
    const timer = window.setInterval(() => {
      void fetchWatchdog();
    }, LIVE_POLL_MS);
    return () => window.clearInterval(timer);
  }, [watchdog, fetchWatchdog]);

  const handleAttach = async () => {
    setAttaching(true);
    setError(null);
    try {
      const { data } = await apiClient.POST('/api/playbook-runs/{key}/watchdog', {
        params: { path: { key: launchKey } },
        body: {
          max_attempts: attempts,
          max_cost: cost,
          max_time: time.trim(),
          ...(prompt.trim() === '' ? {} : { prompt: prompt.trim() }),
        },
      });
      if (data !== undefined) setWatchdog(data);
    } catch (err: unknown) {
      setError(formatError(err));
    } finally {
      setAttaching(false);
    }
  };

  const handleStop = async () => {
    setStopping(true);
    setError(null);
    try {
      const { data } = await apiClient.POST('/api/playbook-runs/{key}/watchdog/stop', {
        params: { path: { key: launchKey } },
      });
      if (data !== undefined) setWatchdog(data);
    } catch (err: unknown) {
      setError(formatError(err));
    } finally {
      setStopping(false);
    }
  };

  if (!loaded) return null;

  if (watchdog !== null) {
    return (
      <Section>
        <SectionHeader title="Watchdog" />
        <SectionBody>
          <WatchdogPanelView
            watchdog={watchdog}
            onStop={() => void handleStop()}
            stopping={stopping}
            error={error}
          />
        </SectionBody>
      </Section>
    );
  }

  return (
    <Section>
      <SectionHeader title="Watchdog" />
      <SectionBody>
        <div className="flex flex-col gap-3" data-testid="watchdog-attach">
          <Note>
            {isDraft
              ? "On a failed run the controller repairs this launch's draft and relaunches it,"
              : "On a failed run the controller copies this launch's frozen pack into a new draft, repairs that copy, and relaunches it — the registry-pinned pack is untouched."}{' '}
            It stops at these caps and inherits this launch's params, ownership, provider and
            dispatch target.
          </Note>
            <FormGrid>
              <NumberInputField
                id="launch-watchdog-attempts"
                label="Relaunches"
                value={attempts}
                onChange={setAttempts}
                hint={
                  caps.data === undefined
                    ? undefined
                    : `This controller caps a watchdog at ${caps.data.watchdog_max_attempts}.`
                }
              />
              <NumberInputField
                id="launch-watchdog-cost"
                label="Watchdog budget (USD)"
                value={cost}
                onChange={(next) => {
                  setCost(clampCeiling(next, caps.data?.watchdog_max_cost ?? null));
                }}
                hint={
                  caps.data === undefined
                    ? undefined
                    : `This controller caps it at ${caps.data.watchdog_max_cost}.`
                }
              />
              <TextField
                id="launch-watchdog-time"
                label="Watchdog wall clock"
                mono
                value={time}
                onChange={setTime}
                hint={
                  caps.data === undefined
                    ? undefined
                    : `This controller caps it at ${caps.data.watchdog_max_time}.`
                }
              />
            </FormGrid>
            <TextAreaField
              id="launch-watchdog-prompt"
              label="Watchdog repair prompt (optional)"
              value={prompt}
              onChange={setPrompt}
              rows={3}
              placeholder="What should the repair preserve or fix? e.g. keep the params; the command is the failing part."
              hint="Shown to every repair turn. It guides the fix; the caps, the launch's authorization, and the pack format still apply."
            />
          <FormActions>
            <Button variant="filled" className="uppercase" disabled={attaching} onClick={() => void handleAttach()}>
              {attaching ? 'Attaching…' : 'Attach watchdog'}
            </Button>
          </FormActions>
        </div>
        {error === null ? null : <FormError>{error}</FormError>}
      </SectionBody>
    </Section>
  );
}
