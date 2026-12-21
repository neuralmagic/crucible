import AxeBuilder from '@axe-core/playwright';
import { expect, test, type Page, type Route } from '@playwright/test';
import { PLAYBOOK_RUN, stubApi } from './api';
import type { components } from '../src/api/schema';

const LAUNCH = '/playbooks/survey/launch';

async function withProvider(page: Page): Promise<void> {
  const provider: components['schemas']['ProviderDto'] = {
    id: 'openai', display_name: 'Test provider', kind: 'openai',
    default_model: 'default-model', models: ['default-model', 'chosen-model'],
    roles: ['agent'], owner: 'user:wren', harness: 'codex',
  };
  await page.route('**/api/config/providers', (route: Route) => route.fulfill({
    status: 200, contentType: 'application/json',
    body: JSON.stringify({ providers: [provider], defaults: [] }),
  }));
}

async function ready(page: Page, path: string): Promise<void> {
  const crashes: string[] = [];
  page.on('pageerror', (e) => crashes.push(String(e)));
  await page.goto(path);
  await page.waitForLoadState('networkidle');
  expect(crashes, `uncaught exceptions on ${path}:\n${crashes.join('\n')}`).toEqual([]);
  await expect(page.locator('main')).toBeVisible();
}

/// Refuse the launch the way the endpoint does, naming the field that failed.
async function refuseWith(page: Page, field: string, message: string): Promise<void> {
  await page.route('**/api/playbooks/survey/launch', (route: Route) =>
    route.fulfill({
      status: 422,
      contentType: 'application/json',
      body: JSON.stringify({
        error: "the supplied parameters do not satisfy the playbook's schema",
        fields: [{ field, message }],
      }),
    }),
  );
}

test.describe('playbook launch form', () => {
  for (const mode of ['now', 'schedule'] as const) {
    test(`sends the selected provider and custom model when launching ${mode}`, async ({ page }) => {
      await stubApi(page);
      await withProvider(page);
      let sent: unknown = null;
      const endpoint = mode === 'now' ? '**/api/playbooks/survey/launch' : '**/api/schedules';
      await page.route(endpoint, (route: Route) => {
        sent = route.request().postDataJSON();
        return route.fulfill({
          status: 422, contentType: 'application/json',
          body: JSON.stringify({ error: 'model rejected by the provider' }),
        });
      });
      await ready(page, LAUNCH);
      await page.locator('#launch-param-topic').fill('attention');
      await page.locator('#launch-provider').click();
      await page.getByRole('option', { name: /Test provider/ }).click();
      await page.locator('#launch-model').selectOption('chosen-model');
      await page.locator('#launch-model').selectOption({ label: 'Other…' });
      await page.locator('#launch-model-other').fill('custom-model');
      if (mode === 'schedule') {
        await page.getByRole('button', { name: 'On a schedule' }).click();
        await page.locator('#launch-tz').fill('UTC');
        await page.getByRole('button', { name: 'Preview firings' }).click();
      }
      const submit = page.getByRole('button', { name: mode === 'now' ? 'Launch' : 'Schedule', exact: true });
      await submit.click();
      await expect.poll(() => sent).toMatchObject({
        provider: 'openai', model: 'custom-model', params: { topic: 'attention' },
      });
      await expect(page.getByRole('alert')).toHaveText('model rejected by the provider');
      await page.locator('#launch-provider').click();
      await page.getByRole('option', { name: 'Configured default' }).click();
      await submit.click();
      await expect.poll(() => sent).not.toHaveProperty('provider');
      expect(sent).not.toHaveProperty('model');
    });
  }

  test('renders the pack schema with defaults and doc strings', async ({ page }) => {
    await stubApi(page);
    await ready(page, LAUNCH);

    await expect(page.locator('#launch-param-topic')).toHaveValue('');
    await expect(page.locator('#launch-param-depth')).toHaveValue('shallow');
    await expect(page.getByText('What the survey covers.')).toBeVisible();
    await expect(page.getByText('How far to chase citations.')).toBeVisible();
  });

  test('checks the pattern on blur', async ({ page }) => {
    await stubApi(page);
    await ready(page, LAUNCH);

    await page.locator('#launch-param-topic').fill('ATTENTION');
    await page.locator('#launch-param-topic').blur();

    await expect(page.getByRole('alert')).toHaveText('topic must match ^[a-z ]+$');
    await expect(page.locator('#launch-param-topic')).toHaveAttribute('aria-invalid', 'true');
  });

  test('ceilings are their own section, bounded by the deploy caps', async ({ page }) => {
    await stubApi(page);
    await ready(page, LAUNCH);

    await expect(page.getByText('Launcher-owned')).toBeVisible();
    await expect(page.getByText('Capped at $25 per run.')).toBeVisible();
    await expect(page.locator('#launch-max-time')).toHaveValue('30m');

    await page.locator('#launch-max-time').fill('6h');
    await page.locator('#launch-max-time').blur();
    await expect(
      page.getByRole('alert').filter({ hasText: "max_time is above this controller's cap of 4h" }),
    ).toBeVisible();
  });

  test('a server rejection lands on the field that produced it', async ({ page }) => {
    await stubApi(page);
    await refuseWith(page, 'topic', '"attention" is already covered by a live run');
    await ready(page, LAUNCH);

    await page.locator('#launch-param-topic').fill('attention');
    await page.getByRole('button', { name: 'Launch' }).click();

    await expect(
      page.getByRole('alert').filter({ hasText: 'is already covered by a live run' }),
    ).toBeVisible();
    await expect(page.locator('#launch-param-topic')).toHaveAttribute('aria-invalid', 'true');
  });

  test('a schedule is withheld until its firings are previewed', async ({ page }) => {
    await stubApi(page);
    await ready(page, LAUNCH);

    await page.getByRole('button', { name: 'On a schedule' }).click();
    await expect(page.locator('#launch-cron-expr')).toHaveValue('0 6 * * MON-FRI');
    await expect(page.getByRole('button', { name: 'Schedule', exact: true })).toBeDisabled();

    await page.locator('#launch-tz').fill('UTC');
    await page.getByRole('button', { name: 'Preview firings' }).click();

    await expect(page.getByText('2026-08-24T06:00:00Z')).toBeVisible();
    await expect(page.getByRole('button', { name: 'Schedule', exact: true })).toBeEnabled();

    await page.locator('#launch-cron-expr').fill('0 7 * * *');
    await expect(page.getByText('2026-08-24T06:00:00Z')).toBeHidden();
    await expect(page.getByRole('button', { name: 'Schedule', exact: true })).toBeDisabled();
  });

  test('a relaunch prefills the form from the run snapshot, still editable', async ({ page }) => {
    await stubApi(page);
    await withProvider(page);
    await page.route('**/api/playbook-runs/*', (route: Route) => route.fulfill({
      status: 200, contentType: 'application/json',
      body: JSON.stringify({
        launch: { ...PLAYBOOK_RUN, agent_provider: 'openai', agent_model: 'chosen-model' },
      }),
    }));
    await ready(page, `${LAUNCH}?relaunch=playbook%3Asurvey%3A0199`);

    await expect(page.locator('#launch-param-topic')).toHaveValue('attention kernels');
    await expect(page.locator('#launch-param-depth')).toHaveValue('deep');
    await expect(page.locator('#launch-max-time')).toHaveValue('2h');
    await expect(page.locator('#launch-provider')).toContainText('Test provider');
    await expect(page.locator('#launch-model')).toHaveValue('chosen-model');
    await expect(page.getByText('Prefilled from playbook:survey:0199')).toBeVisible();

    await page.locator('#launch-param-topic').fill('paged attention');
    await expect(page.locator('#launch-param-topic')).toHaveValue('paged attention');
  });

  test('the runs rail relaunches a listed run', async ({ page }) => {
    await stubApi(page);
    await page.route('**/api/playbook-runs', (route: Route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify([PLAYBOOK_RUN]),
      }),
    );
    await ready(page, '/playbook-runs');

    await page.getByRole('link', { name: 'Relaunch' }).click();
    await expect(page.locator('#launch-param-topic')).toHaveValue('attention kernels');
  });

  /// The launch form says what substrate the pack needs and where this deployment will run it,
  /// so the ceiling section is not the only thing bounding the launch a reader can see.
  test('the form names the substrate the run will use', async ({ page }) => {
    await stubApi(page);
    await ready(page, LAUNCH);

    await expect(page.getByText('Substrate')).toBeVisible();
    await expect(page.getByText('[agent] backend = local')).toBeVisible();
    await expect(page.getByText('local dispatch')).toBeVisible();
    await expect(page.getByText('Cannot dispatch')).toHaveCount(0);
  });

  /// Options a task computed: a list from the latest run with its age, a keyed list that follows
  /// another field and takes other values, a greyed-out pick, and a refresh that recomputes them.
  test('offers task-computed options and refreshes them', async ({ page }) => {
    await stubApi(page);
    await page.route('**/api/playbooks/survey/schema', (route: Route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          type: 'object',
          properties: {
            release: {
              type: 'string',
              'x-choices-from': { task: 'release_options', field: 'releases' },
              'x-choices-snapshot': { value: ['3.6.0 GA', '3.7 Fast-1'], run_id: 'r1', digest: 'd', captured_at: new Date().toISOString() },
            },
            component: {
              type: 'string',
              'x-allow-other': true,
              'x-choices-from': { task: 'release_options', field: 'components', keyed_by: 'release' },
              'x-choices-snapshot': { value: { '3.7 Fast-1': ['vllm', 'flashinfer'] }, run_id: 'r1', digest: 'd', captured_at: null },
            },
            target_branch: {
              type: 'string',
              default: '',
              'x-placeholder-from': { task: 'release_options', field: 'branches', keyed_by: 'release' },
              'x-placeholder-snapshot': { value: { '3.7 Fast-1': 'sync-v0.33.0' }, run_id: 'r1', digest: 'd', captured_at: null },
            },
          },
          required: ['release'],
        }),
      }),
    );
    let sent: unknown = null;
    await page.route('**/api/playbooks/survey/launch', (route: Route) => {
      sent = JSON.parse(route.request().postData() ?? '{}');
      return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ key: 'RUN-0001' }) });
    });
    await ready(page, LAUNCH);

    const release = page.locator('#launch-param-release');
    await expect(release.locator('option')).toHaveText(['Select…', '3.6.0 GA', '3.7 Fast-1']);
    await page.getByRole('button', { name: 'About the options' }).hover();
    await expect(page.getByText(/release_options · \d+s ago/)).toBeVisible();
    await release.selectOption('3.7 Fast-1');

    const component = page.locator('#launch-param-component');
    await expect(component.locator('option')).toHaveText(['—', 'vllm', 'flashinfer', 'Other…']);
    await component.selectOption({ label: 'Other…' });
    await page.locator('#launch-param-component-other').fill('triton');
    await expect(component).toHaveValue('\u0000other');

    await expect(page.locator('#launch-param-target_branch')).toHaveAttribute('placeholder', 'sync-v0.33.0');

    await page.getByRole('button', { name: 'Refresh options' }).click();
    await expect.poll(() => sent).toMatchObject({ params: { 'choices.refresh': 'true' } });
  });

  test('picks several task-computed options and frees what they key for one', async ({ page }) => {
    await stubApi(page);
    const from = (field: string, keyed = true) => ({ task: 'release_options', field, ...(keyed && { keyed_by: 'releases' }) });
    const snapshot = (value: unknown) => ({ value, run_id: 'r1', digest: 'd', captured_at: null });
    await page.route('**/api/playbooks/survey/schema', (route: Route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          type: 'object',
          properties: {
            releases: {
              type: 'array',
              items: { type: 'string' },
              uniqueItems: true,
              default: [],
              'x-choices-from': from('releases', false),
              'x-choices-snapshot': snapshot(['3.6.0 GA', '3.7 Fast-1']),
            },
            component: {
              type: 'string',
              default: '',
              'x-choices-from': from('components'),
              'x-choices-snapshot': snapshot({ '3.7 Fast-1': ['vllm', 'flashinfer'] }),
            },
          },
          'x-order': ['releases', 'component'],
        }),
      }),
    );
    let sent: unknown = null;
    await page.route('**/api/playbooks/survey/launch', (route: Route) => {
      sent = JSON.parse(route.request().postData() ?? '{}');
      return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ key: 'RUN-0001' }) });
    });
    await ready(page, LAUNCH);

    const component = page.locator('#launch-param-component');
    await expect(component).toBeDisabled();
    await page.getByRole('button', { name: '3.7 Fast-1' }).click();
    await expect(component).toBeEnabled();
    await component.selectOption('flashinfer');
    await page.getByRole('button', { name: '3.6.0 GA' }).click();
    await expect(component).toBeDisabled();
    await expect(page.getByText('Applies when releases has exactly one pick.')).toBeVisible();

    await page.getByRole('button', { name: 'Launch', exact: true }).click();
    await expect.poll(() => sent).toMatchObject({ params: { releases: '["3.6.0 GA","3.7 Fast-1"]' } });
    expect((sent as { params: object }).params).not.toHaveProperty('component');
  });

  test('picks from a long list in a dropdown that filters', async ({ page }) => {
    await stubApi(page);
    await page.route('**/api/playbooks/survey/schema', (route: Route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          type: 'object',
          properties: {
            releases: {
              type: 'array',
              items: { type: 'string', enum: ['3.7', '3.6', '3.5', '3.4', '3.3', '3.2'] },
              uniqueItems: true,
              default: [],
            },
          },
        }),
      }),
    );
    let sent: unknown = null;
    await page.route('**/api/playbooks/survey/launch', (route: Route) => {
      sent = JSON.parse(route.request().postData() ?? '{}');
      return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ key: 'RUN-0001' }) });
    });
    await ready(page, LAUNCH);

    const trigger = page.locator('#launch-param-releases');
    await expect(trigger).toHaveText(/None picked/);
    await trigger.click();
    await page.getByRole('option', { name: '3.5' }).click();
    await page.getByRole('option', { name: '3.7' }).click();
    await page.getByPlaceholder('Filter').fill('3.2');
    await expect(page.getByRole('option')).toHaveCount(1);
    await page.getByRole('option', { name: '3.2' }).click();
    await page.keyboard.press('Escape');
    await expect(page.getByRole('option')).toHaveCount(0);
    await expect(trigger).toHaveText(/3 picked/);
    await page.getByRole('button', { name: 'Remove 3.5' }).click();

    await page.getByRole('button', { name: 'Launch', exact: true }).click();
    await expect.poll(() => sent).toMatchObject({ params: { releases: '["3.7","3.2"]' } });
  });

  test('asks for a confirmation only when the picked value is flagged', async ({ page }) => {
    await stubApi(page);
    await page.route('**/api/playbooks/survey/schema', (route: Route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          type: 'object',
          properties: {
            release: {
              type: 'string',
              'x-choices-from': { task: 'release_options', field: 'releases' },
              'x-choices-snapshot': { value: ['3.6.0 GA', '3.7 Fast-2'], run_id: 'r1', digest: 'd', captured_at: null },
            },
            accept_tentative: {
              type: 'boolean',
              default: false,
              'x-confirm-from': { task: 'release_options', field: 'tentative', keyed_by: 'release' },
              'x-confirm-snapshot': {
                value: { '3.6.0 GA': '', '3.7 Fast-2': 'vLLM "0.33.0?" may still change. Launch anyway?' },
                run_id: 'r1',
                digest: 'd',
                captured_at: null,
              },
            },
          },
          required: ['release'],
        }),
      }),
    );
    let sent: unknown = null;
    await page.route('**/api/playbooks/survey/launch', (route: Route) => {
      sent = JSON.parse(route.request().postData() ?? '{}');
      return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ key: 'RUN-0001' }) });
    });
    await ready(page, LAUNCH);

    const confirm = page.locator('#launch-param-accept_tentative');
    await page.locator('#launch-param-release').selectOption('3.6.0 GA');
    await expect(confirm).toHaveCount(0);
    await page.locator('#launch-param-release').selectOption('3.7 Fast-2');
    await expect(confirm).toBeVisible();
    await expect(page.getByText('vLLM "0.33.0?" may still change. Launch anyway?')).toBeVisible();

    await page.getByRole('button', { name: 'Launch' }).click();
    await expect(page.getByRole('alert').filter({ hasText: 'Check this box to launch' })).toBeVisible();
    expect(sent).toBeNull();

    await page.locator('label[for="launch-param-accept_tentative"]').click();
    await page.getByRole('button', { name: 'Launch' }).click();
    await expect.poll(() => sent).toMatchObject({ params: { release: '3.7 Fast-2', accept_tentative: 'true' } });
  });

  test('the registry and the form are accessible', async ({ page }) => {
    await stubApi(page);
    for (const path of ['/playbooks', LAUNCH]) {
      await ready(page, path);
      const { violations } = await new AxeBuilder({ page })
        .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa'])
        .analyze();
      const summary = violations.map((v) => `${v.id} (${v.nodes.length}): ${v.help}`).join('\n');
      expect(violations, `${path}\n${summary}`).toEqual([]);
    }
  });
});
