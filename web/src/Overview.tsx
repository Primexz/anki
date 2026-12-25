import {
  useEffect,
  useImperativeHandle,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type PointerEvent,
} from 'react'
import { ArrowUpRight } from 'lucide-react'
import { kinds, type Project, type Network } from './api'
import type { CanvasProps } from './Graph'
import { labelGrid, layout, pack, type Group } from './overviewLayout'
import { Loading } from './ui'
import './overview.css'

type Props = CanvasProps & { projects: Project[]; onFocusProject: (id: string) => void }
type Position = { x: number; y: number }
type Bubble = { x: number; y: number; r: number; group: Group }
const initial = { x: 0, y: 0, zoom: 1 }

function useGroups(network: Network, projects: Project[]) {
  const snapshot = useMemo(() => ({ network, projects }), [network, projects])
  const [result, setResult] = useState<{ snapshot: typeof snapshot; groups: Group[] }>()
  useEffect(() => {
    let worker: Worker
    function fallback() {
      setResult({ snapshot, groups: layout(snapshot) })
    }
    try {
      worker = new Worker(new URL('./overview.worker.ts', import.meta.url), { type: 'module' })
      worker.onmessage = ({ data }: MessageEvent<Group[]>) => {
        setResult({ snapshot, groups: data })
        worker.terminate()
      }
      worker.onerror = fallback
      worker.postMessage(snapshot)
    } catch {
      fallback()
    }
    return () => worker?.terminate()
  }, [snapshot])
  return result?.snapshot === snapshot ? result.groups : undefined
}

function zoomAt(view: typeof initial, factor: number, x = 0, y = 0) {
  const zoom = Math.min(64, Math.max(0.35, view.zoom * factor))
  const ratio = zoom / view.zoom
  return { zoom, x: x + (view.x - x) * ratio, y: y + (view.y - y) * ratio }
}

export function Overview({
  network,
  projects,
  onFocusProject,
  camera,
  select,
  active,
  light,
  labels,
}: Props) {
  const groups = useGroups(network, projects)
  const host = useRef<HTMLDivElement>(null)
  const canvas = useRef<HTMLCanvasElement>(null)
  const [size, setSize] = useState({ width: 0, height: 0 })
  const [view, setView] = useState(initial)
  const [hover, setHover] = useState('')
  useImperativeHandle(
    camera,
    () => ({
      scale: (factor) => setView((v) => zoomAt(v, 1 / factor)),
      fit: () => setView(initial),
    }),
    [],
  )
  useLayoutEffect(() => {
    const el = host.current!
    const observer = new ResizeObserver(() =>
      setSize({ width: el.clientWidth, height: el.clientHeight }),
    )
    observer.observe(el)
    function wheel(event: WheelEvent) {
      event.preventDefault()
      const rect = el.getBoundingClientRect()
      const factor = Math.exp(-Math.max(-1, Math.min(1, event.deltaY * 0.002)))
      setView((v) =>
        zoomAt(
          v,
          factor,
          event.clientX - rect.x - rect.width / 2,
          event.clientY - rect.y - rect.height / 2,
        ),
      )
      setHover('')
    }
    el.addEventListener('wheel', wheel, { passive: false })
    return () => {
      observer.disconnect()
      el.removeEventListener('wheel', wheel)
    }
  }, [])
  useEffect(() => {
    setView(initial)
    setHover('')
  }, [network])

  const { width, height } = size
  const packed = useMemo(() => pack(groups ?? [], width, height), [groups, width, height])
  const bubbles = useMemo(
    () =>
      packed.map(({ x, y, r, group }) => ({
        group,
        r: r * view.zoom,
        x: (x - width / 2) * view.zoom + width / 2 + view.x,
        y: (y - height / 2) * view.zoom + height / 2 + view.y,
      })),
    [packed, width, height, view],
  )
  const nodes = useMemo(() => new Map(network.nodes.map((n) => [n.id, n])), [network])
  const points = useMemo(() => {
    const map = new Map<string, Position & { r: number; bubble: Bubble }>()
    for (const bubble of bubbles) {
      const { group, x, y, r } = bubble
      const unit = Math.min(0.09, 0.26 / Math.sqrt(group.points.length))
      // Leave space for the fixed-size heading, even when the bubble shrinks.
      const spread = group.points.length < 4 ? 0.48 : 0.67
      const vertical = Math.min(spread * r, Math.max(0.27 * r, 0.71 * r - 24))
      for (const p of group.points) {
        map.set(p.id, {
          x: x + p.x * r * spread,
          y: y + 0.22 * r + p.y * vertical,
          bubble,
          r: Math.max(
            0.65,
            Math.min(
              9 + Math.min(5, Math.sqrt(p.degree) * 1.6),
              r * unit * (0.72 + Math.min(0.5, Math.sqrt(p.degree) * 0.17)),
            ),
          ),
        })
      }
    }
    return map
  }, [bubbles])

  // Repacking can move a zoomed selection across the viewport when the
  // inspector opens. Correct only on a new selection or pack, never on pan.
  const previous = useRef({ packed, active })
  useLayoutEffect(() => {
    if (previous.current.packed === packed && previous.current.active === active) return
    previous.current = { packed, active }
    setHover('')
    const p = points.get(active)
    if (!p) return
    if (p.x < p.r || p.y < p.r || p.x > width - p.r || p.y > height - p.r) {
      setView((v) => ({ ...v, x: v.x + width / 2 - p.x, y: v.y + height / 2 - p.y }))
    }
  }, [packed, active, points, width, height])

  useLayoutEffect(() => {
    const el = canvas.current!
    const ctx = el.getContext('2d')!
    const ratio = window.devicePixelRatio || 1
    if (el.width !== Math.round(width * ratio)) el.width = Math.round(width * ratio)
    if (el.height !== Math.round(height * ratio)) el.height = Math.round(height * ratio)
    ctx.setTransform(ratio, 0, 0, ratio, 0, 0)
    ctx.clearRect(0, 0, width, height)
    const css = getComputedStyle(document.documentElement)
    const colors = new Map(kinds.map((kind) => [kind, css.getPropertyValue('--' + kind).trim()]))
    const color = (id: string) => colors.get(nodes.get(id)!.kind)!
    const selected = hover || active
    let edges = 0
    const links = new Path2D(),
      cross = new Path2D(),
      highlighted = new Path2D()
    for (const { source, target } of network.edges) {
      const a = points.get(source),
        b = points.get(target)
      if (!a || !b) continue
      // Cull only when the entire segment lies past one side. A self-loop
      // extends two radii above its node, and a highlighted stroke needs 1px.
      const pad = source === target ? 2 * a.r + 1 : 1
      if (
        (a.x < -pad && b.x < -pad) ||
        (a.x > width + pad && b.x > width + pad) ||
        (a.y < -pad && b.y < -pad) ||
        (a.y > height + pad && b.y > height + pad)
      )
        continue
      const external = nodes.get(source)!.project_id !== nodes.get(target)!.project_id
      const path =
        selected === source || selected === target ? highlighted : external ? cross : links
      if (source === target) {
        path.moveTo(a.x + a.r, a.y - a.r)
        path.arc(a.x, a.y - a.r, a.r, 0, 2 * Math.PI)
      } else {
        path.moveTo(a.x, a.y)
        path.lineTo(b.x, b.y)
      }
      edges++
    }
    ctx.lineWidth = 1.15
    ctx.strokeStyle = light ? '#b5b5b5' : '#505050'
    ctx.stroke(links)
    ctx.setLineDash([5, 4])
    ctx.strokeStyle = css.getPropertyValue('--muted')
    ctx.stroke(cross)
    ctx.setLineDash([])
    if (points.has(selected)) {
      ctx.lineWidth = 1.8
      ctx.strokeStyle = color(selected)
      ctx.stroke(highlighted)
    }

    const visible: string[] = []
    const reserve = labels ? labelGrid(width, height) : undefined
    if (reserve) {
      for (const { x, y, r, group } of bubbles) {
        const cy = group.points.length ? y - 0.62 * r : y
        const half = Math.min(140, r * 0.8)
        reserve(x - half, cy - 24, x + half, cy + 24, true)
      }
    }
    for (const [id, { x, y, r }] of points) {
      if (x + r < 0 || y + r < 0 || x - r > width || y - r > height) continue
      visible.push(id)
      reserve?.(x - r, y - r, x + r, y + r, true)
      ctx.fillStyle = color(id)
      ctx.beginPath()
      ctx.arc(x, y, r, 0, Math.PI * 2)
      ctx.fill()
      if (id === active || id === hover) {
        ctx.beginPath()
        ctx.arc(x, y, r + 4, 0, Math.PI * 2)
        ctx.strokeStyle = id === active ? css.getPropertyValue('--fg') : color(id)
        ctx.lineWidth = id === active ? 2 : 1.5
        ctx.stroke()
      }
    }

    // Only label nodes with space to spare. Reserve the selected label first.
    ctx.font = '500 12px "Inter Variable", sans-serif'
    ctx.textAlign = 'center'
    ctx.lineJoin = 'round'
    ctx.lineWidth = 4
    ctx.strokeStyle = css.getPropertyValue('--panel')
    ctx.fillStyle = css.getPropertyValue('--text')
    let attempts = 0,
      drawn = 0
    function label(id: string) {
      const { x, y, r, bubble } = points.get(id)!
      if (id !== selected && r < 3.5) return
      attempts++
      const title = nodes.get(id)!.title
      const text = title.length > 23 ? title.slice(0, 22) + '…' : title
      const metrics = ctx.measureText(text)
      const half = metrics.width / 2 + 2
      const below = y + r + 17
      const above = y - r - 9
      let cx: number | undefined
      let cy = below + 6 <= height ? below : above
      // Use the narrowest chord across the label's height. Prefer a small
      // horizontal adjustment below the node before trying the other side.
      for (const baseline of [below, above]) {
        if (baseline < 13 || baseline + 6 > height) continue
        const dy =
          Math.max(
            Math.abs(baseline - metrics.actualBoundingBoxAscent - bubble.y),
            Math.abs(baseline + metrics.actualBoundingBoxDescent - bubble.y),
          ) + 2
        const room = Math.sqrt(Math.max(0, (bubble.r - 2) ** 2 - dy ** 2)) - half
        if (room < 0) continue
        const left = Math.max(half, bubble.x - room)
        const right = Math.min(width - half, bubble.x + room)
        const center = Math.max(left, Math.min(right, x))
        if (left > right || Math.abs(center - x) > 30) continue
        if (
          id !== selected &&
          !reserve?.(center - half, baseline - 13, center + half, baseline + 6)
        )
          continue
        cx = center
        cy = baseline
        break
      }
      if (id === selected) {
        cx ??= Math.max(half, Math.min(width - half, x))
        reserve?.(cx - half, cy - 13, cx + half, cy + 6, true)
      }
      if (cx === undefined) return
      drawn++
      ctx.strokeText(text, cx, cy)
      ctx.fillText(text, cx, cy)
    }
    if (visible.includes(selected)) {
      ctx.fillStyle = css.getPropertyValue('--fg')
      label(selected)
      ctx.fillStyle = css.getPropertyValue('--text')
    }
    for (const id of visible) {
      if (!labels || attempts >= 300 || drawn >= 100) break
      if (id !== selected) label(id)
    }
    el.dataset.visibleNodes = String(visible.length)
    el.dataset.renderedEdges = String(edges)
  }, [points, bubbles, width, height, network, nodes, light, hover, active, labels])

  function nearest(event: PointerEvent<HTMLCanvasElement>) {
    const rect = event.currentTarget.getBoundingClientRect()
    let nearest = '',
      distance = 18
    const x = event.clientX - rect.left,
      y = event.clientY - rect.top
    for (const [id, p] of points) {
      if (Math.abs(x - p.x) >= distance || Math.abs(y - p.y) >= distance) continue
      const d = Math.hypot(x - p.x, y - p.y)
      if (d < distance) {
        nearest = id
        distance = d
      }
    }
    return nearest
  }
  const pointers = useRef(new Map<number, Position>())
  const dragged = useRef(false)
  function move(event: PointerEvent<HTMLCanvasElement>) {
    const prev = pointers.current.get(event.pointerId)
    if (!prev) {
      setHover(nearest(event))
      return
    }
    const x = event.clientX,
      y = event.clientY
    const dx = x - prev.x,
      dy = y - prev.y
    if (!dragged.current && Math.hypot(dx, dy) < 4) return
    dragged.current = true
    pointers.current.set(event.pointerId, { x, y })
    const other = Array.from(pointers.current.entries()).find(([id]) => id !== event.pointerId)?.[1]
    if (other) {
      const factor =
        Math.hypot(x - other.x, y - other.y) /
        Math.max(1, Math.hypot(prev.x - other.x, prev.y - other.y))
      const rect = event.currentTarget.getBoundingClientRect()
      setView((v) => zoomAt(v, factor, other.x - rect.x - width / 2, other.y - rect.y - height / 2))
    } else {
      setView((v) => ({ ...v, x: v.x + dx, y: v.y + dy }))
    }
  }

  return (
    <div ref={host} className="graph-host overview" aria-label="Memory network">
      {!groups && <Loading />}
      <canvas
        ref={canvas}
        className={hover ? 'is-hovered' : ''}
        onPointerDown={(event) => {
          if (event.button !== 0) return
          event.currentTarget.setPointerCapture(event.pointerId)
          pointers.current.set(event.pointerId, { x: event.clientX, y: event.clientY })
          dragged.current = pointers.current.size > 1
          setHover('')
        }}
        onPointerMove={move}
        onPointerLeave={() => setHover('')}
        onPointerCancel={(event) => pointers.current.delete(event.pointerId)}
        onPointerUp={(event) => {
          if (pointers.current.delete(event.pointerId) && !dragged.current) select(nearest(event))
        }}
      />
      {bubbles.map(({ group, x, y, r }) => (
        <div
          key={group.id}
          className="overview-bubble"
          data-compact={r < 110}
          data-small={r < 56}
          data-project={group.id}
          data-active={points.get(active)?.bubble.group === group}
          style={{ left: x - r, top: y - r, width: r * 2, height: r * 2 }}
        >
          <button
            aria-label={'Focus ' + group.name}
            title={
              'Focus ' +
              group.name +
              ' · ' +
              group.points.length +
              (group.points.length === 1 ? ' memory' : ' memories')
            }
            style={{ top: group.points.length ? '19%' : '50%' }}
            onFocus={(event) => {
              if (event.currentTarget.matches(':focus-visible')) setView(initial)
            }}
            onClick={() => onFocusProject(group.id)}
          >
            <strong>{group.name}</strong>
            <small>
              {group.points.length} {group.points.length === 1 ? 'memory' : 'memories'}
            </small>
            <ArrowUpRight />
          </button>
        </div>
      ))}
    </div>
  )
}
