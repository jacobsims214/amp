/**
 * /settings/remote-control/agent-tokens — the signed-in person's agent tokens (protocol 8.4.5).
 *
 * An agent token (`aat_…`) is the credential a harness running on its own (a container, a
 * daemon) uses for remote control, set as AMP_AGENT_TOKEN. This page makes one (name, expiry
 * 0-365 days, 0 = never), shows its secret exactly once, lists the person's tokens with what
 * uses them, and revokes one — which ends that token's live remote sessions within seconds.
 *
 * The API refuses anything but the web UI (`not_ui_channel`), agent accounts and requesters
 * (`agent_not_allowed`), a 21st live token (`token_limit`) and a create it couldn't audit
 * (`audit_unavailable`); each gets a sentence here, never the bare code.
 */
import { useCallback, useEffect, useState } from 'react'
import { AlertTriangle, KeyRound, Loader2, Plus, RefreshCw } from 'lucide-react'
import { Link } from 'react-router-dom'
import { api, type AgentToken, type HttpError } from '../api/client'
import { CopyButton, Pill, SecretReveal } from '../components/admin'
import { PageHeader, Panel } from '../components/ui/PageHeader'
import { ConfirmButton } from '../components/ui/ConfirmButton'
import { errMsg } from '../lib/adminStyles'

const ENV_VAR = 'AMP_AGENT_TOKEN'
const DEFAULT_DAYS = 90
const MAX_DAYS = 365

const thCls = 'amp-label text-left px-3 py-2.5 border-b border-line whitespace-nowrap'
const tdCls = 'px-3 py-2 border-b border-line align-top'

const CODE_TEXT: Record<string, string> = {
  token_limit: 'You already have 20 live agent tokens, the most AMP allows. Revoke one you no longer use, then create this one.',
  not_ui_channel: 'Agent tokens can only be managed here in the AMP web app, signed in as yourself. (With sign-in off, there is no one to own them.)',
  agent_not_allowed: 'Only a person can have agent tokens: agent accounts and requesters can\'t.',
  audit_unavailable: 'AMP couldn\'t record this in the audit log, so it didn\'t go ahead. Try again in a moment.',
  not_found: 'That token isn\'t one of yours any more (it may already be gone).',
}

/** A refusal as a sentence: the code's words when we know the code, else the server's reason. */
function refusal(e: unknown, fallback: string): string {
  const code = (e as HttpError | null)?.code
  return (code && CODE_TEXT[code]) || errMsg(e, fallback)
}

const day = (ms: number) => new Date(ms).toLocaleDateString(undefined, { month: 'short', day: 'numeric', year: 'numeric' })
const stamp = (ms: number) => new Date(ms).toLocaleString()

function Time({ ms, empty = 'never' }: { ms: number | null; empty?: string }) {
  if (ms == null) return <span className="text-ink-3">{empty}</span>
  return <time dateTime={new Date(ms).toISOString()} title={stamp(ms)}>{day(ms)}</time>
}

const isLive = (t: AgentToken, now: number) => t.revoked_at_ms == null && (t.expires_at_ms == null || t.expires_at_ms > now)

/** What uses the token: the harnesses last published with it, and its live sessions. */
function UsedBy({ t }: { t: AgentToken }) {
  if (!t.harnesses.length && !t.live_sessions) return <span className="text-ink-3">not used yet</span>
  return (
    <span className="grid gap-0.5">
      {t.harnesses.map(h => (
        <span key={h.harness_id} className="text-ink-2" title={`Harness key ${h.harness_fp_display}`}>
          {h.label || h.host || 'harness'}{h.label && h.host ? <span className="text-ink-3"> · {h.host}</span> : null}
        </span>
      ))}
      {t.live_sessions > 0 && <span className="amp-num text-[11.5px] text-ink-3">{t.live_sessions} live session{t.live_sessions === 1 ? '' : 's'}</span>}
    </span>
  )
}

function CreateForm({ onCreated, disabled }: { onCreated: (secret: string, t: AgentToken) => void; disabled: boolean }) {
  const [name, setName] = useState('')
  const [days, setDays] = useState(String(DEFAULT_DAYS))
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const n = Number(days)
  const daysOk = days.trim() !== '' && Number.isInteger(n) && n >= 0 && n <= MAX_DAYS
  const never = daysOk && n === 0

  const submit = async (e: React.FormEvent) => {
    e.preventDefault()
    if (!daysOk || !name.trim()) return
    setBusy(true); setError(null)
    try {
      const r = await api.createAgentToken(name.trim(), n)
      setName(''); setDays(String(DEFAULT_DAYS))
      onCreated(r.secret, r.token)
    } catch (err) { setError(refusal(err, 'Creating the token failed.')) } finally { setBusy(false) }
  }

  return (
    <form onSubmit={submit} className="px-4 py-4 grid gap-3" aria-label="New agent token">
      <div className="grid gap-3 sm:grid-cols-[minmax(0,1fr)_160px]">
        <label className="grid gap-1.5">
          <span className="amp-label">Name · where it will run</span>
          <input value={name} onChange={e => setName(e.target.value)} required maxLength={100}
            placeholder="e.g. homelab container" className="amp-input" />
        </label>
        <label className="grid gap-1.5">
          <span className="amp-label">Expires in (days)</span>
          <input type="number" inputMode="numeric" min={0} max={MAX_DAYS} step={1} value={days}
            onChange={e => setDays(e.target.value)} className="amp-input amp-num" aria-describedby="agent-token-days-help"
            aria-invalid={!daysOk || undefined} />
        </label>
      </div>
      <p id="agent-token-days-help" className="m-0 text-[12px] text-ink-3">0 to {MAX_DAYS} days; {DEFAULT_DAYS} by default. 0 means it never expires.</p>
      {!daysOk && <p className="m-0 text-[12.5px] text-danger-ink" role="alert">Enter a whole number of days from 0 to {MAX_DAYS}.</p>}
      {never && (
        <p className="m-0 flex items-start gap-2 border-l-[3px] border-warning bg-surface px-3 py-2 text-[12.5px] text-warning-ink" role="alert">
          <AlertTriangle size={14} className="flex-shrink-0 mt-0.5" aria-hidden="true" />
          <span>This token will never expire. If it leaks, it works until you revoke it here. Prefer an expiry you renew.</span>
        </p>
      )}
      <div className="flex flex-wrap items-center gap-2">
        <button type="submit" disabled={disabled || busy || !name.trim() || !daysOk} className="amp-btn amp-btn-primary">
          {busy ? <Loader2 size={12} className="animate-spin" /> : <Plus size={12} />}Create token
        </button>
        {disabled && <span className="text-[12px] text-ink-3">Copy or dismiss the new token first.</span>}
      </div>
      {error && <p className="m-0 border-l-[3px] border-danger bg-surface px-3 py-2 text-[13px] text-danger-ink" role="alert">{error}</p>}
    </form>
  )
}

function TokenTable({ tokens, onRevoke, busyId, inactive }: {
  tokens: AgentToken[]; onRevoke?: (t: AgentToken) => void; busyId?: number | null; inactive?: boolean
}) {
  const cols = inactive ? ['Name', 'Prefix', 'Created', 'Last used', 'Ended'] : ['Name', 'Prefix', 'Created', 'Last used', 'Expires', 'Used by', '']
  return (
    <div className="overflow-x-auto">
      <table className="w-full border-collapse text-[12.5px]" aria-label={inactive ? 'Revoked or expired agent tokens' : 'Live agent tokens'}>
        <thead><tr className="bg-surface-2">{cols.map((h, i) => <th key={i} className={thCls}>{h}</th>)}</tr></thead>
        <tbody>
          {tokens.map(t => (
            <tr key={t.id} className={inactive ? 'text-ink-3' : undefined}>
              <td className={`${tdCls} font-medium ${inactive ? '' : 'text-ink'}`}>{t.name}</td>
              <td className={`${tdCls} amp-num text-ink-2`}>{t.prefix}…</td>
              <td className={`${tdCls} amp-num text-ink-2`}><Time ms={t.created_at_ms} /></td>
              <td className={`${tdCls} amp-num text-ink-2`}><Time ms={t.last_used_at_ms} /></td>
              {inactive ? (
                <td className={tdCls}>{t.revoked_at_ms != null
                  ? <Pill tone="red">revoked <Time ms={t.revoked_at_ms} /></Pill>
                  : <Pill tone="gray">expired <Time ms={t.expires_at_ms} /></Pill>}</td>
              ) : (
                <>
                  <td className={`${tdCls} amp-num text-ink-2`}>{t.expires_at_ms == null ? <Pill tone="amber" title="This token never expires">never</Pill> : <Time ms={t.expires_at_ms} />}</td>
                  <td className={tdCls}><UsedBy t={t} /></td>
                  <td className={`${tdCls} text-right whitespace-nowrap`}>
                    <ConfirmButton danger label="Revoke"
                      confirmLabel={t.live_sessions ? `Revoke and end ${t.live_sessions} session${t.live_sessions === 1 ? '' : 's'}` : 'Revoke now'}
                      busy={busyId === t.id} onConfirm={() => onRevoke?.(t)} />
                  </td>
                </>
              )}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  )
}

export function AgentTokens() {
  const [tokens, setTokens] = useState<AgentToken[] | null>(null)
  const [loadError, setLoadError] = useState<string | null>(null)
  const [fresh, setFresh] = useState<{ secret: string; name: string } | null>(null)
  const [busyId, setBusyId] = useState<number | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [note, setNote] = useState<string | null>(null)

  const load = useCallback(() => {
    setLoadError(null)
    api.listAgentTokens().then(setTokens).catch(e => setLoadError(refusal(e, 'Loading your agent tokens failed.')))
  }, [])
  useEffect(load, [load])

  const created = (secret: string, t: AgentToken) => {
    setNote(null); setError(null)
    setFresh({ secret, name: t.name })
    // Show the new row at once; the reload fills in what the list knows (harnesses, sessions).
    setTokens(list => [t, ...(list ?? []).filter(x => x.id !== t.id)])
    load()
  }

  const revoke = async (t: AgentToken) => {
    setBusyId(t.id); setError(null); setNote(null)
    try {
      const r = await api.revokeAgentToken(t.id)
      const now = Date.now()
      setTokens(list => (list ?? []).map(x => x.id === t.id ? { ...x, revoked_at_ms: x.revoked_at_ms ?? now, live_sessions: 0 } : x))
      const ended = r?.sessions_ended ?? 0
      setNote(`Revoked "${t.name}".${ended ? ` Ended ${ended} live remote session${ended === 1 ? '' : 's'} that used it.` : ''}`)
      load()
    } catch (err) {
      setError(refusal(err, 'Revoking the token failed.'))
      if ((err as HttpError).code === 'not_found') load()
    } finally { setBusyId(null) }
  }

  const now = Date.now()
  const live = tokens?.filter(t => isLive(t, now)) ?? null
  const inactive = tokens?.filter(t => !isLive(t, now)) ?? []
  const envLine = fresh ? `${ENV_VAR}=${fresh.secret}` : ''

  return (
    <div className="flex flex-col min-h-full bg-bg">
      <PageHeader crumb={<>Settings · <Link to="/sessions" className="hover:underline">Remote control</Link></>} title="Agent tokens"
        meta={<>Credentials for harnesses that run on their own, such as a container or a daemon. Set one as <code className="font-mono">{ENV_VAR}</code>; it acts as you for remote control.</>}
        actions={<button type="button" className="amp-btn amp-btn-sm amp-btn-ghost" onClick={load} aria-label="Refresh"><RefreshCw size={12} />Refresh</button>} />

      <div className="px-3 sm:px-7 py-4 sm:py-5 grid grid-cols-[minmax(0,1fr)] gap-4 max-w-[1100px]" data-testid="agent-tokens-body">
        {note && <p className="m-0 border-l-[3px] border-success bg-surface px-3 py-2 text-[13px] text-ink-2" role="status">{note}</p>}
        {error && <p className="m-0 border-l-[3px] border-danger bg-surface px-3 py-2 text-[13px] text-danger-ink" role="alert">{error}</p>}

        {fresh && (
          <SecretReveal title={`New agent token: ${fresh.name}`} secret={fresh.secret}
            note="Copy it now: AMP keeps only a hash, so it can't be shown again."
            onDone={() => setFresh(null)}>
            <div className="grid gap-1.5">
              <span className="amp-label">Environment variable for the harness</span>
              <div className="flex items-start gap-2">
                <code className="flex-1 min-w-0 px-3 py-2 text-[11.5px] amp-num text-ink break-all bg-surface-2 border border-line">{envLine}</code>
                <CopyButton text={envLine} />
              </div>
              <p className="m-0 text-[12px] text-ink-3">Give it to the harness only: the harness reads <code className="font-mono">{ENV_VAR}</code> at start and hides it from its tools and MCP servers.</p>
            </div>
          </SecretReveal>
        )}

        <Panel label="New" title="Create an agent token" top>
          <CreateForm onCreated={created} disabled={fresh != null} />
        </Panel>

        <Panel label="Yours" title={live == null ? 'Loading…' : live.length ? `${live.length} live token${live.length === 1 ? '' : 's'}` : 'No live tokens'}
          right={live?.length ? <span>at most 20</span> : undefined}>
          {loadError && <p className="m-0 px-4 py-3 text-[13px] text-danger-ink" role="alert">{loadError}</p>}
          {tokens == null && !loadError && <div className="flex justify-center py-6"><Loader2 size={16} className="text-ink-3 animate-spin" aria-label="Loading agent tokens" /></div>}
          {live?.length === 0 && (
            <p className="m-0 px-4 py-4 text-[13px] text-ink-2 flex items-center gap-2"><KeyRound size={14} className="text-ink-3" aria-hidden="true" />No agent tokens yet. Create one for each place a harness runs on its own.</p>
          )}
          {!!live?.length && <TokenTable tokens={live} onRevoke={t => { revoke(t) }} busyId={busyId} />}
          {!!live?.length && (
            <p className="m-0 px-4 py-3 text-[12px] text-ink-3">Revoking a token refuses it at once and ends the live remote sessions that use it within a few seconds. The harness's work keeps running locally.</p>
          )}
        </Panel>

        {inactive.length > 0 && (
          <Panel label="Last 30 days" title="Revoked or expired">
            <TokenTable tokens={inactive} inactive />
          </Panel>
        )}
      </div>
    </div>
  )
}
