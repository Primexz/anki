import { useRef, useState } from 'react'
import {
  useInfiniteQuery,
  useQuery,
  type UseInfiniteQueryResult,
  type UseQueryResult,
} from '@tanstack/react-query'
import {
  Archive,
  ChevronRight,
  Database,
  Hash,
  Search as SearchIcon,
  SlidersHorizontal,
  X,
} from 'lucide-react'
import { api, params, scopeParams, when, type Hit, type Page, type Search } from './api'
import { Details, Dialog, KindLabel, KindOptions, Loading, Problem, useDebounce } from './ui'
import './pages.css'

export type BrowseProps = { scope: string; select: (id: string) => void }

export function QueryError({
  query,
}: {
  query: Pick<UseQueryResult, 'error' | 'isFetching' | 'refetch'>
}) {
  if (!query.error) return null
  return (
    <div className="query-error">
      <Problem error={query.error} />
      <button disabled={query.isFetching} onClick={() => void query.refetch()}>
        Retry
      </button>
    </div>
  )
}

export function LoadMore({
  query,
}: {
  query: Pick<
    UseInfiniteQueryResult,
    | 'hasNextPage'
    | 'isFetching'
    | 'isFetchingNextPage'
    | 'isFetchNextPageError'
    | 'error'
    | 'fetchNextPage'
  >
}) {
  if (!query.hasNextPage) return null
  return (
    <div className="record-more">
      {query.isFetchNextPageError && <Problem error={query.error} />}
      <button disabled={query.isFetching} onClick={() => void query.fetchNextPage()}>
        {query.isFetchingNextPage ? 'Loading…' : query.isFetchNextPageError ? 'Retry' : 'Load more'}
      </button>
    </div>
  )
}

export function scopeLabel(scope: string) {
  return scope === '*'
    ? 'Across projects and Shared'
    : scope
      ? 'Project and shared memories'
      : 'Shared memories'
}

export function SearchDialog({
  scope,
  select,
  close,
  debug,
}: { close: () => void; debug: () => void } & BrowseProps) {
  const [term, set] = useState('')
  const query = useDebounce(term.trim())
  const results = useQuery({
    queryKey: ['search', scope, query],
    queryFn: () => api<Search>('/search', 'POST', { query, ...scopeParams(scope), limit: 20 }),
    enabled: !!query,
  })
  const recent = useQuery({
    queryKey: ['recent', scope],
    queryFn: () =>
      api<Page>('/memories' + params({ ...scopeParams(scope), limit: 6, status: 'active' })),
    enabled: !query,
  })
  const request = query ? results : recent
  const items = query ? results.data?.results : recent.data?.memories
  const [index, focus] = useState(0)
  const current = items?.[index] ? index : 0
  return (
    <Dialog title="Search memories" close={close}>
      <div className="memory-search">
        <div className="query-field">
          <SearchIcon aria-hidden />
          <input
            data-focus
            role="combobox"
            aria-autocomplete="list"
            aria-expanded="true"
            aria-controls="memory-options"
            aria-activedescendant={items?.length ? 'option-' + current : undefined}
            placeholder="Search by keyword…"
            aria-label="Search by keyword"
            value={term}
            onChange={(e) => {
              focus(0)
              set(e.target.value)
            }}
            onKeyDown={(e) => {
              if (!items?.length || e.nativeEvent.isComposing || query !== term.trim()) return
              if (e.key === 'Enter') {
                e.preventDefault()
                select(items[current].id)
              }
              if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
                e.preventDefault()
                const i = (current + (e.key === 'ArrowDown' ? 1 : -1) + items.length) % items.length
                focus(i)
                document.getElementById('option-' + i)?.scrollIntoView({ block: 'nearest' })
              }
            }}
          />
        </div>
        <div className="search-caption">
          <span id="memory-options-label">{query ? 'Results' : 'Recent memories'}</span>
          <small>{scopeLabel(scope)}</small>
        </div>
        <QueryError query={request} />
        {request.isLoading && <Loading />}
        <div
          id="memory-options"
          role="listbox"
          aria-labelledby="memory-options-label"
          key={query}
          className="memory-options"
        >
          {items?.map((item, i) => (
            <button
              role="option"
              aria-selected={current === i}
              tabIndex={-1}
              id={'option-' + i}
              key={item.id}
              onClick={() => select(item.id)}
            >
              <span>
                <span>{item.title}</span>
                {'snippet' in item && item.snippet && item.snippet !== item.title && (
                  <small>{item.snippet}</small>
                )}
              </span>
              {'kind' in item && <KindLabel kind={item.kind} />}
              <ChevronRight aria-hidden />
            </button>
          ))}
        </div>
        {items?.length === 0 && (
          <p className="search-empty" role="status">
            {query ? 'No matches in this scope.' : 'No memories in this scope.'}
          </p>
        )}
        {query && results.data?.has_more && (
          <p className="search-more">
            More matches available. Refine your search to narrow the results.
          </p>
        )}
        <div className="search-footer">
          <button className="text-button" onClick={debug}>
            <SlidersHorizontal />
            Advanced search
          </button>
          <small>
            <kbd>↑</kbd> <kbd>↓</kbd> Navigate <kbd>Enter</kbd> Open
          </small>
        </div>
      </div>
    </Dialog>
  )
}

export function Library({
  scope,
  select,
  archived,
  active,
}: { archived: boolean; active: string } & BrowseProps) {
  const [tag, setTag] = useState('')
  const [kind, setKind] = useState('')
  const input = useRef<HTMLInputElement>(null)
  const filter = useDebounce(tag.trim())
  const list = useInfiniteQuery({
    queryKey: ['list', archived, scope, filter, kind],
    initialPageParam: '',
    queryFn: ({ pageParam }) =>
      api<Page>(
        '/memories' +
          params({
            ...scopeParams(scope),
            limit: 50,
            status: archived ? 'archived' : 'active',
            tag: filter,
            kind,
            cursor: pageParam,
          }),
      ),
    getNextPageParam: (page) => page.next_cursor || undefined,
  })
  const items = list.data?.pages.flatMap((p) => p.memories)
  const title = archived ? 'Archive' : 'Memories'
  const filtered = !!(kind || filter)
  function clear() {
    setTag('')
    setKind('')
    input.current?.focus()
  }
  return (
    <section className="page library">
      <h1>{title}</h1>
      <div className="library-filters">
        <div className="query-field">
          <Hash aria-hidden />
          <input
            ref={input}
            type="search"
            aria-label="Filter by tag"
            placeholder="Filter by tag"
            value={tag}
            onChange={(e) => setTag(e.target.value)}
          />
        </div>
        <select aria-label="Filter by kind" value={kind} onChange={(e) => setKind(e.target.value)}>
          <option value="">All kinds</option>
          <KindOptions />
        </select>
        <button
          aria-label="Clear filters"
          title="Clear filters"
          onClick={clear}
          disabled={!tag && !kind}
        >
          <X aria-hidden />
          <span>Clear filters</span>
        </button>
      </div>
      {!list.isFetchNextPageError && <QueryError query={list} />}
      {list.isLoading && <Loading />}
      {items && (
        <div className="record-list" aria-busy={list.isFetching}>
          <div className="record-count" role="status">
            <span>
              <b>{items.length}</b> {items.length === 1 ? 'memory' : 'memories'}
              {list.hasNextPage && ' loaded'}
            </span>
            <small>{scopeLabel(scope)}</small>
          </div>
          {items.length ? (
            <table className="memory-table" aria-label={title}>
              <thead>
                <tr>
                  <th scope="col">Title</th>
                  <th scope="col" className="record-kind">
                    Kind
                  </th>
                  {scope && (
                    <th scope="col" className="record-scope">
                      Scope
                    </th>
                  )}
                  <th scope="col" className="record-tags">
                    Tags
                  </th>
                  <th scope="col" className="record-time">
                    Updated
                  </th>
                  <th scope="col" className="record-open">
                    <span className="sr-only">Inspect</span>
                  </th>
                </tr>
              </thead>
              <tbody>
                {items.map((item) => (
                  <tr key={item.id} data-current={active === item.id || undefined}>
                    <th scope="row">
                      <button
                        aria-current={active === item.id || undefined}
                        onClick={() => select(item.id)}
                      >
                        <strong>{item.title}</strong>
                      </button>
                    </th>
                    <td className="record-kind">
                      <KindLabel kind={item.kind} />
                    </td>
                    {scope && (
                      <td className="record-scope">{item.project_id ? 'Project' : 'Shared'}</td>
                    )}
                    <td className="record-tags">
                      {item.tags.length ? (
                        <div>
                          <span>
                            {item.tags
                              .slice(0, 2)
                              .map((tag) => '#' + tag)
                              .join('  ')}
                          </span>
                          {item.tags.length > 2 && <small>+{item.tags.length - 2}</small>}
                        </div>
                      ) : (
                        '—'
                      )}
                    </td>
                    <td className="record-time">
                      <time dateTime={item.updated_at}>{when(item.updated_at)}</time>
                    </td>
                    <td className="record-open">
                      <ChevronRight aria-hidden />
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          ) : (
            !list.error && (
              <div className="placeholder">
                {archived ? <Archive /> : <Database />}
                {filtered
                  ? 'No matches for these filters.'
                  : archived
                    ? 'No archived memories in this scope.'
                    : 'No memories in this scope yet.'}
                {!filtered && !archived && <p>Use New memory to add your first record.</p>}
              </div>
            )
          )}
          <LoadMore query={list} />
        </div>
      )}
    </section>
  )
}

function Result({ hit, rank, select }: { hit: Hit; rank: number; select: (id: string) => void }) {
  return (
    <li>
      <button className="result" onClick={() => select(hit.id)}>
        <span className="result-rank">{rank}</span>
        <span>
          <strong>{hit.title}</strong>
          <span className="result-snippet">{hit.snippet}</span>
        </span>
        <small>
          {hit.score != null && <>Score {Number(hit.score).toFixed(3)} · </>}Revision {hit.revision}
        </small>
      </button>
      {hit.explanation != null && (
        <details>
          <summary>Why this result?</summary>
          <Details data={hit.explanation} />
        </details>
      )}
    </li>
  )
}
export function Retrieval({ scope, select }: BrowseProps) {
  const [request, set] = useState<{ path: string; body: Record<string, unknown> }>()
  const results = useQuery({
    queryKey: ['debug', request, scope],
    queryFn: () => api<Search>(request!.path, 'POST', { ...request!.body, ...scopeParams(scope) }),
    enabled: !!request,
    staleTime: Infinity,
  })
  const data = results.data
  return (
    <section className="page retrieval">
      <h1>Retrieval debugger</h1>
      <p>Inspect ranked results and token use for {scopeLabel(scope).toLowerCase()}.</p>
      <form
        className="query-form"
        onSubmit={(e) => {
          e.preventDefault()
          const values = Object.fromEntries(new FormData(e.currentTarget)) as Record<string, string>
          const { mode, limit, budget, semantic, ...filters } = values
          const body = {
            ...Object.fromEntries(Object.entries(filters).filter(([, v]) => v.trim())),
            limit: Number(limit),
            budget: Number(budget),
            semantic: !!semantic,
            explain: true,
          }
          const next = { path: mode, body }
          if (JSON.stringify(request) === JSON.stringify(next)) void results.refetch()
          else set(next)
        }}
      >
        <label>
          Query
          <input name="query" placeholder="What should an agent recall?" required />
        </label>
        <div className="query-fields">
          <label>
            Endpoint
            <select name="mode">
              <option value="/recall">Recall</option>
              <option value="/search">Search</option>
            </select>
          </label>
          <label>
            Token budget
            <input name="budget" type="number" defaultValue={2000} min="1" required />
          </label>
          <label>
            Result limit
            <input name="limit" type="number" defaultValue={10} min="1" max="100" required />
          </label>
        </div>
        <div className="query-fields query-filters">
          <label>
            Kind
            <select name="kind">
              <option value="">All kinds</option>
              <KindOptions />
            </select>
          </label>
          <label>
            Tag
            <input name="tag" />
          </label>
          <label>
            File
            <input name="file" />
          </label>
          <label>
            Symbol
            <input name="symbol" />
          </label>
          <label>
            Branch
            <input name="branch" />
          </label>
        </div>
        <div className="query-actions">
          <label className="inline">
            <input type="checkbox" name="semantic" />
            Semantic search
          </label>
          <button className="primary" disabled={results.isFetching}>
            <SearchIcon />
            Run query
          </button>
        </div>
      </form>
      <QueryError query={results} />
      {results.isLoading && <Loading />}
      {data && (
        <div className="record-list">
          <div className="budget record-count" role="status">
            <span>
              <b>{data.results.length}</b> {data.results.length === 1 ? 'result' : 'results'}
              {data.truncated ? ' · Truncated' : ''}
              {data.has_more ? ' · More available' : ''}
            </span>
            <span>
              <b>
                {data.budget.used} / {data.budget.requested}
              </b>{' '}
              tokens {data.budget.estimated ? '(estimated)' : ''}
            </span>
          </div>
          {data.results.length ? (
            <ol className="query-results">
              {data.results.map((hit, i) => (
                <Result key={hit.id} hit={hit} rank={i + 1} select={select} />
              ))}
            </ol>
          ) : (
            <p className="placeholder">No matches. Try another query or remove a filter.</p>
          )}
        </div>
      )}
    </section>
  )
}
