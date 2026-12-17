import { expect, test } from '@playwright/test';
import { IMPORT_ID, PACK_IMPORT, stubApi } from './api';

const image = `registry.example.com/organization/ci/python@sha256:${'a'.repeat(64)}`;
const execution = { kind: 'container', image, working_dir: 'packages/app', resources: { requests: { cpu_millis: 250 }, limits: { cpu_millis: 1000, memory_mib: 4096 } } };
const command = { executable: 'python3', args: ['-m', 'unittest', 'a b', '$HOME', ''] };
const task = {
  name: 'build', kind: 'command', stage: 'iteration', depends_on: [], session: '',
  needs: 'any', required: true, over: '', max_fanout: 0, when: '', keyed: [], execution, command,
};

test('imported graph shows a long image without moving when details open', async ({ page }) => {
  await stubApi(page);
  await page.route('**/api/playbooks/imports**', (route) =>
    new URL(route.request().url()).pathname.endsWith('/shares') ? route.fallback() : route.fulfill({ json: {
      ...PACK_IMPORT,
      actions: ['read', 'approve'],
      graph: { ...PACK_IMPORT.graph, nodes: PACK_IMPORT.graph.nodes.map((node) => node.name === 'summarize' ? { ...node, execution, command } : node) },
    } }),
  );
  await page.goto(`/playbooks/import/${IMPORT_ID}`);
  const graph = page.getByTestId('workflow-graph');
  const card = graph.locator('[data-task="summarize"]');
  await expect(card).toContainText(image);
  await expect(card).toContainText('over read.paper');
  const viewport = graph.locator('.react-flow__viewport');
  const before = await viewport.getAttribute('style');
  await card.click();
  const panel = page.getByRole('complementary', { name: 'Task summarize' });
  await expect(panel).toContainText(image);
  await expect(panel).toContainText('packages/app');
  await expect(panel).toContainText('250 millicores');
  await expect(panel).toContainText('4096 MiB');
  await expect(panel).toContainText(JSON.stringify(command.args));
  await expect(panel).toContainText('container');
  expect(await panel.evaluate((element) => element.scrollWidth <= element.clientWidth)).toBe(true);
  await expect(viewport).toHaveAttribute('style', before ?? '');
  await graph.screenshot({ path: '/tmp/crucible-image-graph-import.png' });
});

for (const source of ['recorded', 'live']) {
  test(`${source} run graph retains image metadata and keeps its viewport when selected`, async ({ page }) => {
    await stubApi(page);
    if (source === 'recorded') {
      await page.route(/\/api\/runs\/RUN-0412\/graph(?:\?.*)?$/, (route) => route.fulfill({ json: {
        plan_version: 1, tasks: [task], results: [{ task: 'build', iter: 0, status: 'fail', note: 'container execution is unsupported', links: [], repairs: [] }],
        outputs: [], fanout: [], decisions: [],
      } }));
    } else {
      await page.route(/\/api\/runs\/RUN-0412\/graph(?:\?.*)?$/, (route) => route.fulfill({ status: 404, json: { error: 'not ingested yet' } }));
      await page.route('**/api/runs/RUN-0412/live', (route) => route.fulfill({ contentType: 'text/event-stream', body:
        `event: session\ndata: ${JSON.stringify({ kind: 'plan_admitted', plan_version: 1, tasks: [task] })}\n\nevent: end\ndata: run-not-running\n\n`,
      }));
    }
    await page.goto('/runs/RUN-0412');
    const graph = page.getByTestId('workflow-graph');
    const card = graph.locator('[data-task="build"]');
    await expect(card).toContainText(image);
    const viewport = graph.locator('.react-flow__viewport');
    const before = await viewport.getAttribute('style');
    const height = await graph.evaluate((element) => element.getBoundingClientRect().height);
    await card.click();
    const panel = page.getByRole('complementary', { name: 'Task build' });
    await expect(panel).toContainText(image);
  await expect(panel).toContainText('packages/app');
  await expect(panel).toContainText('250 millicores');
  await expect(panel).toContainText('4096 MiB');
  await expect(panel).toContainText(JSON.stringify(command.args));
    await expect(viewport).toHaveAttribute('style', before ?? '');
    expect(await graph.evaluate((element) => element.getBoundingClientRect().height)).toBe(height);
    expect(await panel.evaluate((element) => element.scrollWidth <= element.clientWidth)).toBe(true);
    await graph.screenshot({ path: `/tmp/crucible-image-graph-${source}.png` });
    await graph.press('Escape');
    await expect(panel).toBeHidden();
    await expect(viewport).toHaveAttribute('style', before ?? '');
  });
}
