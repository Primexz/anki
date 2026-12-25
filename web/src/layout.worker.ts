import {
  forceSimulation,
  forceLink,
  forceX,
  forceY,
  forceManyBody,
  forceCollide,
  type SimulationLinkDatum,
} from 'd3-force'
import { MultiDirectedGraph } from 'graphology'
import { kinds, type Network } from './api'
self.onmessage = (event: MessageEvent<Network>) => self.postMessage(layout(event.data))
function layout(network: Network) {
  const graph = new MultiDirectedGraph()
  const nodes = network.nodes.slice().sort((a, b) => a.id.localeCompare(b.id))
  nodes.forEach((n) => graph.addNode(n.id))
  const edges = network.edges.filter((e) => graph.hasNode(e.source) && graph.hasNode(e.target))
  edges.forEach(({ source, target }) => graph.addEdge(source, target))
  const groups = new Map<string, number>()
  let count = 0
  for (const n of nodes) {
    if (groups.has(n.id) || !graph.degree(n.id)) continue
    const queue = [n.id]
    groups.set(n.id, count)
    for (const id of queue)
      for (const other of graph.neighbors(id)) {
        if (!groups.has(other)) {
          groups.set(other, count)
          queue.push(other)
        }
      }
    count++
  }
  const points = nodes.map((n) => {
    const component = groups.get(n.id)
    const group = component ?? kinds.indexOf(n.kind)
    const angle = group * 2.4 + 0.3
    const radius = component == null ? Math.sqrt(nodes.length) * 9 : Math.sqrt(group) * 110
    return {
      id: n.id,
      x: 0,
      y: 0,
      tx: Math.cos(angle) * radius,
      ty: Math.sin(angle) * radius * 0.76,
    }
  })
  points.forEach((p, i) => {
    p.x = p.tx + Math.cos(i * 2.4) * 20
    p.y = p.ty + Math.sin(i * 2.4) * 20
  })
  const sim = forceSimulation(points)
    .force(
      'links',
      forceLink<(typeof points)[number], SimulationLinkDatum<(typeof points)[number]>>(
        edges.map(({ source, target }) => ({ source, target })),
      )
        .id((p) => p.id)
        .distance((edge) => {
          const a = graph.degree(
            typeof edge.source === 'object' ? edge.source.id : String(edge.source),
          )
          const b = graph.degree(
            typeof edge.target === 'object' ? edge.target.id : String(edge.target),
          )
          return a >= 4 && b >= 4 ? 220 : 88
        })
        .strength(0.72),
    )
    .force('x', forceX<(typeof points)[number]>((p) => p.tx).strength(0.085))
    .force('y', forceY<(typeof points)[number]>((p) => p.ty).strength(0.16))
    .force('charge', forceManyBody().strength(-185))
    .force('collision', forceCollide(33))
    .stop()
  sim.tick(130)
  const xs = points.map((p) => p.x),
    ys = points.map((p) => p.y)
  const centerX = (Math.max(...xs) + Math.min(...xs)) / 2,
    centerY = (Math.max(...ys) + Math.min(...ys)) / 2
  const extent = Math.max(110, Math.max(...xs) - Math.min(...xs), Math.max(...ys) - Math.min(...ys))
  points.forEach(({ id, x, y }, i) => {
    const degree = graph.degree(id)
    const size =
      Math.max(3, 8 - Math.log2(1 + nodes.length / 20)) +
      Math.min(11, Math.sqrt(degree) * 2.1) +
      (nodes[i].importance === 'pinned' ? 3 : 0)
    graph.mergeNodeAttributes(id, { x: (x - centerX) / extent, y: (y - centerY) / extent, size })
  })
  return graph.mapNodes((id, { x, y, size }) => ({ id, x, y, size }))
}
