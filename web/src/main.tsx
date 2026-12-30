import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react'
import { flushSync } from 'react-dom'
import { createRoot } from 'react-dom/client'
import {
  QueryClient,
  QueryClientProvider,
  useQuery,
  type QueryFilters,
} from '@tanstack/react-query'
import {
  Activity as Pulse,
  Archive,
  BookOpen,
  CheckCheck,
  ChevronsUpDown,
  Eye,
  EyeOff,
  Folder,
  Globe2,
  Layers3,
  LayoutGrid,
  LogOut,
  Menu,
  Moon,
  PanelLeft,
  Plus,
  Search,
  Settings2,
  Share2,
  Sun,
  Terminal,
  UserRound,
  WifiOff,
  X,
} from 'lucide-react'
import '@fontsource-variable/inter/index.css'
import './styles.css'
import { api, ApiError, useAction, type Entry, type Project } from './api'
import { Brand, Dialog, Loading, Problem, ProjectOptions } from './ui'
import { Constellation } from './Constellation'
import { GraphView } from './Graph'
import { Editor, Inspector } from './Memory'
import { Activity, MergeDialog, Review, useGraph } from './Maintenance'
import { Settings } from './Settings'
import { Library, Retrieval, SearchDialog } from './Browse'
import { ProjectActions } from './ProjectActions'
import { UpdateDialog } from './UpdateDialog'
import { readPreference, savePreference } from './preferences'

const client = new QueryClient({ defaultOptions: { queries: { retry: false, staleTime: 5000 } } })
function Login({ done }: { done: () => void }) {
  const login = useAction()
  const [visible, toggle] = useState(false)
  return (
    <main className="login">
      <Brand />
      <Constellation />
      <form
        className="stack"
        onSubmit={(e) => {
          e.preventDefault()
          if (login.isPending) return
          const token = String(new FormData(e.currentTarget).get('token')).trim()
          login.mutate(async () => {
            await api('/session', 'POST', { token })
            done()
          })
        }}
      >
        <div>
          <h1>Sign in to Anki</h1>
          <p>Enter your owner token to open your memory graph.</p>
        </div>
        <div>
          <label htmlFor="token">Owner token</label>
          <div className="password">
            <input
              id="token"
              aria-describedby="token-help"
              autoComplete="current-password"
              autoCapitalize="none"
              spellCheck={false}
              placeholder="Paste owner token"
              name="token"
              type={visible ? 'text' : 'password'}
              required
            />
            <button
              type="button"
              className="icon"
              aria-label={visible ? 'Hide token' : 'Show token'}
              title={visible ? 'Hide token' : 'Show token'}
              onClick={() => toggle(!visible)}
            >
              {visible ? <EyeOff /> : <Eye />}
            </button>
          </div>
        </div>
        <Problem error={login.error} />
        <button className="primary" disabled={login.isPending}>
          {login.isPending ? 'Signing in…' : 'Sign in'}
        </button>
        <small id="token-help">
          Find your token in <code>~/.anki/owner.token</code> or your custom Anki home.
        </small>
      </form>
    </main>
  )
}
const pages = [
  ['Graph', Share2],
  ['Memories', BookOpen],
  ['Review', CheckCheck],
  ['Activity', Pulse],
  ['Archive', Archive],
  ['Retrieval', Terminal],
  ['Settings', Settings2],
] as const
const navigation = [['Overview', LayoutGrid], ...pages] as const
type View = (typeof pages)[number][0]
type Route = { view: View; scope: string; overview: boolean }

function page(view: View, scope: string, overview = false): Route {
  return { view, scope, overview: view === 'Graph' && overview }
}

function href({ view, scope, overview }: Route) {
  const query = new URLSearchParams()
  if (overview) query.set('view', 'overview')
  if (scope) query.set('project', scope)
  return '/' + view.toLowerCase() + (query.size ? '?' + query : '')
}

function knownProject(id: string | null, projects: Project[]) {
  return projects.find((project) => project.id === id)?.id ?? ''
}

function readRoute(projects: Project[]): Route {
  const view =
    pages.find(([name]) => '/' + name.toLowerCase() === location.pathname)?.[0] ?? 'Graph'
  const query = new URLSearchParams(location.search)
  const project = query.get('project')
  if (project === 'all') return page(view, '', true)
  return page(view, knownProject(project, projects), query.get('view') === 'overview')
}

function currentPath() {
  return location.pathname + location.search + location.hash
}

type ProjectList = { projects: Project[] }
const workspaceData: QueryFilters = {
  predicate: ({ queryKey }) =>
    !['projects', 'credentials', 'background-maintenance', 'embeddings'].includes(
      String(queryKey[0]),
    ),
}
// Disambiguate labels for navigation without changing names used in project actions.
function workspaceProjects(projects: Project[]) {
  const taken = new Set(projects.map((project) => project.name.toLowerCase()))
  if (!taken.has('shared')) return projects
  return projects.map((project) => {
    if (project.name.toLowerCase() !== 'shared') return project
    let name = `${project.name} (project)`
    for (let i = 2; taken.has(name.toLowerCase()); i++) name = `${project.name} (project ${i})`
    taken.add(name.toLowerCase())
    return { ...project, name }
  })
}
function ProjectForm({ done, close }: { done: (id: string) => void; close: () => void }) {
  const add = useAction()
  const dismissed = useRef(false)
  function dismiss() {
    dismissed.current = true
    close()
  }
  return (
    <Dialog title="New project" close={dismiss}>
      <form
        className="stack"
        onSubmit={(e) => {
          e.preventDefault()
          const name = new FormData(e.currentTarget).get('name')
          add.mutate(async () => {
            const project = await api<Project>('/projects', 'POST', { name })
            // A pending list fetch may predate the new project. Seed it before navigating.
            await client.cancelQueries({ queryKey: ['projects'] })
            client.setQueryData<ProjectList>(['projects'], (data) =>
              !data || data.projects.some((p) => p.id === project.id)
                ? data
                : { projects: [...data.projects, project] },
            )
            if (!dismissed.current) done(project.id)
          })
        }}
      >
        <label>
          Project name
          <input data-focus required name="name" maxLength={128} />
        </label>
        <Problem error={add.error} />
        <footer>
          <button className="primary" disabled={add.isPending}>
            Create project
          </button>
        </footer>
      </form>
    </Dialog>
  )
}
type WorkspaceProps = {
  projects: Project[]
  projectError: Error | null
  logout: () => void
}
function Workspace({ projects: canonical, projectError, logout }: WorkspaceProps) {
  const projects = useMemo(() => workspaceProjects(canonical), [canonical])
  const previousProjects = useRef(canonical)
  const [route, setRoute] = useState(() => readRoute(projects))
  const { view, scope, overview } = route
  const current = overview ? 'Overview' : view
  // Overview broadens reads without replacing the project remembered by navigation.
  const readScope = overview ? '*' : scope
  const active = useRef<Route | null>(route)
  const canDismissEditor = useRef<() => boolean>(null)
  const position = useRef(0)
  const rollback = useRef<{ resume?: () => void } | null>(null)
  const [selected, setSelected] = useState('')
  const [menu, open] = useState(false)
  const [collapsed, fold] = useState(false)
  const menuButton = useRef<HTMLButtonElement>(null)
  const selector = useRef<HTMLSelectElement>(null)
  const [notice, setNotice] = useState<{ message: string }>()
  useEffect(() => {
    if (!notice) return
    const timer = setTimeout(() => setNotice(undefined), 3000)
    return () => clearTimeout(timer)
  }, [notice])
  const closeMenu = useRef<HTMLButtonElement>(null)
  const expandSidebar = useRef<HTMLButtonElement>(null)
  const collapseSidebar = useRef<HTMLButtonElement>(null)
  const viewRef = useRef<HTMLDivElement>(null)
  const returnFocus = useRef<HTMLElement | null>(null)
  const [modal, show] = useState('')
  const [entry, edit] = useState<Entry>()
  const [pair, prepare] = useState({ target: '', source: '' })
  const [light, theme] = useState(document.documentElement.dataset.theme === 'light')
  const graph = useGraph(scope, { enabled: view === 'Graph', overview })
  const graphError = graph.error ?? (overview ? projectError : null)
  function refreshGraph() {
    void graph.refetch({ cancelRefetch: false })
    if (overview)
      void client.refetchQueries({ queryKey: ['projects'], exact: true }, { cancelRefetch: false })
  }
  // Ignore late mutation callbacks from a page that has since been left.
  const select = useCallback(
    (id: string) => {
      if (active.current === route) setSelected(id)
    },
    [route],
  )
  const close = () => {
    if (active.current === route) show('')
  }
  const create = () => {
    edit(undefined)
    show('editor')
  }
  const display = useCallback((next: Route, selection = '', refresh = false) => {
    active.current = next
    setRoute(next)
    setSelected(selection)
    open(false)
    // Losing the underlying scope during a refresh is not consent to discard an editor.
    if (!refresh || !canDismissEditor.current) {
      show('')
      edit(undefined)
    }
    prepare({ target: '', source: '' })
  }, [])
  async function projectChanged(updated: Project | null) {
    if (!active.current) return
    // The workspace resolves names from projects. Renaming doesn't change memory pages.
    const affected: QueryFilters = updated
      ? {
          predicate: ({ queryKey }) =>
            queryKey[0] === 'projects' || (queryKey[0] === 'activity' && queryKey[1] === scope),
        }
      : { queryKey: ['projects'] }
    await client.cancelQueries(affected)
    client.setQueryData<ProjectList>(
      ['projects'],
      (data) =>
        data && {
          projects: updated
            ? data.projects.map((p) => (p.id === updated.id ? updated : p))
            : data.projects.filter((p) => p.id !== scope),
        },
    )
    if (!updated && active.current?.scope === scope) {
      const next = page(active.current.view, '', active.current.overview)
      const returnToSelector = active.current === route
      history.replaceState(history.state, '', href(next))
      flushSync(() => display(next, '', true))
      if (returnToSelector) selector.current?.focus()
    }
    void client.invalidateQueries(affected)
    setNotice({ message: updated ? 'Project renamed' : 'Project deleted' })
  }
  function change(next: Route, selection = '') {
    if (active.current !== route) return
    // A save can finish before the browser returns to the editor's history entry.
    if (rollback.current) {
      rollback.current.resume = () => change(next, selection)
      return
    }
    const path = href(next)
    if (currentPath() !== path) history.pushState({ ankiIndex: ++position.current }, '', path)
    display(next, selection)
  }
  useLayoutEffect(() => {
    function restore(event?: PopStateEvent) {
      const index: number = history.state?.ankiIndex ?? 0
      // popstate fires after traversal. Undo a declined move without adding an entry.
      if (
        event &&
        index !== position.current &&
        (rollback.current || canDismissEditor.current?.() === false)
      ) {
        rollback.current ??= {}
        history.go(position.current - index)
        return
      }
      if (rollback.current) {
        if (!event) return
        const { resume } = rollback.current
        rollback.current = null
        resume?.()
        return
      }
      position.current = index
      const next = readRoute(projects)
      const path = href(next)
      if (currentPath() !== path || history.state?.ankiIndex == null)
        history.replaceState({ ankiIndex: index }, '', path)
      // Refreshing projects should leave the current inspector and dialogs alone.
      if (event || !active.current || href(active.current) !== path) display(next, '', !event)
    }
    restore()
    window.addEventListener('popstate', restore)
    return () => window.removeEventListener('popstate', restore)
  }, [projects, display])
  useLayoutEffect(() => {
    if (previousProjects.current === canonical) return
    const remaining = new Set(canonical.map((p) => p.id))
    const removed = previousProjects.current.some((p) => !remaining.has(p.id))
    previousProjects.current = canonical
    if (!removed) return

    // Both local deletes and list refreshes can remove projects. Discard old snapshots,
    // including pages or graph reads that started before the deletion was discovered.
    const inspected = client.getQueryData<Entry>(['memory', selected])
    if (selected && (!inspected || (inspected.project_id && !remaining.has(inspected.project_id))))
      setSelected('')
    void client.cancelQueries(workspaceData).then(() => {
      // Route normalization above has now detached the lost scope and its inspector.
      if (active.current) void client.resetQueries(workspaceData)
    })
  }, [canonical, selected])
  useLayoutEffect(() => {
    document.title = current + ' · Anki'
  }, [current])
  useLayoutEffect(
    () => () => {
      active.current = null
      document.title = 'Anki · Memory graph'
    },
    [],
  )
  function merge(target: string, source = '') {
    prepare({ target, source })
    show('merge')
  }
  const auth = useAction()
  useLayoutEffect(() => {
    if (!selected) {
      const opener = returnFocus.current
      returnFocus.current = null
      if (opener?.isConnected && document.activeElement === document.body) {
        opener.focus({ preventScroll: true })
        opener.scrollIntoView({ block: 'nearest', inline: 'nearest' })
      }
      return
    }

    // Remember the opener before making its view inert. Following links
    // inside the inspector should still return to the original control.
    const pane = viewRef.current!
    const opener = document.activeElement
    if (opener instanceof HTMLElement && opener.closest('.view, .toolbar, .sidebar')) {
      returnFocus.current = opener
    } else if (opener === document.body && !returnFocus.current) {
      // Some browsers leave focus on the body when a row is tapped.
      returnFocus.current = pane.querySelector('button[aria-current="true"]')
    }
    const overlay = matchMedia('(max-width: 1100px)')
    function syncOverlay() {
      if (overlay.matches && pane.contains(document.activeElement)) {
        pane.parentElement
          ?.querySelector<HTMLButtonElement>('.inspector > header button')
          ?.focus({ preventScroll: true })
      }
      pane.inert = overlay.matches
    }
    syncOverlay()
    overlay.addEventListener('change', syncOverlay)
    return () => {
      overlay.removeEventListener('change', syncOverlay)
      pane.inert = false
    }
  }, [selected, route])
  useLayoutEffect(() => {
    if (!menu) return
    closeMenu.current?.focus()
    const mobile = matchMedia('(max-width: 760px)')
    const dismiss = () => open(false)
    mobile.addEventListener('change', dismiss)
    return () => {
      mobile.removeEventListener('change', dismiss)
      requestAnimationFrame(() => menuButton.current?.focus())
    }
  }, [menu])
  function toggleSidebar() {
    const next = collapsed ? collapseSidebar : expandSidebar
    fold(!collapsed)
    requestAnimationFrame(() => next.current?.focus())
  }
  useEffect(() => {
    function key(e: KeyboardEvent) {
      if (document.querySelector('dialog[open]')) return
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') {
        e.preventDefault()
        open(false)
        show('search')
      }
      if (e.key === 'Escape') {
        if (menu) open(false)
        else setSelected('')
      }
    }
    window.addEventListener('keydown', key)
    return () => window.removeEventListener('keydown', key)
  }, [menu])
  const props = { scope, select }
  const project = !overview && scope ? canonical.find((p) => p.id === scope) : undefined
  const scopeName = overview
    ? 'Jump to project'
    : (projects.find((project) => project.id === scope)?.name ?? 'Shared')
  return (
    <div className={'workspace' + (collapsed ? ' collapsed' : '') + (menu ? ' expanded' : '')}>
      {menu && (
        <button
          className="scrim"
          tabIndex={-1}
          aria-label="Close navigation"
          onClick={() => open(false)}
        />
      )}
      <nav className="sidebar" id="navigation" aria-label="Main">
        <div className="sidebar-heading between">
          <Brand />
          <button
            ref={closeMenu}
            className="icon mobile"
            title="Close menu"
            onClick={() => open(false)}
          >
            <X />
          </button>
        </div>
        <button
          className="command desktop"
          aria-label="Search memories"
          aria-keyshortcuts="Meta+K Control+K"
          onClick={() => show('search')}
        >
          <Search />
          Search memories
          <kbd aria-hidden="true">
            {/Mac|iPhone|iPad/.test(navigator.platform) ? '⌘ K' : 'Ctrl K'}
          </kbd>
        </button>
        <div className="group-label">Workspace</div>
        {navigation.map(([name, Icon]) => {
          const target = name === 'Overview' ? page('Graph', scope, true) : page(name, scope)
          return (
            <div key={name}>
              {name === 'Retrieval' && <div className="group-label">Tools</div>}
              <a
                className="button nav-item"
                href={href(target)}
                aria-current={current === name ? 'page' : undefined}
                onClick={(e) => {
                  if (
                    e.defaultPrevented ||
                    e.button !== 0 ||
                    e.metaKey ||
                    e.ctrlKey ||
                    e.shiftKey ||
                    e.altKey
                  )
                    return
                  e.preventDefault()
                  change(target)
                }}
              >
                <Icon />
                {name}
              </a>
            </div>
          )
        })}
        <div className="sidebar-footer">
          <button
            ref={collapseSidebar}
            className="nav-item desktop"
            title="Collapse sidebar"
            onClick={toggleSidebar}
          >
            <PanelLeft />
            Collapse sidebar
          </button>
          <button
            className="nav-item"
            onClick={() => {
              const mode = light ? 'dark' : 'light'
              savePreference('anki-theme', mode)
              document.documentElement.dataset.theme = mode
              theme(!light)
            }}
          >
            {light ? <Moon /> : <Sun />}
            {light ? 'Dark' : 'Light'} theme
          </button>
          <Problem error={auth.error} />
          <div className="user">
            <UserRound />
            Owner
            <button
              title="Sign out"
              disabled={auth.isPending}
              className="icon ml-auto"
              onClick={() =>
                auth.mutate(async () => {
                  await api('/session', 'DELETE')
                  logout()
                })
              }
            >
              <LogOut />
            </button>
          </div>
        </div>
      </nav>
      <main inert={menu}>
        <header className="toolbar">
          <button
            ref={menuButton}
            className="mobile icon"
            title="Open menu"
            aria-expanded={menu}
            aria-controls="navigation"
            onClick={() => open(true)}
          >
            <Menu />
          </button>
          {collapsed && (
            <button
              ref={expandSidebar}
              className="desktop icon"
              title="Expand sidebar"
              onClick={toggleSidebar}
            >
              <PanelLeft />
            </button>
          )}
          <div className="project-controls">
            <div className="scope">
              {overview ? <Layers3 /> : scope ? <Folder /> : <Globe2 />}
              <select
                ref={selector}
                aria-label="Project scope"
                title={scopeName}
                value={overview ? 'overview' : scope}
                onChange={(e) =>
                  e.target.value === '+' ? show('project') : change(page(view, e.target.value))
                }
              >
                {overview && (
                  <option value="overview" disabled>
                    Jump to project
                  </option>
                )}
                <ProjectOptions projects={projects} />
                <option value="+">＋ New project</option>
              </select>
              <ChevronsUpDown />
            </div>
            {project && (
              <ProjectActions
                key={href(route)}
                project={project}
                changed={projectChanged}
                copied={() => setNotice({ message: 'Project ID copied' })}
              />
            )}
          </div>
          <button
            className="quick-search icon"
            title="Search memories"
            aria-keyshortcuts="Meta+K Control+K"
            onClick={() => show('search')}
          >
            <Search />
          </button>
          <button
            className="new-memory"
            onClick={create}
            aria-label="New memory"
            title="New memory"
          >
            <Plus />
            <span>New memory</span>
          </button>
        </header>
        <div className={'content' + (selected ? ' inspecting' : '')}>
          <div className="view" key={href(route)} ref={viewRef}>
            {view === 'Graph' && (
              <GraphView
                network={graph.data}
                fetching={graph.isFetching}
                onRefresh={refreshGraph}
                projects={projects}
                overview={overview}
                onFocusProject={(id) => change(page('Graph', id))}
                active={selected}
                select={select}
                light={light}
                create={create}
              />
            )}
            {view === 'Graph' && graphError && (
              <div className="status-error surface">
                <WifiOff />
                <Problem error={graphError} />
                <button disabled={graph.isFetching} onClick={refreshGraph}>
                  Retry
                </button>
              </div>
            )}
            {(view === 'Memories' || view === 'Archive') && (
              <Library {...props} active={selected} archived={view === 'Archive'} />
            )}
            {view === 'Review' && <Review {...props} merge={merge} />}
            {view === 'Activity' && <Activity {...props} />}
            {view === 'Settings' && <Settings />}
            {view === 'Retrieval' && <Retrieval {...props} />}
          </div>
          {selected && (
            <Inspector
              scope={readScope}
              key={selected}
              id={selected}
              projects={projects}
              select={select}
              edit={(item) => {
                edit(item)
                show('editor')
              }}
              merge={(item) => merge(item.id)}
            />
          )}
        </div>
      </main>
      <div role="status" className="project-notice surface">
        {notice?.message}
      </div>
      <UpdateDialog blocked={menu || !!modal} />
      {modal === 'search' && (
        <SearchDialog
          scope={readScope}
          close={close}
          select={(id) => {
            select(id)
            close()
          }}
          debug={() => change(page('Retrieval', scope))}
        />
      )}
      {modal === 'editor' && (
        <Editor
          ref={canDismissEditor}
          scope={readScope}
          entry={entry}
          projects={projects}
          close={close}
          saved={(item) => {
            const project =
              overview || !item.project_id ? scope : knownProject(item.project_id, projects)
            change(page(entry ? view : 'Graph', project, overview), item.id)
          }}
        />
      )}
      {modal === 'project' && (
        <ProjectForm done={(id) => change(page('Graph', id))} close={close} />
      )}
      {modal === 'merge' && <MergeDialog {...pair} select={select} close={close} />}
    </div>
  )
}
function App() {
  const [signedOut, set] = useState(false)
  const session = useQuery({
    queryKey: ['projects'],
    queryFn: () => api<ProjectList>('/projects'),
    enabled: !signedOut,
  })
  function logout() {
    set(true)
    client.clear()
  }
  useEffect(() => {
    window.addEventListener('sessionexpired', logout)
    return () => window.removeEventListener('sessionexpired', logout)
  }, [])
  if (signedOut || (session.error instanceof ApiError && session.error.status === 401))
    return (
      <Login
        done={() => {
          set(false)
          void session.refetch()
        }}
      />
    )
  if (session.data)
    return (
      <Workspace projects={session.data.projects} projectError={session.error} logout={logout} />
    )
  if (session.error)
    return (
      <div className="placeholder">
        <Problem error={session.error} />
        <button onClick={() => void session.refetch()}>Reconnect</button>
      </div>
    )
  return <Loading />
}
document.documentElement.dataset.theme = readPreference('anki-theme') || 'dark'
createRoot(document.getElementById('root')!).render(
  <QueryClientProvider client={client}>
    <App />
  </QueryClientProvider>,
)
