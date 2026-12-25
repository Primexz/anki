import type { Network } from './api'
import { simulationFor } from './graphLayout'
import { layoutPoints } from './overviewLayout'

self.onmessage = ({ data }: MessageEvent<Network>) => {
  // Graph has one layout even when links span several projects.
  const points = layoutPoints(data, simulationFor(data.nodes.length))
  const pinned = new Set(data.nodes.filter((n) => n.importance === 'pinned').map((n) => n.id))
  const base = Math.max(3, 8 - Math.log2(1 + data.nodes.length / 20))
  self.postMessage(
    points.map(({ id, x, y, degree }) => {
      const size = base + Math.min(11, Math.sqrt(degree) * 2.1) + (pinned.has(id) ? 3 : 0)
      // Sigma and the SVG fallback use a centered unit square with y pointing up.
      return { id, x: x / 2, y: -y / 2, size }
    }),
  )
}
