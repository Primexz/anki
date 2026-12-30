import { useRef } from 'react'
import { useMutation, useQueryClient } from '@tanstack/react-query'
export const kinds = [
  'fact',
  'decision',
  'preference',
  'procedure',
  'lesson',
  'note',
  'constraint',
] as const
export type Kind = (typeof kinds)[number]
export const relations = [
  'related_to',
  'depends_on',
  'references',
  'supersedes',
  'contradicts',
  'derived_from',
]
export type Project = { id: string; name: string }
export type Reference = {
  path: string
  symbol?: string
  branch?: string
  commit?: string
  hash?: string
}
export type Entry = {
  id: string
  title: string
  summary: string
  content: string
  kind: Kind
  project_id: string | null
  tags: string[]
  references: Reference[]
  importance: 'normal' | 'high' | 'pinned'
  status: 'active' | 'archived' | 'superseded'
  revision: number
  created_by: string
  updated_by: string
  created_at: string
  updated_at: string
}
export type Link = { source: string; target: string; relation: string }
export type Vertex = Pick<Entry, 'id' | 'title' | 'kind' | 'project_id'> & Partial<Entry>
export type Network = { nodes: Vertex[]; edges: Link[] }
export type Hit = Pick<Entry, 'id' | 'title' | 'revision'> & {
  score?: number
  snippet: string
  explanation?: unknown
}
export type Search = {
  results: Hit[]
  budget: { requested: number; used: number; estimated: boolean }
  has_more: boolean
  truncated: boolean
}
export type Page = { memories: Entry[]; next_cursor?: string }
export type MaintenanceStatus = {
  enabled: boolean
  paused: boolean
  state: 'disabled' | 'idle' | 'running' | 'paused' | 'unavailable' | 'rate_limited'
  provider_host: string | null
  model: string | null
  context_window: number
  pending: number
  oldest_pending_at: string | null
  next_run_at: string | null
  last_success_at: string | null
  links_created: number
  updated: number
  merged: number
  archived: number
  requests_today: number
  daily_requests: number
  input_tokens: number
  output_tokens: number
  average_context_tokens: number
  peak_context_tokens: number
  last_error: string | null
  last_error_detail?: string | null
}
export const endpoint = '/api/1.0'
export class ApiError extends Error {
  constructor(
    public status: number,
    message: string,
    public code?: string,
  ) {
    super(message)
  }
}
export async function api<T = unknown>(
  path: string,
  method = 'GET',
  body?: unknown,
  revision?: number,
  key?: string,
): Promise<T> {
  const headers: Record<string, string> = {}
  if (body !== undefined) headers['Content-Type'] = 'application/json'
  if (revision !== undefined) headers['If-Match'] = '"' + revision + '"'
  if (method === 'POST' && ['/memories', '/maintenance/merge', '/projects'].includes(path))
    headers['Idempotency-Key'] = key ?? crypto.randomUUID()
  return request<T>(path, { method, headers, body: JSON.stringify(body) })
}
async function request<T>(path: string, init: RequestInit): Promise<T> {
  const res = await fetch(endpoint + path, {
    ...init,
    cache: 'no-store',
    credentials: 'same-origin',
  })
  const signingIn = path === '/session' && init.method === 'POST'
  if (res.status === 401 && !signingIn) window.dispatchEvent(new Event('sessionexpired'))
  const raw = await res.text()
  let data
  try {
    data = raw ? JSON.parse(raw) : null
  } catch {
    throw new ApiError(res.status, 'The server returned an invalid response.')
  }
  if (!res.ok) {
    throw new ApiError(
      res.status,
      data?.error?.message || data?.message || res.statusText,
      data?.error?.code,
    )
  }
  return data
}
export const graphOverviewKey = ['graph-overview'] as const
type OverviewPage = Network & { next_cursor?: string | null }
export async function fetchOverview(signal: AbortSignal): Promise<Network> {
  const nodes = new Map<string, Vertex>()
  const edges: Link[] = []
  const cursors = new Set<string>()
  let path = '/graph/overview'
  while (true) {
    const page = await request<OverviewPage>(path, { signal })
    if (!Array.isArray(page?.nodes) || !Array.isArray(page.edges))
      throw new Error('Invalid graph overview page.')
    for (const node of page.nodes) nodes.set(node.id, node)
    // The server pages in strict (source, target, relation) order, so each link is unique.
    for (const edge of page.edges) edges.push(edge)
    const cursor = page.next_cursor
    if (cursor == null) break
    if (typeof cursor !== 'string' || !cursor || cursors.has(cursor))
      throw new Error('Invalid graph overview cursor.')
    cursors.add(cursor)
    path = '/graph/overview' + params({ cursor })
  }
  // Edges can arrive before either endpoint, even on a page with no nodes.
  return {
    nodes: [...nodes.values()],
    edges: edges.filter(({ source, target }) => nodes.has(source) && nodes.has(target)),
  }
}
export const scopeParams = (scope: string) =>
  scope === '*' ? { all_projects: true } : scope ? { project: scope } : {}
export function params(values: Record<string, unknown>) {
  const search = new URLSearchParams()
  for (const [k, v] of Object.entries(values)) if (v !== '' && v != null) search.set(k, String(v))
  return '?' + search
}
export const memoryPath = (id: string) => '/memories/' + encodeURIComponent(id)
export function useAction() {
  const client = useQueryClient()
  return useMutation({
    mutationFn: (execute: () => Promise<unknown>) => execute(),
    onSuccess: () => {
      // Invalidation alone can reuse an initial overview fetch that predates the edit.
      void client.cancelQueries({ queryKey: graphOverviewKey, exact: true })
      void client.invalidateQueries()
    },
  })
}
export const when = (date: string) => {
  const d = new Date(date)
  return isNaN(d.getTime())
    ? date
    : d.toLocaleString(undefined, { dateStyle: 'medium', timeStyle: 'short' })
}
export const titleCase = (s: string) => s.charAt(0).toUpperCase() + s.slice(1).replaceAll('_', ' ')

// A draft owns its retry keys. A new draft with identical text is a new intent.
export function useIdempotentPost<T>(path: string) {
  const last = useRef<{ payload: string; key: string } | null>(null)
  return (body: unknown) => {
    const payload = JSON.stringify(body)
    if (last.current?.payload !== payload) last.current = { payload, key: crypto.randomUUID() }
    return api<T>(path, 'POST', body, undefined, last.current.key)
  }
}
