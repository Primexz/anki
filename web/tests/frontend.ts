import { expect, type Page } from '@playwright/test'
import { createServer } from 'node:net'
import { once } from 'node:events'
import { preview } from 'vite'

export async function port() {
  const socket = createServer()
  socket.listen(0, '127.0.0.1')
  await once(socket, 'listening')
  const address = socket.address()
  socket.close()
  if (!address || typeof address === 'string') throw Error('Missing test port')
  return address.port
}
export async function frontend(proxy: string) {
  const n = await port()
  const server = await preview({
    configFile: false,
    preview: {
      host: '127.0.0.1',
      port: n,
      strictPort: true,
      // Exercise the new build under the same policy as the embedded Axum UI.
      headers: {
        'Content-Security-Policy':
          "default-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; object-src 'none'; base-uri 'none'; frame-ancestors 'none'",
      },
      proxy: { '/api': { target: proxy, changeOrigin: false } },
    },
  })
  return { url: 'http://127.0.0.1:' + n, close: () => server.httpServer.close() }
}
export async function expectNoOverflow(page: Page) {
  const overflow = await page
    .locator('html, main, .toolbar, .view, .record-list, .inspector, nav')
    .evaluateAll((elements) =>
      elements
        .filter((el) => el.scrollWidth > el.clientWidth)
        .map((el) => el.className || el.tagName),
    )
  expect(overflow).toEqual([])
}
