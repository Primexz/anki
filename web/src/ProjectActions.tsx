import { useEffect, useLayoutEffect, useRef, useState } from 'react'
import { useQueryClient } from '@tanstack/react-query'
import { Copy, Ellipsis, Pencil, Trash2 } from 'lucide-react'
import { api, ApiError, type Project } from './api'
import { Dialog, Loading, Problem } from './ui'

type ActionProps = {
  project: Project
  changed: (updated: Project | null) => Promise<void>
}
type DialogProps = ActionProps & { close: () => void }
type Preview = Project & {
  counts: { active: number; archived: number; superseded: number; total: number }
  preview_token: string
}

const path = (project: Project) => '/projects/' + encodeURIComponent(project.id)

export function ProjectActions({ project, changed, copied }: ActionProps & { copied: () => void }) {
  const trigger = useRef<HTMLButtonElement>(null)
  const menu = useRef<HTMLDivElement>(null)
  const [start, open] = useState<number>()
  const [dialog, show] = useState<'rename' | 'copy' | 'delete'>()
  const expanded = start !== undefined
  function dismiss() {
    open(undefined)
    trigger.current?.focus()
  }
  useLayoutEffect(() => {
    if (start === undefined) return
    const list = menu.current!
    Array.from(list.querySelectorAll('button')).at(start)?.focus()
    function outside(e: Event) {
      const target = e.target as Node
      if (!list.contains(target) && !trigger.current?.contains(target)) open(undefined)
    }
    document.addEventListener('pointerdown', outside)
    document.addEventListener('focusin', outside)
    return () => {
      document.removeEventListener('pointerdown', outside)
      document.removeEventListener('focusin', outside)
    }
  }, [start])

  async function copy() {
    dismiss()
    try {
      await navigator.clipboard.writeText(project.id)
      if (trigger.current) copied()
    } catch {
      show('copy')
    }
  }
  const props = { project, changed, close: () => show(undefined) }
  return (
    <>
      <button
        ref={trigger}
        type="button"
        className="icon"
        title="Project actions"
        aria-label="Project actions"
        aria-haspopup="menu"
        aria-expanded={expanded}
        aria-controls={expanded ? 'project-actions' : undefined}
        onClick={() => open(expanded ? undefined : 0)}
        onKeyDown={(e) => {
          if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
            e.preventDefault()
            open(e.key === 'ArrowDown' ? 0 : -1)
          }
        }}
      >
        <Ellipsis />
      </button>
      {expanded && (
        <div
          id="project-actions"
          className="project-menu surface"
          role="menu"
          aria-label="Project actions"
          ref={menu}
          onKeyDown={(e) => {
            if (e.key === 'Tab') {
              dismiss()
              return
            }
            const items = Array.from(e.currentTarget.querySelectorAll('button'))
            const index = items.indexOf(document.activeElement as HTMLButtonElement)
            switch (e.key) {
              case 'Escape':
                dismiss()
                break
              case 'ArrowDown':
                items[(index + 1) % items.length].focus()
                break
              case 'ArrowUp':
                items.at(index - 1)?.focus()
                break
              case 'Home':
                items[0].focus()
                break
              case 'End':
                items.at(-1)?.focus()
                break
              default:
                return
            }
            e.preventDefault()
            e.stopPropagation()
          }}
        >
          <button
            role="menuitem"
            tabIndex={-1}
            onClick={() => {
              dismiss()
              show('rename')
            }}
          >
            <Pencil /> Rename project
          </button>
          <button role="menuitem" tabIndex={-1} onClick={copy}>
            <Copy /> Copy project ID
          </button>
          <hr />
          <button
            role="menuitem"
            tabIndex={-1}
            className="project-danger"
            onClick={() => {
              dismiss()
              show('delete')
            }}
          >
            <Trash2 /> Delete project
          </button>
        </div>
      )}
      {dialog === 'rename' && <RenameProject {...props} />}
      {dialog === 'delete' && <DeleteProject {...props} />}
      {dialog === 'copy' && (
        <Dialog title="Copy project ID" close={props.close}>
          <div className="stack">
            <p>Clipboard unavailable. Select and copy the project ID manually.</p>
            <label>
              Project ID
              <input data-focus readOnly value={project.id} onFocus={(e) => e.target.select()} />
            </label>
          </div>
        </Dialog>
      )}
    </>
  )
}

function useProjectWrite() {
  const client = useQueryClient()
  const locked = useRef(false)
  const [pending, setPending] = useState(false)
  const [error, setError] = useState<Error | null>(null)
  async function submit(write: () => Promise<void>, stale?: () => void) {
    if (locked.current) return
    locked.current = true
    setPending(true)
    setError(null)
    try {
      await write()
    } catch (e) {
      if (e instanceof ApiError && (e.status === 404 || e.status === 409))
        void client.invalidateQueries({ queryKey: ['projects'] })
      if (stale && e instanceof ApiError && e.status === 409 && e.code === 'stale_preview') stale()
      else setError(e as Error)
    } finally {
      locked.current = false
      setPending(false)
    }
  }
  return { pending, error, submit, clear: () => setError(null) }
}

function RenameProject({ project, changed, close }: DialogProps) {
  const write = useProjectWrite()
  const [expected, setExpected] = useState(project.name)
  const [draft, setDraft] = useState(project.name)
  const name = draft.trim()
  const stale = expected !== project.name
  const invalid = new TextEncoder().encode(name).length > 128
  const disabled = !name || invalid || stale || name === project.name || write.pending
  return (
    <Dialog title="Rename project" close={close} busy={write.pending}>
      <form
        className="stack"
        onSubmit={(e) => {
          e.preventDefault()
          if (disabled) return
          void write.submit(async () => {
            const updated = await api<Project>(path(project), 'PATCH', {
              name,
              expected_name: expected,
            })
            await changed(updated)
            close()
          })
        }}
      >
        <label>
          Project name
          <input
            data-focus
            required
            value={draft}
            disabled={write.pending}
            aria-invalid={invalid || !!write.error}
            onFocus={(e) => e.target.select()}
            onChange={(e) => {
              write.clear()
              setExpected(project.name)
              setDraft(e.target.value)
            }}
          />
        </label>
        {invalid && (
          <p className="error" role="alert">
            Project names can be at most 128 bytes.
          </p>
        )}
        {stale ? (
          <p role="alert" className="error">
            This project was renamed to “{project.name}”. Edit the name to try again.
          </p>
        ) : (
          <Problem error={write.error} />
        )}
        <p className="muted">
          Unlinked Git repositories use the repository name for capture. Future captures may
          recreate the old project. Link the repository by project ID to keep saving here.
        </p>
        <footer>
          <button type="button" disabled={write.pending} onClick={close}>
            Cancel
          </button>
          <button className="primary" disabled={disabled}>
            {write.pending ? 'Renaming…' : 'Rename project'}
          </button>
        </footer>
      </form>
    </Dialog>
  )
}

function DeleteProject({ project, changed, close }: DialogProps) {
  const client = useQueryClient()
  const write = useProjectWrite()
  const [preview, setPreview] = useState<Preview>()
  const [error, setError] = useState<Error | null>(null)
  const [attempt, retry] = useState(0)
  const [stale, setStale] = useState(false)
  const [confirmation, confirm] = useState('')
  const url = path(project)
  // Only opening the dialog, retrying or a stale token should replace the reviewed snapshot.
  useEffect(() => {
    let current = true
    api<Preview>(url + '/deletion-preview').then(
      (data) => {
        if (current) setPreview(data)
      },
      (e) => {
        if (current) setError(e)
        if (e instanceof ApiError && e.status === 404)
          void client.invalidateQueries({ queryKey: ['projects'] })
      },
    )
    return () => {
      current = false
    }
  }, [url, attempt, client])

  function refresh() {
    setPreview(undefined)
    setError(null)
    confirm('')
    retry((n) => n + 1)
  }
  const disabled = !preview || confirmation !== preview.name || write.pending
  return (
    <Dialog title="Delete project" close={close} busy={write.pending}>
      <form
        className="stack"
        onSubmit={(e) => {
          e.preventDefault()
          if (!preview || disabled) return
          void write.submit(
            async () => {
              await api(url, 'DELETE', {
                confirm_name: confirmation,
                preview_token: preview.preview_token,
              })
              await changed(null)
            },
            () => {
              setStale(true)
              refresh()
            },
          )
        }}
      >
        {stale && (
          <p role="alert" className="error">
            This project changed. Review the updated counts and type the name again.
          </p>
        )}
        {error ? (
          <Problem error={error} />
        ) : !preview ? (
          <Loading />
        ) : (
          <>
            <p>
              Permanently delete the project{' '}
              <strong className="whitespace-pre-wrap">“{preview.name}”</strong> and{' '}
              <strong>
                {preview.counts.total} {preview.counts.total === 1 ? 'memory' : 'memories'}
              </strong>
              ? This cannot be undone.
            </p>
            <dl className="project-counts">
              <div>
                <dt>Active</dt>
                <dd>{preview.counts.active}</dd>
              </div>
              <div>
                <dt>Archived</dt>
                <dd>{preview.counts.archived}</dd>
              </div>
              <div>
                <dt>Superseded</dt>
                <dd>{preview.counts.superseded}</dd>
              </div>
            </dl>
            <label>
              Type <strong className="whitespace-pre-wrap">{preview.name}</strong> to confirm
              <input
                autoFocus
                autoComplete="off"
                autoCapitalize="none"
                spellCheck={false}
                disabled={write.pending}
                value={confirmation}
                onChange={(e) => {
                  write.clear()
                  confirm(e.target.value)
                }}
              />
            </label>
            <Problem error={write.error} />
          </>
        )}
        <footer>
          <button type="button" onClick={close} disabled={write.pending}>
            Cancel
          </button>
          {error ? (
            <button type="button" onClick={refresh}>
              Retry
            </button>
          ) : (
            <button className="project-danger" disabled={disabled}>
              {write.pending ? 'Deleting…' : 'Delete project'}
            </button>
          )}
        </footer>
      </form>
    </Dialog>
  )
}
