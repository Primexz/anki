import { useEffect, useImperativeHandle, useLayoutEffect, useRef, useState, type Ref } from 'react'
import { useInfiniteQuery, useQuery, useQueryClient } from '@tanstack/react-query'
import { lazy, Suspense } from 'react'
import {
  Archive,
  ArchiveRestore,
  ArrowDownLeft,
  ArrowUpRight,
  Copy,
  Eye,
  FileCode2,
  History,
  Link2,
  Merge,
  Pencil,
  Plus,
  Trash2,
  Unlink,
  X,
} from 'lucide-react'
import {
  api,
  ApiError,
  memoryPath,
  params,
  relations,
  scopeParams,
  titleCase,
  useAction,
  useIdempotentPost,
  when,
  type Entry,
  type Link,
  type Network,
  type Page,
  type Project,
  type Reference,
  type Search,
} from './api'
import { Dialog, KindLabel, KindOptions, Loading, Problem, ProjectOptions, useDebounce } from './ui'
import './memory.css'

const MarkdownContent = lazy(() => import('./Body'))
function Body({ text }: { text: string }) {
  return (
    <Suspense fallback={<Loading />}>
      <MarkdownContent text={text} />
    </Suspense>
  )
}
type EditorProps = {
  ref: Ref<() => boolean>
  entry?: Entry
  scope: string
  projects: Project[]
  close: () => void
  saved: (entry: Entry) => void
}
export function Editor({ ref, entry, scope, projects, close, saved }: EditorProps) {
  const [preview, setPreview] = useState(false)
  const [content, setContent] = useState(entry?.content ?? '')
  const [refs, setRefs] = useState<Reference[]>(entry?.references ?? [])
  const save = useAction()
  const create = useIdempotentPost<Entry>('/memories')
  const client = useQueryClient()
  const [originalDeleted, setOriginalDeleted] = useState(false)
  const [destinationChosen, setDestinationChosen] = useState(false)
  const [project, setProject] = useState(
    entry ? (entry.project_id ?? '') : scope === '*' ? '' : scope,
  )
  // An entry can arrive ahead of the project list. Keep its original ID usable until
  // we observe it in the list or the server rejects that destination.
  const [unlisted, setUnlisted] = useState(() =>
    entry?.project_id && !projects.some((p) => p.id === entry.project_id) ? entry.project_id : null,
  )
  useLayoutEffect(() => {
    if (unlisted && projects.some((p) => p.id === unlisted)) setUnlisted(null)
  }, [projects, unlisted])
  const listed = projects.some((p) => p.id === project)
  const missingProject = !!project && !listed && project !== unlisted
  const chooseDestination = originalDeleted && !destinationChosen
  // A project refresh can normalize the route while a save is in flight.
  const onSaved = useRef(saved)
  useLayoutEffect(() => {
    onSaved.current = saved
  }, [saved])
  const dirty = useRef(false)
  const saving = useRef(false)
  function canDismiss() {
    return !saving.current && (!dirty.current || confirm('Discard unsaved changes?'))
  }
  useImperativeHandle(ref, () => canDismiss)
  function dismiss() {
    if (canDismiss()) close()
  }
  return (
    <Dialog wide title={entry ? 'Edit memory' : 'New memory'} close={dismiss} busy={save.isPending}>
      <form
        className="stack memory-editor"
        onChange={() => (dirty.current = true)}
        onSubmit={(e) => {
          e.preventDefault()
          if (saving.current || missingProject || chooseDestination) return
          const fields = Object.fromEntries(new FormData(e.currentTarget)) as Record<string, string>
          const body = {
            ...fields,
            project_id: project || null,
            content,
            tags: fields.tags
              .split(',')
              .map((t) => t.trim())
              .filter(Boolean),
            references: refs.map((r) =>
              Object.fromEntries(Object.entries(r).filter(([, v]) => v?.trim())),
            ),
          }
          saving.current = true
          save.mutate(
            async () => {
              if (!entry || originalDeleted) {
                const item = await create(body)
                onSaved.current(item)
                return
              }
              const path = memoryPath(entry.id)
              let item: Entry
              try {
                item = await api<Entry>(path, 'PATCH', body, entry.revision)
              } catch (error) {
                if (!(error instanceof ApiError && error.status === 404)) throw error
                if (project === unlisted) setUnlisted(null)
                // PATCH can also fail because its destination disappeared. Bypass the
                // inspector cache and confirm the original is gone before offering a copy.
                try {
                  await api<Entry>(path)
                } catch (lookup) {
                  if (!(lookup instanceof ApiError && lookup.status === 404)) throw lookup
                  setOriginalDeleted(true)
                  dirty.current = true
                  return
                }
                void client.invalidateQueries({ queryKey: ['projects'] })
                throw error
              }
              onSaved.current(item)
            },
            {
              onSettled: () => {
                saving.current = false
              },
            },
          )
        }}
      >
        <fieldset className="contents" disabled={save.isPending}>
          <label>
            Title
            <input
              data-focus
              required
              name="title"
              maxLength={256}
              placeholder="What should Anki remember?"
              defaultValue={entry?.title}
            />
          </label>
          <div className="columns">
            <label>
              Kind
              <select name="kind" defaultValue={entry?.kind ?? 'note'}>
                <KindOptions />
              </select>
            </label>
            <label>
              Importance
              <select name="importance" defaultValue={entry?.importance ?? 'normal'}>
                <option value="normal">Normal</option>
                <option value="high">High</option>
                <option value="pinned">Pinned</option>
              </select>
            </label>
            <label>
              Project
              <select
                name="project_id"
                value={chooseDestination ? '?' : project}
                aria-invalid={missingProject || chooseDestination}
                aria-describedby={
                  missingProject || originalDeleted ? 'draft-destination' : undefined
                }
                onChange={(e) => {
                  setDestinationChosen(true)
                  setProject(e.target.value)
                }}
              >
                {chooseDestination && (
                  <option value="?" disabled>
                    Choose a destination
                  </option>
                )}
                <ProjectOptions projects={projects} />
                {unlisted && !listed && project === unlisted && (
                  <option value={unlisted}>Current project ({unlisted})</option>
                )}
                {missingProject && (
                  <option value={project} disabled>
                    Project unavailable
                  </option>
                )}
              </select>
            </label>
          </div>
          {(missingProject || originalDeleted) && (
            <p role="alert" className="error" id="draft-destination">
              {originalDeleted
                ? 'The original memory was deleted. Choose a destination and save this draft as a new memory.'
                : 'The selected project no longer exists. Choose another project or Shared to save this draft.'}
            </p>
          )}
          <label>
            Summary
            <input
              name="summary"
              placeholder="Optional one-line description"
              maxLength={2048}
              defaultValue={entry?.summary}
            />
          </label>
          <div>
            <div className="between mb-1">
              {preview ? <span>Content</span> : <label htmlFor="content">Content</label>}
              <button className="text-button" type="button" onClick={() => setPreview(!preview)}>
                {preview ? <Pencil /> : <Eye />}
                {preview ? 'Write' : 'Preview'}
              </button>
            </div>
            {preview ? (
              <div className="preview" aria-label="Content preview" role="region" tabIndex={0}>
                <Body text={content || 'Nothing to preview.'} />
              </div>
            ) : (
              <textarea
                id="content"
                rows={6}
                required
                value={content}
                placeholder="Write in Markdown…"
                onChange={(e) => setContent(e.target.value)}
              />
            )}
          </div>
          <label>
            Tags
            <input
              name="tags"
              placeholder="Separate with commas"
              defaultValue={entry?.tags.join(', ')}
            />
          </label>
          <div className="between reference-heading">
            <h3>Code references</h3>
            <button
              className="text-button"
              type="button"
              onClick={() => {
                setRefs([...refs, { path: '' }])
                dirty.current = true
              }}
            >
              <Plus />
              Add reference
            </button>
          </div>
          {refs.map((r, i) => (
            <div
              className="reference"
              role="group"
              aria-label={'Code reference ' + (i + 1)}
              key={i}
            >
              {(['path', 'symbol', 'branch', 'commit', 'hash'] as const).map((field) => (
                <label key={field}>
                  {titleCase(field)}
                  <input
                    required={field === 'path'}
                    value={r[field] ?? ''}
                    onChange={(e) =>
                      setRefs(refs.map((v, j) => (j === i ? { ...v, [field]: e.target.value } : v)))
                    }
                  />
                </label>
              ))}
              <button
                className="icon"
                type="button"
                title="Remove reference"
                aria-label="Remove reference"
                onClick={() => {
                  dirty.current = true
                  setRefs(refs.filter((_, j) => i !== j))
                }}
              >
                <Trash2 />
              </button>
            </div>
          ))}
          <Problem error={save.error} />
          <footer>
            <button type="button" onClick={dismiss}>
              Cancel
            </button>
            <button
              className="primary"
              disabled={save.isPending || missingProject || chooseDestination || !content.trim()}
            >
              {originalDeleted ? 'Save as new memory' : entry ? 'Save changes' : 'Create memory'}
            </button>
          </footer>
        </fieldset>
      </form>
    </Dialog>
  )
}
const revisionFields = [
  'title',
  'summary',
  'content',
  'kind',
  'project_id',
  'importance',
  'tags',
  'references',
  'status',
] as const

export function RevisionChanges({ before, after }: { before: Entry; after: Entry }) {
  const changes = revisionFields.filter(
    (key) => JSON.stringify(before[key]) !== JSON.stringify(after[key]),
  )
  if (!changes.length) return <p>No memory fields changed.</p>
  return (
    <div className="stack">
      {changes.map((key) => (
        <div key={key}>
          <strong>{key === 'project_id' ? 'Project' : titleCase(key)}</strong>
          <dl className="revision-diff">
            {[before, after].map((snapshot) => {
              const value = snapshot[key]
              return (
                <div key={snapshot.revision}>
                  <dt>Revision {snapshot.revision}</dt>
                  <dd>
                    {value === null
                      ? 'Shared'
                      : Array.isArray(value)
                        ? value
                            .map((v) => (typeof v === 'string' ? v : JSON.stringify(v)))
                            .join('\n') || 'None'
                        : value || 'Empty'}
                  </dd>
                </div>
              )
            })}
          </dl>
        </div>
      ))}
    </div>
  )
}

function RevisionDialog({
  entry,
  projects,
  close,
}: {
  entry: Entry
  projects: Project[]
  close: () => void
}) {
  const [base] = useState(() => ({ id: entry.id, revision: entry.revision }))
  const [compare, setCompare] = useState<number>()
  const client = useQueryClient()
  const path = memoryPath(base.id)
  const revisions = useInfiniteQuery({
    queryKey: ['revisions', base.id],
    initialPageParam: 0,
    queryFn: ({ pageParam }) =>
      api<{ revisions: Entry[] }>(
        path + '/revisions' + params({ before: pageParam || undefined, limit: 50 }),
      ),
    getNextPageParam: ({ revisions }) =>
      revisions.length === 50 && revisions.at(-1)!.revision > 1
        ? revisions.at(-1)!.revision
        : undefined,
  })
  const restore = useAction()
  const [target, setTarget] = useState<number>()
  const missingProject =
    restore.error instanceof ApiError &&
    restore.error.status === 409 &&
    restore.error.code === 'restore_project_missing'
  const stale =
    entry.id !== base.id ||
    entry.revision !== base.revision ||
    revisions.data?.pages[0]?.revisions.some((v) => v.revision > base.revision) ||
    (!missingProject &&
      restore.error instanceof ApiError &&
      [409, 412].includes(restore.error.status))
  useEffect(() => {
    if (stale) void client.invalidateQueries({ queryKey: ['memory', base.id] })
  }, [stale, client, base.id])
  function restoreRevision(revision: number, keepCurrent = false) {
    if (stale || restore.isPending) return
    setTarget(revision)
    restore.mutate(async () => {
      await api(
        path + '/restore',
        'POST',
        keepCurrent ? { revision, keep_current_project: true } : { revision },
        base.revision,
      )
      close()
    })
  }
  const currentScope = entry.project_id
    ? 'project “' +
      (projects.find((p) => p.id === entry.project_id)?.name ?? entry.project_id) +
      '”'
    : 'Shared'
  return (
    <Dialog title="Revision history" close={close} busy={restore.isPending}>
      <div className="stack revision-history">
        {stale ? (
          <p className="error" role="alert">
            This memory changed. Close and reopen revision history to review the latest version.
          </p>
        ) : (
          <Problem error={revisions.error || (missingProject ? null : restore.error)} />
        )}
        {revisions.isLoading ? (
          <Loading />
        ) : (
          revisions.data?.pages
            .flatMap((page) => page.revisions)
            .map((v) => (
              <details key={v.revision}>
                <summary>
                  Revision {v.revision}
                  {v.revision === base.revision ? ' (current)' : ''}
                  <small>{when(v.updated_at)}</small>
                </summary>
                <div className="stack py-3">
                  <strong>{v.title}</strong>
                  <KindLabel kind={v.kind} />
                  {v.summary && <p>{v.summary}</p>}
                  <Body text={v.content} />
                  <p className="muted">
                    {[...v.tags, v.status, v.updated_by].filter(Boolean).join(' · ')}
                  </p>
                  {!stale && base.revision !== v.revision && (
                    <>
                      <button
                        aria-expanded={compare === v.revision}
                        onClick={() => setCompare(compare === v.revision ? undefined : v.revision)}
                      >
                        Compare with current revision
                      </button>
                      {compare === v.revision && <RevisionChanges before={v} after={entry} />}
                    </>
                  )}
                  {base.revision !== v.revision && entry.status !== 'superseded' && (
                    <button
                      disabled={stale || restore.isPending}
                      onClick={() => restoreRevision(v.revision)}
                    >
                      Restore revision {v.revision}
                    </button>
                  )}
                </div>
              </details>
            ))
        )}
        {revisions.hasNextPage && (
          <button disabled={revisions.isFetching} onClick={() => void revisions.fetchNextPage()}>
            Older revisions
          </button>
        )}
      </div>
      {missingProject && !stale && target !== undefined && (
        <Dialog title="Restore in current scope?" close={() => restore.reset()}>
          <div className="stack">
            <p>
              The original project no longer exists. Restore revision {target} and keep this memory
              in its current scope, <strong>{currentScope}</strong>?
            </p>
            <footer>
              <button data-focus onClick={() => restore.reset()}>
                Cancel
              </button>
              <button className="primary" onClick={() => restoreRevision(target, true)}>
                Restore in current scope
              </button>
            </footer>
          </div>
        </Dialog>
      )}
    </Dialog>
  )
}
export function Picker({
  entry,
  choose,
  project = entry.project_id ?? '',
}: {
  entry: Entry
  project?: string
  choose: (id: string) => void
}) {
  const [term, set] = useState('')
  const query = useDebounce(term.trim())
  const scope = scopeParams(project)
  const targets = useQuery({
    queryKey: ['picker', entry.id, project, query],
    queryFn: async () =>
      query
        ? (await api<Search>('/search', 'POST', { ...scope, query, limit: 30 })).results
        : (await api<Page>('/memories' + params({ ...scope, status: 'active', limit: 30 })))
            .memories,
  })
  const items = targets.data?.filter((t) => t.id !== entry.id)
  return (
    <>
      <input
        data-focus
        aria-label="Find memory"
        placeholder="Find another memory…"
        value={term}
        onChange={(e) => set(e.target.value)}
      />
      <Problem error={targets.error} />
      <div className="rows max-h-72 overflow-auto">
        {targets.isLoading && <Loading />}
        {items?.map((item) => (
          <button type="button" key={item.id} onClick={() => choose(item.id)}>
            {item.title}
            <ArrowUpRight />
          </button>
        ))}
        {!items?.length && !targets.isLoading && <p>No other memories found.</p>}
      </div>
    </>
  )
}
async function changeLink(method: 'POST' | 'DELETE', link: Link, entry: Entry) {
  if (link.relation !== 'supersedes') return api('/relations', method, link)
  const out = link.source === entry.id
  const other = await api<Entry>(memoryPath(out ? link.target : link.source))
  if (other.project_id !== entry.project_id)
    throw Error('Supersession requires two memories in the same project or two shared memories.')
  return api('/relations', method, {
    ...link,
    source_revision: out ? entry.revision : other.revision,
    target_revision: out ? other.revision : entry.revision,
  })
}
function LinkDialog({ entry, scope, close }: { entry: Entry; scope: string; close: () => void }) {
  const [relation, setRelation] = useState(relations[0])
  const action = useAction()
  return (
    <Dialog title="Link memory" close={close}>
      <div className="stack link-dialog">
        <strong>{entry.title}</strong>
        <select
          aria-label="Relation"
          value={relation}
          onChange={(e) => setRelation(e.target.value)}
        >
          {relations.map((r) => (
            <option key={r} value={r}>
              {titleCase(r)}
            </option>
          ))}
        </select>
        <Problem error={action.error} />
        <Picker
          entry={entry}
          project={relation === 'supersedes' ? (entry.project_id ?? '') : scope}
          choose={(target) => {
            if (!action.isPending)
              action.mutate(async () => {
                await changeLink('POST', { source: entry.id, target, relation }, entry)
                close()
              })
          }}
        />
      </div>
    </Dialog>
  )
}
export function useMemory(id: string) {
  return useQuery({
    queryKey: ['memory', id],
    queryFn: () => api<Entry>(memoryPath(id)),
    enabled: !!id,
    refetchInterval: 10000,
  })
}

function ReferenceField({ field, value }: { field: keyof Reference; value?: string }) {
  if (!value) return null
  const short =
    (field === 'commit' || field === 'hash') &&
    value.match(/^((?:sha256:)?[a-f0-9]{12})[a-f0-9]+$/i)
  return (
    <div>
      {titleCase(field)}
      {short ? (
        <details>
          <summary title={value}>
            <span className="sr-only">Full {field} </span>
            <code>{short[1]}…</code>
          </summary>
          <code>{value}</code>
        </details>
      ) : (
        <code>{value}</code>
      )}
    </div>
  )
}

function VerifyCommand({ id }: { id: string }) {
  const [message, setMessage] = useState('')
  if (!/^mem_[a-zA-Z0-9_-]+$/.test(id)) return null
  const command = 'anki-client verify ' + id
  async function copy() {
    try {
      await navigator.clipboard.writeText(command)
      setMessage('Command copied.')
    } catch {
      setMessage('Clipboard unavailable. Select and copy the command manually.')
    }
  }
  return (
    <div className="verify-command">
      <div className="between">
        <small>Run in your local repository</small>
        <button
          className="icon"
          title="Copy verification command"
          aria-label="Copy verification command"
          onClick={copy}
        >
          <Copy />
        </button>
      </div>
      <code>{command}</code>
      <small role="status">{message}</small>
    </div>
  )
}

type InspectorProps = {
  id: string
  scope: string
  projects: Project[]
  select: (id: string) => void
  edit: (entry: Entry) => void
  merge: (entry: Entry) => void
}
export function Inspector({ id, scope, projects, select, edit, merge }: InspectorProps) {
  const memory = useMemory(id)
  const entry = memory.data
  useEffect(() => {
    if (entry && entry.id !== id) select(entry.id)
  }, [entry, id, select])
  const graph = useQuery({
    queryKey: ['neighbors', id, scope],
    queryFn: () => api<Network>('/graph' + params({ root: id, ...scopeParams(scope), limit: 200 })),
    enabled: !!entry,
    refetchInterval: 10000,
  })
  const action = useAction()
  const [dialog, set] = useState('')
  const close = () => set('')
  const heading = useRef<HTMLButtonElement>(null)
  const links = graph.data?.edges.filter((e) => e.source === id || e.target === id)
  useEffect(() => {
    heading.current?.focus({ preventScroll: true })
  }, [])
  return (
    <aside
      aria-label="Memory details"
      className="inspector"
      onKeyDown={(e) => {
        if (e.key === 'Escape' && !dialog) select('')
      }}
    >
      <header className="between">
        {entry ? <KindLabel kind={entry.kind} /> : <span>Memory</span>}
        {entry && entry.status !== 'active' && <strong>{titleCase(entry.status)}</strong>}
        <button ref={heading} aria-label="Close memory" className="icon" onClick={() => select('')}>
          <X />
        </button>
      </header>
      <Problem error={memory.error} />
      {memory.isLoading && <Loading />}
      {entry && (
        <div className="stack memory-detail">
          <div>
            <h2>{entry.title}</h2>
            <p className="memory-meta">
              {projects.find((p) => p.id === entry.project_id)?.name ??
                entry.project_id ??
                'Shared'}{' '}
              · Revision {entry.revision} · {titleCase(entry.importance)}
            </p>
          </div>
          <div className="memory-actions">
            {entry.status === 'active' && (
              <button onClick={() => edit(entry)}>
                <Pencil />
                Edit
              </button>
            )}
            <button title="Revision history" onClick={() => set('history')}>
              <History />
              History
            </button>
            {entry.status === 'archived' && (
              <button
                className="memory-delete square"
                title="Delete permanently"
                onClick={() => {
                  if (confirm('Permanently delete this memory and its revision history?'))
                    action.mutate(async () => {
                      await api(memoryPath(id), 'DELETE', {}, entry.revision)
                      select('')
                    })
                }}
              >
                <Trash2 />
              </button>
            )}
            {entry.status !== 'superseded' && (
              <button
                className={entry.status === 'active' ? 'square' : undefined}
                disabled={action.isPending}
                title={entry.status === 'active' ? 'Archive memory' : 'Restore memory'}
                onClick={() =>
                  action.mutate(async () => {
                    await api(
                      memoryPath(id) + (entry.status === 'active' ? '/archive' : '/restore'),
                      'POST',
                      {},
                      entry.revision,
                    )
                    select('')
                  })
                }
              >
                {entry.status === 'active' ? (
                  <Archive />
                ) : (
                  <>
                    <ArchiveRestore />
                    Restore
                  </>
                )}
              </button>
            )}
            {entry.status === 'active' && (
              <button className="square" title="Merge memories" onClick={() => merge(entry)}>
                <Merge />
              </button>
            )}
          </div>
          <Problem error={action.error} />
          {entry.summary && <p className="memory-summary">{entry.summary}</p>}
          <Body text={entry.content} />
          {!!entry.tags.length && (
            <div className="flex flex-wrap gap-1">
              {entry.tags.map((t) => (
                <span className="tag" key={t}>
                  #{t}
                </span>
              ))}
            </div>
          )}
          {!!entry.references.length && (
            <div className="section memory-references">
              <h3>Saved code references</h3>
              {entry.references.map((r, i) => (
                <div className="code-ref" key={i}>
                  <FileCode2 /> <code>{r.path}</code>
                  {(['symbol', 'branch', 'commit', 'hash'] as const).map((field) => (
                    <ReferenceField key={field} field={field} value={r[field]} />
                  ))}
                </div>
              ))}
              <VerifyCommand id={entry.id} />
            </div>
          )}
          <Problem error={graph.error} />
          {entry.status !== 'archived' && (
            <div className="section memory-links">
              <div className="between">
                <h3>Links</h3>
                {entry.status === 'active' && (
                  <button className="text-button" onClick={() => set('link')}>
                    <Link2 />
                    Link memory
                  </button>
                )}
              </div>
              {graph.isLoading && <Loading />}
              {!graph.error && links?.length === 0 && (
                <p>No linked memories visible in this scope.</p>
              )}
              {links?.map((e) => {
                const out = e.source === id,
                  other = out ? e.target : e.source
                const title = graph.data?.nodes.find((n) => n.id === other)?.title || other
                return (
                  <div className="between" key={other + out + e.relation}>
                    <button className="link-row" onClick={() => select(other)}>
                      <span>
                        {out ? <ArrowUpRight /> : <ArrowDownLeft />}
                        {titleCase(e.relation)}
                      </span>
                      {title}
                    </button>
                    <button
                      className="icon"
                      title="Unlink memory"
                      aria-label={'Unlink memory ' + title}
                      onClick={() => action.mutate(() => changeLink('DELETE', e, entry))}
                    >
                      <Unlink />
                    </button>
                  </div>
                )
              })}
            </div>
          )}
          <small>
            Updated {when(entry.updated_at)} by {entry.updated_by}
          </small>
          {dialog === 'history' && (
            <RevisionDialog entry={entry} projects={projects} close={close} />
          )}
          {dialog === 'link' && <LinkDialog scope={scope} entry={entry} close={close} />}
        </div>
      )}
    </aside>
  )
}
