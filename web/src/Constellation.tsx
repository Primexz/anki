import { memo } from 'react'

// Decorative example only. Keep the original constellation's positions and seed.
const clusters = [
  // center, radius, point count, color
  [315, 220, 110, 33, 'fact'],
  [149, 153, 89, 21, 'decision'],
  [426, 86, 80, 24, 'procedure'],
  [525, 281, 85, 24, 'preference'],
  [166, 362, 91, 20, 'lesson'],
  [374, 422, 80, 22, 'note'],
  [37, 269, 40, 9, 'constraint'],
] as const

export const Constellation = memo(function Constellation() {
  let seed = 2743
  const rand = () => (seed = (seed * 16807) % 2147483647) / 2147483647
  const points = clusters.flatMap(([x, y, radius, count, kind]) =>
    Array.from({ length: count }, (_, i) => {
      const angle = rand() * Math.PI * 2
      const distance = i ? radius * (0.24 + 0.85 * Math.sqrt(rand())) : 0
      return {
        x: Math.round(x + Math.cos(angle) * distance),
        y: Math.round(y + Math.sin(angle) * distance),
        size: i ? 1.5 + 5 * rand() ** 3 : 11,
        hub: i === 0,
        kind,
      }
    }),
  )

  // One path per color connects nearby points and bridges neighboring hubs.
  const links = new Map<string, string>()
  points.forEach((a, i) => {
    let path = links.get(a.kind) ?? ''
    for (let j = 0; j < i; j++) {
      const b = points[j]
      const limit = a.hub && b.hub ? 260 : a.kind !== b.kind ? 70 : b.hub ? 105 : 65
      if (Math.hypot(a.x - b.x, a.y - b.y) <= limit) path += `M${a.x} ${a.y}L${b.x} ${b.y}`
    }
    links.set(a.kind, path)
  })

  return (
    <svg className="sky-art" viewBox="-30 -20 670 550" aria-hidden="true" focusable="false">
      {clusters.map(([x, y, radius, , kind]) => (
        <g key={kind} color={`var(--${kind})`}>
          <radialGradient id={`glow-${kind}`}>
            <stop stopColor="currentColor" stopOpacity=".26" />
            <stop offset="1" stopColor="currentColor" stopOpacity="0" />
          </radialGradient>
          <circle cx={x} cy={y} r={radius * 1.65} fill={`url(#glow-${kind})`} />
          <circle
            cx={x}
            cy={y}
            r={radius * 0.86}
            fill="none"
            stroke="currentColor"
            strokeDasharray="2 6"
            opacity=".42"
          />
        </g>
      ))}
      {Array.from(links, ([kind, path]) => (
        <path
          key={kind}
          d={path}
          stroke={`var(--${kind})`}
          strokeWidth=".9"
          vectorEffect="non-scaling-stroke"
          opacity=".42"
        />
      ))}
      {points.map(({ x, y, size, kind }, i) => (
        <circle
          key={i}
          cx={x}
          cy={y}
          r={size}
          color={`var(--${kind})`}
          fill="currentColor"
          stroke="currentColor"
          strokeOpacity=".2"
          strokeWidth={size * 1.5}
          paintOrder="stroke"
        />
      ))}
    </svg>
  )
})
