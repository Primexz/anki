import { useEffect, useImperativeHandle, useMemo, useRef, useState, type Ref } from 'react'
import { MultiDirectedGraph } from 'graphology'
import type Sigma from 'sigma'
import { Maximize, Minus, Plus, RefreshCw, Type, X } from 'lucide-react'
import { kinds, type Network, type Kind, type Project } from './api'
import { KindLabel, Loading } from './ui'
import { Overview } from './Overview'
import './graph.css'

type Props = { network: Network; select: (id: string) => void; active: string; light: boolean }
export type GraphCamera = { scale: (factor: number) => void; fit: () => void }
export type CanvasProps = Props & { labels: boolean; camera: Ref<GraphCamera> }
type GraphProps = Omit<Props, 'network'> & {
  network: Network | undefined
  fetching: boolean
  onRefresh: () => void
  create: () => void
  overview: boolean
  projects: Project[]
  onFocusProject: (id: string) => void
}
type Point = { id: string; x: number; y: number; size: number }
function useLayout(network: Network, light: boolean) {
  const [result, set] = useState<{ network: Network; points: Point[] }>()
  useEffect(() => {
    const worker = new Worker(new URL('./layout.worker.ts', import.meta.url), { type: 'module' })
    worker.onmessage = (e: MessageEvent<Point[]>) => {
      set({ network, points: e.data })
      worker.terminate()
    }
    worker.onerror = () => {
      // A server blocking workers still gets a usable deterministic radial layout.
      const points = network.nodes.map(({ id }, i) => {
        const r = 0.5 * Math.sqrt(i / network.nodes.length)
        return { id, x: r * Math.cos(i * 2.4), y: r * Math.sin(i * 2.4), size: 7 }
      })
      set({ network, points })
    }
    worker.postMessage(network)
    return () => {
      worker.onmessage = null
      worker.onerror = null
      worker.terminate()
    }
  }, [network])
  return useMemo(() => {
    // Drop the previous layout while a replacement for this snapshot is pending.
    if (result?.network !== network) return
    const graph = new MultiDirectedGraph()
    const css = getComputedStyle(document.documentElement)
    const coords = new Map(result.points.map((p) => [p.id, p]))
    for (const n of result.network.nodes) {
      graph.addNode(n.id, {
        ...coords.get(n.id),
        label: n.title,
        color: css.getPropertyValue('--' + n.kind).trim(),
      })
    }
    for (const { source, target } of result.network.edges)
      if (graph.hasNode(source) && graph.hasNode(target))
        graph.addEdge(source, target, { size: 1.15, color: light ? '#b5b5b5' : '#505050' })
    return graph
  }, [network, result, light])
}
// Adapt the simulation's long axis to the viewport, keeping camera zoom independent.
function fit(graph: MultiDirectedGraph, el: HTMLElement) {
  const width = el.clientWidth,
    height = el.clientHeight
  const portrait = height > width
  const small = width < 600
  const span = Math.max(1, Math.min(width, height))
  const xs = graph.mapNodes((_, n) => n.baseX ?? n.x),
    ys = graph.mapNodes((_, n) => n.baseY ?? n.y)
  const dx = Math.max(...xs) - Math.min(...xs),
    dy = Math.max(...ys) - Math.min(...ys)
  const swap = portrait !== dy > dx
  const wx = swap ? dy : dx,
    wy = swap ? dx : dy
  const padding = small ? 30 : 70
  const maxX = (width - padding * 2) / span,
    maxY = (height - (small ? 72 : 100)) / span
  const scale = Math.min(maxX / Math.max(0.5, wx), maxY / Math.max(0.5, wy))
  const scaleX = Math.min(maxX / Math.max(0.5, wx), scale * 1.35)
  const scaleY = Math.min(maxY / Math.max(0.5, wy), scale * 1.35)
  graph.updateEachNodeAttributes((_, n) => {
    const { baseX = n.x, baseY = n.y, baseSize = n.size } = n
    return {
      ...n,
      baseX,
      baseY,
      baseSize,
      x: (swap ? baseY : baseX) * scaleX,
      y: (swap ? baseX : baseY) * scaleY,
      size: baseSize * (small ? 0.8 : 1.08),
    }
  })
}
function Canvas({ network, select, active, light, labels, camera }: CanvasProps) {
  const graph = useLayout(network, light)
  const host = useRef<HTMLDivElement>(null)
  const renderer = useRef<Sigma | null>(null)
  const [fallback, setFallback] = useState(false)
  const [zoom, setZoom] = useState(1)
  const control = useRef({ active, labels, select })
  useEffect(() => {
    control.current = { active, labels, select }
    renderer.current?.refresh()
  }, [active, labels, select])
  useEffect(() => {
    if (fallback || !graph) return
    let cancelled = false
    let observer: ResizeObserver | undefined
    const el = host.current!
    import('sigma')
      .then(({ default: Sigma }) => {
        if (cancelled) return
        const sigma = new Sigma(graph, el, {
          stagePadding: 0,
          renderLabels: false,
          enableCameraRotation: false,
          minCameraRatio: 0.07,
          maxCameraRatio: 3,
          defaultDrawNodeHover: () => {},
          allowInvalidContainer: true,
        })
        renderer.current = sigma
        sigma.setCustomBBox({ x: [-0.5, 0.5], y: [-0.5, 0.5] })
        function resize() {
          fit(graph!, el)
          sigma.resize()
          sigma.refresh()
        }
        observer = new ResizeObserver(resize)
        observer.observe(el)
        const ctx = sigma.getCanvases().labels.getContext('2d')!
        const theme = getComputedStyle(document.documentElement)
        const background = theme.getPropertyValue('--bg').trim()
        const foreground = theme.getPropertyValue('--fg').trim()
        const textColor = theme.getPropertyValue('--text').trim()
        let hover = ''
        sigma.on('enterNode', ({ node }) => {
          hover = node
          el.style.cursor = 'pointer'
          sigma.refresh()
        })
        sigma.on('leaveNode', () => {
          hover = ''
          el.style.cursor = 'grab'
          sigma.refresh()
        })
        sigma.on('clickNode', ({ node }) => control.current.select(node))
        sigma.on('clickStage', ({ event }) => {
          let nearest = '',
            distance = 22
          graph.forEachNode((key) => {
            const p = sigma.framedGraphToViewport(sigma.getNodeDisplayData(key)!)
            const d = Math.hypot(event.x - p.x, event.y - p.y)
            if (d < distance) {
              nearest = key
              distance = d
            }
          })
          control.current.select(nearest)
        })
        sigma.setSetting('edgeReducer', (key, attrs) => {
          const id = hover || control.current.active
          return id && graph.hasExtremity(key, id)
            ? { ...attrs, color: graph.getNodeAttribute(id, 'color'), size: 1.75 }
            : attrs
        })
        sigma.on('afterRender', () => {
          const { width, height } = sigma.getDimensions()
          ctx.clearRect(0, 0, width, height)
          const id = hover || control.current.active
          const rects: number[][] = []
          const sorted = graph
            .nodes()
            .map((key) => {
              const { x, y, size, color, label } = sigma.getNodeDisplayData(key)!
              return {
                key,
                ...sigma.framedGraphToViewport({ x, y }),
                r: sigma.scaleSize(size),
                color,
                label: label || '',
              }
            })
            .filter((p) => p.x >= 0 && p.x <= width && p.y >= 0 && p.y <= height)
            .sort((a, b) => Number(b.key === id) - Number(a.key === id) || b.r - a.r)
          for (const { key, x, y, r, color } of sorted) {
            const active = control.current.active === key
            if (active || hover === key) {
              ctx.beginPath()
              ctx.arc(x, y, r + 4, 0, Math.PI * 2)
              ctx.strokeStyle = active ? foreground : color
              ctx.lineWidth = active ? 2 : 1.5
              ctx.stroke()
            }
            rects.push([x - r, y - r, x + r, y + r])
          }

          ctx.textAlign = 'center'
          ctx.lineJoin = 'round'
          // Leave room for full-width glyphs in narrow viewports.
          const limit = Math.max(1, Math.min(27, Math.floor((width - 8) / 13)))
          for (const { key, x, y, r, label } of sorted) {
            if (key !== id && (!control.current.labels || r < 4)) continue
            const hub = graph.degree(key) >= 4
            ctx.font =
              hub || key === id
                ? '600 13px "Inter Variable", sans-serif'
                : '500 12px "Inter Variable", sans-serif'
            const text = label.length > limit ? label.slice(0, limit - 1) + '…' : label
            const half = ctx.measureText(text).width / 2
            const cx = Math.max(half + 4, Math.min(width - half - 4, x))
            const possible = [y + r + 18, y - r - 10].filter((c) => c >= 13 && c <= height - 6)
            const free = possible.find(
              (c) =>
                !rects.some(
                  ([l, t, r, b]) =>
                    l < cx + half + 4 && r > cx - half - 4 && t < c + 6 && b > c - 12,
                ),
            )
            if (free === undefined && key !== id) continue
            const cy = free ?? possible[0] ?? y + r + 18
            const box = [cx - half - 4, cy - 12, cx + half + 4, cy + 6]
            rects.push(box)
            ctx.strokeStyle = background
            ctx.lineWidth = 4
            ctx.strokeText(text, cx, cy)
            ctx.fillStyle = hub || key === id ? foreground : textColor
            ctx.fillText(text, cx, cy)
          }
          // Record the completed frame on its canvas, which goes away with the renderer.
          ctx.canvas.dataset.visibleNodes = String(sorted.length)
          ctx.canvas.dataset.renderedEdges = String(graph.size)
        })
        resize()
      })
      .catch(() => {
        if (!cancelled) setFallback(true)
      })
    return () => {
      cancelled = true
      observer?.disconnect()
      renderer.current?.kill()
      renderer.current = null
      el.replaceChildren()
    }
  }, [graph, fallback])
  useImperativeHandle(
    camera,
    () => ({
      scale(factor) {
        const current = renderer.current?.getCamera()
        if (current) void current.animate({ ratio: current.ratio * factor }, { duration: 180 })
        else setZoom((z) => Math.max(0.5, Math.min(z / factor, 5)))
      },
      fit() {
        void renderer.current?.getCamera().animatedReset()
        setZoom(1)
      },
    }),
    [],
  )
  return (
    <>
      {!graph && <Loading />}
      <div className="graph-host" ref={host} aria-label="Memory network" />
      {fallback && graph && (
        <div className="graph-host overflow-auto">
          <svg width={zoom * 100 + '%'} height={zoom * 100 + '%'} viewBox="-640 -640 1280 1280">
            {graph.mapEdges((id, _, _s, _t, a, b) => (
              <line
                key={id}
                x1={a.x * 1000}
                y1={-a.y * 1000}
                x2={b.x * 1000}
                y2={-b.y * 1000}
                stroke="var(--muted)"
                strokeOpacity=".6"
                strokeWidth="2"
              />
            ))}
            {graph.mapNodes((id, n) => (
              <g
                key={id}
                transform={'translate(' + n.x * 1000 + ',' + -n.y * 1000 + ')'}
                onClick={() => select(id)}
                className="cursor-pointer"
              >
                <circle
                  r={n.size * 2}
                  fill={n.color}
                  stroke={id === active ? 'currentColor' : 'none'}
                  strokeWidth="4"
                />
                {labels && (
                  <text textAnchor="middle" fill="currentColor" fontSize="22" y={n.size * 2 + 30}>
                    {n.label.slice(0, 24)}
                  </text>
                )}
              </g>
            ))}
          </svg>
        </div>
      )}
    </>
  )
}
// Keep keyboard selection available without mounting thousands of hidden buttons.
function MemoryButtons({ network, select }: Pick<Props, 'network' | 'select'>) {
  const [query, setQuery] = useState('')
  const [limit, setLimit] = useState(500)
  const matches =
    query && network.nodes.length > 500
      ? network.nodes.filter((n) => n.title.toLowerCase().includes(query.toLowerCase()))
      : network.nodes
  return (
    <div className="graph-list sr-only focus-within:not-sr-only surface">
      {network.nodes.length > 500 && (
        <input
          type="search"
          aria-label="Find a graph memory"
          placeholder="Find a graph memory"
          value={query}
          onChange={(event) => {
            setQuery(event.target.value)
            setLimit(500)
          }}
        />
      )}
      {matches.slice(0, limit).map((n) => (
        <button key={n.id} onClick={() => select(n.id)}>
          {n.title}
        </button>
      ))}
      {!matches.length && <p role="status">No matching memories</p>}
      {matches.length > limit && (
        <button onClick={() => setLimit(limit + 500)}>Show more memories</button>
      )}
    </div>
  )
}
export function GraphView({
  create,
  fetching,
  onRefresh,
  network,
  overview,
  projects,
  onFocusProject,
  ...props
}: GraphProps) {
  const camera = useRef<GraphCamera>(null)
  const [labels, setLabels] = useState(true)
  const [kind, set] = useState<Kind>()
  const filtered = useMemo(() => {
    if (!network || !kind) return network
    const nodes = network.nodes.filter((n) => n.kind === kind)
    const ids = new Set(nodes.map((n) => n.id))
    return { nodes, edges: network.edges.filter((e) => ids.has(e.source) && ids.has(e.target)) }
  }, [kind, network])
  const canvas = { ...props, labels, camera }
  const empty = !overview && network?.nodes.length === 0
  const showCanvas = filtered && (filtered.nodes.length > 0 || (overview && !kind))
  return (
    <section className="graph" aria-labelledby="graph-title">
      <div className="graph-heading">
        <h1 id="graph-title">{overview ? 'Overview' : 'Memory graph'}</h1>
        {filtered && (
          <p>
            <span>
              <strong>{filtered.nodes.length}</strong>{' '}
              {filtered.nodes.length === 1 ? 'memory' : 'memories'}
            </span>{' '}
            <span aria-hidden="true">·</span>{' '}
            <span>
              <strong>{filtered.edges.length}</strong>{' '}
              {filtered.edges.length === 1 ? 'link' : 'links'}
            </span>
          </p>
        )}
        {showCanvas && (
          <div className="controls" role="group" aria-label="Graph controls">
            <button title="Zoom in" onClick={() => camera.current?.scale(0.75)}>
              <Plus />
            </button>
            <button title="Zoom out" onClick={() => camera.current?.scale(1.33)}>
              <Minus />
            </button>
            <button title="Fit graph" onClick={() => camera.current?.fit()}>
              <Maximize />
            </button>
            <button
              title="Toggle labels"
              aria-label="Toggle labels"
              aria-pressed={labels}
              onClick={() => setLabels(!labels)}
            >
              <Type />
              <span>Labels</span>
            </button>
          </div>
        )}
        {overview && (
          <button
            className="graph-refresh"
            title="Refresh graph"
            aria-label="Refresh graph"
            disabled={fetching}
            onClick={onRefresh}
          >
            <RefreshCw className={fetching ? 'animate-spin' : ''} />
            Refresh
          </button>
        )}
      </div>
      {!network || !filtered ? (
        fetching && (
          <div className="empty">
            <Loading />
          </div>
        )
      ) : empty ? (
        <div className="empty">
          <h2>No memories yet</h2>
          <p>Save a fact, decision, or lesson. Link memories to see how they connect.</p>
          <button className="primary" onClick={create}>
            <Plus />
            Create first memory
          </button>
        </div>
      ) : (
        <div className="graph-frame">
          {showCanvas ? (
            <div className="graph-stage">
              {overview ? (
                <Overview
                  {...canvas}
                  network={filtered}
                  projects={projects}
                  onFocusProject={onFocusProject}
                />
              ) : (
                <Canvas {...canvas} network={filtered} />
              )}
              <MemoryButtons key={kind} network={filtered} select={props.select} />
            </div>
          ) : (
            <div className="empty">
              <p>No matching memories</p>
              <button onClick={() => set(undefined)}>Clear filter</button>
            </div>
          )}
          <div className="legend" role="group" aria-label="Filter by kind">
            {kinds.map((k) => (
              <button
                key={k}
                aria-pressed={kind === k}
                disabled={!network.nodes.some((n) => n.kind === k)}
                onClick={() => set(kind === k ? undefined : k)}
              >
                <KindLabel kind={k} />
                {kind === k && <X />}
              </button>
            ))}
          </div>
        </div>
      )}
    </section>
  )
}
