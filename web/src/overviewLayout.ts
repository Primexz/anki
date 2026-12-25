import type { Network, Project } from './api'

export type Point = { id: string; x: number; y: number; degree: number }
export type Group = Project & { points: Point[] }
export type Snapshot = { network: Network; projects: Project[] }

export type Relax = (points: Point[], links: { source: string; target: string }[]) => void

export function layout({ network, projects }: Snapshot, relax?: Relax): Group[] {
  const members = new Map<string, Network>()
  const names = new Map(projects.map(({ id, name }) => [id, name]))
  const scope = new Map<string, Network>()
  members.set('', { nodes: [], edges: [] })
  for (const id of names.keys()) members.set(id, { nodes: [], edges: [] })
  for (const node of network.nodes) {
    const id = node.project_id ?? ''
    if (!members.has(id)) members.set(id, { nodes: [], edges: [] })
    const group = members.get(id)!
    group.nodes.push(node)
    scope.set(node.id, group)
  }
  for (const edge of network.edges) {
    const group = scope.get(edge.source)
    if (group && group === scope.get(edge.target)) group.edges.push(edge)
  }

  return Array.from(members, ([id, group]) => ({
    id,
    name: id ? (names.get(id) ?? id) : 'Shared',
    points: layoutPoints(group, relax),
  })).sort((a, b) => b.points.length - a.points.length || a.id.localeCompare(b.id))
}

// Keep the topology in a unit circle, independent of the viewport and camera.
export function layoutPoints(network: Network, relax?: Relax): Point[] {
  const neighbors = new Map<string, string[]>()
  for (const node of network.nodes) neighbors.set(node.id, [])
  for (const { source, target } of network.edges) {
    if (source === target || !neighbors.has(source) || !neighbors.has(target)) continue
    neighbors.get(source)!.push(target)
    neighbors.get(target)!.push(source)
  }
  function byDegree(a: string, b: string) {
    return neighbors.get(b)!.length - neighbors.get(a)!.length || a.localeCompare(b)
  }

  // Visit each component breadth first, starting at its busiest node. Track
  // visited IDs only for positioning. Rendering uses the original edge list.
  const visited = new Set<string>()
  const points: Point[] = []
  const links = []
  for (const root of Array.from(neighbors.keys()).sort(byDegree)) {
    if (visited.has(root)) continue
    visited.add(root)
    const queue = [root]
    for (const source of queue) {
      const adjacent = neighbors.get(source)!
      for (const target of adjacent.sort(byDegree)) {
        if (relax && source < target) links.push({ source, target })
        if (visited.has(target)) continue
        visited.add(target)
        queue.push(target)
      }
      // A compact spiral keeps consecutive siblings close even for graphs
      // too large to simulate. Its pitch gives each node roughly equal area.
      const radius = Math.sqrt(points.length) * 0.58
      const angle = radius * Math.PI * 2
      points.push({
        id: source,
        x: radius * Math.cos(angle),
        y: radius * Math.sin(angle),
        degree: adjacent.length,
      })
    }
  }
  if (links.length) relax?.(points, links)
  let left = Infinity,
    right = -Infinity,
    top = Infinity,
    bottom = -Infinity
  for (const p of points) {
    left = Math.min(left, p.x)
    right = Math.max(right, p.x)
    top = Math.min(top, p.y)
    bottom = Math.max(bottom, p.y)
  }
  let extent = 0.85
  for (const p of points) {
    p.x -= (left + right) / 2
    p.y -= (top + bottom) / 2
    extent = Math.max(extent, Math.hypot(p.x, p.y))
  }
  for (const p of points) {
    p.x /= extent
    p.y /= extent
  }
  return points
}

// Compare row counts in landscape coordinates, then transpose for portrait.
// Compress the range of radii so even small projects keep readable headings.
export function pack(groups: Group[], width: number, height: number) {
  const portrait = height > width
  const w = Math.max(width, height)
  const h = Math.min(width, height)
  const radii = groups.map(({ points }) =>
    points.length ? 1 + Math.min(1, Math.log2(points.length) * 0.17) : 0.78,
  )
  let best = 0
  let result: { x: number; y: number; r: number; group: Group }[] = []
  const maxRows = Math.min(groups.length, Math.ceil(Math.sqrt((groups.length * h) / w) * 2), 64)
  for (let rows = 1; rows <= maxRows; rows++) {
    const lines = Array.from({ length: rows }, () => ({
      width: 0,
      height: 0,
      items: [] as number[],
    }))
    // Greedy shortest row keeps large and small bubbles interleaved.
    for (let i = 0; i < groups.length; i++) {
      const row = lines.reduce((a, b) => (a.width <= b.width ? a : b))
      row.items.push(i)
      row.width += radii[i] * 2 + 0.22
      row.height = Math.max(row.height, radii[i] * 2 + 0.22)
    }
    const used = lines.reduce((sum, row) => sum + row.height, 0)
    const scale = Math.min(w / Math.max(...lines.map((row) => row.width)), h / used)
    if (scale <= best) continue
    best = scale
    result = []
    let y = (h - used * scale) / 2
    for (const row of lines) {
      const cy = y + (row.height * scale) / 2
      let x = (w - row.width * scale) / 2
      for (const i of row.items) {
        const r = radii[i] * scale
        const cx = x + r + 0.11 * scale
        result.push({ x: portrait ? cy : cx, y: portrait ? cx : cy, r, group: groups[i] })
        x += 2 * r + 0.22 * scale
      }
      y += row.height * scale
    }
  }
  return result
}

// Each cell covers 4 × 4 CSS pixels. Mark nodes unconditionally, then claim free
// rectangles for labels without walking the list of visible nodes again.
export function labelGrid(width: number, height: number) {
  const cols = Math.ceil(width / 4),
    rows = Math.ceil(height / 4)
  const used = new Uint8Array(cols * rows)
  return (left: number, top: number, right: number, bottom: number, force = false) => {
    const x0 = Math.max(0, Math.floor(left / 4)),
      x1 = Math.min(cols, Math.ceil(right / 4))
    const y0 = Math.max(0, Math.floor(top / 4)),
      y1 = Math.min(rows, Math.ceil(bottom / 4))
    if (x1 <= x0 || y1 <= y0) return false
    if (!force) {
      for (let y = y0; y < y1; y++)
        for (let x = x0; x < x1; x++) if (used[y * cols + x]) return false
    }
    for (let y = y0; y < y1; y++) used.fill(1, y * cols + x0, y * cols + x1)
    return true
  }
}
