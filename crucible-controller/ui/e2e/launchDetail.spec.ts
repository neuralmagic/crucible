import AxeBuilder from '@axe-core/playwright';
import { expect, test, type Page, type Route } from '@playwright/test';
import { ROUTES, stubApi } from './api';

const LAUNCH = '/playbook-runs/playbook%3Asurvey%3A0199';
const FAILED = '/playbook-runs/playbook%3Asurvey%3A0198';
const SECRETS_REFUSED = '/playbook-runs/playbook%3Asurvey%3A0197';

async function ready(page: Page, path: string): Promise<void> {
  const crashes: string[] = [];
  page.on('pageerror', (e) => crashes.push(String(e)));
  await page.goto(path);
  await page.waitForLoadState('networkidle');
  expect(crashes, `uncaught exceptions on ${path}:\n${crashes.join('\n')}`).toEqual([]);
  await expect(page.locator('main')).toBeVisible();
}


/// Launch 0199 with its run finished, which is when it offers a rerun.
async function finished(page: Page): Promise<void> {
  const detail = ROUTES['/api/playbook-runs/playbook:survey:0199'];
  if (typeof detail !== 'object' || detail === null || Array.isArray(detail) || !Array.isArray(detail.runs)) {
    throw new Error('launch 0199 fixture has no runs');
  }
  const runs = detail.runs.map((run) =>
    typeof run === 'object' && run !== null && !Array.isArray(run) ? { ...run, status: 'failed' } : run,
  );
  const body = { ...detail, runs };
  await page.route('**/api/playbook-runs/playbook%3Asurvey%3A0199', (route: Route) =>
    route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(body) }),
  );
}

const ISSUE = /\/api\/issues\/playbook(%3A|:)survey(%3A|:)0199$/;

test.describe('the launch header', () => {
  /// The header names the playbook and links its run; the key is there to copy, not to read.
  test('leads with the playbook, its run and how long it ran', async ({ page }) => {
    await stubApi(page);
    await page.route(ISSUE, (route: Route) =>
      route.fulfill({
        json: {
          issue: {},
          events: [
            { key: 'playbook:survey:0199', from: 'new', to: 'running', ts: '2026-10-27T01:53:04Z' },
            { key: 'playbook:survey:0199', from: 'running', to: 'done', ts: '2026-10-27T02:03:19Z' },
          ],
        },
      }),
    );
    await ready(page, LAUNCH);

    await expect(page.getByRole('heading', { level: 1 })).toHaveText('survey');
    await expect(page.getByRole('link', { name: 'RUN-0412' })).toHaveAttribute(
      'href',
      '/playbook-runs/playbook%3Asurvey%3A0199/runs/RUN-0412',
    );
    await expect(page.getByTestId('wall-time')).toHaveText('ran 10m 15s');
    await expect(page.getByRole('button', { name: 'Copy playbook:survey:0199' })).toBeVisible();
  });

  /// A run that is still going has no wall time to show yet.
  test('shows no wall time while the launch runs', async ({ page }) => {
    await stubApi(page);
    await page.route(ISSUE, (route: Route) =>
      route.fulfill({
        json: {
          issue: {},
          events: [{ key: 'playbook:survey:0199', from: 'new', to: 'running', ts: '2026-10-27T01:53:04Z' }],
        },
      }),
    );
    await ready(page, LAUNCH);
    await expect(page.getByRole('heading', { level: 1 })).toHaveText('survey');
    await expect(page.getByTestId('wall-time')).toHaveCount(0);
  });

  /// Two tracker issues and a pull request sit on the header line as three marked links.
  test('carries every issue and pull request the run reported', async ({ page }) => {
    await stubApi(page);
    const graph = ROUTES['/api/runs/RUN-0412/graph'];
    if (typeof graph !== 'object' || graph === null || Array.isArray(graph) || !Array.isArray(graph.results)) {
      throw new Error('RUN-0412 graph fixture has no results');
    }
    const links = [
      { url: 'https://tracker.example.com/browse/ITEM-1306', provider: 'jira', kind: 'issue', label: 'ITEM-1306' },
      { url: 'https://tracker.example.com/browse/ITEM-1307', provider: 'jira', kind: 'issue', label: 'ITEM-1307' },
      { url: 'https://github.com/example/repo-a/pull/9', provider: 'github', kind: 'pull_request', label: '#9' },
    ];
    const results = graph.results.map((r, i) =>
      typeof r === 'object' && r !== null && !Array.isArray(r) ? { ...r, links: i === 0 ? links : [] } : r,
    );
    await page.route('**/api/runs/RUN-0412/graph', (route: Route) => route.fulfill({ json: { ...graph, results } }));
    await ready(page, LAUNCH);

    const header = page.getByTestId('run-links');
    const marked = header.getByRole('link');
    await expect(marked).toHaveCount(3);
    for (const [name, mark] of [['ITEM-1306', 'Jira'], ['ITEM-1307', 'Jira'], ['#9', 'GitHub']] as const) {
      await expect(header.getByRole('link', { name }).locator(`svg[aria-label="${mark}"]`)).toBeVisible();
    }
    const boxes = await marked.evaluateAll((els) =>
      els.map((e) => {
        const r = e.getBoundingClientRect();
        return { left: r.left, right: r.right, top: r.top };
      }),
    );
    for (let i = 1; i < boxes.length; i++) {
      const prev = boxes[i - 1];
      const box = boxes[i];
      expect(prev && box && prev.right <= box.left).toBe(true);
      expect(prev && box && Math.abs(prev.top - box.top) < 2).toBe(true);
    }
  });
});

test.describe('the launch view', () => {
  /// A launch is authorized, then dispatched: the values and ceilings it froze, where it came
  /// from, and what its run did — none of which the issue journey has a place for.
  test('shows the frozen params, the ceilings and the origin link', async ({ page }) => {
    await stubApi(page);
    await ready(page, LAUNCH);

    const params = page.getByTestId('launch-params');
    await expect(params).toContainText('topic');
    await expect(params).toContainText('attention kernels');
    await expect(page.getByText('max $12.00 / 2h')).toBeVisible();
    await expect(page.getByRole('link', { name: 'survey', exact: true })).toHaveAttribute(
      'href',
      '/playbooks/survey/launch',
    );
    await expect(page.getByRole('link', { name: 'Relaunch' })).toBeVisible();
  });

  /// Dispatch is a field of its own with the failure where a person looks for it, not a line of
  /// ranking rationale on a page of blanks.
  test('makes a failed dispatch first-class, with its reason', async ({ page }) => {
    await stubApi(page);
    await ready(page, FAILED);

    await expect(page.getByTestId('dispatch-state')).toContainText('failed');
    await expect(page.getByText('why it did not start')).toBeVisible();
    await expect(page.getByTestId('dispatch-failure')).toContainText(
      'needs a deploy profile',
    );
    await expect(page.getByTestId('dispatch-failure')).toHaveClass(/text-red/);
    await expect(page.getByText('3 failed')).toBeVisible();
    await expect(page.getByText('Ranking rationale')).toHaveCount(0);
    await expect(page.getByText('Journey')).toHaveCount(0);
  });

  /// A launch whose retry dispatched keeps its earlier failure, as a past attempt rather than the
  /// reason it did not start.
  test('shows a failure before a successful dispatch as the last failed attempt', async ({ page }) => {
    await stubApi(page);
    await ready(page, LAUNCH);

    await expect(page.getByTestId('dispatch-state')).toContainText('dispatched');
    await expect(page.getByText('last failed attempt')).toBeVisible();
    await expect(page.getByText('why it did not start')).toHaveCount(0);
    const failure = page.getByTestId('dispatch-failure');
    await expect(failure).toContainText('etcdserver: request timed out');
    await expect(failure).toHaveClass(/text-ink-2/);
    await expect(failure).not.toHaveClass(/text-red/);
    await expect(page.getByText('1 failed', { exact: true })).toBeVisible();
  });

  /// A launch that dispatched on its first attempt has nothing to say about dispatch.
  test('shows no dispatch block for a clean dispatch', async ({ page }) => {
    await stubApi(page);
    const detail = ROUTES['/api/playbook-runs/playbook:survey:0199'];
    if (typeof detail !== 'object' || detail === null || Array.isArray(detail)) {
      throw new Error('launch 0199 fixture is not an object');
    }
    const body = {
      ...detail,
      dispatch: { state: 'dispatched', failure: null, failed_at: null, failures: 0 },
    };
    await page.route('**/api/playbook-runs/playbook%3Asurvey%3A0199', (route: Route) =>
      route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(body) }),
    );
    await ready(page, LAUNCH);

    await expect(page.getByTestId('launch-params')).toBeVisible();
    await expect(page.getByTestId('dispatch-state')).toHaveCount(0);
    await expect(page.getByTestId('dispatch-failure')).toHaveCount(0);
    await expect(page.getByText('last failed attempt')).toHaveCount(0);
    await expect(page.getByText('why it did not start')).toHaveCount(0);
  });

  /// A launch that resolved no credentials says which one, and offers the page that fixes it —
  /// the refusal is the whole of what the launcher can act on.
  test('names the secret a refused launch has no binding for', async ({ page }) => {
    await stubApi(page);
    await ready(page, SECRETS_REFUSED);

    await expect(page.getByTestId('secrets-refusal')).toContainText('pr_token');
    await expect(page.getByTestId('secrets-refusal')).toContainText('neuralmagic/crucible');
    await expect(page.getByRole('link', { name: 'Open secrets' })).toHaveAttribute(
      'href',
      '/secrets',
    );
    // The generic error block would only repeat the same text with the prefix on it.
    await expect(page.getByText('Error', { exact: true })).toHaveCount(0);
  });

  /// A dispatched launch draws its run's task graph on the same surface the wizard and the studio
  /// use, per-instance status included.
  test('draws the dispatched run task graph', async ({ page }) => {
    await stubApi(page);
    await ready(page, LAUNCH);

    const graph = page.getByTestId('workflow-graph');
    await expect(graph).toBeVisible();
    await expect(graph.locator('[data-task="read"]')).toContainText('pass');
    await expect(graph.locator('[data-task="summarize[flashinfer]"]')).toContainText('fail');
    await expect(page.getByRole('link', { name: 'RUN-0412' })).toBeVisible();
  });

  /// The graph runs left to right until this device says otherwise; turning it top down stacks
  /// the layers, and the choice outlives the page.
  test('turns the task graph top down and remembers it', async ({ page }) => {
    await stubApi(page);
    await ready(page, LAUNCH);

    const graph = page.getByTestId('workflow-graph');
    const read = graph.locator('[data-task="read"]');
    const summarize = graph.locator('[data-task="summarize"]');
    const box = async (card: typeof read) => {
      const found = await card.boundingBox();
      if (found === null) throw new Error('card is not laid out');
      return found;
    };

    const toggle = graph.getByRole('toolbar', { name: 'Graph view' });
    await expect(toggle.getByRole('button', { name: 'Lay the graph out left to right' })).toHaveAttribute('aria-pressed', 'true');
    let a = await box(read);
    let b = await box(summarize);
    expect(b.x).toBeGreaterThan(a.x + a.width);
    expect(Math.abs(b.y - a.y)).toBeLessThan(a.height);

    await toggle.getByRole('button', { name: 'Lay the graph out top down' }).click();
    await expect(toggle.getByRole('button', { name: 'Lay the graph out top down' })).toHaveAttribute('aria-pressed', 'true');
    await expect.poll(async () => (await box(summarize)).y - (await box(read)).y).toBeGreaterThan(0);
    a = await box(read);
    b = await box(summarize);
    expect(Math.abs(b.x - a.x)).toBeLessThan(2);
    expect(b.y).toBeGreaterThan(a.y + a.height);

    await page.reload();
    await expect(graph).toBeVisible();
    await expect(
      graph.getByRole('toolbar', { name: 'Graph view' }).getByRole('button', { name: 'Lay the graph out top down' }),
    ).toHaveAttribute('aria-pressed', 'true');
    a = await box(read);
    b = await box(summarize);
    expect(b.y).toBeGreaterThan(a.y + a.height);
  });

  /// A launch key opens the launch view wherever it renders, and an old issue link redirects to it
  /// rather than rendering a ladder a playbook never climbs.
  test('an issue link to a launch redirects here', async ({ page }) => {
    await stubApi(page);
    await ready(page, '/issues/playbook%3Asurvey%3A0199');

    await expect(page).toHaveURL(/\/playbook-runs\/playbook%3Asurvey%3A0199$/);
    await expect(page.getByTestId('launch-params')).toBeVisible();
  });

  test('the launch view is accessible', async ({ page }) => {
    await stubApi(page);
    for (const path of [LAUNCH, FAILED]) {
      await ready(page, path);
      const { violations } = await new AxeBuilder({ page })
        .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa'])
        .analyze();
      const summary = violations.map((v) => `${v.id} (${v.nodes.length}): ${v.help}`).join('\n');
      expect(violations, `${path}\n${summary}`).toEqual([]);
    }
  });

  /// A finished run offers a rerun: what it would reuse at what cost, what runs again, and a way
  /// to widen it from a task. The rerun is a launch of the same pack with the same values.
  test('reruns a finished run from a chosen task', async ({ page }) => {
    await stubApi(page);
    await finished(page);
    const asked: string[] = [];
    await page.route('**/api/runs/RUN-0412/rerun**', (route: Route) => {
      const from = new URL(route.request().url()).searchParams.get('from') ?? '';
      asked.push(from);
      const widened = from.includes('summarize');
      return route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          run_id: 'RUN-0412',
          playbook: 'survey',
          draft_version: null,
          reused: widened
            ? [{ task: 'discover', cost_usd: 0.25 }]
            : [
                { task: 'discover', cost_usd: 0.25 },
                { task: 'summarize', cost_usd: 1.5 },
              ],
          rerun: widened ? ['rank', 'summarize'] : ['rank'],
          reused_usd: widened ? 0.25 : 1.75,
          changed: [],
        }),
      });
    });
    const posted: unknown[] = [];
    await page.route('**/api/playbooks/survey/launch', (route: Route) => {
      posted.push(JSON.parse(route.request().postData() ?? 'null'));
      return route.fulfill({
        status: 201,
        contentType: 'application/json',
        body: JSON.stringify({ key: 'playbook:survey:0300' }),
      });
    });
    await ready(page, LAUNCH);

    await page.locator('summary', { hasText: 'Rerun' }).click();
    const tasks = page.getByTestId('rerun-tasks');
    await expect(tasks.locator('li[data-state="reused"]')).toHaveCount(2);
    await expect(tasks.locator('li[data-state="reruns"]')).toContainText('rank');
    await expect(page.getByText('$1.75 reused')).toBeVisible();

    await tasks.locator('li', { hasText: 'summarize' }).getByRole('button', { name: 'Rerun from' }).click();
    await expect(page.getByRole('button', { name: 'Rerun 2' })).toBeVisible();
    expect(asked).toContain('summarize');

    await page.getByRole('button', { name: 'Rerun 2' }).click();
    await expect(page).toHaveURL(/\/playbook-runs\/playbook%3Asurvey%3A0300$/);
    expect(posted).toEqual([
      {
        params: { topic: 'attention kernels', depth: 'deep' },
        max_cost: 12,
        max_time: '2h',
        rerun: { of: 'RUN-0412', from: ['summarize'] },
      },
    ]);
  });

  /// An edit to a task the rerun would reuse is named before anything launches, with the one move
  /// that makes the rerun honest: run that task again too.
  test('holds a rerun whose reused task changed until it is included', async ({ page }) => {
    await stubApi(page);
    await finished(page);
    await page.route('**/api/runs/RUN-0412/rerun**', (route: Route) => {
      const from = new URL(route.request().url()).searchParams.get('from') ?? '';
      const included = from.includes('discover');
      return route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          run_id: 'RUN-0412',
          playbook: 'survey',
          draft_version: null,
          reused: [],
          rerun: included ? ['discover', 'rank', 'summarize'] : [],
          reused_usd: 0,
          changed: included ? [] : ['discover'],
        }),
      });
    });
    await ready(page, LAUNCH);

    await page.locator('summary', { hasText: 'Rerun' }).click();
    const tasks = page.getByTestId('rerun-tasks');
    await expect(tasks.locator('li[data-state="changed"]')).toContainText('discover');
    await expect(page.getByRole('button', { name: /^Rerun \d/ })).toBeDisabled();
    await tasks.getByRole('button', { name: 'Include' }).click();
    await expect(page.getByRole('button', { name: 'Rerun 3' })).toBeEnabled();
  });
});

/// A running draft launch offers the watchdog on its own page: attach, watch, stop. A
/// registry-pinned launch has no editable pack, so it offers no attach.
test('a running draft launch can attach a watchdog and stop it', async ({ page }) => {
  await stubApi(page);
  const detail = ROUTES['/api/playbook-runs/playbook:survey:0199'];
  if (typeof detail !== 'object' || detail === null || Array.isArray(detail)) {
    throw new Error('launch 0199 fixture is an object');
  }
  const launch = detail.launch;
  if (typeof launch !== 'object' || launch === null || Array.isArray(launch)) {
    throw new Error('launch fixture has a launch');
  }
  const body = {
    ...detail,
    launch: { ...launch, draft_version: 2, origin: 'draft', status: 'running' },
    runs: [{ run_id: 'RUN-0412', status: 'running', dispatch: 'local', pod: null, cost_usd: 0.1 }],
  };
  await page.route(/\/api\/playbook-runs\/playbook(%3A|:)survey(%3A|:)0199$/, (route: Route) =>
    route.fulfill({ status: 200, json: body }),
  );
  const active = {
    id: 'wd_1',
    draft_id: 'survey',
    state: 'watching',
    created_by: 'wren',
    created_at: '2026-12-03T00:00:00Z',
    updated_at: '2026-12-03T00:00:00Z',
    max_attempts: 3,
    attempts: 0,
    max_cost: 10,
    spent_usd: 0,
    max_time: '2h',
    deadline_at: '2026-12-03T02:00:00Z',
    current_launch_key: 'playbook:survey:0199',
    current_run_id: null,
    base_version: 2,
    produced_version: null,
    stop_requested: false,
    stop_reason: null,
    prompt: 'keep the params and fix the command',
    last_outcome: null,
    active: true,
    turns: [],
    activity: [
      {
        seq: 1,
        at: '2026-12-03T00:00:00Z',
        attempt: null,
        kind: 'state',
        line: 'watching the armed launch playbook:survey:0199',
      },
    ],
  };
  const stopped = { ...active, state: 'stopped', active: false, stop_reason: 'stopped by wren' };
  let current: unknown = null;
  let sent: Record<string, unknown> | null = null;
  await page.route(/\/api\/playbook-runs\/playbook(%3A|:)survey(%3A|:)0199\/watchdog$/, (route: Route) => {
    if (route.request().method() === 'POST') {
      const body = route.request().postDataJSON();
      sent = typeof body === 'object' && body !== null ? (body as Record<string, unknown>) : null;
      current = active;
      return route.fulfill({ status: 201, json: active });
    }
    return route.fulfill({ status: 200, json: current });
  });
  await page.route(/\/api\/playbook-runs\/playbook(%3A|:)survey(%3A|:)0199\/watchdog\/stop$/, (route: Route) => {
    current = stopped;
    return route.fulfill({ status: 200, json: stopped });
  });
  await ready(page, LAUNCH);

  await expect(page.getByTestId('watchdog-attach')).toBeVisible();
  const prompt = page.getByLabel('Watchdog repair prompt (optional)');
  await expect(prompt).toBeVisible();
  await prompt.fill('keep the params and fix the command');
  await page.getByRole('button', { name: 'Attach watchdog' }).click();
  await expect.poll(() => sent).not.toBeNull();
  expect(sent?.['prompt']).toBe('keep the params and fix the command');
  const panel = page.getByTestId('watchdog-panel');
  await expect(panel).toBeVisible();
  await expect(panel.getByText('watching the run')).toBeVisible();
  await expect(page.getByTestId('watchdog-activity')).toContainText(
    'watching the armed launch',
  );
  await expect(panel.getByText('repair guidance')).toBeVisible();
  await page.getByRole('button', { name: 'Stop watchdog' }).click();
  await expect(page.getByText('stopped by wren')).toBeVisible();
  await expect(page.getByRole('button', { name: 'Stop watchdog' })).toHaveCount(0);
});

/// A registry-pinned launch is watchable too: the attach form says the controller will copy the
/// frozen pack into a draft, not edit the registered one.
test('a registry-pinned launch offers an attach that repairs a draft copy', async ({ page }) => {
  await stubApi(page);
  await ready(page, FAILED);
  await expect(page.getByTestId('watchdog-attach')).toBeVisible();
  await expect(page.getByText(/copies this launch's frozen pack into a new draft/)).toBeVisible();
  await expect(page.getByRole('button', { name: 'Attach watchdog' })).toBeVisible();
});
