import { expect, test, type Page } from '@playwright/test'
import { frontend } from './frontend'

const endpoint = '**/api/1.0/admin/updates'
const release = (latest_tag: string | null) => ({ installed_version: '1.9.9', latest_tag })
let server: Awaited<ReturnType<typeof frontend>>

test.beforeAll(async () => {
  server = await frontend('http://127.0.0.1:1')
})
test.afterAll(() => server.close())
test.beforeEach(async ({ context }) => {
  // Only serve local UI assets. API calls and the release tab need explicit mocks.
  await context.route('**/*', (route) => {
    const url = new URL(route.request().url())
    return url.origin === server.url && !url.pathname.startsWith('/api/')
      ? route.continue()
      : route.abort()
  })
  await context.route('**/api/1.0/projects', (route) => route.fulfill({ json: { projects: [] } }))
})

// Wait for the optional response before asserting that nothing was shown.
async function open(page: Page) {
  const checked = page.waitForResponse(endpoint)
  await page.goto(server.url + '/retrieval')
  await (await checked).finished()
  await page.getByLabel('Query', { exact: true }).fill('test')
}

test('only checks for updates after successful owner sign-in', async ({ page }) => {
  let signedIn = false
  const checks: { signedIn: boolean; method: string }[] = []
  const denied = {
    status: 401,
    json: { error: { code: 'unauthorized', message: 'Invalid token' } },
  }
  await page.route('**/api/1.0/projects', (route) =>
    route.fulfill(signedIn ? { json: { projects: [] } } : denied),
  )
  await page.route('**/api/1.0/session', (route) => {
    signedIn = route.request().postDataJSON().token === 'test-owner'
    return route.fulfill(signedIn ? { json: {} } : denied)
  })
  await page.route(endpoint, (route) => {
    checks.push({ signedIn, method: route.request().method() })
    return route.fulfill({ json: release('v2.0.0') })
  })
  await page.goto(server.url + '/retrieval')
  const token = page.getByLabel('Owner token', { exact: true })
  const signIn = page.getByRole('button', { name: 'Sign in', exact: true })
  await token.fill('incorrect')
  await signIn.click()
  await expect(page.getByRole('alert')).toHaveText('Invalid token')
  expect(checks).toEqual([])
  await token.fill('test-owner')
  await signIn.click()
  const dialog = page.getByRole('dialog', { name: 'Anki update available' })
  await expect(dialog).toContainText('v2.0.0')
  await dialog.getByRole('button', { name: 'Dismiss' }).click()
  await page.getByLabel('Query', { exact: true }).fill('signed in')
  expect(checks).toEqual([{ signedIn: true, method: 'GET' }])
})

test('show release notes and remember dismissal until a newer stable version', async ({ page }) => {
  let tag = 'v1.10.0'
  await page.route(endpoint, (route) => route.fulfill({ json: release(tag) }))
  const dialog = page.getByRole('dialog', { name: 'Anki update available' })
  await page.goto(server.url + '/retrieval')
  await expect(dialog).toContainText('v1.9.9')
  await expect(dialog).toContainText('v1.10.0')
  await expect(dialog.getByRole('button', { name: 'Dismiss' })).toBeFocused()
  await expect(dialog.getByRole('button', { name: /install/i })).toHaveCount(0)
  const link = dialog.getByRole('link', { name: 'View release notes' })
  const notes = 'https://github.com/Primexz/anki/releases/tag/v1.10.0'
  await expect(link).toHaveAttribute('href', notes)
  await expect(link).toHaveAttribute('rel', 'noopener noreferrer')
  await page.context().route(notes, (route) => route.fulfill({ body: 'Release notes' }))
  const popup = page.waitForEvent('popup')
  await link.click()
  const tab = await popup
  await expect(tab).toHaveURL(notes)
  await expect(tab.locator('body')).toHaveText('Release notes')
  await tab.close()
  await expect(dialog).toBeVisible()
  await dialog.getByRole('button', { name: 'Dismiss' }).click()
  await expect(dialog).toHaveCount(0)

  await open(page)
  await expect(dialog).toHaveCount(0)
  tag = 'v1.9.10'
  await open(page)
  await expect(dialog).toHaveCount(0)
  tag = 'v1.10.1'
  await page.reload()
  await expect(dialog).toContainText(tag)
  await page.keyboard.press('Escape')
  await expect(dialog).toHaveCount(0)
  await open(page)
  await expect(dialog).toHaveCount(0)
})

test('dismissing a newer release closes a stale notification in another tab', async ({
  page,
  context,
}) => {
  let tag = 'v1.10.0'
  await context.route(endpoint, (route) => route.fulfill({ json: release(tag) }))
  const url = server.url + '/retrieval'
  await page.goto(url)
  const stale = page.getByRole('dialog', { name: 'Anki update available' })
  await expect(stale).toContainText(tag)
  tag = 'v1.10.1'
  const newer = await context.newPage()
  await newer.goto(url)
  const current = newer.getByRole('dialog', { name: 'Anki update available' })
  await expect(current).toContainText(tag)
  await current.getByRole('button', { name: 'Dismiss' }).click()
  await expect(current).toHaveCount(0)
  await expect(stale).toHaveCount(0)
  await newer.close()
  await open(page)
  await expect(stale).toHaveCount(0)
})

test('equal, older, prerelease and malformed versions never interrupt the workspace', async ({
  page,
}) => {
  for (const json of [
    release('v1.9.9'),
    release('v1.8.20'),
    release('v2.0.0-rc.1'),
    release('v2.0.0/path'),
    release('v01.10.0'),
    release('2.0.0'),
    release(null),
    { installed_version: 'invalid', latest_tag: 'v2.0.0' },
    { installed_version: '1.9.9', latest_tag: 2 },
  ]) {
    await page.route(endpoint, (route) => route.fulfill({ json }), { times: 1 })
    await open(page)
    await expect(page.getByRole('dialog')).toHaveCount(0)
  }
})

test('unavailable checks leave the owner signed in without an error', async ({ page }) => {
  for (const response of [
    { status: 401, json: { error: { code: 'unauthorized', message: 'Unauthorized' } } },
    { status: 503, json: release('v2.0.0') },
    { status: 200, body: 'not JSON' },
  ]) {
    await page.route(endpoint, (route) => route.fulfill(response), { times: 1 })
    await open(page)
    await expect(page.getByRole('alert')).toHaveCount(0)
    await expect(page.getByRole('dialog')).toHaveCount(0)
  }
  await page.route(endpoint, (route) => route.abort())
  const failed = page.waitForEvent('requestfailed', (r) => r.url().endsWith('/admin/updates'))
  await page.reload()
  await failed
  await page.getByLabel('Query', { exact: true }).fill('still signed in')
  await expect(page.getByRole('alert')).toHaveCount(0)
  await expect(page.getByRole('dialog')).toHaveCount(0)
})

async function openWithPendingUpdate(page: Page, path = '/retrieval') {
  let checks = 0
  let respond!: () => void
  const ready = new Promise<void>((resolve) => (respond = resolve))
  await page.route(endpoint, async (route) => {
    checks++
    await ready
    await route.fulfill({ json: release('v2.0.0') })
  })
  const started = page.waitForRequest(endpoint)
  await page.goto(server.url + path)
  await started
  return {
    get checks() {
      return checks
    },
    async respond() {
      const checked = page.waitForResponse(endpoint)
      respond()
      await (await checked).finished()
    },
  }
}

test('a late update waits for the editor and does not check again on navigation', async ({
  page,
}) => {
  await page.route('**/api/1.0/memories?*', (route) => route.fulfill({ json: { memories: [] } }))
  const pending = await openWithPendingUpdate(page)
  await page.getByRole('button', { name: 'New memory' }).click()
  const editor = page.getByRole('dialog', { name: 'New memory' })
  const update = page.getByRole('dialog', { name: 'Anki update available' })
  const title = editor.getByLabel('Title', { exact: true })
  await expect(title).toBeFocused()
  await title.fill('Draft')
  await pending.respond()
  await expect(title).toBeFocused()
  await editor.getByLabel('Content', { exact: true }).fill('Still editing')
  await expect(update).toHaveCount(0)

  // Declining the native discard prompt must keep the draft and the update queued.
  for (const discard of [false, true]) {
    const prompt = page.waitForEvent('dialog').then(async (dialog) => {
      if (discard) await dialog.accept()
      else await dialog.dismiss()
      return dialog.type()
    })
    await editor.getByRole('button', { name: 'Cancel' }).click()
    expect(await prompt).toBe('confirm')
    if (!discard) {
      await expect(title).toHaveValue('Draft')
      await expect(update).toHaveCount(0)
    }
  }
  await expect(editor).toHaveCount(0)
  await expect(update).toContainText('v2.0.0')
  await update.getByRole('button', { name: 'Close dialog' }).click()
  await page.getByRole('link', { name: 'Archive' }).click()
  await expect(page).toHaveURL(server.url + '/archive')
  await expect(page.getByText('No archived memories in this scope.')).toBeVisible()
  await page.getByRole('link', { name: 'Retrieval' }).click()
  await page.getByLabel('Query', { exact: true }).fill('still usable')
  await expect(page.getByRole('dialog')).toHaveCount(0)
  expect(pending.checks).toBe(1)
})

test('a late update appears after the project rename dialog unmounts', async ({ page }) => {
  const project = { id: 'prj_tools', name: 'Tools' }
  await page.route('**/api/1.0/projects', (route) =>
    route.fulfill({ json: { projects: [project] } }),
  )
  await page.route('**/api/1.0/projects/prj_tools', (route) => {
    project.name = route.request().postDataJSON().name
    return route.fulfill({ json: project })
  })
  const pending = await openWithPendingUpdate(page, '/retrieval?project=' + project.id)
  await page.getByRole('button', { name: 'Project actions' }).click()
  await page.getByRole('menuitem', { name: 'Rename project' }).click()
  const name = page.getByRole('textbox', { name: 'Project name' })
  await expect(name).toBeFocused()
  await pending.respond()
  await name.fill('Release tools')
  const update = page.getByRole('dialog', { name: 'Anki update available' })
  await expect(update).toHaveCount(0)
  await page.getByRole('button', { name: 'Rename project' }).click()
  await expect(update).toContainText('v2.0.0')
  await update.getByRole('button', { name: 'Dismiss' }).click()
  await expect(page.getByLabel('Project scope').locator('option:checked')).toHaveText(
    'Release tools',
  )
  expect(pending.checks).toBe(1)
})

test('notification fits on a phone and closes when browser storage is blocked', async ({
  page,
}) => {
  await page.setViewportSize({ width: 360, height: 740 })
  await page.addInitScript(() => {
    Object.defineProperty(window, 'localStorage', {
      get() {
        throw new DOMException('Storage blocked', 'SecurityError')
      },
    })
  })
  await page.route(endpoint, (route) => route.fulfill({ json: release('v2.0.0') }))
  await page.goto(server.url + '/retrieval')
  const dialog = page.getByRole('dialog')
  await expect(dialog).toBeVisible()
  expect(await dialog.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(true)
  await dialog.getByRole('button', { name: 'Dismiss' }).click()
  await page.getByLabel('Query', { exact: true }).fill('still usable')
})
