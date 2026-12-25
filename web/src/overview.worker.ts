import { simulationFor } from './graphLayout'
import { layout, type Snapshot } from './overviewLayout'

self.onmessage = ({ data }: MessageEvent<Snapshot>) => {
  self.postMessage(layout(data, simulationFor(data.network.nodes.length)))
}
