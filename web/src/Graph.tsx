import { useEffect, useImperativeHandle, useMemo, useRef, useState, type Ref } from 'react'
import { MultiDirectedGraph } from 'graphology'
import type Sigma from 'sigma'
import { Maximize, Minus, Plus, RefreshCw, Type, X } from 'lucide-react'
import { kinds, type Network, type Kind, type Project } from './api'
import { KindLabel, Loading } from './ui'
import { Overview } from './Overview'
import { labelGrid } from './overviewLayout'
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
  const maxX = Math.max(1, width - padding * 2) / span / Math.max(0.5, wx)
  const maxY = Math.max(1, height - (small ? 72 : 88)) / span / Math.max(0.5, wy)
  const scaleX = Math.min(maxX, maxY * 1.3)
  const scaleY = Math.min(maxY, maxX * 1.3)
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
type ScreenPoint = { x: number; y: number; r: number }
type Label = { key: string; text: string; x: number; y: number; strong: boolean; forced?: boolean }
function labelFont(strong: boolean) {
  return strong ? '600 13px "Inter Variable", sans-serif' : '500 12px "Inter Variable", sans-serif'
}

// Both renderers supply visible points in priority order, in screen coordinates.
function placeLabels(
  graph: MultiDirectedGraph,
  points: Map<string, ScreenPoint>,
  ctx: CanvasRenderingContext2D | null,
  { width, height, zoom }: { width: number; height: number; zoom: number },
  { active, labels }: Pick<CanvasProps, 'active' | 'labels'>,
  hover: string,
) {
  const placed: Label[] = []
  if ((!labels && !active && !hover) || !width || !height) return placed
  const reserve = labelGrid(width, height)
  for (const { x, y, r } of points.values()) reserve(x - r, y - r, x + r, y + r, true)

  // Limit both the number of captions and how close they can cluster. Zooming
  // in relaxes both constraints while keeping text and node collisions off limits.
  const span = Math.min(width, height)
  const budget = Math.min(
    100,
    Math.ceil(Math.min(2 * Math.sqrt(graph.order), span / 64) * zoom ** 1.5),
  )
  const spacing = Math.min(120, span * 0.21) / Math.max(1, zoom)
  const normalLimit = width < 600 ? 17 : 23
  function place(key: string, focused: boolean, expand = focused && width >= 600) {
    const point = points.get(key)
    if (!point) return
    const { x, y, r } = point
    const strong = focused || graph.degree(key) >= 4
    if (ctx) ctx.font = labelFont(strong)
    const title: string = graph.getNodeAttribute(key, 'label')
    const maxLength = expand ? 48 : focused ? 27 : normalLimit
    const limit = Math.max(1, Math.min(maxLength, Math.floor((width - 10) / 13)))
    const text = title.length > limit ? title.slice(0, limit - 1) + '…' : title
    const half = (ctx?.measureText(text).width ?? text.length * 8) / 2 + 5
    const baselines = [y + r + 19, y - r - 11].filter((cy) => cy >= 14 && cy + 7 <= height)
    const center = Math.max(half, Math.min(width - half, x))
    for (const shift of strong ? [0, -28, 28] : [0]) {
      const cx = center + shift
      if (cx < half || cx > width - half) continue
      for (const cy of baselines) {
        if (!focused && placed.some((p) => Math.hypot((p.x - cx) * 0.7, p.y - cy) < spacing))
          continue
        if (!reserve(cx - half, cy - 13, cx + half, cy + 7)) continue
        placed.push({ key, text, x: cx, y: cy, strong })
        return
      }
    }
    if (!focused) return
    // Only expand a focused title when its full footprint is clear.
    if (expand && title.length > 27) {
      place(key, true, false)
      return
    }
    // On dense graphs a focused title can cover a node, but never the other focused title.
    const first = placed[0]
    const cy =
      baselines.find((b) => !first || Math.abs(first.y - b) >= 22) ??
      (first ? first.y + (first.y < height / 2 ? 22 : -22) : height / 2)
    reserve(center - half, cy - 13, center + half, cy + 7, true)
    placed.push({ key, text, x: center, y: cy, strong, forced: true })
  }
  place(hover, true)
  if (active !== hover) place(active, true)
  let attempts = 0
  for (const [key, { r }] of points) {
    if (!labels || placed.length >= budget || attempts >= 300) break
    if (key === active || key === hover || r < 4) continue
    attempts++
    place(key, false)
  }
  return placed
}

function Canvas({ network, select, active, light, labels, camera }: CanvasProps) {
  const graph = useLayout(network, light)
  // Node size already incorporates degree and pinned importance. Rank once per layout.
  const ranked = useMemo(
    () =>
      graph
        ?.nodes()
        .sort(
          (a, b) =>
            graph.getNodeAttribute(b, 'size') - graph.getNodeAttribute(a, 'size') ||
            graph.degree(b) - graph.degree(a),
        ) ?? [],
    [graph],
  )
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
      .then(({ default: Sigma, DEFAULT_STYLES }) => {
        if (cancelled) return
        let hover = ''
        const sigma = new Sigma(graph, el, {
          settings: {
            stagePadding: 0,
            itemSizesReference: 'screen',
            renderLabels: false,
            enableCameraRotation: false,
            minCameraRatio: 0.07,
            maxCameraRatio: 3,
            allowInvalidContainer: true,
          },
          styles: { nodes: { ...DEFAULT_STYLES.nodes, backdropVisibility: 'hidden' } },
          edgeReducer(key) {
            const id = hover || control.current.active
            return id && graph.hasExtremity(key, id)
              ? { color: graph.getNodeAttribute(id, 'color'), size: 1.75 }
              : {}
          },
        })
        renderer.current = sigma
        sigma.setCustomBBox({ x: [-0.5, 0.5], y: [-0.5, 0.5] })
        // Sigma 4 renders the graph on one WebGL stage. Keep our captions in
        // a separate non-interactive layer with the same pixel density.
        const overlay = sigma.createCanvas('labels', { style: { pointerEvents: 'none' } })
        const ctx = overlay.getContext('2d')!
        sigma.on('resize', () => {
          const { width, height } = sigma.getDimensions()
          const stage = sigma.getStageCanvas()
          overlay.width = stage.width
          overlay.height = stage.height
          ctx.setTransform(stage.width / width, 0, 0, stage.height / height, 0, 0)
        })
        sigma.resize(true)
        function resize() {
          fit(graph!, el)
          sigma.resize()
          sigma.refresh()
        }
        observer = new ResizeObserver(resize)
        observer.observe(el)
        const theme = getComputedStyle(document.documentElement)
        const background = theme.getPropertyValue('--bg').trim()
        const foreground = theme.getPropertyValue('--fg').trim()
        const textColor = theme.getPropertyValue('--text').trim()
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
        sigma.on('afterRender', () => {
          const { width, height } = sigma.getDimensions()
          ctx.clearRect(0, 0, width, height)
          const points = new Map<string, ScreenPoint>()
          for (const key of ranked) {
            const node = sigma.getNodeDisplayData(key)!
            const { x, y } = sigma.framedGraphToViewport(node)
            const r = sigma.scaleSize(node.size)
            if (x + r < 0 || x - r > width || y + r < 0 || y - r > height) continue
            points.set(key, { x, y, r })
            const active = control.current.active === key
            if (active || hover === key) {
              ctx.beginPath()
              ctx.arc(x, y, r + 4, 0, Math.PI * 2)
              ctx.strokeStyle = active ? foreground : node.color
              ctx.lineWidth = active ? 2 : 1.5
              ctx.stroke()
            }
          }
          const view = { width, height, zoom: 1 / sigma.getCamera().ratio }
          const captions = placeLabels(graph, points, ctx, view, control.current, hover)
          ctx.textAlign = 'center'
          ctx.lineJoin = 'round'
          ctx.strokeStyle = background
          ctx.lineWidth = 4
          for (const { x, y, text, strong } of captions) {
            ctx.font = labelFont(strong)
            ctx.strokeText(text, x, y)
            ctx.fillStyle = strong ? foreground : textColor
            ctx.fillText(text, x, y)
          }
          // Record the completed frame on its canvas, which goes away with the renderer.
          ctx.canvas.dataset.visibleNodes = String(points.size)
          ctx.canvas.dataset.renderedEdges = String(graph.size)
          ctx.canvas.dataset.renderedLabels = String(captions.length)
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
  }, [graph, fallback, ranked])
  useImperativeHandle(
    camera,
    () => ({
      scale(factor) {
        const current = renderer.current?.getCamera()
        if (current) void current.animate({ ratio: current.ratio * factor }, { duration: 180 })
        else setZoom((z) => Math.max(0.5, Math.min(z / factor, 5)))
      },
      fit() {
        void renderer.current?.getCamera().reset({ duration: 180 })
        setZoom(1)
      },
    }),
    [],
  )
  return (
    <>
      {!graph && <Loading />}
      <div className="graph-host" ref={host} aria-label="Memory network" />
      {fallback && graph && <SvgGraph {...{ graph, ranked, zoom, labels, active, select }} />}
    </>
  )
}
function SvgGraph(
  props: Pick<CanvasProps, 'labels' | 'active' | 'select'> & {
    graph: MultiDirectedGraph
    ranked: string[]
    zoom: number
  },
) {
  const { graph, ranked, zoom, active, select } = props
  const host = useRef<HTMLDivElement>(null)
  const [hover, setHover] = useState('')
  const [scroll, setScroll] = useState({ x: 0, y: 0 })
  const [size, setSize] = useState({ width: 0, height: 0 })
  const ctx = useMemo(() => document.createElement('canvas').getContext('2d'), [])
  useEffect(() => {
    const el = host.current!
    const observer = new ResizeObserver(() => {
      fit(graph, el)
      setSize({ width: el.clientWidth, height: el.clientHeight })
    })
    observer.observe(el)
    return () => observer.disconnect()
  }, [graph])
  const width = size.width * Math.max(zoom, 1),
    height = size.height * Math.max(zoom, 1)
  const points = useMemo(() => {
    const span = Math.min(size.width, size.height) * zoom
    const points = new Map<string, ScreenPoint>()
    for (const key of ranked) {
      const { x, y, size } = graph.getNodeAttributes(key)
      points.set(key, {
        x: width / 2 + x * span,
        y: height / 2 - y * span,
        r: size * Math.sqrt(zoom),
      })
    }
    return points
  }, [graph, ranked, size, width, height, zoom])
  // Keep the full SVG geometry stable while the viewport and focus change.
  const geometry = useMemo(
    () => (
      <g>
        {graph.mapEdges((id, _, source, target) => {
          const a = points.get(source)!,
            b = points.get(target)!
          return (
            <line
              key={id}
              x1={a.x}
              y1={a.y}
              x2={b.x}
              y2={b.y}
              stroke="var(--muted)"
              strokeOpacity=".6"
              strokeWidth="1.15"
            />
          )
        })}
        {graph.mapNodes((id, n) => {
          const { x, y, r } = points.get(id)!
          return (
            <circle
              key={id}
              cx={x}
              cy={y}
              r={r}
              fill={n.color}
              onClick={() => select(id)}
              onPointerEnter={() => setHover(id)}
              onPointerLeave={() => setHover('')}
              className="cursor-pointer"
            />
          )
        })}
      </g>
    ),
    [graph, points, select],
  )
  const left = Math.max(0, Math.min(scroll.x, width - size.width))
  const top = Math.max(0, Math.min(scroll.y, height - size.height))
  const visible = useMemo(() => {
    const result = new Map<string, ScreenPoint>()
    for (const [key, p] of points) {
      const x = p.x - left,
        y = p.y - top,
        r = p.r
      if (x + r < 0 || x - r > size.width || y + r < 0 || y - r > size.height) continue
      result.set(key, { x, y, r })
    }
    return result
  }, [points, left, top, size])
  const captions = placeLabels(graph, visible, ctx, { ...size, zoom }, props, hover)
  return (
    <div
      ref={host}
      className="graph-host overflow-auto"
      onScroll={({ currentTarget }) =>
        setScroll({ x: currentTarget.scrollLeft, y: currentTarget.scrollTop })
      }
    >
      <svg width={width} height={height}>
        {geometry}
        {(active === hover ? [active] : [active, hover]).map((id) => {
          const point = points.get(id)
          if (!point) return null
          return (
            <circle
              key={id}
              cx={point.x}
              cy={point.y}
              r={point.r}
              fill="none"
              stroke="currentColor"
              strokeWidth="2"
              pointerEvents="none"
            />
          )
        })}
        {captions.map(({ key, x, y, text, strong, forced }) => (
          <text
            key={key}
            x={x + left}
            y={y + top}
            textAnchor="middle"
            fill="currentColor"
            stroke="var(--bg)"
            strokeWidth="4"
            paintOrder="stroke"
            style={{ font: labelFont(strong) }}
            pointerEvents={forced ? 'none' : 'auto'}
            className={forced ? undefined : 'cursor-pointer'}
            onClick={forced ? undefined : () => select(key)}
          >
            {text}
          </text>
        ))}
      </svg>
    </div>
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
