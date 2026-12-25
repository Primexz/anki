import { forceSimulation, forceLink, forceX, forceY, forceCollide, forceManyBody } from 'd3-force'
import { layout, type Point, type Snapshot } from './overviewLayout'

self.onmessage = ({ data }: MessageEvent<Snapshot>) => {
  // Share one simulation budget across the snapshot. At very low tick counts
  // the deterministic breadth-first layout gives a better result than partial relaxation.
  const ticks = Math.min(65, Math.floor(12000 / Math.max(1, data.network.nodes.length)))
  if (ticks < 8) return self.postMessage(layout(data))
  self.postMessage(
    layout(data, (points, links) => {
      // Limit force work on dense or very large components.
      if (points.length > 500 || links.length > 2500) return
      const simulation = forceSimulation(points)
        .force(
          'links',
          forceLink<Point, (typeof links)[number]>(links)
            .id((p) => p.id)
            .distance(1.6),
        )
        .force('x', forceX().strength(0.06))
        .force('y', forceY().strength(0.06))
        .force('charge', forceManyBody().strength(-0.25))
        .force('space', forceCollide(0.65).iterations(2))
        .stop()
      simulation.tick(ticks)
    }),
  )
}
