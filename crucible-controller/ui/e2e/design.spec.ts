import AxeBuilder from '@axe-core/playwright';
import { expect, test, type Page } from '@playwright/test';
import { stubApi } from './api';

const ROUTES = [
  { path: '/', name: 'dashboard' },
  { path: '/approvals', name: 'approvals' },
  { path: '/schedules', name: 'schedules' },
  { path: '/playbook-runs', name: 'playbook-runs' },
  { path: '/activity', name: 'activity' },
  { path: '/secrets', name: 'secrets' },
];

const VARIANTS = [
  { brand: 'crucible', theme: 'light', suffix: 'light' },
  { brand: 'crucible', theme: 'dark', suffix: 'dark' },
  { brand: 'redhat', theme: 'light', suffix: 'redhat-light' },
  { brand: 'redhat', theme: 'dark', suffix: 'redhat-dark' },
] as const;

type Variant = (typeof VARIANTS)[number];

async function settle(page: Page, variant: Variant): Promise<void> {
  await page.clock.setFixedTime(new Date('2026-08-24T12:00:00Z'));
  await page.emulateMedia({ colorScheme: variant.theme });
  await page.addInitScript(({ theme, brand }: { theme: string; brand: string }) => {
    localStorage.setItem('theme', theme);
    localStorage.setItem('brand', brand);
  }, variant);
}

async function ready(page: Page, path: string): Promise<void> {
  const crashes: string[] = [];
  page.on('pageerror', (e) => crashes.push(String(e)));

  await page.goto(path);
  await page.waitForLoadState('networkidle');
  await page.evaluate(() => document.fonts.ready);

  expect(crashes, `uncaught exceptions on ${path}:\n${crashes.join('\n')}`).toEqual([]);
  await expect(page.locator('main')).toBeVisible();
  await expect(page.locator('#root')).not.toBeEmpty();
}

for (const variant of VARIANTS) {
  test.describe(`${variant.suffix} theme`, () => {
    for (const route of ROUTES) {
      test(`${route.name} matches its baseline`, async ({ page }) => {
        await stubApi(page);
        await settle(page, variant);
        await ready(page, route.path);

        await expect(page).toHaveScreenshot(`${route.name}-${variant.suffix}.png`, { fullPage: true });
      });
    }
  });
}

test.describe('design rules', () => {
  test('nothing in the product is rounded and nothing casts a shadow', async ({ page }) => {
    await stubApi(page);
    await ready(page, '/playbook-runs');

    const violations = await page.evaluate(() => {
      const bad: string[] = [];
      for (const el of document.querySelectorAll('*')) {
        const s = getComputedStyle(el);
        const radius = [s.borderTopLeftRadius, s.borderTopRightRadius, s.borderBottomLeftRadius, s.borderBottomRightRadius];
        const rounded = radius.some((r) => r !== '0px' && r !== '');
        const shadowed = s.boxShadow !== 'none' && s.boxShadow !== '';
        if (rounded || shadowed) {
          bad.push(`${el.tagName.toLowerCase()}.${el.className.toString().slice(0, 40)} radius=${radius[0]} shadow=${s.boxShadow}`);
        }
      }
      return bad;
    });

    expect(violations, `rounded or shadowed elements:\n${violations.join('\n')}`).toEqual([]);
  });

  test('numeric table cells carry tabular figures', async ({ page }) => {
    await stubApi(page);
    await ready(page, '/playbook-runs');

    const cells = await page.evaluate(() =>
      [...document.querySelectorAll('td')]
        .filter((td) => /^[$\d]/.test(td.textContent?.trim() ?? ''))
        .map((td) => getComputedStyle(td).fontVariantNumeric),
    );

    expect(cells.length).toBeGreaterThan(0);
    for (const v of cells) expect(v).toContain('tabular-nums');
  });
});

for (const variant of VARIANTS) {
  test.describe(`${variant.suffix} accessibility`, () => {
    for (const route of ROUTES) {
      test(`${route.name} has no WCAG A/AA violations`, async ({ page }) => {
        await stubApi(page);
        await settle(page, variant);
        await ready(page, route.path);

        const { violations } = await new AxeBuilder({ page })
          .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa'])
          .analyze();

        const summary = violations.map((v) => `${v.id} (${v.nodes.length}): ${v.help}`).join('\n');
        expect(violations, summary).toEqual([]);
      });
    }
  });
}
