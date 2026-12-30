import { test as base, expect, type Locator, type Page, type Route } from '@playwright/test'
import { expectNoOverflow, frontend } from './frontend'

const project = { id: 'prj_0193a071-ef15-7227-9e03-a77d87e70817', name: 'Shared' }
const other = { id: 'prj_other', name: 'Payments and reconciliation services' }
const endpoint = '/api/1.0/projects/' + project.id
const names = ['Rename project', 'Copy project ID', 'Delete project']

const test = base.extend<{ workspace: Awaited<ReturnType<typeof workspace>> }>({
  workspace: async ({ page }, use) => {
    const server = await frontend('http://127.0.0.1:1')
    try {
      await use(await workspace(page, server.url))
    } finally {
      server.close()
    }
  },
})

async function workspace(page: Page, url: string) {
  const state = {
    projects: [project, other],
    previews: 0,
    creates: [] as Record<string, unknown>[],
    patches: [] as unknown[],
    deletes: [] as unknown[],
    blocked: false,
  }
  await page.route('**/api/1.0/**', (route) => {
    const request = route.request()
    const { pathname, searchParams } = new URL(request.url())
    const conflict = (code: string, message: string) =>
      route.fulfill({ status: 409, json: { error: { code, message } } })
    if (pathname === '/api/1.0/projects')
      return route.fulfill({ json: { projects: state.projects } })
    if (pathname === '/api/1.0/graph/overview')
      return route.fulfill({ json: { nodes: [], edges: [] } })
    if (pathname === '/api/1.0/memories' && request.method() === 'POST') {
      const body = request.postDataJSON()
      state.creates.push(body)
      return route.fulfill({ json: { ...movedMemory, ...body, id: 'mem_copy', revision: 1 } })
    }
    if (pathname === '/api/1.0/memories/mem_copy')
      return route.fulfill({
        json: { ...movedMemory, ...state.creates[0], id: 'mem_copy', revision: 1 },
      })
    if (pathname === '/api/1.0/graph') return route.fulfill({ json: { nodes: [], edges: [] } })
    if (pathname === '/api/1.0/memories') {
      const scoped = searchParams.get('project')
      const memory = {
        id: 'mem_1',
        title: scoped ? 'Project guidelines' : 'Shared guidelines',
        project_id: scoped,
        kind: 'note',
        tags: [],
        updated_at: '2026-01-01',
      }
      return route.fulfill({ json: { memories: [memory] } })
    }
    if (pathname === endpoint && request.method() === 'PATCH') {
      const body = request.postDataJSON()
      state.patches.push(body)
      if (body.name === other.name) return conflict('conflict', 'Project already exists')
      const updated = { ...project, name: body.name }
      state.projects = [updated, other]
      return route.fulfill({ json: updated })
    }
    const active = state.deletes.length && !state.blocked ? 5 : 4
    const counts = { active, archived: 2, superseded: 1, total: active + 3 }
    if (pathname === endpoint + '/deletion-preview' && request.method() === 'GET') {
      const preview_token = 'snapshot-' + ++state.previews
      return route.fulfill({ json: { ...project, counts, preview_token } })
    }
    if (pathname === endpoint && request.method() === 'DELETE') {
      state.deletes.push(request.postDataJSON())
      if (state.blocked) return conflict('conflict', 'Incoming redirects from another scope')
      if (state.deletes.length === 1) return conflict('stale_preview', 'Project changed')
      state.projects = [other]
      return route.fulfill({ json: { id: project.id, deleted: true, counts } })
    }
    return route.abort()
  })
  const scope = page.getByLabel('Project scope')
  const actions = page.getByRole('button', { name: 'Project actions' })
  const menu = page.getByRole('menu', { name: 'Project actions' })
  const dialog = page.getByRole('dialog')
  const scopedUrl = url + '/memories?project=' + project.id
  await page.goto(scopedUrl)
  await expect(scope).toHaveValue(project.id)
  async function choose(name: string) {
    await actions.click()
    await menu.getByRole('menuitem', { name, exact: true }).click()
  }
  return { url, scopedUrl, state, scope, actions, menu, dialog, choose }
}

async function expectSelected(input: Locator, text: string) {
  await expect(input).toBeFocused()
  await expect(input).toHaveValue(text)
  expect(
    await input.evaluate((el: HTMLInputElement) => [el.selectionStart, el.selectionEnd]),
  ).toEqual([0, text.length])
}

async function capture(page: Page, name: string) {
  await page.evaluate(() => document.fonts.ready)
  await page.screenshot({ path: test.info().outputPath(name + '.png'), animations: 'disabled' })
}

async function expectAdjacent(scope: Locator, actions: Locator) {
  await expect(actions).toBeInViewport({ ratio: 1 })
  const selector = (await scope.boundingBox())!
  const button = (await actions.boundingBox())!
  const gap = button.x - selector.x - selector.width
  expect(gap).toBeGreaterThanOrEqual(-1)
  expect(gap).toBeLessThanOrEqual(16)
  expect(Math.abs(button.y + button.height / 2 - selector.y - selector.height / 2)).toBeLessThan(3)
  await scope.press('Tab')
  await expect(actions).toBeFocused()
}

test('project actions follow the selector, support keyboard navigation and hide outside projects', async ({
  page,
  workspace,
}) => {
  const { scope, actions, menu } = workspace
  await expect(scope.locator('option:checked')).not.toHaveText('Shared')
  await expectAdjacent(scope, actions)
  await actions.press('Enter')
  await expect(actions).toHaveAttribute('aria-expanded', 'true')
  const items = menu.getByRole('menuitem')
  await expect(items).toHaveText(names)
  await expect(items.first()).toBeFocused()
  await capture(page, 'desktop-menu')
  await page.keyboard.press('ArrowDown')
  await expect(items.nth(1)).toBeFocused()
  await page.keyboard.press('End')
  await expect(items.last()).toBeFocused()
  await page.keyboard.press('ArrowDown')
  await expect(items.first()).toBeFocused()
  await page.keyboard.press('Escape')
  await expect(menu).toBeHidden()
  await expect(actions).toBeFocused()
  await expect(actions).toHaveAttribute('aria-expanded', 'false')
  await page.getByRole('link', { name: 'Overview', exact: true }).click()
  await expect(scope).toHaveValue('overview')
  await expect(actions).toBeHidden()
  await page.getByRole('link', { name: 'Memories', exact: true }).click()
  await expect(scope).toHaveValue(project.id)
  await expect(actions).toBeVisible()
  await scope.selectOption('')
  await expect(scope.locator('option:checked')).toHaveText('Shared')
  await expect(actions).toBeHidden()
})

test('copy sends the ID, announces success and selects a manual fallback when unavailable', async ({
  page,
  workspace,
}) => {
  const { choose, menu, dialog } = workspace
  const writes: string[] = []
  await page.exposeFunction('recordCopy', (id: string) => writes.push(id))
  await page.evaluate(() =>
    Object.defineProperty(navigator, 'clipboard', {
      configurable: true,
      value: { writeText: Reflect.get(window, 'recordCopy') },
    }),
  )
  await choose('Copy project ID')
  await expect(menu).toBeHidden()
  await expect(page.getByRole('status').filter({ hasText: /project ID copied/i })).toBeVisible()
  expect(writes).toEqual([project.id])
  await page.evaluate(() => Object.defineProperty(navigator, 'clipboard', { value: undefined }))
  await choose('Copy project ID')
  await expect(dialog).toContainText(/manually/i)
  const id = dialog.getByRole('textbox', { name: 'Project ID' })
  await expect(id).not.toBeEditable()
  await expectSelected(id, project.id)
  await page.keyboard.press('Escape')
  await expect(dialog).toBeHidden()
  expect(writes).toEqual([project.id])
})

test('rename selects the canonical name, preserves errors and accepts a trimmed case-only change', async ({
  page,
  workspace,
}) => {
  const { choose, dialog, scope, scopedUrl, state } = workspace
  const input = dialog.getByRole('textbox', { name: 'Project name' })
  const save = dialog.getByRole('button', { name: 'Rename project' })
  await choose('Rename project')
  await expectSelected(input, project.name)
  await expect(save).toBeDisabled()
  await input.fill('   ')
  await expect(save).toBeDisabled()
  await input.fill('é'.repeat(65))
  await expect(dialog.getByRole('alert')).toContainText('128')
  await expect(save).toBeDisabled()
  await dialog.getByRole('button', { name: 'Cancel' }).click()
  await expect(dialog).toBeHidden()
  expect(state.patches).toEqual([])
  await choose('Rename project')
  await expectSelected(input, project.name)
  await capture(page, 'desktop-rename')
  await input.fill(other.name)
  await save.click()
  await expect(dialog.getByRole('alert')).toContainText('Project already exists')
  await expect(input).toHaveValue(other.name)
  await input.fill('  SHARED  ')
  await input.press('Enter')
  await expect(dialog).toBeHidden()
  expect(state.patches).toEqual([
    { name: other.name, expected_name: project.name },
    { name: 'SHARED', expected_name: project.name },
  ])
  await expect(scope).toHaveValue(project.id)
  await expect(scope.locator('option:checked')).toHaveText('SHARED (project)')
  await expect(page).toHaveURL(scopedUrl)
})

test('a blocked delete shows the conflict without asking for another preview', async ({
  page,
  workspace,
}) => {
  const { choose, state, dialog, scopedUrl } = workspace
  state.blocked = true
  await choose('Delete project')
  await dialog.getByRole('textbox').fill(project.name)
  await dialog.getByRole('button', { name: 'Delete project' }).click()
  await expect(dialog.getByRole('alert')).toHaveText('Incoming redirects from another scope')
  await expect(page).toHaveURL(scopedUrl)
  await dialog.getByRole('button', { name: 'Cancel' }).click()
  expect(state.previews).toBe(1)
  expect(state.deletes).toEqual([{ confirm_name: project.name, preview_token: 'snapshot-1' }])
})

for (const mobile of [false, true]) {
  const size = mobile ? 'mobile' : 'desktop'
  test(
    size + ' deletion requires exact confirmation, renews stale previews and returns to Shared',
    async ({ page, workspace }) => {
      const { actions, menu, scope, choose, dialog, state, url, scopedUrl } = workspace
      if (mobile) {
        await page.setViewportSize({ width: 360, height: 740 })
        await scope.selectOption(other.id)
        await expectAdjacent(scope, actions)
        await actions.click()
        await expect(menu).toBeInViewport({ ratio: 1 })
        await expect(menu.getByRole('menuitem')).toHaveText(names)
        await expectNoOverflow(page)
        await capture(page, 'mobile-menu')
        await page.keyboard.press('Escape')
        await scope.selectOption(project.id)
      }
      const input = dialog.getByRole('textbox', { name: 'Type Shared to confirm' })
      const remove = dialog.getByRole('button', { name: 'Delete project' })
      await choose('Delete project')
      await expect(dialog).toContainText('7 memories')
      await expect(dialog.locator('dt')).toHaveText(['Active', 'Archived', 'Superseded'])
      await expect(dialog.locator('dd')).toHaveText(['4', '2', '1'])
      await expect(remove).toBeInViewport({ ratio: 1 })
      await expectNoOverflow(page)
      await capture(page, size + '-delete')
      for (const wrong of ['', 'shared', 'Shared ', ' Shared', 'Shared (project)']) {
        await input.fill(wrong)
        await expect(remove).toBeDisabled()
      }
      await input.fill(project.name)
      await expect(remove).toBeEnabled()
      await dialog.getByRole('button', { name: 'Cancel' }).click()
      await expect(dialog).toBeHidden()
      expect(state.deletes).toEqual([])
      await expect(page).toHaveURL(scopedUrl)
      await choose('Delete project')
      await expect(input).toHaveValue('')
      await input.fill(project.name)
      await remove.click()
      await expect(dialog.getByRole('alert')).toContainText(/changed/i)
      await expect(dialog).toContainText('8 memories')
      await expect(dialog.locator('dd')).toHaveText(['5', '2', '1'])
      await expect(input).toHaveValue('')
      await expect(remove).toBeDisabled()
      await expect(page).toHaveURL(scopedUrl)
      expect(state.deletes).toEqual([{ confirm_name: project.name, preview_token: 'snapshot-2' }])
      await capture(page, size + '-stale')
      await input.fill(project.name)
      await remove.click()
      await expect(page).toHaveURL(url + '/memories')
      expect(state.deletes).toEqual([
        { confirm_name: project.name, preview_token: 'snapshot-2' },
        { confirm_name: project.name, preview_token: 'snapshot-3' },
      ])
      await expect(dialog).toBeHidden()
      await expect(scope).toHaveValue('')
      await expect(scope.locator('option[value="' + project.id + '"]')).toHaveCount(0)
      await expect(actions).toBeHidden()
      await expect(page.getByRole('rowheader')).toHaveText('Shared guidelines')
      await page.reload()
      await expect(page).toHaveURL(url + '/memories')
      await expect(scope).toHaveValue('')
    },
  )
}

test('a missing initial preview reconciles the project list and returns to Shared', async ({
  page,
  workspace,
}) => {
  const { choose, scope, state, dialog, actions, url } = workspace
  const overview = page.getByRole('link', { name: 'Overview', exact: true })
  const kept = { ...movedMemory, id: 'mem_kept', title: 'Shared notes', project_id: null }
  let reads = 0
  await page.route('**/api/1.0/graph/overview', (route) => {
    reads++
    const nodes = state.projects.includes(project) ? [movedMemory, kept] : [kept]
    return route.fulfill({ json: { nodes, edges: [] } })
  })
  await overview.click()
  await expect(
    page.getByRole('button', { name: 'Focus Shared (project)', exact: true }),
  ).toBeVisible()
  await expect(page.getByRole('button', { name: movedMemory.title, exact: true })).toHaveCount(1)
  await page.getByRole('link', { name: 'Memories', exact: true }).click()
  await page.route('**' + endpoint + '/deletion-preview', (route) => {
    state.projects = [other]
    return route.fulfill({
      status: 404,
      json: { error: { code: 'not_found', message: 'Project not found' } },
    })
  })
  await choose('Delete project')
  await expect(page).toHaveURL(url + '/memories')
  await expect(scope).toHaveValue('')
  await expect(scope.locator('option[value="' + project.id + '"]')).toHaveCount(0)
  await expect(actions).toBeHidden()
  await expect(dialog).toBeHidden()
  expect(state.deletes).toEqual([])
  await overview.click()
  await expect.poll(() => reads).toBeGreaterThan(1)
  await expect(page.getByRole('button', { name: kept.title, exact: true })).toHaveCount(1)
  await expect(page.getByRole('button', { name: movedMemory.title, exact: true })).toHaveCount(0)
})

async function holdRequest(page: Page, path: string, submit: Locator) {
  let hold!: (route: Route) => void
  const pending = new Promise<Route>((resolve) => {
    hold = resolve
  })
  await page.route('**' + path, hold, { times: 1 })
  await submit.click()
  return pending
}

test('a delayed deletion preserves Overview when navigating back during the write', async ({
  page,
  workspace,
}) => {
  const { choose, state, scope, dialog, url } = workspace
  await page.getByRole('link', { name: 'Overview', exact: true }).click()
  await expect(scope).toHaveValue('overview')
  await page.getByRole('link', { name: 'Memories', exact: true }).click()
  await choose('Delete project')
  await dialog.getByRole('textbox').fill(project.name)
  // Hold the DELETE response until popstate has restored the previous view.
  const route = await holdRequest(
    page,
    endpoint,
    dialog.getByRole('button', { name: 'Delete project' }),
  )
  expect(route.request().method()).toBe('DELETE')
  await page.goBack()
  await expect(page).toHaveURL(url + '/graph?view=overview&project=' + project.id)
  await expect(scope).toHaveValue('overview')
  state.projects = [other]
  await route.fulfill({
    json: {
      id: project.id,
      deleted: true,
      counts: { active: 4, archived: 2, superseded: 1, total: 7 },
    },
  })
  await expect(page).toHaveURL(url + '/graph?view=overview')
  await expect(scope).toHaveValue('overview')
  await expect(page.getByRole('heading', { name: 'Overview', exact: true })).toBeVisible()
  await expect(scope.locator('option[value="' + project.id + '"]')).toHaveCount(0)
})

const movedMemory = {
  id: 'mem_1',
  title: 'Project guidelines',
  content: 'Current notes',
  kind: 'note',
  status: 'active',
  revision: 3,
  project_id: project.id,
  tags: [],
  references: [],
  importance: 'normal',
  updated_at: '2026-01-01',
}

async function openMemory(page: Page) {
  await page.route('**/api/1.0/memories/mem_1', (route) => route.fulfill({ json: movedMemory }))
  await page.route('**/api/1.0/graph?*', (route) =>
    route.fulfill({ json: { nodes: [movedMemory], edges: [] } }),
  )
  await page.getByRole('button', { name: movedMemory.title }).click()
  await expect(page.getByRole('heading', { name: movedMemory.title })).toBeVisible()
}

for (const editing of [false, true]) {
  test(
    'refresh after external deletion preserves a dirty ' + (editing ? 'edit' : 'new memory'),
    async ({ page, workspace }) => {
      const { state, scope, dialog } = workspace
      await page.clock.install()
      if (editing) await openMemory(page)
      await page.getByRole('button', { name: editing ? 'Edit' : 'New memory', exact: true }).click()
      const title = dialog.getByLabel('Title', { exact: true })
      const content = dialog.getByLabel('Content', { exact: true })
      const destination = dialog.getByRole('combobox', { name: 'Project', exact: true })
      await title.fill('Unsaved title')
      await content.fill('Keep this private draft.')
      await expect(destination).toHaveValue(project.id)
      // Refocus after the project list has gone stale, as when returning from another tab.
      state.projects = [{ ...other, name: 'Updated elsewhere' }]
      await page.clock.fastForward(6000)
      await page.evaluate(() => window.dispatchEvent(new Event('visibilitychange')))
      await expect(scope.locator('option[value="' + other.id + '"]')).toHaveText(
        'Updated elsewhere',
      )
      await expect(title).toHaveValue('Unsaved title')
      await expect(content).toHaveValue('Keep this private draft.')
      await expect(destination).toHaveValue(project.id)
      await expect(dialog.getByRole('alert')).toContainText(/no longer exists/i)
      const save = dialog.getByRole('button', { name: editing ? 'Save changes' : 'Create memory' })
      await expect(save).toBeDisabled()
      await destination.selectOption(other.id)
      await expect(save).toBeEnabled()
      const draft = {
        project_id: other.id,
        title: 'Unsaved title',
        content: 'Keep this private draft.',
      }
      if (editing) {
        const patch = await holdRequest(page, '/api/1.0/memories/mem_1', save)
        expect(patch.request().method()).toBe('PATCH')
        expect(patch.request().postDataJSON()).toMatchObject(draft)
        const gone = {
          status: 404,
          json: { error: { code: 'not_found', message: 'Memory no longer exists' } },
        }
        await page.route('**/api/1.0/memories/mem_1', (route) => route.fulfill(gone))
        await patch.fulfill(gone)
        const recover = dialog.getByRole('button', { name: /save as new/i })
        await expect(recover).toBeVisible()
        await expect(content).toHaveValue(draft.content)
        expect(state.creates).toEqual([])
        await capture(page, 'recover-draft')
        await recover.click()
      } else {
        await save.click()
      }
      await expect(dialog).toBeHidden()
      expect(state.creates).toEqual([expect.objectContaining(draft)])
    },
  )
}

test('restoring from a deleted project requires confirmation before retrying in the current scope', async ({
  page,
  workspace,
}) => {
  const prior = { ...movedMemory, revision: 1, project_id: 'prj_removed', content: 'Prior notes' }
  const attempts: unknown[] = []
  await page.route('**/api/1.0/memories/mem_1/revisions?*', (route) =>
    route.fulfill({ json: { revisions: [movedMemory, prior] } }),
  )
  await page.route('**/api/1.0/memories/mem_1/restore', (route) => {
    const req = route.request()
    const body = req.postDataJSON()
    attempts.push({ method: req.method(), match: req.headers()['if-match'], body })
    if (!body.keep_current_project)
      return route.fulfill({
        status: 409,
        json: {
          error: { code: 'restore_project_missing', message: 'The original project was deleted.' },
        },
      })
    return route.fulfill({ json: { ...movedMemory, revision: 4, content: prior.content } })
  })
  await openMemory(page)
  await page.getByRole('button', { name: 'History', exact: true }).click()
  await workspace.dialog.locator('summary').filter({ hasText: 'Revision 1' }).click()
  const restore = page.getByRole('button', { name: 'Restore revision 1' })
  const prompt = page.getByRole('dialog', { name: 'Restore in current scope?' })
  const original = { method: 'POST', match: '"3"', body: { revision: 1 } }
  await restore.click()
  await expect(prompt).toContainText('Restore revision 1')
  await expect(prompt).toContainText('Shared (project)')
  await prompt.getByRole('button', { name: 'Cancel' }).click()
  await expect(prompt).toBeHidden()
  expect(attempts).toEqual([original])
  await restore.click()
  await expect(prompt).toBeVisible()
  expect(attempts).toEqual([original, original])
  await capture(page, 'restore-current-scope')
  await prompt.getByRole('button', { name: 'Restore in current scope' }).click()
  await expect(workspace.dialog).toHaveCount(0)
  expect(attempts).toEqual([
    original,
    original,
    { ...original, body: { revision: 1, keep_current_project: true } },
  ])
})

test('an in-flight save to a surviving destination closes after the original project disappears', async ({
  page,
  workspace,
}) => {
  const { state, scope, dialog, url } = workspace
  await page.clock.install()
  await page.getByRole('button', { name: 'New memory', exact: true }).click()
  await dialog.getByLabel('Title', { exact: true }).fill('Save elsewhere')
  await dialog.getByLabel('Content', { exact: true }).fill('Surviving content')
  await dialog.getByRole('combobox', { name: 'Project', exact: true }).selectOption(other.id)
  const pending = await holdRequest(
    page,
    '/api/1.0/memories',
    dialog.getByRole('button', { name: 'Create memory' }),
  )
  expect(pending.request().postDataJSON().project_id).toBe(other.id)
  const expectLocked = async () => {
    await expect(dialog.getByLabel('Title', { exact: true })).not.toBeEditable()
    await expect(dialog.getByLabel('Content', { exact: true })).not.toBeEditable()
    await expect(dialog.getByRole('combobox', { name: 'Project', exact: true })).toBeDisabled()
    await expect(
      dialog.locator(
        'input:enabled:not([readonly]), textarea:enabled:not([readonly]), select:enabled',
      ),
    ).toHaveCount(0)
  }
  await expectLocked()
  state.projects = [other]
  await page.clock.fastForward(6000)
  await page.evaluate(() => window.dispatchEvent(new Event('visibilitychange')))
  await expect(page).toHaveURL(url + '/memories')
  await expect(scope).toHaveValue('')
  await expect(dialog).toBeVisible()
  await expectLocked()
  await pending.fallback()
  await expect(dialog).toBeHidden()
  await expect(page).toHaveURL(url + '/graph?project=' + other.id)
  await expect(scope).toHaveValue(other.id)
  await expect(page.getByRole('heading', { name: 'Save elsewhere' })).toBeVisible()
  expect(state.creates).toHaveLength(1)
})
