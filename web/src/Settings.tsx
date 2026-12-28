import { useState, type ReactNode } from 'react'
import { useMutation, useQuery } from '@tanstack/react-query'
import { DatabaseBackup, Download, KeyRound, RefreshCw, ShieldCheck, Trash2 } from 'lucide-react'
import { api, endpoint, titleCase, useAction, when, type MaintenanceStatus } from './api'
import { Loading, Problem } from './ui'
import { QueryError } from './Browse'
import { useCredentials } from './Maintenance'

function SettingsGroup({
  title,
  description,
  children,
}: {
  title: string
  description: ReactNode
  children: ReactNode
}) {
  return (
    <section className="section settings-group" aria-label={title}>
      <div>
        <h2>{title}</h2>
        <p>{description}</p>
      </div>
      <div className="settings-fields">{children}</div>
    </section>
  )
}

function Metrics({ rows }: { rows: [string, ReactNode][] }) {
  return (
    <dl className="metrics">
      {rows.map(([label, value]) => (
        <div key={label}>
          <dt>{label}</dt>
          <dd>{value}</dd>
        </div>
      ))}
    </dl>
  )
}

const maintenancePath = '/admin/maintenance'
const maintenanceFeedback = {
  test: ['Testing connection…', 'Connection successful.'],
  pause: ['Pausing maintenance…', 'Maintenance paused.'],
  resume: ['Resuming maintenance…', 'Maintenance resumed.'],
  run: ['Requesting a run…', 'Maintenance run requested.'],
  reorganize: ['Requesting reorganization…', 'Reorganization requested.'],
}
const responseHints = new Map([
  ['empty_content', 'The model returned an empty reply. Check that it supports text output.'],
  ['truncated', 'The reply was cut short. Check the model’s output token limit.'],
  ['refused', 'The provider refused or filtered the reply. Review its content policy.'],
  ['invalid_envelope', 'Unexpected response format. Check the provider’s chat API compatibility.'],
  ['invalid_json', 'The model returned invalid JSON. Check its JSON output support.'],
  [
    'invalid_actions',
    'The proposed actions failed validation. Check the model’s structured output support.',
  ],
  ['response_too_large', 'The reply was too large. Check the model’s output limit.'],
])

const rejectionReasons = new Map([
  ['outside_review', 'A proposed change referred to a memory outside this review.'],
  ['conflicting_actions', 'The proposed changes conflicted with each other.'],
  ['protected_change', 'A proposed change would affect protected content or relationships.'],
  ['unsafe_content', 'The proposed content failed a safety check.'],
  ['invalid_change', 'A proposed change was invalid.'],
  ['change_conflict', 'A proposed change conflicted with the current library.'],
])

function maintenanceError({ last_error, last_error_detail }: MaintenanceStatus) {
  if (last_error === 'proposal_rejected') {
    const reason =
      rejectionReasons.get(last_error_detail ?? '') ?? 'The proposed changes were rejected.'
    return `${reason} No changes from this review were applied.`
  }
  if (last_error !== 'invalid_provider_response') return last_error
  return (
    responseHints.get(last_error_detail ?? '') ??
    'Invalid provider response. Check model compatibility.'
  )
}

function BackgroundMaintenance() {
  const status = useQuery({
    queryKey: ['background-maintenance'],
    queryFn: () => api<MaintenanceStatus>(maintenancePath),
    refetchInterval: 10000,
  })
  const action = useMutation({
    mutationFn: (command: keyof typeof maintenanceFeedback) =>
      api(maintenancePath + '/' + command, 'POST', {}),
    // A failed test or run can also change the provider state and request count.
    onSettled: () => status.refetch(),
  })
  const data = status.data
  const busy = action.isPending || status.isError
  const canRun = data?.enabled && !data.paused && data.state === 'idle'
  const format = (n: number) => n.toLocaleString()
  return (
    <SettingsGroup
      title="Background maintenance"
      description="When enabled, the server sends related memories, including older notes, to the configured model for review. Local indexing and health checks always run."
    >
      <QueryError query={status} />
      {status.isLoading && <Loading />}
      {data && (
        <>
          <p>
            <strong>{titleCase(data.state)}</strong>
            {data.paused && data.state !== 'paused' && ' · Paused'}
            {' · ' + (data.provider_host || 'No provider') + ' · ' + (data.model || 'No model')}
          </p>
          {!data.enabled && (
            <p>Enable maintenance in the server configuration to review memories.</p>
          )}
          {data.last_error && (
            <p className="error" aria-live="polite">
              {data.state === 'running' ? 'Previous attempt failed' : 'Last error'} ·{' '}
              {maintenanceError(data)}
            </p>
          )}
          <div className="settings-actions maintenance-actions">
            <button
              aria-describedby="connection-help"
              disabled={busy || !data.provider_host || !data.model}
              onClick={() => action.mutate('test')}
            >
              Test connection
            </button>
            <button
              disabled={busy || !data.enabled}
              onClick={() => action.mutate(data.paused ? 'resume' : 'pause')}
            >
              {data.paused ? 'Resume' : 'Pause'}
            </button>
            <button disabled={busy || !canRun} onClick={() => action.mutate('run')}>
              Run now
            </button>
            <button
              disabled={busy || !canRun}
              onClick={() => {
                if (
                  confirm(
                    'Request a review of the entire library, including older notes? This may use multiple model requests.',
                  )
                )
                  action.mutate('reorganize')
              }}
            >
              Reorganize
            </button>
          </div>
          <small id="connection-help">The connection test sends only synthetic data.</small>
          {(action.isPending || action.isSuccess) && (
            <p role="status">{maintenanceFeedback[action.variables][action.isPending ? 0 : 1]}</p>
          )}
          <Problem error={action.error} />
          <Metrics
            rows={[
              [
                'Pending',
                format(data.pending) +
                  (data.oldest_pending_at ? ' · oldest since ' + when(data.oldest_pending_at) : ''),
              ],
              ['Next run', data.next_run_at ? when(data.next_run_at) : 'Not scheduled'],
              ['Last success', data.last_success_at ? when(data.last_success_at) : 'None recorded'],
              [
                'Changes',
                `${format(data.links_created)} links created · ${format(data.updated)} updated · ${format(data.merged)} merged · ${format(data.archived)} archived`,
              ],
              [
                'Requests today',
                `${format(data.requests_today)} of ${format(data.daily_requests)}`,
              ],
              [
                'Tokens',
                `${format(data.input_tokens)} input · ${format(data.output_tokens)} output`,
              ],
              ['Context window', `${format(data.context_window)} tokens`],
              [
                'Context usage',
                `${format(data.average_context_tokens)} tokens on average · ${format(data.peak_context_tokens)} peak`,
              ],
            ]}
          />
        </>
      )}
    </SettingsGroup>
  )
}

function Credentials() {
  const list = useCredentials()
  const [token, show] = useState('')
  const action = useAction()
  return (
    <SettingsGroup
      title="Agent credentials"
      description="Issue a separate token for each coding agent. Revoking a token stops that agent's access."
    >
      <QueryError query={list} />
      {list.isLoading && <Loading />}
      {list.data?.credentials.length === 0 && <p>No agent credentials.</p>}
      <ul className="credential-list">
        {list.data?.credentials.map((c) => (
          <li key={c.id}>
            <div id={'credential-' + c.id}>
              <strong>{c.name}</strong>
              <small>{c.id}</small>
            </div>
            <button
              title={'Revoke ' + c.name}
              aria-describedby={'credential-' + c.id}
              disabled={action.isPending}
              onClick={() => {
                if (confirm('Revoke access for ' + c.name + '?'))
                  action.mutate(async () => {
                    await api('/admin/credentials/' + c.id, 'DELETE')
                    show('')
                  })
              }}
            >
              <Trash2 />
              Revoke
            </button>
          </li>
        ))}
      </ul>
      {token ? (
        <div className="stack">
          <strong role="status">Copy this token now. It is only shown once.</strong>
          <input
            aria-label="New agent token"
            readOnly
            value={token}
            onFocus={(e) => e.target.select()}
          />
          <button className="self-start" onClick={() => show('')}>
            Dismiss token
          </button>
        </div>
      ) : (
        <form
          className="settings-line"
          onSubmit={(e) => {
            e.preventDefault()
            const name = new FormData(e.currentTarget).get('name')
            action.mutate(async () =>
              show((await api<{ token: string }>('/admin/credentials', 'POST', { name })).token),
            )
          }}
        >
          <input
            aria-label="Credential name"
            placeholder="Credential name"
            name="name"
            required
            maxLength={128}
          />
          <button disabled={action.isPending}>
            <KeyRound />
            Issue token
          </button>
        </form>
      )}
      <Problem error={action.error} />
    </SettingsGroup>
  )
}
type Embeddings = {
  model: string
  enabled: boolean
  installed: boolean
  available: boolean
  vectors: number
  pending: number
  retrying: number
}
function EmbeddingsPanel() {
  const status = useQuery({
    queryKey: ['embeddings'],
    queryFn: () => api<Embeddings>('/admin/embeddings'),
    refetchInterval: 10000,
  })
  const data = status.data
  const action = useAction()
  const choices = data?.installed
    ? [data.enabled ? 'disable' : 'enable', ...(data.enabled ? ['rebuild'] : []), 'remove']
    : ['install']
  return (
    <SettingsGroup
      title="Local embeddings"
      description="Enable semantic search with a model that runs on this server."
    >
      <QueryError query={status} />
      {status.isLoading && <Loading />}
      {data && (
        <>
          <p>
            <strong>
              {data.enabled ? 'Enabled' : data.installed ? 'Disabled' : 'Not installed'}
            </strong>
            {' · '}
            {data.model}
          </p>
          {data.enabled && (
            <p>
              {data.vectors} vectors · {data.pending} pending · {data.retrying} retrying
            </p>
          )}
          {data.available ? (
            <div className="flex gap-2 flex-wrap">
              {choices.map((c) => (
                <button
                  key={c}
                  disabled={action.isPending}
                  onClick={() => {
                    if (c === 'remove' && !confirm('Remove the model and its vectors?')) return
                    if (
                      c === 'install' &&
                      !confirm('Download and install the embedding model on the server?')
                    )
                      return
                    action.mutate(() => api('/admin/embeddings/' + c, 'POST', {}))
                  }}
                >
                  {titleCase(c)}
                </button>
              ))}
            </div>
          ) : (
            <p>This server was built without semantic search support.</p>
          )}
        </>
      )}
      {action.isPending && <p role="status">Updating embeddings…</p>}
      <Problem error={action.error} />
    </SettingsGroup>
  )
}
export function Settings() {
  const [path, set] = useState('')
  const backup = useAction()
  const reindex = useAction()
  return (
    <section className="page settings-page">
      <h1>Settings</h1>
      <OverviewPanel />
      <BackgroundMaintenance />
      <Credentials />
      <SettingsGroup
        title="Backups"
        description="Create a verified database snapshot on this server or verify an existing backup."
      >
        <div className="flex gap-2 flex-wrap">
          <button
            disabled={backup.isPending}
            onClick={() =>
              backup.mutate(async () =>
                set(
                  (await api<{ path: string }>('/admin/backup', 'POST', { action: 'create' })).path,
                ),
              )
            }
          >
            <DatabaseBackup />
            Create backup
          </button>
          <a className="button" download="anki-export.json" href={endpoint + '/admin/export'}>
            <Download />
            Export JSON
          </a>
        </div>
        <form
          className="settings-line"
          onSubmit={(event) => {
            event.preventDefault()
            if (path.trim() && !backup.isPending)
              backup.mutate(() => api('/admin/backup', 'POST', { action: 'verify', path }))
          }}
        >
          <input
            aria-label="Backup file"
            disabled={backup.isPending}
            placeholder="Backup file name or path"
            value={path}
            onChange={(e) => {
              backup.reset()
              set(e.target.value)
            }}
          />
          <button disabled={!path.trim() || backup.isPending}>
            <ShieldCheck />
            Verify
          </button>
        </form>
        {backup.isPending && <p role="status">Checking backup…</p>}
        {backup.isSuccess && <p role="status">Backup verified.</p>}
        <Problem error={backup.error} />
      </SettingsGroup>
      <EmbeddingsPanel />
      <SettingsGroup
        title="Search index"
        description="Rebuild the keyword index from stored memories. Search may be unavailable briefly."
      >
        <button
          className="self-start"
          disabled={reindex.isPending}
          onClick={() => reindex.mutate(() => api('/admin/reindex', 'POST', {}))}
        >
          <RefreshCw />
          Rebuild index
        </button>
        {reindex.isPending && <p role="status">Rebuilding index…</p>}
        {reindex.isSuccess && <p role="status">Index rebuilt.</p>}
        <Problem error={reindex.error} />
      </SettingsGroup>
    </section>
  )
}

const clientDefaults = [
  ['session_budget', 'Startup', 1000],
  ['prompt_budget', 'Per prompt', 500],
  ['default_budget', 'MCP default', 2000],
  ['max_budget', 'MCP maximum', 16000],
  ['default_limit', 'MCP result limit', 10],
] as const
type ClientBudgets = Partial<Record<(typeof clientDefaults)[number][0], number | null>>

function AgentContext({ budgets }: { budgets?: ClientBudgets }) {
  return (
    <SettingsGroup
      title="Agent context"
      description={
        <>
          {budgets
            ? 'These settings apply to clients sharing the server’s Anki home.'
            : 'This server did not report client budgets. Showing built-in defaults.'}{' '}
          Remote clients have their own settings. Run{' '}
          <code className="whitespace-nowrap">anki-client hooks doctor</code> on each client to check.
        </>
      }
    >
      <Metrics
        rows={clientDefaults.map(([key, label, fallback]) => {
          const configured = budgets?.[key]
          const value = configured ?? fallback
          const unit = key === 'default_limit' ? 'result' : 'token'
          return [
            label,
            <span className="budget-value">
              {value.toLocaleString()} {unit}
              {value === 1 ? '' : 's'}{' '}
              <small>{configured == null ? 'Built-in default' : 'Server home config'}</small>
            </span>,
          ]
        })}
      />
    </SettingsGroup>
  )
}

const numericSettings = [
  ['interval_hours', 'Backup interval (hours)', 1, 87600],
  ['retention_days', 'Daily retention (days)', 1, 36500],
  ['retention_weeks', 'Weekly retention (weeks)', 0, 5200],
  ['default_token_budget', 'Default token budget', 1, 100000],
  ['default_limit', 'Default result limit', 1, 100],
] as const
type Preferences = Record<(typeof numericSettings)[number][0], number> & { backup_enabled: boolean }
type Overview = Preferences & {
  client_budgets?: ClientBudgets
  active: number
  archived: number
  superseded: number
  sections: number
  mutations: number
  pending_jobs: number
  database_bytes: number
  wal_bytes: number
  backup_last_success: number
  search_count: number
  empty_searches: number
  recall_tokens: number
}
function OverviewPanel() {
  const overview = useQuery({
    queryKey: ['overview'],
    queryFn: () => api<Overview>('/admin/overview'),
    refetchInterval: 15000,
  })
  const data = overview.data
  const save = useAction()
  const [changes, set] = useState<Partial<Preferences>>({})
  if (!data) return overview.error ? <QueryError query={overview} /> : <Loading />
  const values = { ...data, ...changes }
  const changed = Object.entries(changes).filter(([k, v]) => v !== data[k as keyof Preferences])
  const mb = (n: number) => (n / 1048576).toFixed(2) + ' MiB'
  const metrics: [string, string][] = [
    [
      'Library',
      data.active + ' active · ' + data.archived + ' archived · ' + data.superseded + ' superseded',
    ],
    ['Index', data.sections + ' sections · ' + data.pending_jobs + ' pending jobs'],
    ['Storage', mb(data.database_bytes) + ' database · ' + mb(data.wal_bytes) + ' WAL'],
    ['Activity', data.mutations + ' changes'],
    [
      'Since startup',
      data.search_count +
        ' searches · ' +
        data.empty_searches +
        ' empty · ' +
        data.recall_tokens +
        ' recall tokens',
    ],
    [
      'Last backup',
      data.backup_last_success
        ? new Date(data.backup_last_success * 1000).toLocaleString()
        : 'None recorded',
    ],
  ]
  return (
    <>
      <SettingsGroup
        title="Server health"
        description="Memory counts, storage and search activity across this server."
      >
        <QueryError query={overview} />
        <Metrics rows={metrics} />
      </SettingsGroup>
      <SettingsGroup
        title="Server defaults"
        description="Set the automatic backup schedule and retention. Requests can override the search defaults."
      >
        <form
          onChange={() => save.reset()}
          onSubmit={(e) => {
            e.preventDefault()
            if (!changed.length || save.isPending) return
            save.mutate(async () => {
              await api('/admin/settings', 'PUT', Object.fromEntries(changed))
              set({})
              await overview.refetch()
            })
          }}
        >
          <fieldset disabled={save.isPending} className="stack">
            <legend className="sr-only">Backup and search settings</legend>
            <label className="inline">
              <input
                type="checkbox"
                checked={values.backup_enabled}
                onChange={(e) => set({ ...changes, backup_enabled: e.target.checked })}
              />
              Automatic backups
            </label>
            <div className="defaults-fields">
              {numericSettings.map(([key, label, min, max]) => (
                <label key={key}>
                  {label}
                  <input
                    type="number"
                    min={min}
                    max={max}
                    required
                    value={Number.isNaN(values[key]) ? '' : values[key]}
                    onChange={(e) => set({ ...changes, [key]: e.target.valueAsNumber })}
                  />
                </label>
              ))}
            </div>
            <div className="settings-actions">
              <button className="primary" disabled={!changed.length}>
                Save defaults
              </button>
              {save.isPending && <span role="status">Saving defaults…</span>}
              {save.isSuccess && <span role="status">Defaults saved.</span>}
            </div>
          </fieldset>
          <Problem error={save.error} />
        </form>
      </SettingsGroup>
      <AgentContext budgets={data.client_budgets} />
    </>
  )
}
