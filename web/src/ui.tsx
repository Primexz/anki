import { useEffect, useLayoutEffect, useRef, useState, type ReactNode } from 'react'
import { CircleAlert, LoaderCircle, X } from 'lucide-react'
import { kinds, titleCase, type Kind, type Project } from './api'
export function Problem({ error }: { error: Error | null }) {
  return error ? (
    <div role="alert" className="error">
      <CircleAlert size={16} />
      {error.message}
    </div>
  ) : null
}
export function Loading() {
  return (
    <div className="flex items-center justify-center gap-2 p-6 muted" role="status">
      <LoaderCircle className="animate-spin" />
      Loading…
    </div>
  )
}
export function Brand() {
  return (
    <span className="brand">
      <img src="/anki.svg" alt="" width="26" height="26" />
      Anki
    </span>
  )
}
export function Dialog({
  title,
  children,
  close,
  wide = false,
  busy = false,
}: {
  title: string
  children: ReactNode
  close: () => void
  wide?: boolean
  busy?: boolean
}) {
  const ref = useRef<HTMLDialogElement>(null)
  // Close while still mounted so the browser can restore focus to the opener.
  useLayoutEffect(() => {
    const dialog = ref.current!
    dialog.showModal()
    dialog.querySelector<HTMLElement>('[data-focus]')?.focus()
    return () => dialog.close()
  }, [])
  return (
    <dialog
      aria-label={title}
      className={wide ? 'wide' : ''}
      ref={ref}
      onCancel={(e) => {
        e.preventDefault()
        e.stopPropagation()
        if (!busy) close()
      }}
      onClick={(e) => {
        if (!busy && e.target === ref.current) close()
      }}
    >
      <div>
        <header className="between">
          <h2>{title}</h2>
          <button
            className="icon"
            type="button"
            aria-label="Close dialog"
            disabled={busy}
            onClick={close}
          >
            <X />
          </button>
        </header>
        {children}
      </div>
    </dialog>
  )
}
export function KindLabel({ kind }: { kind: Kind }) {
  return (
    <span className="kind">
      <i style={{ backgroundColor: 'var(--' + kind + ')' }} />
      {titleCase(kind)}
    </span>
  )
}
export function KindOptions() {
  return kinds.map((k) => (
    <option key={k} value={k}>
      {titleCase(k)}
    </option>
  ))
}
export function ProjectOptions({ projects }: { projects: Project[] }) {
  return (
    <>
      <option value="">Shared</option>
      {projects.map((p) => (
        <option key={p.id} value={p.id}>
          {p.name}
        </option>
      ))}
    </>
  )
}
export function useDebounce(value: string) {
  const [delayed, set] = useState(value)
  useEffect(() => {
    const timer = setTimeout(() => set(value), 220)
    return () => clearTimeout(timer)
  }, [value])
  return delayed
}
export function Details({ data }: { data: unknown }) {
  return <pre className="details">{JSON.stringify(data, null, 2)}</pre>
}
