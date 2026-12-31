import { test, expect, type Page } from '@playwright/test'
import { execFileSync, spawn } from 'node:child_process'
import { mkdtempSync, readFileSync, rmSync, existsSync, writeFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { once } from 'node:events'
import { expectNoOverflow, frontend, port } from './frontend'
import { kinds, type MaintenanceStatus } from '../src/api'

async function capture(page: Page, name: string) {
  await page.evaluate(() => document.fonts.ready)
  await page.screenshot({ path: 'test-results/' + name + '.png', animations: 'disabled' })
}
async function expectGraphFrame(page: Page, nodes: number, edges: number) {
  const canvas = page.locator('.graph-host canvas.sigma-labels, .graph-host.overview canvas')
  await expect
    .poll(
      () =>
        canvas.evaluateAll((elements) => {
          const frame = elements[0] as HTMLCanvasElement | undefined
          if (!frame) return null
          const host = frame.parentElement!
          const stage = host.querySelector<HTMLCanvasElement>('canvas.sigma-stage')
          if (stage && (frame.width !== stage.width || frame.height !== stage.height)) return null
          return {
            nodes: Number(frame.dataset.visibleNodes),
            edges: Number(frame.dataset.renderedEdges),
            resized:
              frame.clientWidth === host.clientWidth && frame.clientHeight === host.clientHeight,
          }
        }),
      { timeout: 12000 },
    )
    .toEqual({ nodes, edges, resized: true })
}

// Singletons sit on the vertical centerline, below the bubble heading.
async function singletonPosition(page: Page, name: string) {
  const box = await page
    .locator('.overview-bubble')
    .filter({
      has: page.getByRole('button', { name: 'Focus ' + name, exact: true }),
    })
    .boundingBox()
  if (!box) throw Error('Missing bubble for ' + name)
  return [box.x + box.width / 2, box.y + box.height * 0.61] as const
}

function sidebar(page: Page, name: string) {
  return page.getByRole('navigation').getByRole('link', { name, exact: true })
}

async function expectCurrentPage(page: Page, name: string) {
  await expect(page.locator('nav a[aria-current="page"]')).toHaveText([name])
}

test('scoped deep links survive login, reload and browser history', async ({ page }) => {
  const server = await frontend('http://127.0.0.1:1')
  const project = { id: 'p/a+b&c', name: 'Project' }
  const query = '?project=' + encodeURIComponent(project.id)
  const scope = page.getByLabel('Project scope')
  let signedIn = false
  try {
    await page.route('**/api/1.0/**', (route) => {
      const { pathname, searchParams } = new URL(route.request().url())
      if (pathname.endsWith('/session')) {
        signedIn = true
        return route.fulfill({ json: {} })
      }
      if (!signedIn) return route.fulfill({ status: 401, json: { error: 'Unauthorized' } })
      if (pathname.endsWith('/projects')) return route.fulfill({ json: { projects: [project] } })
      if (pathname.endsWith('/memories')) {
        const title =
          searchParams.get('all_projects') === 'true'
            ? 'All data'
            : (searchParams.get('project') ?? 'Shared data')
        const memory = { id: 'm', title, kind: 'note', tags: [], updated_at: '2026-01-01' }
        return route.fulfill({ json: { memories: [memory] } })
      }
      return route.abort()
    })
    const check = async (path: string, value: string, title: string) => {
      await expect(page).toHaveURL(server.url + path)
      await expect(scope).toHaveValue(value)
      await expect(
        page.getByRole('heading', {
          name: path.startsWith('/archive') ? 'Archive' : 'Memories',
          exact: true,
        }),
      ).toBeVisible()
      await expect(page.getByRole('table').getByRole('rowheader')).toHaveText(title)
    }
    await page.goto(server.url + '/memories' + query)
    await page.getByLabel('Owner token', { exact: true }).fill('test-token')
    await page.getByRole('button', { name: 'Sign in' }).click()
    await check('/memories' + query, project.id, project.id)
    await expect(sidebar(page, 'Overview')).toHaveAttribute(
      'href',
      '/graph?view=overview&project=' + encodeURIComponent(project.id),
    )
    await expect(sidebar(page, 'Graph')).toHaveAttribute('href', '/graph' + query)
    await page.getByRole('button', { name: 'New memory', exact: true }).click()
    await page.getByLabel('Content', { exact: true }).fill('Private draft')
    await expect(page).toHaveURL(server.url + '/memories' + query)
    await page.reload()
    await check('/memories' + query, project.id, project.id)
    await expect(page.getByRole('dialog')).toHaveCount(0)
    const archive = sidebar(page, 'Archive')
    await expect(archive).toHaveAttribute('href', '/archive' + query)
    await archive.click()
    await check('/archive' + query, project.id, project.id)
    await expect(archive).toHaveAttribute('aria-current', 'page')
    await expect(scope.locator('option').filter({ hasText: 'All projects' })).toHaveCount(0)
    await scope.selectOption('')
    await check('/archive', '', 'Shared data')

    await page.getByRole('button', { name: 'New memory', exact: true }).click()
    const content = page.getByLabel('Content', { exact: true })
    await content.fill('Keep this draft')
    const declined = page.waitForEvent('dialog').then(async (dialog) => {
      await dialog.dismiss()
      return dialog.type()
    })
    await page.goBack()
    expect(await declined).toBe('confirm')
    await expect(page).toHaveURL(server.url + '/archive')
    await expect(scope).toHaveValue('')
    await expect(content).toHaveValue('Keep this draft')
    page.once('dialog', (dialog) => dialog.accept())
    await page.getByRole('button', { name: 'Cancel', exact: true }).click()
    await expect(page.getByRole('dialog')).toHaveCount(0)
    await check('/archive', '', 'Shared data')
    await page.goBack()
    await check('/archive' + query, project.id, project.id)
    await page.goBack()
    await check('/memories' + query, project.id, project.id)
    await page.goForward()
    await check('/archive' + query, project.id, project.id)
    await page.goForward()
    await check('/archive', '', 'Shared data')
    await page.goto(server.url + '/archive?project=all')
    await check('/archive', '', 'Shared data')
  } finally {
    server.close()
  }
})

test('Memories filters and inspector preserve the current row on laptop and phone', async ({
  page,
}) => {
  const server = await frontend('http://127.0.0.1:1')
  const project = { id: 'payments', name: 'Payments API' }
  const identifier = 'PaymentAuthorizationReconciliationRetryPolicyConfiguration'
  const records = [
    ['Retry failed webhooks', 'webhooks', 'delivery'],
    ['Invoice numbering', 'billing', 'invoices'],
    ['Store amounts in minor units', 'billing', 'currency'],
    ['Verify webhook signatures', 'webhooks', 'security'],
    ['Refund approval window', 'refunds'],
    ['Rotate signing keys', 'security', 'keys'],
    ['Replay duplicate events safely', 'webhooks', 'events'],
    ['Daily ledger reconciliation', 'ledger', 'jobs'],
    ['Currency conversion rates', 'billing', 'currency'],
    ['Pin the API version', 'api'],
    ['Monitor callback latency', 'webhooks', 'metrics'],
    ['Partial refunds', 'refunds', 'ledger'],
    ['Invoice PDF templates', 'billing', 'invoices'],
    ['Sandbox test accounts', 'testing'],
    ['Out-of-order events', 'webhooks', 'events'],
    ['Monthly settlement report', 'ledger'],
    ['Zahlungsbestätigung für zurückgestellte Überweisungen', 'payments', 'banking'],
    [identifier, 'payments', 'authorization'],
    ['Audit log retention', 'security'],
    ['Queue backpressure', 'webhooks', 'delivery'],
    ['Cancel pending transfers', 'banking'],
    ['Exchange rate rounding', 'billing'],
    ['Export accounting entries', 'ledger'],
    ['Webhook delivery receipts', 'webhooks'],
    ['Dispute evidence uploads', 'disputes'],
    ['Reissue an invoice', 'billing'],
    ['Reconcile chargebacks', 'disputes'],
    ['Track failed payouts', 'banking'],
    ['Subscription renewal reminders', 'billing'],
    ['Simulate a declined card', 'testing'],
  ].map(([title, ...tags], i) => ({
    id: 'mem_' + crypto.randomUUID(),
    title,
    tags,
    project_id: tags.includes('security') ? null : project.id,
    kind: kinds[(i + 3) % kinds.length],
    updated_at: new Date(Date.UTC(2026, 11, 18, 14 - 5 * i, 32 - 13 * i)).toISOString(),
    updated_by: 'owner',
    revision: 3,
    status: 'active',
    importance: 'normal',
    content:
      'Retry temporary failures with **exponential backoff**. Stop after five attempts and notify the on-call engineer.',
    references: [
      { path: 'src/payments/' + (title === identifier ? identifier : 'delivery') + '.ts' },
    ],
  }))
  const table = page.getByRole('table', { name: 'Memories' })
  const rows = table.getByRole('button')
  const tag = page.getByLabel('Filter by tag')
  const clear = page.getByRole('button', { name: 'Clear filters' })
  const nav = page.getByRole('navigation')
  const inspector = page.getByRole('complementary', { name: 'Memory details' })
  const close = inspector.getByRole('button', { name: 'Close memory' })
  const markdown = inspector.locator('.markdown strong').filter({ hasText: 'exponential backoff' })
  const expectSelection = async (titles: string[]) => {
    await expect(table.locator('tr[data-current] button')).toHaveText(titles)
    await expect(table.locator('button[aria-current="true"]')).toHaveText(titles)
  }
  const checkOverlayFocus = async () => {
    await expect(close).toBeFocused()
    await page.keyboard.press('Shift+Tab')
    await expect(page.locator('.view:focus-within')).toHaveCount(0)
    await page.keyboard.press('Tab')
    await expect(close).toBeFocused()
    await close.click()
  }
  const target = table.getByRole('button', { name: identifier })
  const position = () => page.locator('.view').evaluate((el) => el.scrollTop)
  const inspect = async (input: 'keyboard' | 'click') => {
    await expect(target).toBeInViewport({ ratio: 0.9 })
    const before = await position()
    expect(before).toBeGreaterThan(0)
    if (input === 'keyboard') await page.keyboard.press('Enter')
    else await target.click()
    await expect(close).toBeFocused()
    await expect(inspector.getByRole('heading', { name: identifier })).toBeVisible()
    await expect(inspector.getByText('src/payments/' + identifier + '.ts')).toBeVisible()
    await expectNoOverflow(page)
    if (input === 'keyboard') await page.keyboard.press('Escape')
    else await close.click()
    await expect(inspector).toBeHidden()
    await expect(target).toBeFocused()
    await expect(target).toBeInViewport({ ratio: 0.9 })
    // Allow reflow by one row, but catch jumping back to the top or recentering.
    expect(Math.abs((await position()) - before)).toBeLessThan(
      await target.evaluate((el) => el.clientHeight),
    )
  }
  try {
    await page.route('**/api/1.0/**', (route) => {
      const { pathname, searchParams } = new URL(route.request().url())
      const json = (data: unknown) => route.fulfill({ json: data })
      if (pathname.endsWith('/projects')) return json({ projects: [project] })
      if (pathname.endsWith('/memories')) {
        const filter = searchParams.get('tag')
        return json({ memories: records.filter((r) => !filter || r.tags.includes(filter)) })
      }
      if (pathname.endsWith('/search')) {
        const { query } = route.request().postDataJSON()
        return json({ results: records.filter((r) => r.title.includes(query)) })
      }
      if (pathname.endsWith('/graph')) return json({ nodes: [], edges: [] })
      const memory = records.find((r) => pathname.endsWith('/memories/' + r.id))
      return memory ? json(memory) : route.abort()
    })
    await page.setViewportSize({ width: 1366, height: 768 })
    await page.goto(server.url + '/memories?project=' + project.id)
    await expect(rows).toHaveCount(records.length)
    await expect(table.getByRole('columnheader')).toHaveText([
      'Title',
      'Kind',
      'Scope',
      'Tags',
      'Updated',
      'Inspect',
    ])
    await expectNoOverflow(page)
    await capture(page, 'memories')
    await page.getByTitle('Collapse sidebar').click()
    await expect(nav).toBeHidden()
    await expect(page.getByTitle('Expand sidebar')).toBeFocused()
    await expectNoOverflow(page)
    await page.keyboard.press('Enter')
    await expect(page.getByTitle('Collapse sidebar')).toBeFocused()
    await expectCurrentPage(page, 'Memories')

    await tag.click()
    await page.keyboard.type('webhooks')
    await expect(rows).toHaveCount(records.filter((r) => r.tags.includes('webhooks')).length)
    await capture(page, 'memories-filter')
    await rows.first().click()
    await expect(inspector.getByText('No linked memories visible in this scope.')).toBeVisible()
    await expect(markdown).toBeVisible()
    await expectSelection(['Retry failed webhooks'])
    await capture(page, 'memories-details')
    // Search changes the selection, but the original row still owns return focus.
    await page.keyboard.press('Control+k')
    const next = 'Verify webhook signatures'
    const search = page.getByLabel('Search by keyword')
    await expect(search).toBeFocused()
    await search.fill('webhook')
    await expect(page.getByText('Results', { exact: true })).toBeVisible()
    await expect(
      page.getByRole('option', { name: 'Retry failed webhooks', selected: true }),
    ).toBeVisible()
    await page.keyboard.press('ArrowDown')
    await expect(page.getByRole('option', { name: next, selected: true })).toBeVisible()
    await page.keyboard.press('Enter')
    await expect(inspector.getByRole('heading', { name: next })).toBeVisible()
    await expectSelection([next])
    await close.click()
    await expect(rows.first()).toBeFocused()
    await expectSelection([])
    await expect(tag).toHaveValue('webhooks')

    await tag.selectText()
    await page.keyboard.type('unmatched')
    await expect(page.getByText('No matches for these filters.')).toBeVisible()
    await expect(rows).toHaveCount(0)
    await page.keyboard.press('Tab')
    await expect(page.getByLabel('Filter by kind')).toBeFocused()
    await page.keyboard.press('Tab')
    await expect(clear).toBeFocused()
    await page.keyboard.press('Enter')
    await expect(tag).toBeFocused()
    await expect(tag).toHaveValue('')
    await expect(rows).toHaveCount(records.length)
    await page.keyboard.press('Tab')
    await expect(page.getByLabel('Filter by kind')).toBeFocused()
    for (const record of records) {
      await page.keyboard.press('Tab')
      if (record.title === identifier) break
    }
    await expect(target).toBeFocused()
    await inspect('keyboard')

    await page.setViewportSize({ width: 1100, height: 768 })
    await page.keyboard.press('Enter')
    await checkOverlayFocus()
    await expect(target).toBeFocused()

    await page.setViewportSize({ width: 390, height: 844 })
    await page.goto(server.url + '/memories?project=' + project.id)
    await expect(rows).toHaveCount(records.length)
    await expect(table.getByRole('columnheader')).toHaveText(['Title', 'Kind', 'Inspect'])
    await expectNoOverflow(page)
    await capture(page, 'memories-mobile')
    await rows.first().click()
    await expect(markdown).toBeVisible()
    await expect(inspector.getByText('No linked memories visible in this scope.')).toBeVisible()
    await capture(page, 'memories-details-mobile')
    await checkOverlayFocus()
    await expect(rows.first()).toBeFocused()
    await target.evaluate((el) => el.scrollIntoView({ block: 'center' }))
    await inspect('click')
    await page.setViewportSize({ width: 320, height: 568 })
    const menu = page.getByTitle('Open menu')
    await menu.click()
    await expect(page.getByTitle('Close menu')).toBeFocused()
    await expectCurrentPage(page, 'Memories')
    await expectNoOverflow(page)
    await page.keyboard.press('Escape')
    await expect(nav).toBeHidden()
    await expect(menu).toBeFocused()
    await expectNoOverflow(page)
    await target.click()
    await expect(inspector.getByRole('heading', { name: identifier })).toBeInViewport()
    await expectNoOverflow(page)
  } finally {
    server.close()
  }
})

test('graph and browse show saved references and only copy a safe local check', async ({
  page,
}) => {
  const server = await frontend('http://127.0.0.1:1')
  const ref = {
    path: 'src/ledger.ts',
    symbol: 'Ledger.update',
    branch: 'feat/' + 'a'.repeat(80) + '$(test)',
    commit: 'abc12345'.repeat(5),
    hash: 'sha256:' + 'fedcba98'.repeat(8),
  }
  const memory = {
    id: 'mem_' + crypto.randomUUID(),
    title: 'Ledger updates',
    content: 'Save the balance.',
    kind: 'note',
    status: 'active',
    importance: 'normal',
    revision: 1,
    updated_at: '2026-01-01',
    tags: [],
    references: [ref, { path: 'legacy.ts', commit: 'v1' }],
  }
  const unsafe = { ...memory, id: 'mem_bad;echo', title: 'Unsafe ID' }
  const plain = { ...memory, id: 'mem_plain', title: 'No references', references: [] }
  const memories = [memory, unsafe, plain]
  const inspector = page.getByRole('complementary', { name: 'Memory details' })
  const copy = inspector.getByRole('button', { name: 'Copy verification command' })
  const command = 'anki-client verify ' + memory.id
  const writes: string[] = []
  try {
    await page.exposeFunction('recordCopy', (text: string) => writes.push(text))
    await page.addInitScript(() => {
      Object.defineProperty(navigator, 'clipboard', {
        value: { writeText: Reflect.get(window, 'recordCopy') },
        configurable: true,
      })
    })
    await page.route('**/api/1.0/**', (route) => {
      const path = new URL(route.request().url()).pathname
      if (path.endsWith('/projects')) return route.fulfill({ json: { projects: [] } })
      if (path.endsWith('/graph')) return route.fulfill({ json: { nodes: memories, edges: [] } })
      if (path.endsWith('/memories')) return route.fulfill({ json: { memories } })
      const entry = memories.find((m) => path.endsWith('/memories/' + encodeURIComponent(m.id)))
      return entry ? route.fulfill({ json: entry }) : route.abort()
    })
    await page.goto(server.url + '/graph')
    await page.getByRole('button', { name: memory.title }).press('Enter')
    await expect(inspector.getByRole('heading', { name: 'Saved code references' })).toBeVisible()
    for (const value of [ref.path, ref.symbol, ref.branch, 'legacy.ts', 'v1', command])
      await expect(inspector.getByText(value, { exact: true })).toBeVisible()
    await expect(inspector.getByRole('link')).toHaveCount(0)
    await copy.click()
    await expect(inspector.locator('.verify-command').getByRole('status')).toHaveText(
      'Command copied.',
    )
    expect(writes).toEqual([command])
    await inspector.getByRole('button', { name: 'Close memory' }).click()
    await sidebar(page, 'Memories').click()
    await page.setViewportSize({ width: 360, height: 740 })
    await page.getByRole('button', { name: memory.title }).click()
    for (const [exact, short] of [
      [ref.commit, 'abc12345abc1…'],
      [ref.hash, 'sha256:fedcba98fedc…'],
    ]) {
      const value = inspector.getByText(exact, { exact: true })
      await expect(value).toBeHidden()
      await inspector.locator('summary').filter({ hasText: short }).press('Enter')
      await expect(value).toBeVisible()
    }
    await page.evaluate(() => Object.defineProperty(navigator, 'clipboard', { value: undefined }))
    await copy.click()
    await expect(inspector.getByRole('status')).toContainText('copy the command manually')
    await expect(inspector.getByText(command, { exact: true })).toBeVisible()
    await expectNoOverflow(page)
    await page.keyboard.press('Escape')
    await page.getByRole('button', { name: unsafe.title }).click()
    await expect(inspector.getByText(ref.path)).toBeVisible()
    await expect(inspector).not.toContainText('anki-client verify')
    await expect(copy).toHaveCount(0)
    await page.keyboard.press('Escape')
    await page.getByRole('button', { name: plain.title }).click()
    await expect(inspector.getByRole('heading', { name: plain.title })).toBeVisible()
    await expect(inspector.getByText('Saved code references')).toHaveCount(0)
    await expect(copy).toHaveCount(0)
  } finally {
    server.close()
  }
})

test('unknown projects and unknown pages fall back independently', async ({ page }) => {
  const server = await frontend('http://127.0.0.1:1')
  try {
    await page.route('**/api/1.0/admin/updates', (route) =>
      route.fulfill({ json: { installed_version: '1.0.0', latest_tag: null } }),
    )
    await page.route('**/api/1.0/projects', (route) =>
      route.fulfill({ json: { projects: [{ id: 'p', name: 'Project' }] } }),
    )
    await page.route('**/api/1.0/graph?*', (route) =>
      route.fulfill({ json: { nodes: [], edges: [] } }),
    )
    await page.goto(server.url + '/retrieval?project=missing')
    await expect(page.getByLabel('Query', { exact: true })).toBeVisible()
    await expect(page.getByLabel('Project scope')).toHaveValue('')
    await expect(page).toHaveURL(server.url + '/retrieval')
    await page.goto(server.url + '/unknown?project=p')
    await expect(page.getByText('Memory graph')).toBeVisible()
    await expect(page.getByLabel('Project scope')).toHaveValue('p')
    await expect(page).toHaveURL(server.url + '/graph?project=p')
  } finally {
    server.close()
  }
})

test('expired sessions clear the workspace, errors remain actionable', async ({ page }) => {
  const server = await frontend('http://127.0.0.1:1')
  try {
    let expired = false
    await page.route('**/api/1.0/**', (route) => {
      const path = new URL(route.request().url()).pathname
      if (expired)
        return route.fulfill({ status: 401, json: { error: { message: 'Access denied' } } })
      if (path.endsWith('/projects')) return route.fulfill({ json: { projects: [] } })
      return route.fulfill({ status: 503, json: { error: { message: 'Unavailable' } } })
    })
    await page.goto(server.url)
    await expect(page.getByRole('alert')).toHaveText('Unavailable')
    expired = true
    await page.getByText('Retry').click()
    await expect(page.getByLabel('Owner token', { exact: true })).toBeVisible()
    await page.getByLabel('Owner token', { exact: true }).fill('invalid')
    await page.getByRole('button', { name: 'Sign in' }).click()
    await expect(page.getByRole('alert')).toHaveText('Access denied')
  } finally {
    server.close()
  }
})

test('real owner session, graph and maintenance', async ({ page }) => {
  const exe = resolve(process.env.ANKI_TEST_BINARY || '../target/debug/anki-full')
  test.skip(!existsSync(exe), 'Build the anki-full debug binary for the live smoke test')
  const home = mkdtempSync(resolve('test-results', 'home-'))
  const env = { ANKI_HOME: home, HOME: home, PATH: process.env.PATH }
  const address = '127.0.0.1:' + (await port())
  const url = 'http://' + address
  const errors: string[] = []
  page.on('pageerror', (e) => errors.push(e.message))
  page.on('console', (m) => {
    if (m.type() === 'error' && /content security policy/i.test(m.text()))
      errors.push(m.text().slice(0, 120))
  })
  page.on('response', (r) => {
    if (r.status() >= 400 && r.status() !== 401) console.log(r.status(), r.url())
  })
  const server = await frontend(url)
  execFileSync(exe, ['init'], { env, stdio: 'ignore', cwd: home })
  // Exercise the real owner endpoint without contacting GitHub.
  writeFileSync(home + '/config.toml', '[server]\ncheck_for_updates = false\n')
  const child = spawn(exe, ['serve', '--bind', address], { env, stdio: 'ignore', cwd: home })
  try {
    await expect
      .poll(async () =>
        fetch(url + '/health')
          .then((r) => r.ok)
          .catch(() => false),
      )
      .toBeTruthy()
    await page.goto(server.url)
    await expect(page.getByText('Sign in to Anki')).toBeVisible()
    await expect(page.getByLabel('Owner token', { exact: true })).toHaveValue('')
    await page
      .getByLabel('Owner token', { exact: true })
      .fill(readFileSync(home + '/owner.token', 'utf8').trim())
    const button = (name: string) => page.getByRole('button', { name, exact: true })
    const updateCheck = page.waitForResponse('**/api/1.0/admin/updates')
    await button('Sign in').click()
    const updates = await updateCheck
    expect(updates.status()).toBe(200)
    expect(await updates.json()).toEqual({
      installed_version: expect.stringMatching(/^\d+\.\d+\.\d+$/),
      latest_tag: null,
    })
    await expect(button('Create first memory')).toBeVisible()
    await capture(page, 'empty')
    await page.reload()
    await button('Create first memory').click()
    await page.getByLabel('Title', { exact: true }).fill('Build cache')
    await page
      .getByLabel('Content', { exact: true })
      .fill(
        'Cache **artifacts** by digest. <script>alert(1)</script> ![tracker](https://example.invalid/a)',
      )
    await button('Preview').click()
    await expect(page.locator('.preview strong')).toHaveText('artifacts')
    await expect(page.locator('.preview img,.preview script')).toHaveCount(0)
    await button('Create memory').click()
    const inspector = page.locator('.inspector')
    await expect(inspector.getByRole('heading', { name: 'Build cache', exact: true })).toBeVisible()
    await button('Edit').click()
    await page.getByLabel('Title', { exact: true }).fill('Build cache v2')
    await button('Save changes').click()
    await expect(inspector.getByText('Build cache v2')).toBeVisible()
    await sidebar(page, 'Activity').click()
    await button('View changes to Build cache v2 in revision 2').click()
    await expect(page.locator('.revision-diff dd')).toHaveText(['Build cache', 'Build cache v2'])
    await button('Open current memory').click()
    await button('History').click()
    await page.locator('summary').filter({ hasText: 'Revision 1' }).click()
    await button('Compare with current revision').click()
    await expect(page.locator('.revision-diff dd')).toHaveText(['Build cache', 'Build cache v2'])
    await button('Restore revision 1').click()
    await expect(inspector.getByRole('heading', { name: 'Build cache', exact: true })).toBeVisible()
    await page.getByTitle('Archive memory').click()
    const archived = page.locator('.event').filter({ hasText: 'Archived memory' })
    await archived.getByRole('button', { name: /^mem_/ }).click()
    await expect(button('Restore')).toBeVisible()
    await button('Close memory').click()
    await sidebar(page, 'Archive').click()
    await page.getByRole('table', { name: 'Archive' }).getByRole('button').first().click()
    await button('Restore').click()
    await expect(inspector).toHaveCount(0)
    await sidebar(page, 'Graph').click()
    await expect(page.locator('canvas.sigma-stage')).toBeVisible()
    await page.locator('.graph-host').click()
    await expect(inspector.getByRole('heading', { name: 'Build cache', exact: true })).toBeVisible()
    await button('Close memory').click()
    await page.keyboard.press('Control+k')
    await page.getByLabel('Search by keyword').fill('cache')
    await expect(page.getByText('Results', { exact: true })).toBeVisible()
    await page.getByRole('dialog').getByText('Build cache', { exact: true }).click()
    await expect(inspector).toBeVisible()
    await button('Close memory').click()
    await sidebar(page, 'Retrieval').click()
    await page.getByLabel('Query', { exact: true }).fill('cache')
    await button('Run query').click()
    await expect(page).toHaveURL(server.url + '/retrieval')
    await page.getByText('Why this result?').click()
    await expect(page.locator('.budget')).toContainText('2000')
    await sidebar(page, 'Settings').click()
    const limit = page.getByLabel('Default result limit')
    await expect(limit).toBeVisible()
    await limit.fill('12')
    await button('Save defaults').click()
    await expect(page.getByText('Defaults saved.')).toBeVisible()
    const overview = await page.request.get(server.url + '/api/1.0/admin/overview')
    expect((await overview.json()).default_limit).toBe(12)
    await capture(page, 'settings')
    await page.getByLabel('Credential name').fill('test-worker')
    await button('Issue token').click()
    await expect(page.getByLabel('New agent token')).toBeVisible()
    await button('Dismiss token').click()
    page.once('dialog', (d) => d.accept())
    await button('Revoke').click()
    await expect(button('Revoke')).toHaveCount(0)
    await button('Create backup').click()
    await expect(page.getByText('Backup verified.')).toBeVisible()
    await button('Verify').click()
    await expect(page.getByText('Backup verified.')).toBeVisible()
    // Revoke the session as the request leaves the page, before any background
    // refresh can notice the expiry and hide the sign-out control.
    await page.route(
      '**/api/1.0/session',
      async (route) => {
        const revoke = await page.request.delete(route.request().url(), {
          headers: { Origin: server.url },
        })
        expect(revoke.ok()).toBeTruthy()
        await route.continue()
      },
      { times: 1 },
    )
    const expiredLogout = page.waitForResponse(
      (r) => r.url().endsWith('/session') && r.request().method() === 'DELETE',
    )
    await page.getByTitle('Sign out').click()
    expect((await expiredLogout).status()).toBe(401)
    await expect(page.getByText('Server health')).toHaveCount(0)
    await page
      .getByLabel('Owner token', { exact: true })
      .fill(readFileSync(home + '/owner.token', 'utf8').trim())
    await button('Sign in').click()
    await sidebar(page, 'Memories').click()
    await expect(page.getByRole('heading', { name: 'Memories' })).toBeVisible()
    await page.getByLabel('Project scope').selectOption('+')
    await page.getByLabel('Project name').fill('Test project')
    await button('Create project').click()
    await expect(page.getByRole('dialog')).toHaveCount(0)
    await expect(page.getByLabel('Project scope')).toHaveValue(/^prj_/)
    await expect(page.getByText('Memory graph')).toBeVisible()

    // Populate only this temporary test instance, using its session cookie.
    const post = async (path: string, data: object) => {
      const r = await page.request.post(server.url + '/api/1.0/' + path, {
        headers: { Origin: server.url, 'Idempotency-Key': crypto.randomUUID() },
        data,
      })
      expect(r.ok(), await r.text()).toBeTruthy()
      return r.json()
    }
    const projects = await (await page.request.get(server.url + '/api/1.0/projects')).json()
    const project_id = projects.projects[0].id
    await expect(page).toHaveURL(server.url + '/graph?project=' + project_id)
    const names = [
      'Build pipeline',
      'Compiler flags',
      'CI runners',
      'Release tags',
      'Test coverage',
      'Build scripts',
      'Dependency pins',
      'Parallel jobs',
      'Schema migrations',
      'Foreign keys',
      'SQL planner',
      'Write locks',
      'Query latency',
      'Index tuning',
      'Data retention',
      'Backup windows',
      'HTTP routing',
      'Session cookies',
      'Error format',
      'Rate limiting',
      'API versions',
      'TLS settings',
      'Request tracing',
      'Header checks',
      'UI architecture',
      'Graph layout',
      'Color tokens',
      'Responsive design',
      'Icon library',
      'Keyboard access',
      'Theme state',
      'Typography',
    ]
    const ids: string[] = []
    for (const [i, title] of names.entries()) {
      const n = await post('memories', {
        title,
        content:
          i === 8
            ? 'Apply **forward-only migrations** before the new application version starts.\n\n- Back up the database before each migration.\n- Check foreign keys after migrating.\n- Test rollback with a clean snapshot.'
            : 'Isolated browser test for ' + title,
        ...(i === 8
          ? { tags: ['sqlite', 'storage'], references: [{ path: 'migrations/0001_core.sql' }] }
          : {}),
        kind: kinds[(i * 3) % kinds.length],
        project_id,
      })
      ids.push(n.id)
      if (i % 8)
        await post('relations', { source: ids[i - (i % 8)], target: n.id, relation: 'related_to' })
      if (i % 8 > 3 && i % 2 === 0)
        await post('relations', { source: ids[i - 1], target: n.id, relation: 'depends_on' })
      if (i % 8 === 0 && i)
        await post('relations', { source: ids[i - 8], target: n.id, relation: 'references' })
    }
    await expectGraphFrame(page, 33, 39)
    await expect(page.getByText(/33 memories.*39 links/)).toBeVisible()
    await sidebar(page, 'Overview').click()
    await expect(button('Focus Shared')).toBeVisible()
    await expect(button('Focus Test project')).toBeVisible()
    await expect(page.getByText(/33 memories.*39 links/)).toBeVisible()
    await expectGraphFrame(page, 33, 39)
    await capture(page, 'overview-real')
    await page.mouse.click(...(await singletonPosition(page, 'Shared')))
    await expect(inspector.getByRole('heading', { name: 'Build cache' })).toBeVisible()
    await button('Close memory').click()
    await sidebar(page, 'Graph').click()
    await expect(page).toHaveURL(server.url + '/graph?project=' + project_id)
    await expectGraphFrame(page, 33, 39)
    await capture(page, 'desktop')
    await page.keyboard.press('Control+k')
    await page.getByLabel('Search by keyword').fill('Schema migrations')
    await page.getByRole('dialog').getByText('Schema migrations', { exact: true }).click()
    await expect(inspector.getByRole('heading', { name: 'Schema migrations' })).toBeVisible()
    await expect(inspector.locator('.link-row').first()).toBeVisible()
    await expectGraphFrame(page, 33, 39)
    await capture(page, 'inspector')
    await button('Close memory').click()
    await page.setViewportSize({ width: 390, height: 844 })
    await expectGraphFrame(page, 33, 39)
    await capture(page, 'mobile')
    const legend = page.locator('.legend')
    expect(await legend.evaluate((el) => el.clientWidth >= el.scrollWidth)).toBeTruthy()
    await page.getByTitle('Zoom in').click()
    await page.getByTitle('Fit graph').click()
    await page.getByTitle('Open menu').click()
    await button('Light theme').click()
    await page.getByTitle('Close menu').click()
    await page.setViewportSize({ width: 1440, height: 900 })
    await expectGraphFrame(page, 33, 39)
    await capture(page, 'light')
    await button('Dark theme').click()
    await page.getByLabel('Project scope').selectOption('')
    await expectGraphFrame(page, 1, 0)
    await page.getByLabel('Project scope').selectOption(project_id)
    await expectGraphFrame(page, 33, 39)
    await sidebar(page, 'Memories').click()
    await page.getByRole('table', { name: 'Memories' }).getByRole('button').first().click()
    await expect(inspector.getByRole('heading', { name: 'Typography' })).toBeVisible()
    await button('Link memory').click()
    await page.getByLabel('Relation', { exact: true }).selectOption('supersedes')
    await page.getByRole('dialog').getByText('Theme state', { exact: true }).click()
    await expect(inspector.getByText('Supersedes')).toBeVisible()
    await inspector
      .locator('.between')
      .filter({ hasText: 'Supersedes' })
      .getByTitle('Unlink memory')
      .click()
    await expect(inspector.getByText('Supersedes')).toHaveCount(0)
    await page.getByTitle('Merge memories').click()
    await page.getByRole('dialog').getByText('Theme state', { exact: true }).click()
    const draft = 'Keep the two theme and typography rules.'
    await page.getByLabel('Merged content').fill(draft)
    await button('Preview merge').click()
    await expect(button('Confirm merge')).toBeVisible()
    // A concurrent link edit changes the graph version without changing the memory revision.
    await post('relations', { source: ids[31], target: ids[0], relation: 'references' })
    const conflict = page.waitForResponse((r) => r.url().endsWith('/maintenance/merge'))
    await button('Confirm merge').click()
    expect((await conflict).status()).toBe(412)
    await expect(page.getByRole('alert')).toContainText('Preview the merge again')
    await expect(page.getByLabel('Merged content')).toHaveValue(draft)
    await button('Preview merge').click()
    await button('Confirm merge').click()
    await button('Undo merge').click()
    await expect(page.getByRole('dialog')).toHaveCount(0)
    await expect(inspector.getByText('Typography', { exact: true })).toBeVisible()
    await page.getByTitle('Merge memories').click()
    await page.getByRole('dialog').getByText('Theme state', { exact: true }).click()
    await button('Preview merge').click()
    await button('Confirm merge').click()
    await button('Done').click()
    await sidebar(page, 'Activity').click()
    const merged = page.locator('.event').first()
    await expect(merged).toContainText('Merged memories')
    await expect(merged).toContainText(ids[30])
    await expect(merged).toContainText(ids[31])
    await merged
      .getByRole('button', { name: /^View changes/ })
      .first()
      .click()
    await expect(page.locator('.revision-diff dd')).toHaveText(['active', 'superseded'])
    await button('Close dialog').click()
    page.once('dialog', (d) => d.accept())
    await button('Undo merge').click()
    await expect(page.locator('.event').first()).toContainText('Undid merge')
    await expect(button('Undo merge')).toHaveCount(0)

    // Verify the browser's real cookie-authenticated project writes and subsequent graph refresh.
    await sidebar(page, 'Graph').click()
    await button('Project actions').click()
    await page.getByRole('menuitem', { name: 'Rename project' }).click()
    await page.getByLabel('Project name').fill('Release tools')
    await button('Rename project').click()
    await expect(page.getByLabel('Project scope').locator('option:checked')).toHaveText(
      'Release tools',
    )
    await button('Project actions').click()
    await page.getByRole('menuitem', { name: 'Delete project' }).click()
    await expect(page.getByRole('dialog')).toContainText('32 memories')
    await page.getByRole('textbox', { name: 'Type Release tools to confirm' }).fill('Release tools')
    await button('Delete project').click()
    await expect(page).toHaveURL(server.url + '/graph')
    await expectGraphFrame(page, 1, 0)
    await expect(page.getByLabel('Project scope')).toHaveValue('')
    await page.getByTitle('Sign out').click()
    await expect
      .poll(async () => (await page.request.get(server.url + '/api/1.0/projects')).status())
      .toBe(401)
    await expect(page.getByText('Sign in to Anki')).toBeVisible()
    expect(errors).toEqual([])
  } finally {
    server.close()
    if (child.exitCode === null) {
      child.kill('SIGTERM')
      await once(child, 'exit')
    }
    rmSync(home, { recursive: true, force: true })
  }
})

test('retry keys, unknown project scope, and stale merge drafts', async ({ page }) => {
  const server = await frontend('http://127.0.0.1:1')
  const target = {
    id: 'a',
    title: 'Target',
    project_id: 'missing',
    content: 'original',
    kind: 'note',
    importance: 'normal',
    tags: [],
    references: [],
    status: 'active',
    revision: 4,
  }
  const source = { ...target, id: 'b', title: 'Source', content: 'first' }
  const creates: string[] = [],
    merges: string[] = [],
    previews: string[] = []
  const applyBodies: Record<string, unknown>[] = []
  let patch: Record<string, unknown> = {}
  try {
    await page.route('**/api/1.0/**', (route) => {
      const req = route.request()
      const path = new URL(req.url()).pathname.slice('/api/1.0'.length)
      const json = (data: unknown) => route.fulfill({ json: data })
      if (path === '/projects') return json({ projects: [] })
      if (path === '/graph') return json({ nodes: [target, source], edges: [] })
      if (path === '/memories') {
        creates.push(req.headers()['idempotency-key'])
        return creates.length === 1 ? route.abort() : json(target)
      }
      if (path === '/memories/a') {
        if (req.method() === 'PATCH') patch = req.postDataJSON()
        return json(target)
      }
      if (path === '/memories/b') return json(source)
      if (path === '/maintenance/review')
        return json({ candidates: [{ id: 'a', other_id: 'b', reason: 'similar' }] })
      if (path === '/maintenance/merge') {
        const data = req.postDataJSON()
        if (data.preview) {
          if (source.revision === 4) {
            source.revision++
            source.content = 'updated'
          }
          previews.push(req.headers()['idempotency-key'])
          return json({ ...data, affected_edges: 1, preview_token: 'opaque-' + previews.length })
        }
        merges.push(req.headers()['idempotency-key'])
        applyBodies.push(data)
        if (merges.length === 1)
          return route.fulfill({ status: 412, json: { error: { message: 'Link changed' } } })
        return merges.length === 2 ? route.abort() : json({ id: 'merged', preview: false })
      }
      return route.abort()
    })
    await page.goto(server.url)
    const button = (name: string) => page.getByRole('button', { name, exact: true })
    await button('New memory').click()
    await page.getByLabel('Title', { exact: true }).fill('Target')
    await page.getByLabel('Content', { exact: true }).fill('body')
    await button('Create memory').click()
    await expect(page.getByRole('alert')).toBeVisible()
    await button('Create memory').click()
    const expectSharedTarget = async () => {
      await expect(
        page.locator('.inspector').getByRole('heading', { name: 'Target', exact: true }),
      ).toBeVisible()
      await expect(page).toHaveURL(server.url + '/graph')
      await expect(page.getByLabel('Project scope')).toHaveValue('')
    }
    await expectSharedTarget()
    await button('Edit').click()
    expect(creates).toHaveLength(2)
    expect(creates[0]).toBeTruthy()
    expect(creates[0]).toBe(creates[1])
    await button('Save changes').click()
    await expect(page.getByRole('dialog')).toHaveCount(0)
    expect(patch.project_id).toBe('missing')
    await expectSharedTarget()
    await sidebar(page, 'Review').click()
    await expect(page.locator('.review-row').getByText('Similar', { exact: true })).toBeVisible()
    await button('Merge').click()
    await page.getByLabel('Merged content').fill('custom text')
    await button('Preview merge').click()
    await expect(page.getByText(/A memory changed/)).toBeVisible()
    await expect(button('Preview merge')).toBeDisabled()
    await expect(page.getByLabel('Merged content')).toHaveValue('custom text')
    await button('Reload and replace draft').click()
    await expect(page.getByLabel('Merged content')).toHaveValue('original\n\nupdated')
    await page.getByLabel('Merged content').fill('keep this edit')
    await button('Preview merge').click()
    await button('Confirm merge').click()
    await expect(page.getByRole('alert')).toContainText('Preview the merge again')
    await expect(button('Confirm merge')).toHaveCount(0)
    await expect(page.getByLabel('Merged content')).toHaveValue('keep this edit')
    await button('Preview merge').click()
    await button('Confirm merge').click()
    await expect(page.getByRole('alert')).toBeVisible()
    await button('Confirm merge').click()
    await expect(button('Done')).toBeVisible()
    const expected = {
      source: 'b',
      target: 'a',
      source_revision: 5,
      target_revision: 4,
      content: 'keep this edit',
      preview: false,
    }
    expect(applyBodies).toEqual(
      ['opaque-2', 'opaque-3', 'opaque-3'].map((preview_token) => ({ ...expected, preview_token })),
    )
    expect(merges).toHaveLength(3)
    expect(merges[1]).toMatch(/^[a-f0-9-]{36}$/)
    expect(previews).not.toContain(merges[1])
    expect(merges[0]).not.toBe(merges[1])
    expect(merges[1]).toBe(merges[2])
  } finally {
    server.close()
  }
})

const maintenance: MaintenanceStatus = {
  enabled: true,
  paused: false,
  state: 'idle',
  provider_host: 'inference.example.test',
  model: 'review-large',
  context_window: 128000,
  pending: 12,
  oldest_pending_at: '2026-01-02T03:04:05Z',
  next_run_at: '2026-01-04T18:15:00Z',
  last_success_at: '2026-01-03T18:00:00Z',
  links_created: 14,
  updated: 8,
  merged: 6,
  archived: 3,
  requests_today: 17,
  daily_requests: 100,
  input_tokens: 73000,
  output_tokens: 4200,
  average_context_tokens: 4500,
  peak_context_tokens: 8100,
  last_error: null,
}

async function mockSettings(page: Page) {
  const overview = {
    active: 42,
    archived: 3,
    superseded: 5,
    sections: 80,
    mutations: 82,
    pending_jobs: 0,
    backup_last_success: 0,
    database_bytes: 1024,
    wal_bytes: 0,
    search_count: 100,
    empty_searches: 9,
    recall_tokens: 2100,
    backup_enabled: false,
    interval_hours: 24,
    retention_days: 7,
    retention_weeks: 8,
    default_token_budget: 500,
    default_limit: 5,
  }
  const patches: unknown[] = []
  await page.route('**/api/1.0/**', (route) => {
    const json = (data: unknown) => route.fulfill({ json: data })
    const { pathname } = new URL(route.request().url())
    if (pathname.endsWith('/graph/overview'))
      return json({
        nodes: [{ id: 'm', project_id: null, title: 'Release checklist', kind: 'note' }],
        edges: [],
      })
    switch (pathname.split('/').pop()) {
      case 'projects':
        return json({ projects: [] })
      case 'graph':
        return json({ nodes: [], edges: [] })
      case 'credentials':
        return json({ credentials: [] })
      case 'embeddings':
        return json({ available: false, model: 'local' })
      case 'overview':
        return json(overview)
      case 'maintenance':
        return json(maintenance)
      case 'settings':
        expect(route.request().method()).toBe('PUT')
        const patch = route.request().postDataJSON()
        patches.push(patch)
        return json(Object.assign(overview, patch))
      default:
        return route.abort()
    }
  })
  return { overview, patches }
}

test('server health and partial owner settings update', async ({ page }) => {
  const server = await frontend('http://127.0.0.1:1')
  try {
    const { overview, patches } = await mockSettings(page)
    await page.goto(server.url)
    await sidebar(page, 'Settings').click()
    await expect(page.getByText(/42 active/)).toBeVisible()
    await expect(page).toHaveURL(server.url + '/settings')
    // Switch views while both overview responses are fresh in the query cache.
    await sidebar(page, 'Overview').click()
    await expect(page.getByText(/1 memory.*0 links/)).toBeVisible()
    await sidebar(page, 'Settings').click()
    await expect(page.getByText(/42 active.*3 archived.*5 superseded/)).toBeVisible()
    await page.reload()
    await expect(page.getByText(/42 active/)).toBeVisible()
    await page.getByLabel('Automatic backups').check()
    await page.getByLabel('Default result limit').fill('9')
    await page.getByRole('button', { name: 'Save defaults' }).click()
    await expect(page.getByText('Defaults saved.')).toBeVisible()
    expect(patches).toEqual([{ backup_enabled: true, default_limit: 9 }])
    const context = page.getByRole('region', { name: 'Agent context' })
    const values = context.locator('dd')
    await expect(context).toContainText('This server did not report client budgets.')
    await expect(context).toContainText('anki-client hooks doctor')
    await expect(context.locator('input')).toHaveCount(0)
    await expect(values).toHaveText([
      '1,000 tokens Built-in default',
      '500 tokens Built-in default',
      '2,000 tokens Built-in default',
      '16,000 tokens Built-in default',
      '10 results Built-in default',
    ])
    await context.evaluate((el) => el.scrollIntoView())
    await capture(page, 'maintenance-budgets-defaults')

    // The server's editable search limit is independent of the client's MCP result limit.
    const client_budgets = {
      session_budget: 0,
      prompt_budget: 0,
      default_budget: 3200,
      max_budget: null,
    }
    Object.assign(overview, { client_budgets })
    await page.reload()
    await expect(context).toContainText('clients sharing the server’s Anki home')
    await expect(context).toContainText('Remote clients have their own settings.')
    await expect(values).toHaveText([
      '0 tokens Server home config',
      '0 tokens Server home config',
      '3,200 tokens Server home config',
      '16,000 tokens Built-in default',
      '10 results Built-in default',
    ])
    await context.evaluate((el) => el.scrollIntoView())
    await capture(page, 'maintenance-budgets-desktop')
    await page.setViewportSize({ width: 390, height: 844 })
    await context.evaluate((el) => el.scrollIntoView())
    await expectNoOverflow(page)
    await capture(page, 'maintenance-budgets-mobile')

    Object.assign(client_budgets, {
      session_budget: 1800,
      prompt_budget: 500,
      default_budget: null,
      max_budget: 24000,
      default_limit: 15,
    })
    await page.reload()
    await expect(values).toHaveText([
      '1,800 tokens Server home config',
      '500 tokens Server home config',
      '2,000 tokens Built-in default',
      '24,000 tokens Server home config',
      '15 results Server home config',
    ])
  } finally {
    server.close()
  }
})

test('background maintenance shows usage and refreshes owner controls after each command', async ({
  page,
}) => {
  const server = await frontend('http://127.0.0.1:1')
  const status = { ...maintenance }
  const commands: string[] = []
  const panel = page.getByRole('region', { name: 'Background maintenance' })
  const button = (name: string) => panel.getByRole('button', { name, exact: true })
  let release!: () => void
  const connection = new Promise<void>((done) => {
    release = done
  })
  try {
    await mockSettings(page)
    await page.route('**/api/1.0/admin/maintenance**', async (route) => {
      const request = route.request()
      const path = new URL(request.url()).pathname
      if (request.method() === 'GET') {
        expect(path).toBe('/api/1.0/admin/maintenance')
        return route.fulfill({ json: status })
      }
      expect(request.method()).toBe('POST')
      expect(request.postDataJSON()).toEqual({})
      const command = path.slice('/api/1.0/admin/maintenance/'.length)
      commands.push(command)
      if (command === 'test') {
        await connection
        status.requests_today++
      } else if (command === 'pause' || command === 'resume') {
        status.paused = command === 'pause'
        status.state = status.paused ? 'paused' : 'idle'
      } else if (command === 'run') status.pending--
      else if (command === 'reorganize') status.state = 'running'
      return route.fulfill({ json: { ok: true } })
    })
    await page.goto(server.url + '/settings')
    await expect(panel).toContainText('Idle · inference.example.test · review-large')
    await expect(panel.locator('input')).toHaveCount(0)
    await expect(panel.locator('dd')).toHaveText([
      /12 · oldest since .*2026/,
      /2026/,
      /2026/,
      '14 links created · 8 updated · 6 merged · 3 archived',
      '17 of 100',
      '73,000 input · 4,200 output',
      '128,000 tokens',
      '4,500 tokens on average · 8,100 peak',
    ])
    await panel.evaluate((el) => el.scrollIntoView())
    await expectNoOverflow(page)
    await capture(page, 'maintenance-desktop')
    await button('Test connection').press('Enter')
    await expect(panel.getByRole('status')).toHaveText('Testing connection…')
    await expect(panel.locator('button:enabled')).toHaveCount(0)
    release()
    await expect(panel.getByRole('status')).toHaveText('Connection successful.')
    await expect(panel).toContainText('18 of 100')
    await button('Pause').click()
    await expect(button('Resume')).toBeEnabled()
    await expect(button('Run now')).toBeDisabled()
    await expect(button('Reorganize')).toBeDisabled()
    await page.setViewportSize({ width: 390, height: 844 })
    await button('Resume').click()
    await expect(button('Pause')).toBeEnabled()
    await button('Run now').click()
    await expect(panel).toContainText('11 · oldest since')
    await panel.evaluate((el) => el.scrollIntoView())
    await expectNoOverflow(page)
    await capture(page, 'maintenance-mobile')
    page.once('dialog', (dialog) => dialog.dismiss())
    await button('Reorganize').click()
    page.once('dialog', (dialog) => dialog.accept())
    await button('Reorganize').click()
    await expect(panel).toContainText('Running')
    await expect(button('Run now')).toBeDisabled()
    await expect(button('Reorganize')).toBeDisabled()
    expect(commands).toEqual(['test', 'pause', 'resume', 'run', 'reorganize'])
  } finally {
    release()
    server.close()
  }
})

test('background maintenance handles missing configuration, retry and provider errors', async ({
  page,
}) => {
  const server = await frontend('http://127.0.0.1:1')
  const panel = page.getByRole('region', { name: 'Background maintenance' })
  const status: MaintenanceStatus = {
    ...maintenance,
    state: 'disabled',
    enabled: false,
    provider_host: null,
    model: null,
    pending: 0,
    oldest_pending_at: null,
    next_run_at: null,
    last_success_at: null,
  }
  try {
    await mockSettings(page)
    await page.route('**/api/1.0/admin/maintenance', (route) => route.fulfill({ json: status }))
    await page.route(
      '**/api/1.0/admin/maintenance',
      (route) =>
        route.fulfill({ status: 503, json: { error: { message: 'Status unavailable.' } } }),
      { times: 1 },
    )
    await page.goto(server.url + '/settings')
    await expect(panel.getByRole('alert')).toHaveText('Status unavailable.')
    await panel.getByRole('button', { name: 'Retry' }).click()
    await expect(panel).toContainText('Disabled')
    await expect(panel).toContainText('No provider · No model')
    await expect(panel).toContainText('Not scheduled')
    await expect(panel).toContainText('None recorded')
    await expect(panel.locator('button:enabled')).toHaveCount(0)
    Object.assign(status, maintenance, {
      state: 'unavailable',
      model: 'review-' + 'large'.repeat(12),
      last_error: 'Connection timed out.',
    })
    await page.route('**/api/1.0/admin/maintenance/test', (route) => {
      status.state = 'rate_limited'
      status.last_error = 'Daily request limit reached.'
      return route.fulfill({ status: 429, json: { error: { message: 'Try again tomorrow.' } } })
    })
    await page.setViewportSize({ width: 320, height: 568 })
    await page.reload()
    await expect(panel).toContainText('Last error · Connection timed out.')
    await panel.getByRole('button', { name: 'Test connection' }).click()
    await expect(panel.getByRole('alert')).toHaveText('Try again tomorrow.')
    await expect(panel).toContainText('Rate limited')
    await expect(panel).toContainText('Last error · Daily request limit reached.')
    await expect(panel.getByRole('button', { name: 'Run now' })).toBeDisabled()
    await expectNoOverflow(page)
  } finally {
    server.close()
  }
})

test('background maintenance distinguishes a previous failure from a running retry and clears it on success', async ({
  page,
}) => {
  const server = await frontend('http://127.0.0.1:1')
  const panel = page.getByRole('region', { name: 'Background maintenance' })
  const status: MaintenanceStatus = {
    ...maintenance,
    state: 'unavailable',
    last_error: 'invalid_provider_response',
  }
  try {
    await mockSettings(page)
    await page.route('**/api/1.0/admin/maintenance', (route) => route.fulfill({ json: status }))
    await page.clock.install()
    await page.goto(server.url + '/settings')
    await expect(panel).toContainText('Last error · Invalid provider response.')
    const nextRun = panel.locator('dl > div').filter({ hasText: 'Next run' })
    await expect(nextRun.locator('dd')).toHaveText(/2026/)
    status.state = 'running'
    status.next_run_at = null
    status.last_error_detail = 'private provider text'
    await page.clock.fastForward(10000)
    await expect(panel).toContainText('Running · inference.example.test · review-large')
    await expect(panel).toContainText('Previous attempt failed · Invalid provider response.')
    await expect(panel).not.toContainText('private provider text')
    await expect(nextRun.locator('dd')).toHaveText('Not scheduled')
    await page.setViewportSize({ width: 320, height: 568 })
    for (const [detail, hint] of [
      ['empty_content', 'The model returned an empty reply.'],
      ['truncated', 'The reply was cut short.'],
      ['refused', 'The provider refused or filtered the reply.'],
      ['invalid_envelope', 'Unexpected response format.'],
      ['invalid_json', 'The model returned invalid JSON.'],
      ['invalid_actions', 'The proposed actions failed validation.'],
      ['response_too_large', 'The reply was too large.'],
    ]) {
      status.last_error_detail = detail
      await page.clock.fastForward(10000)
      await expect(panel).toContainText('Previous attempt failed · ' + hint)
      await expectNoOverflow(page)
    }
    Object.assign(status, maintenance, { last_error_detail: null })
    await page.clock.fastForward(10000)
    await expect(panel).toContainText('Idle · inference.example.test · review-large')
    await expect(panel.locator('.error')).toHaveCount(0)
    await expect(nextRun.locator('dd')).toHaveText(/2026/)
  } finally {
    server.close()
  }
})

test('background maintenance explains rejected proposals using only known reasons', async ({
  page,
}) => {
  const server = await frontend('http://127.0.0.1:1')
  const panel = page.getByRole('region', { name: 'Background maintenance' })
  const status: MaintenanceStatus = { ...maintenance, last_error: 'proposal_rejected' }
  const fallback = 'The proposed changes were rejected.'
  const outcome = 'No changes from this review were applied.'
  try {
    await mockSettings(page)
    await page.route('**/api/1.0/admin/maintenance', (route) => route.fulfill({ json: status }))
    await page.clock.install()
    await page.goto(server.url + '/settings')
    const error = panel.locator('.error')
    await expect(error).toHaveText(`Last error · ${fallback} ${outcome}`)
    const nextRun = panel.locator('dl > div').filter({ hasText: 'Next run' }).locator('dd')
    await expect(nextRun).toHaveText(/2026/)
    status.state = 'running'
    status.next_run_at = null
    await page.setViewportSize({ width: 320, height: 568 })
    for (const [detail, reason] of [
      ['private provider text', fallback],
      ['outside_review', 'A proposed change referred to a memory outside this review.'],
      ['conflicting_actions', 'The proposed changes conflicted with each other.'],
      ['protected_change', 'A proposed change would affect protected content or relationships.'],
      ['unsafe_content', 'The proposed content failed a safety check.'],
      ['invalid_change', 'A proposed change was invalid.'],
      ['change_conflict', 'A proposed change conflicted with the current library.'],
    ]) {
      status.last_error_detail = detail
      await page.clock.fastForward(10000)
      await expect(error).toHaveText(`Previous attempt failed · ${reason} ${outcome}`)
      await expect(panel).not.toContainText('private provider text')
      await expect(nextRun).toHaveText('Not scheduled')
      await expectNoOverflow(page)
    }
  } finally {
    server.close()
  }
})

test('expired logout clears cached memories and supports retry after a sign-in error', async ({
  page,
}) => {
  const server = await frontend('http://127.0.0.1:1')
  const token = page.getByLabel('Owner token', { exact: true })
  const signIn = page.getByRole('button', { name: 'Sign in' })
  const illustration = page.locator('main.login svg.sky-art')
  const signedOutRequests: string[] = []
  let signedOut = false
  async function checkLogin() {
    await expect(token).toHaveAttribute('type', 'password')
    await expect(token).toHaveValue('')
    await expect(illustration).toHaveAttribute('aria-hidden', 'true')
    await expect(illustration).toHaveJSProperty('tabIndex', -1)
    await expect(illustration).toBeInViewport()
    await expect(illustration.locator('circle').first()).toBeVisible()
    await expectNoOverflow(page)
    await token.click({ trial: true })
    await page.getByRole('button', { name: 'Show token' }).click({ trial: true })
    await signIn.click({ trial: true })
  }
  const memory = {
    id: 'private',
    title: 'Private memory',
    kind: 'note',
    tags: [],
    updated_at: '2026-01-01',
  }
  try {
    await page.route('**/api/1.0/**', (route) => {
      const request = route.request()
      const path = new URL(request.url()).pathname
      if (path.endsWith('/session')) {
        if (request.method() === 'POST' && request.postDataJSON().token === 'test-retry') {
          signedOut = false
          return route.fulfill({ json: {} })
        }
        signedOut = true
        const message = request.method() === 'DELETE' ? 'Session expired' : 'Invalid owner token'
        return route.fulfill({ status: 401, json: { error: { message } } })
      }
      if (signedOut) signedOutRequests.push(path)
      if (path.endsWith('/projects')) return route.fulfill({ json: { projects: [] } })
      if (path.endsWith('/graph')) return route.fulfill({ json: { nodes: [memory], edges: [] } })
      if (path.endsWith('/memories')) return route.fulfill({ json: { memories: [memory] } })
      return route.abort()
    })
    await page.goto(server.url)
    await sidebar(page, 'Memories').click()
    await expect(page.getByText(memory.title)).toBeVisible()
    await page.getByTitle('Sign out').click()
    await expect(page.getByText(memory.title)).toHaveCount(0)
    await expect(page.getByRole('navigation')).toHaveCount(0)
    await expect(page.getByRole('alert')).toHaveCount(0)
    await checkLogin()
    await capture(page, 'sign-in')
    await page.setViewportSize({ width: 820, height: 1024 })
    await checkLogin()
    await capture(page, 'sign-in-tablet')
    await page.setViewportSize({ width: 390, height: 844 })
    await checkLogin()
    await capture(page, 'sign-in-mobile')
    await token.fill('invalid')
    await token.press('Tab')
    await expect(page.getByRole('button', { name: 'Show token' })).toBeFocused()
    await page.keyboard.press('Enter')
    await expect(token).toHaveAttribute('type', 'text')
    await expect(token).toHaveValue('invalid')
    await page.getByRole('button', { name: 'Hide token' }).click()
    await expect(token).toHaveAttribute('type', 'password')
    await signIn.click()
    await expect(page.getByRole('alert')).toHaveText('Invalid owner token')
    await page.setViewportSize({ width: 667, height: 320 })
    // Trial clicks can scroll controls into view, so check the initial layout first.
    await expect(token).toBeInViewport({ ratio: 0.99 })
    await expect(signIn).toBeInViewport({ ratio: 0.99 })
    expect(await page.evaluate(() => window.scrollY)).toBeLessThanOrEqual(1)
    await expectNoOverflow(page)
    await expect(token).toHaveAttribute('type', 'password')
    await expect(token).toHaveValue('invalid')
    await capture(page, 'sign-in-landscape')
    await signIn.click({ trial: true })
    await token.click()
    await page.setViewportSize({ width: 320, height: 568 })
    await expectNoOverflow(page)
    await token.fill('test-retry')
    await token.press('Enter')
    await expect(page.getByRole('table', { name: 'Memories' })).toContainText(memory.title)
    await expect(page.getByRole('alert')).toHaveCount(0)
    await page.setViewportSize({ width: 1440, height: 900 })
    await page.getByRole('button', { name: 'Light theme' }).click()
    await page.getByTitle('Sign out').click()
    await checkLogin()
    await capture(page, 'sign-in-light')
    await page.setViewportSize({ width: 390, height: 844 })
    await checkLogin()
    await capture(page, 'sign-in-mobile-light')
    expect(signedOutRequests).toEqual([])
  } finally {
    server.close()
  }
})

test('revision history blocks stale restores after a conflict or background refresh', async ({
  page,
}) => {
  const server = await frontend('http://127.0.0.1:1')
  const memory = {
    id: 'a',
    title: 'Current',
    content: 'draft',
    kind: 'note',
    status: 'active',
    revision: 2,
    tags: [],
    references: [],
    importance: 'normal',
    updated_at: '2026-01-01',
  }
  const attempts: string[] = []
  try {
    await page.clock.install()
    await page.route('**/api/1.0/**', (route) => {
      const req = route.request()
      const path = new URL(req.url()).pathname.slice('/api/1.0'.length)
      const json = (data: unknown) => route.fulfill({ json: data })
      if (path === '/projects') return json({ projects: [] })
      if (path === '/graph') return json({ nodes: [memory], edges: [] })
      if (path === '/memories') return json({ memories: [memory] })
      if (path === '/memories/a') return json(memory)
      if (path === '/memories/a/revisions')
        return json({ revisions: [memory, { ...memory, revision: 1 }] })
      if (path === '/memories/a/restore') {
        attempts.push(req.headers()['if-match'])
        memory.revision++
        return route.fulfill({ status: 412, json: { error: { message: 'Stale' } } })
      }
      return route.abort()
    })
    await page.goto(server.url)
    const button = (name: string) => page.getByRole('button', { name, exact: true })
    await sidebar(page, 'Memories').click()
    await page.getByText('Current', { exact: true }).click()
    const open = async () => {
      await button('History').click()
      await page.locator('summary').filter({ hasText: 'Revision 1' }).click()
      await expect(button('Restore revision 1')).toBeEnabled()
    }
    await open()
    await button('Restore revision 1').click()
    await expect(button('Restore revision 1')).toBeDisabled()
    await expect(page.getByRole('alert')).toContainText('reopen revision history')
    await button('Close dialog').click()
    await expect(page.getByText(/Revision 3 ·/)).toBeVisible()
    await open()
    memory.revision++
    await page.clock.fastForward(11000)
    await expect(page.getByRole('alert')).toContainText('reopen revision history')
    await expect(button('Restore revision 1')).toBeDisabled()
    expect(attempts).toEqual(['"2"'])
  } finally {
    server.close()
  }
})

test('review appends the server offset and resets on filter or scope change', async ({ page }) => {
  const server = await frontend('http://127.0.0.1:1')
  const offsets: string[] = []
  try {
    await page.route('**/api/1.0/**', (route) => {
      const url = new URL(route.request().url())
      const json = (data: unknown) => route.fulfill({ json: data })
      if (url.pathname.endsWith('/projects'))
        return json({ projects: [{ id: 'p', name: 'Project' }] })
      if (url.pathname.endsWith('/graph')) return json({ nodes: [], edges: [] })
      if (url.pathname.endsWith('/review')) {
        const params = url.searchParams
        const offset = params.get('offset')
        offsets.push([params.get('project'), params.get('reason'), offset].join('/'))
        if (offset === '7') return json({ candidates: [{ id: 'Next item', reason: 'orphan' }] })
        return json({
          candidates: [{ id: 'First item', reason: params.get('reason') || 'stale' }],
          next_offset: 7,
        })
      }
      return route.abort()
    })
    await page.goto(server.url)
    const button = (name: string) => page.getByRole('button', { name, exact: true })
    await sidebar(page, 'Review').click()
    await button('Load more').click()
    await expect(button('First item')).toBeVisible()
    await expect(button('Next item')).toBeVisible()
    await expect(button('Load more')).toHaveCount(0)
    await page.getByLabel('Review reason').selectOption('orphan')
    await expect(button('Next item')).toHaveCount(0)
    await button('Load more').click()
    await expect(button('Next item')).toBeVisible()
    await page.getByLabel('Review reason').selectOption('')
    await expect(button('Load more')).toBeVisible()
    await page.getByLabel('Project scope').selectOption('p')
    await expect(page).toHaveURL(server.url + '/review?project=p')
    await expect(button('First item')).toBeVisible()
    expect(offsets).toEqual(['//0', '//7', '/orphan/0', '/orphan/7', '//0', 'p//0'])
  } finally {
    server.close()
  }
})

test('automatic activity keeps owner reversals and purges effective when filtered', async ({
  page,
}) => {
  const server = await frontend('http://127.0.0.1:1')
  const source = 'mem_' + crypto.randomUUID()
  const target = 'mem_' + crypto.randomUUID()
  const receipt = 'mrg_' + crypto.randomUUID()
  const finalized = 'mrg_' + crypto.randomUUID()
  const deleted = 'mem_' + crypto.randomUUID()
  const event = (operation: string, resource_id: string, details?: object) => ({
    id: crypto.randomUUID(),
    operation,
    resource_id,
    actor: 'agent:1',
    created_at: '2026-01-02T03:04:05Z',
    details,
  })
  const pair = { automatic: true, source, target, source_revision: 3, target_revision: 2 }
  const events = [
    {
      ...event('maintenance.merge', receipt, {
        ...pair,
        reason: 'Both notes describe the same build process.',
      }),
      actor: 'maintenance',
    },
    event('maintenance.merge', source, { automatic: true }),
    event('maintenance.merge', 'mrg_invalid', { automatic: true }),
    event('maintenance.finalize', finalized, { automatic: false }),
    event('maintenance.merge', finalized, pair),
    event('relations.create', source, { source, target, relation: 'depends_on' }),
    event('memories.purge', deleted, { automatic: false }),
    event('memories.archive', deleted, { automatic: true }),
    event('memories.update', target),
  ]
  const undo: unknown[] = []
  const revisions: string[] = []
  try {
    await page.route('**/api/1.0/**', (route) => {
      const req = route.request()
      const url = new URL(req.url())
      const json = (data: unknown) => route.fulfill({ json: data })
      switch (url.pathname.slice('/api/1.0'.length)) {
        case '/projects':
          return json({ projects: [] })
        case '/graph':
          return json({ nodes: [{ id: target, title: 'Build steps', kind: 'note' }], edges: [] })
        case '/admin/credentials':
          return json({ credentials: [{ id: '1', name: 'Test agent' }] })
        case '/activity':
          return json({ events })
        case '/memories/' + source + '/revisions':
          revisions.push(url.search)
          return json({
            revisions: [3, 2].map((revision) => ({
              id: source,
              title: 'Original source',
              revision,
              content: 'v'.repeat(250) + revision,
            })),
          })
        case '/maintenance/undo':
          undo.push(req.postDataJSON())
          events.unshift(event('maintenance.undo', receipt, { automatic: false }))
          return json({ undone: true })
        default:
          return route.abort()
      }
    })
    await page.goto(server.url)
    await sidebar(page, 'Activity').click()
    await expect(page.getByText('Added link · Depends on')).toBeVisible()
    await expect(page.getByText('Updated memory')).toBeVisible()
    await expect(page.getByText('Automatic', { exact: true })).toHaveCount(5)
    await page.getByLabel('Automatic actions only').check()
    await expect(page.locator('.event')).toHaveCount(5)
    await expect(page.getByRole('button', { name: deleted })).toHaveCount(0)
    const first = page.locator('.event').first()
    await expect(first).toContainText('Background maintenance')
    await expect(first).toContainText('Merged memories')
    await expect(first).toContainText('Reason · Both notes describe the same build process.')
    await expect(page.locator('.event').nth(1)).toContainText('Test agent')
    await expect(first).toContainText(target)
    await expect(first).toContainText('Build steps')
    await capture(page, 'maintenance-activity')
    await page.setViewportSize({ width: 390, height: 844 })
    expect(await first.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBeTruthy()
    expect(revisions).toEqual([])
    await first
      .getByRole('button', { name: 'View changes to ' + source + ' in revision 3' })
      .click()
    const dialog = page.getByRole('dialog')
    await expect(dialog.getByText('Original source')).toBeVisible()
    expect(revisions).toEqual(['?before=4&limit=2'])
    expect(await dialog.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBeTruthy()
    await page.keyboard.press('Escape')
    const reverse = page.getByRole('button', { name: 'Undo merge' })
    await expect(reverse).toHaveCount(1)
    page.once('dialog', (d) => d.accept())
    await reverse.click()
    await expect(reverse).toHaveCount(0)
    expect(undo).toEqual([{ id: receipt }])
    await expect(page.getByText('Undid merge')).toHaveCount(0)
    await page.getByLabel('Automatic actions only').uncheck()
    await expect(page.getByText('Undid merge')).toBeVisible()
  } finally {
    server.close()
  }
})

async function openCatalogGraph(page: Page, url: string) {
  const project = { id: 'catalog', name: 'Catalog' }
  const nodes = Array.from({ length: 40 }, (_, i) => ({
    id: 'item-' + i,
    title: 'Catalog entry ' + i,
    kind: kinds[i % kinds.length],
    project_id: i === 0 ? null : project.id,
  }))
  const edges = nodes.slice(1).map(({ id }, i) => ({
    source: nodes[Math.floor(i / 3)].id,
    target: id,
    relation: 'related_to',
  }))
  await page.route('**/api/1.0/**', (route) => {
    const { pathname } = new URL(route.request().url())
    const json = (data: unknown) => route.fulfill({ json: data })
    if (pathname.endsWith('/projects')) return json({ projects: [project] })
    if (pathname.endsWith('/graph')) return json({ nodes, edges })
    const memory = nodes.find((n) => pathname.endsWith('/memories/' + n.id))
    if (!memory) return route.abort()
    return json({
      ...memory,
      content: 'Catalog description',
      status: 'active',
      importance: 'normal',
      tags: [],
      references: [],
      revision: 1,
      updated_at: '2026-01-01',
    })
  })
  await page.goto(url + '/graph?project=catalog')
  return { nodes, edges }
}

test('project graph limits labels at fit and reveals more detail when zoomed', async ({ page }) => {
  const server = await frontend('http://127.0.0.1:1')
  const canvas = page.locator('canvas.sigma-labels')
  const labels = () => canvas.evaluate((el) => Number(el.dataset.renderedLabels))
  try {
    const { nodes, edges } = await openCatalogGraph(page, server.url)
    await expectGraphFrame(page, nodes.length, edges.length)
    const fitted = await labels()
    expect(fitted).toBeGreaterThan(0)
    expect(fitted).toBeLessThan(nodes.length / 2)

    await page.getByTitle('Zoom in').click()
    await expect.poll(labels).toBeGreaterThan(fitted)
    await page.getByTitle('Fit graph').click()
    await expectGraphFrame(page, nodes.length, edges.length)
    await expect.poll(labels).toBe(fitted)

    const toggle = page.getByRole('button', { name: 'Toggle labels' })
    await toggle.click()
    await expect.poll(labels).toBe(0)
    await toggle.click()
    await expect.poll(labels).toBe(fitted)

    await page.setViewportSize({ width: 390, height: 844 })
    await expectGraphFrame(page, nodes.length, edges.length)
    const narrow = await labels()
    expect(narrow).toBeGreaterThan(0)
    expect(narrow).toBeLessThan(fitted)
  } finally {
    server.close()
  }
})

test('project graph without WebGL keeps links short and nodes selectable after zoom and scroll', async ({
  playwright,
}) => {
  const browser = await playwright.chromium.launch({
    executablePath: process.env.CHROMIUM_PATH,
    args: ['--disable-webgl'],
  })
  const server = await frontend('http://127.0.0.1:1')
  try {
    const page = await browser.newPage()
    const { nodes, edges } = await openCatalogGraph(page, server.url)
    const graph = page.locator('.graph-host:has(svg)')
    const circles = graph.locator('circle')
    const links = graph.locator('line')
    const labels = graph.locator('text')
    await expect(circles).toHaveCount(nodes.length)
    await expect(links).toHaveCount(edges.length)
    await expect(labels.first()).toBeVisible()

    // Compare link lengths to the graph footprint, independent of screen size.
    const relativeLength = await graph.locator('svg > g').evaluate((geometry: SVGGElement) => {
      const lines = Array.from(geometry.querySelectorAll('line'))
      const mean = lines.reduce((sum, line) => sum + line.getTotalLength(), 0) / lines.length
      const { width, height } = geometry.getBBox()
      return mean / Math.hypot(width, height)
    })
    expect(relativeLength).toBeLessThan(0.2)

    const inspector = page.locator('.inspector')
    const title = (await labels.first().textContent())!
    await labels.first().click()
    await expect(inspector.getByRole('heading', { name: title, exact: true })).toBeVisible()
    await inspector.getByRole('button', { name: 'Close memory' }).click()

    for (let i = 0; i < 6; i++) await page.getByTitle('Zoom in').click()
    // The tree root is shared and all its children belong to the project.
    const root = circles.first()
    await root.scrollIntoViewIfNeeded()
    expect(await graph.evaluate((el) => el.scrollLeft + el.scrollTop)).toBeGreaterThan(0)
    await expect(labels.first()).toBeInViewport()
    await expect(labels.last()).toBeInViewport()
    await page.getByTitle('Toggle labels').click()
    await expect(labels).toHaveCount(0)
    await root.hover()
    await expect(labels).toHaveText([nodes[0].title])
    await expect(labels).toBeInViewport()
    await root.click()
    await expect(
      inspector.getByRole('heading', { name: nodes[0].title, exact: true }),
    ).toBeVisible()
  } finally {
    server.close()
    await browser.close()
  }
})

test('graph overview joins paginated groups, filters links and preserves focus across navigation', async ({
  page,
}) => {
  const server = await frontend('http://127.0.0.1:1')
  const groups = [
    {
      id: null,
      name: 'Shared',
      titles: ['Release checklist', 'Code review', 'Version tags', 'Rollback plan', 'On-call rota'],
    },
    {
      id: 'api',
      name: 'Payments API',
      titles: [
        'Invoice lifecycle',
        'Webhook retries',
        'Ledger entries',
        'Duplicate events',
        'Queue metrics',
        'Currency codes',
        'Tax rules',
        'Refund window',
        'Replay failures',
      ],
    },
    {
      id: 'ios',
      name: 'Mobile',
      titles: ['Offline sync', 'Conflict policy', 'Local cache', 'Retry sync'],
    },
    {
      id: 'ui',
      name: 'Design system',
      titles: ['Color tokens', 'Contrast checks', 'Theme switcher'],
    },
    { id: 'docs', name: 'Handbook', titles: ['Writing guide'] },
  ]
  const nodes = groups.flatMap(({ id: project_id, titles }) =>
    titles.map((title, i) => ({
      id: (project_id ?? 'shared') + i,
      title,
      kind: kinds[i % kinds.length],
      project_id,
    })),
  )
  const link = (source: string, target: string) => ({ source, target, relation: 'related_to' })
  const edges = groups.flatMap(({ id, titles }) => {
    const prefix = id ?? 'shared'
    return titles.slice(1).map((_, i) => link(prefix + Math.floor(i / 2), prefix + (i + 1)))
  })
  edges.push(link('shared0', 'api0'), link('ios0', 'ui0'))
  const button = (name: string) => page.getByRole('button', { name, exact: true })
  const scope = page.getByLabel('Project scope')
  const mode = async (overview: boolean, project = '') => {
    await expectCurrentPage(page, overview ? 'Overview' : 'Graph')
    await expect(button('Overview')).toHaveCount(0)
    await expect(button('Focused')).toHaveCount(0)
    if (!overview) await expect(scope).toHaveValue(project)
    await expect(page).toHaveURL(
      (url) =>
        url.pathname === '/graph' &&
        url.searchParams.get('project') === (project || null) &&
        url.searchParams.get('view') === (overview ? 'overview' : null),
    )
  }
  const totals = (n: number, e: number) =>
    expect(page.locator('.graph-heading p')).toHaveText(
      new RegExp('^' + n + ' memories.*' + e + ' links$'),
    )
  const bubbles = async () => {
    await totals(22, 19)
    await expectGraphFrame(page, 22, 19)
    for (const { name, titles } of groups) {
      const heading = button('Focus ' + name)
      await expect(heading).toBeVisible()
      await expect(heading).toContainText(name)
      await expect(heading).toContainText(String(titles.length))
    }
  }
  let failPage = true
  try {
    await page.route('**/api/1.0/**', (route) => {
      const { pathname, searchParams: q } = new URL(route.request().url())
      const json = (data: unknown) => route.fulfill({ json: data })
      if (pathname.endsWith('/projects'))
        return json({ projects: groups.slice(1).map(({ id, name }) => ({ id, name })) })
      if (q.has('all_projects') && !q.has('root')) return route.abort()
      if (pathname.endsWith('/graph/overview')) {
        if (q.has('project') || route.request().method() !== 'GET') return route.abort()
        // Edges arrive before some of their endpoints. Both cursors must round-trip intact.
        switch (q.get('cursor')) {
          case null:
            return json({ nodes: nodes.slice(0, 5), edges: [], next_cursor: 'edges+/=&' })
          case 'edges+/=&':
            if (failPage)
              return route.fulfill({ status: 503, json: { message: 'Page unavailable' } })
            return json({ nodes: [], edges, next_cursor: 'remaining nodes' })
          case 'remaining nodes':
            return json({ nodes: nodes.slice(5), edges: [], next_cursor: null })
        }
      }
      if (pathname.endsWith('/graph')) {
        const scoped = nodes.filter(
          (n) =>
            q.get('all_projects') === 'true' || !n.project_id || n.project_id === q.get('project'),
        )
        const ids = new Set(scoped.map((n) => n.id))
        return json({
          nodes: scoped,
          edges: edges.filter((e) => ids.has(e.source) && ids.has(e.target)),
        })
      }
      if (pathname.endsWith('/memories/docs0'))
        return json({
          ...nodes.at(-1),
          content: 'Use sentence case for section titles.',
          status: 'active',
          importance: 'normal',
          tags: [],
          references: [],
          revision: 1,
          updated_at: '2026-01-01',
        })
      return route.abort()
    })
    await page.goto(server.url + '/graph?project=api')
    await mode(false, 'api')
    await totals(14, 13)
    await expect(page.locator('nav .group-label, nav a')).toHaveText([
      'Workspace',
      'Overview',
      'Graph',
      'Memories',
      'Review',
      'Activity',
      'Archive',
      'Tools',
      'Retrieval',
      'Settings',
    ])
    await expect(sidebar(page, 'Overview')).toHaveAttribute(
      'href',
      '/graph?view=overview&project=api',
    )
    await expect(button('Refresh graph')).toHaveCount(0)
    await sidebar(page, 'Overview').click()
    await expect(page.getByText('Page unavailable')).toBeVisible()
    await mode(true, 'api')
    await expect(sidebar(page, 'Graph')).toHaveAttribute('href', '/graph?project=api')
    await sidebar(page, 'Graph').click()
    await mode(false, 'api')
    await totals(14, 13)
    await sidebar(page, 'Overview').click()
    await expect(page.getByText('Page unavailable')).toBeVisible()
    failPage = false
    await button('Retry').click()
    await mode(true, 'api')
    await bubbles()
    await expect(button('Refresh graph')).toBeVisible()
    await expect(sidebar(page, 'Memories')).toHaveAttribute('href', '/memories?project=api')
    await page.reload()
    await mode(true, 'api')
    await bubbles()
    await capture(page, 'overview-dark')
    await button('Light theme').click()
    await bubbles()
    await capture(page, 'overview-light')
    await button('Dark theme').click()

    const fact = page.getByLabel('Filter by kind').getByRole('button', { name: 'Fact' })
    await fact.click()
    await totals(6, 2)
    await expectGraphFrame(page, 6, 2)
    await fact.click()
    await bubbles()
    const canvas = page.locator('.overview canvas')
    for (let i = 0; i < 3; i++) await page.getByTitle('Zoom in').click()
    await canvas.hover()
    await page.mouse.down()
    await page.mouse.move(1150, 450)
    await page.mouse.up()
    await expect(button('Focus Handbook')).not.toBeInViewport()
    const neighbors = page.waitForRequest((request) => {
      const url = new URL(request.url())
      return url.pathname === '/api/1.0/graph' && url.searchParams.get('root') === 'docs0'
    })
    await button('Writing guide').press('Enter')
    const query = new URL((await neighbors).url()).searchParams
    expect(query.get('all_projects')).toBe('true')
    expect(query.has('project')).toBe(false)
    await expect(
      page.locator('.inspector').getByRole('heading', { name: 'Writing guide' }),
    ).toBeVisible()
    await mode(true, 'api')
    // After the inspector resizes the graph, the selected node must still be hittable.
    await page.mouse.move(...(await singletonPosition(page, 'Handbook')))
    await expect(canvas).toHaveCSS('cursor', 'pointer')
    await page.getByTitle('Fit graph').click()
    await expectGraphFrame(page, 22, 19)
    await button('Close memory').click()
    await sidebar(page, 'Graph').click()
    await mode(false, 'api')
    await totals(14, 13)
    await page.goBack()
    await mode(true, 'api')
    await button('Focus Mobile').click()
    await mode(false, 'ios')
    await totals(9, 7)
    await page.goBack()
    await mode(true, 'api')
    await page.goForward()
    await mode(false, 'ios')

    await page.goto(server.url + '/graph?project=all')
    await expect(page).toHaveURL(server.url + '/graph?view=overview')
    await mode(true)
    await scope.selectOption('ui')
    await mode(false, 'ui')
    await totals(8, 6)
    await page.goBack()
    await mode(true)
    await page.setViewportSize({ width: 390, height: 844 })
    await bubbles()
    expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(390)
    await capture(page, 'overview-mobile')
    // At minimum zoom the project heading must leave its singleton clickable.
    for (let i = 0; i < 4; i++) await page.getByTitle('Zoom out').click()
    await page.mouse.click(...(await singletonPosition(page, 'Handbook')))
    await expect(
      page.locator('.inspector').getByRole('heading', { name: 'Writing guide' }),
    ).toBeVisible()
    await button('Close memory').click()
    await page.getByTitle('Fit graph').click()
    await button('Focus Shared').click()
    await mode(false)
    await totals(5, 4)
  } finally {
    server.close()
  }
})

test('mobile sidebar opens Overview from Memories and restores the project in Graph', async ({
  page,
}) => {
  const server = await frontend('http://127.0.0.1:1')
  const menu = page.getByTitle('Open menu')
  const nav = page.getByRole('navigation')
  const memories = server.url + '/memories?project=p'
  const overview = '/graph?view=overview&project=p'
  const graph = '/graph?project=p'
  try {
    await page.setViewportSize({ width: 390, height: 844 })
    await page.route('**/api/1.0/**', (route) => {
      const { pathname } = new URL(route.request().url())
      if (pathname.endsWith('/projects'))
        return route.fulfill({
          json: { projects: [{ id: 'p', name: 'Zahlungsabwicklung und Rechnungsverwaltung' }] },
        })
      if (pathname.endsWith('/memories')) return route.fulfill({ json: { memories: [] } })
      if (pathname.endsWith('/graph/overview') || pathname.endsWith('/graph'))
        return route.fulfill({ json: { nodes: [], edges: [] } })
      return route.abort()
    })
    await page.goto(memories)
    await expect(page.getByLabel('Project scope')).toHaveValue('p')
    await expectNoOverflow(page)
    await menu.click()
    await expectCurrentPage(page, 'Memories')
    await expect(sidebar(page, 'Overview')).toHaveAttribute('href', overview)
    await sidebar(page, 'Overview').click()
    await expect(nav).toBeHidden()
    await expect(page).toHaveURL(server.url + overview)
    await expect(page.getByRole('button', { name: 'Refresh graph' })).toBeVisible()
    await menu.click()
    await expectCurrentPage(page, 'Overview')
    await expect(sidebar(page, 'Graph')).toHaveAttribute('href', graph)
    await sidebar(page, 'Graph').click()
    await expect(nav).toBeHidden()
    await expect(page).toHaveURL(server.url + graph)
    await expectCurrentPage(page, 'Graph')
    await expect(page.getByLabel('Project scope')).toHaveValue('p')
    await page.goBack()
    await expect(page).toHaveURL(server.url + overview)
    await expectCurrentPage(page, 'Overview')
    await page.goBack()
    await expect(page).toHaveURL(memories)
    await expectCurrentPage(page, 'Memories')
    await page.goForward()
    await expect(page).toHaveURL(server.url + overview)
    await expectCurrentPage(page, 'Overview')
  } finally {
    server.close()
  }
})

test('empty Overview returns to Shared through the Graph sidebar link', async ({ page }) => {
  const server = await frontend('http://127.0.0.1:1')
  try {
    await page.route('**/api/1.0/**', (route) =>
      route.fulfill({
        json: route.request().url().endsWith('/projects')
          ? { projects: [] }
          : { nodes: [], edges: [] },
      }),
    )
    await page.goto(server.url + '/graph?view=overview')
    await expectCurrentPage(page, 'Overview')
    await expect(sidebar(page, 'Graph')).toHaveAttribute('href', '/graph')
    await expect(page.getByText(/0 memories.*0 links/)).toBeVisible()
    await sidebar(page, 'Graph').click()
    await expect(page).toHaveURL(server.url + '/graph')
    await expectCurrentPage(page, 'Graph')
    await expect(sidebar(page, 'Overview')).toHaveAttribute('href', '/graph?view=overview')
    await expect(page.getByRole('button', { name: 'Create first memory' })).toBeVisible()
  } finally {
    server.close()
  }
})

test('overview refresh retains data on failure and exposes new memories beyond 500', async ({
  page,
}) => {
  const server = await frontend('http://127.0.0.1:1')
  const button = (name: string) => page.getByRole('button', { name, exact: true })
  const nodes = Array.from({ length: 501 }, (_, i) => ({
    id: String(i),
    title: 'Record ' + (i + 1),
    kind: 'note',
    project_id: i ? 'p' : null,
  }))
  let state = 'initial'
  try {
    await page.route('**/api/1.0/**', (route) => {
      const path = new URL(route.request().url()).pathname
      if (path.endsWith('/projects'))
        return route.fulfill({
          json: { projects: [{ id: 'p', name: state === 'updated' ? 'Shared' : 'Notes' }] },
        })
      if (!path.endsWith('/graph/overview')) return route.abort()
      if (state === 'failed')
        return route.fulfill({ status: 503, json: { message: 'Refresh failed' } })
      return route.fulfill({
        json: { nodes: state === 'initial' ? nodes.slice(0, 2) : nodes, edges: [] },
      })
    })
    const url = server.url + '/graph?view=overview&project=p'
    await page.goto(url)
    await expectGraphFrame(page, 2, 0)
    state = 'failed'
    await button('Refresh graph').click()
    await expect(page.getByText('Refresh failed')).toBeVisible()
    await expectGraphFrame(page, 2, 0)
    await expect(page).toHaveURL(url)
    state = 'updated'
    await button('Refresh graph').click()
    await expectGraphFrame(page, 501, 0)
    await expect(page.getByText('Refresh failed')).toHaveCount(0)
    await expect(page).toHaveURL(url)
    await expect(button('Focus Shared')).toContainText('1 memory')
    await expect(button('Focus Shared (project)')).toContainText('500 memories')
    const find = page.getByLabel('Find a graph memory')
    await find.focus()
    await find.fill('Record 501')
    await find.press('Tab')
    await expect(button('Record 501')).toBeFocused()
  } finally {
    server.close()
  }
})
