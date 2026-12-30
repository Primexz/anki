import { useState } from 'react'
import { useInfiniteQuery, useQuery, useQueryClient } from '@tanstack/react-query'
import { CheckCircle2, Merge, Undo2 } from 'lucide-react'
import {
  api,
  ApiError,
  fetchOverview,
  graphOverviewKey,
  memoryPath,
  params,
  scopeParams,
  titleCase,
  useAction,
  useIdempotentPost,
  when,
  type Entry,
  type Network,
} from './api'
import { Dialog, Loading, Problem } from './ui'
import { Picker, RevisionChanges, useMemory } from './Memory'
import { LoadMore, QueryError, scopeLabel, type BrowseProps } from './Browse'

export function useGraph(scope: string, { enabled = true, overview = false } = {}) {
  return useQuery({
    queryKey: overview ? graphOverviewKey : ['graph', scope],
    queryFn: (context) =>
      overview
        ? fetchOverview(context.signal)
        : api<Network>('/graph' + params({ ...scopeParams(scope), limit: 500 })),
    refetchInterval: overview ? false : 6000,
    staleTime: overview ? 30000 : 5000,
    enabled,
  })
}
type Candidate = { id: string; reason: string; other_id?: string }
export function Review({
  scope,
  select,
  merge,
}: BrowseProps & { merge: (id: string, other: string) => void }) {
  const graph = useGraph(scope)
  const [filter, setFilter] = useState('')
  const review = useInfiniteQuery({
    queryKey: ['review', scope, filter],
    gcTime: 0,
    initialPageParam: 0,
    queryFn: ({ pageParam }) =>
      api<{ candidates: Candidate[]; next_offset?: number }>(
        '/maintenance/review' +
          params({ ...scopeParams(scope), reason: filter, offset: pageParam, limit: 100 }),
      ),
    getNextPageParam: (page) => page.next_offset,
  })
  const candidates = review.data?.pages.flatMap((page) => page.candidates)
  const titles = new Map(graph.data?.nodes.map((node) => [node.id, node.title]))
  return (
    <section className="page review-page">
      <h1>Review</h1>
      <div className="review-toolbar">
        <p>
          Check duplicates, similar memories, contradictions, and memories that may need attention.
        </p>
        <select
          aria-label="Review reason"
          value={filter}
          onChange={(e) => setFilter(e.target.value)}
        >
          <option value="">All reasons</option>
          {['duplicate', 'similar', 'contradiction', 'orphan', 'stale'].map((r) => (
            <option key={r} value={r}>
              {titleCase(r)}
            </option>
          ))}
        </select>
      </div>
      {!review.isFetchNextPageError && <QueryError query={review} />}
      <QueryError query={graph} />
      {review.isLoading && <Loading />}
      {candidates && (
        <div className="record-list" aria-busy={review.isFetching}>
          <div className="record-count" role="status">
            <span>
              <b>{candidates.length}</b> {candidates.length === 1 ? 'suggestion' : 'suggestions'}
              {review.hasNextPage && ' loaded'}
            </span>
            <small>{scopeLabel(scope)}</small>
          </div>
          {candidates.length ? (
            <table className="review-table" aria-label="Review suggestions">
              <thead>
                <tr>
                  <th scope="col">Memories</th>
                  <th scope="col">Reason</th>
                  <th scope="col">
                    <span className="sr-only">Action</span>
                  </th>
                </tr>
              </thead>
              <tbody>
                {candidates.map(({ id, other_id, reason }, i) => (
                  <tr key={id + reason + other_id} className="review-row">
                    <th scope="row" id={'candidate-' + i}>
                      <button onClick={() => select(id)}>{titles.get(id) || id}</button>
                      {other_id && (
                        <button onClick={() => select(other_id)}>
                          {titles.get(other_id) || other_id}
                        </button>
                      )}
                    </th>
                    <td>{titleCase(reason)}</td>
                    <td>
                      {other_id && (
                        <button
                          title="Merge"
                          aria-label="Merge"
                          aria-describedby={'candidate-' + i}
                          onClick={() => merge(id, other_id)}
                        >
                          <Merge />
                          <span>Merge</span>
                        </button>
                      )}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          ) : (
            !review.error && (
              <div className="placeholder">
                <CheckCircle2 />
                {filter ? 'No suggestions for this reason.' : 'Nothing to review.'}
                {filter && <button onClick={() => setFilter('')}>Clear filter</button>}
              </div>
            )
          )}
          <LoadMore query={review} />
        </div>
      )}
    </section>
  )
}

type MergeProps = {
  target: string
  source?: string
  close: () => void
  select: (id: string) => void
}
type Receipt = { preview: false; id: string }
// Older activity can include per-memory merge events alongside the receipt.
const isReceipt = (id: string) =>
  /^mrg_[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(id)
type MergePreview = {
  preview: true
  preview_token: string
  affected_edges: number
  content: string
  target_revision: number
  source_revision: number
}
export function MergeDialog({ target, source, close, select }: MergeProps) {
  const [other, choose] = useState(source || '')
  const t = useMemory(target),
    s = useMemory(other)
  return (
    <Dialog wide title="Merge memories" close={close}>
      <div className="stack">
        <Problem error={t.error || s.error} />
        {t.data &&
          (!other ? (
            <>
              <p>
                Keep <strong>{t.data.title}</strong> and merge another memory from the same scope
                into it.
              </p>
              <Picker entry={t.data} choose={choose} />
            </>
          ) : s.data ? (
            <MergeForm
              target={t.data}
              source={s.data}
              done={() => {
                close()
                select(target)
              }}
            />
          ) : (
            <Loading />
          ))}
      </div>
    </Dialog>
  )
}
function MergeForm({ target, source, done }: { target: Entry; source: Entry; done: () => void }) {
  const [base, setBase] = useState({ target, source })
  const mergedText = () =>
    target.content === source.content ? target.content : target.content + '\n\n' + source.content
  const [content, set] = useState(mergedText)
  const client = useQueryClient()
  const submit = useIdempotentPost<Receipt | MergePreview>('/maintenance/merge')
  const stale =
    target.revision !== base.target.revision ||
    source.revision !== base.source.revision ||
    target.id !== base.target.id ||
    source.id !== base.source.id
  const [preview, show] = useState<MergePreview>()
  const [receipt, save] = useState<Receipt>()
  const action = useAction()
  const ready =
    preview &&
    !stale &&
    preview.target_revision === base.target.revision &&
    preview.source_revision === base.source.revision
  if (receipt)
    return (
      <>
        <p role="status">Merged into {target.title}.</p>
        <Problem error={action.error} />
        <footer>
          {isReceipt(receipt.id) && (
            <button
              disabled={action.isPending}
              onClick={() =>
                action.mutate(async () => {
                  await api('/maintenance/undo', 'POST', { id: receipt.id })
                  done()
                })
              }
            >
              <Undo2 />
              Undo merge
            </button>
          )}
          <button className="primary" onClick={done}>
            Done
          </button>
        </footer>
      </>
    )
  return (
    <>
      <p>
        Keep <strong>{base.target.title}</strong> and redirect <strong>{base.source.title}</strong>{' '}
        to it. Tags, references, and links will be combined.
      </p>
      <label>
        Merged content
        <textarea
          rows={10}
          value={content}
          onChange={(e) => {
            set(e.target.value)
            show(undefined)
          }}
          disabled={action.isPending}
        />
      </label>
      {stale && (
        <div className="stack">
          <p role="alert" className="error">
            A memory changed. Copy any draft edits you want to keep before reloading both memories.
          </p>
          <button
            disabled={action.isPending}
            onClick={() => {
              show(undefined)
              setBase({ source, target })
              set(mergedText())
              action.reset()
            }}
          >
            Reload and replace draft
          </button>
        </div>
      )}
      {ready && <p role="status">Preview ready · {preview.affected_edges} links affected</p>}
      <Problem error={action.error} />
      <footer>
        <button
          disabled={stale || action.isPending || !content.trim()}
          className="primary"
          onClick={() =>
            action.mutate(async () => {
              try {
                const result = await submit({
                  target: base.target.id,
                  source: base.source.id,
                  content,
                  preview: !ready,
                  ...(ready ? { preview_token: preview.preview_token } : {}),
                  target_revision: base.target.revision,
                  source_revision: base.source.revision,
                })
                if (ready && !result.preview && result.id) {
                  save(result)
                } else if (
                  !ready &&
                  result.preview &&
                  typeof result.preview_token === 'string' &&
                  result.preview_token &&
                  result.content === content &&
                  result.target_revision === base.target.revision &&
                  result.source_revision === base.source.revision
                ) {
                  show(result)
                } else {
                  throw new Error(
                    'The server returned an invalid merge response. Please check the server version.',
                  )
                }
              } catch (error) {
                if (error instanceof ApiError && error.status === 412) {
                  show(undefined)
                  await client.invalidateQueries({ queryKey: ['memory'] })
                  throw new Error(
                    'The memories or their links changed. Preview the merge again before confirming.',
                  )
                }
                throw error
              }
            })
          }
        >
          {ready ? 'Confirm merge' : 'Preview merge'}
        </button>
      </footer>
    </>
  )
}
type EventItem = {
  id: string
  resource_id: string
  operation: string
  created_at: string
  actor: string
  revision: number | null
  details?: {
    automatic?: boolean
    reason?: string
    target?: string
    source?: string
    source_revision?: number
    target_revision?: number
    relation?: string
  }
}
const actionNames: Record<string, string> = {
  'memories.create': 'Created memory',
  'memories.update': 'Updated memory',
  'memories.archive': 'Archived memory',
  'memories.restore': 'Restored memory',
  'memories.purge': 'Permanently deleted memory',
  'memories.supersession': 'Changed supersession status',
  'relations.create': 'Added link',
  'relations.delete': 'Removed link',
  'maintenance.merge': 'Merged memories',
  'maintenance.undo': 'Undid merge',
  'maintenance.finalize': 'Finalized merge',
  'projects.create': 'Created project',
  'projects.rename': 'Renamed project',
  'projects.delete': 'Deleted project',
}

type Change = { id: string; revision: number }
function ChangeDialog({
  id,
  revision,
  close,
  select,
}: Change & {
  close: () => void
  select: (id: string) => void
}) {
  // Look up the event's snapshots directly, even if the source now redirects.
  const snapshots = useQuery({
    queryKey: ['changes', id, revision],
    queryFn: () =>
      api<{ revisions: Entry[] }>(
        memoryPath(id) + '/revisions' + params({ before: revision + 1, limit: 2 }),
      ),
  })
  const [after, before] = snapshots.data?.revisions ?? []
  return (
    <Dialog wide title="Memory changes" close={close}>
      <div className="stack wrap-anywhere">
        <Problem error={snapshots.error} />
        {snapshots.isLoading && <Loading />}
        {snapshots.data &&
          (after?.revision === revision && before?.revision === revision - 1 ? (
            <>
              <h3>{after.title}</h3>
              <RevisionChanges before={before} after={after} />
            </>
          ) : (
            <p>These revisions are unavailable.</p>
          ))}
        <footer>
          <button
            onClick={() => {
              close()
              select(id)
            }}
          >
            Open current memory
          </button>
        </footer>
      </div>
    </Dialog>
  )
}
type Credentials = { credentials: { name: string; id: string; created_at: string }[] }
export function useCredentials() {
  return useQuery({
    queryKey: ['credentials'],
    queryFn: () => api<Credentials>('/admin/credentials'),
  })
}
export function Activity({ scope, select }: BrowseProps) {
  const events = useQuery({
    queryKey: ['activity', scope],
    queryFn: () =>
      api<{ events: EventItem[] }>('/activity' + params({ ...scopeParams(scope), limit: 100 })),
    refetchInterval: 10000,
  })
  const graph = useGraph(scope)
  const agents = useCredentials()
  const actor = (id: string) =>
    agents.data?.credentials.find((c) => 'agent:' + c.id === id)?.name ?? id
  const undo = useAction()
  const [automatic, setAutomatic] = useState(false)
  const [change, setChange] = useState<Change>()
  const recent = events.data?.events ?? []
  const visible = automatic ? recent.filter((e) => e.details?.automatic === true) : recent
  // An owner undo or purge can be outside the active filter.
  const closed = new Set(
    recent
      .filter((e) => ['maintenance.undo', 'maintenance.finalize'].includes(e.operation))
      .map((e) => e.resource_id),
  )
  const purged = new Set(
    recent.filter((e) => e.operation === 'memories.purge').map((e) => e.resource_id),
  )
  const titles = new Map(graph.data?.nodes.map((node) => [node.id, node.title]))
  function memory(id: string, revision?: number | null, role?: string) {
    const title = titles.get(id)
    return (
      <div className="event-memory">
        {role && <small>{role}</small>}
        {purged.has(id) ? (
          <p>{id} · Deleted</p>
        ) : (
          <>
            <button className="event-title" onClick={() => select(id)}>
              {title || id}
            </button>
            {role && title && <small>{id}</small>}
            {revision != null && <small>Revision {revision}</small>}
            {revision != null && revision > 1 && (
              <button
                className="text-button"
                aria-label={`View changes to ${title || id} in revision ${revision}`}
                onClick={() => setChange({ id, revision })}
              >
                View changes
              </button>
            )}
          </>
        )}
      </div>
    )
  }
  return (
    <section className="page activity-page">
      <h1>Activity</h1>
      <div className="activity-toolbar">
        <p>{scope ? 'Project and shared activity' : 'Shared activity'}</p>
        {(automatic || recent.some((e) => typeof e.details?.automatic === 'boolean')) && (
          <label className="inline">
            <input
              type="checkbox"
              checked={automatic}
              onChange={(e) => setAutomatic(e.target.checked)}
            />
            Automatic actions only
          </label>
        )}
      </div>
      <QueryError query={events} />
      <Problem error={undo.error} />
      {events.isLoading && <Loading />}
      {events.data && (
        <div className="record-list">
          <div className="record-count" role="status">
            <span>
              <b>{visible.length}</b> {automatic && 'of ' + recent.length + ' '}
              {(automatic ? recent : visible).length === 1 ? 'event' : 'events'}
            </span>
            <small>{recent.length === 100 ? 'Latest 100 in this scope' : 'Newest first'}</small>
          </div>
          {!visible.length && !events.error && (
            <div className="placeholder">
              {automatic ? 'No automatic actions in recent activity.' : 'No activity yet.'}
            </div>
          )}
          <ol className="activity-log">
            {visible.map(
              ({ id, resource_id, revision, operation, details, created_at, actor: actorId }) => {
                const { source, target, source_revision, target_revision, relation } = details ?? {}
                const receipt = isReceipt(resource_id)
                return (
                  <li key={id} className="event">
                    <div className="event-heading">
                      <div>
                        <strong>
                          {actionNames[operation] ?? titleCase(operation.replaceAll('.', ' · '))}
                          {relation && ' · ' + titleCase(relation)}
                        </strong>
                        {details?.automatic === true && <span className="tag">Automatic</span>}
                      </div>
                      <time dateTime={created_at}>{when(created_at)}</time>
                    </div>
                    {actorId === 'maintenance' && details?.reason && (
                      <p className="event-reason">Reason · {details.reason}</p>
                    )}
                    {source && target ? (
                      <>
                        {memory(source, source_revision, 'Source')}
                        {memory(target, target_revision, 'Target')}
                      </>
                    ) : resource_id.startsWith('mem_') ? (
                      memory(resource_id, revision)
                    ) : (
                      !receipt && <p>{resource_id}</p>
                    )}
                    <div className="event-footer">
                      <small id={'actor-' + id}>
                        {actorId === 'maintenance' ? 'Background maintenance' : actor(actorId)}{' '}
                        {receipt && '· ' + resource_id}
                      </small>
                      {operation === 'maintenance.merge' && receipt && !closed.has(resource_id) && (
                        <button
                          aria-describedby={'actor-' + id}
                          disabled={undo.isPending}
                          onClick={() => {
                            if (confirm('Undo this merge?'))
                              undo.mutate(() =>
                                api('/maintenance/undo', 'POST', { id: resource_id }),
                              )
                          }}
                        >
                          <Undo2 />
                          Undo merge
                        </button>
                      )}
                    </div>
                  </li>
                )
              },
            )}
          </ol>
        </div>
      )}
      {change && <ChangeDialog {...change} select={select} close={() => setChange(undefined)} />}
    </section>
  )
}
