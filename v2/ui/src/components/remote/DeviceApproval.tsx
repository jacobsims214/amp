/**
 * Device approval for the harness owner (protocol 7.8 / 8.5.2, AMP #6275; approved mockup 238 v1,
 * state "Device approval"). A new browser that paired with one of your laptops can't control it
 * until you approve it from a device you already use. Each pending request is a card: which laptop
 * it wants, the new device's name, raw user agent and when it asked, and its key, which the new
 * device shows on its waiting screen — approve only if the two match, and only for a device you
 * are holding right now (protocol 7.8.1, AMP #6329).
 *
 * Shown on the Sessions list (every harness of yours) and under the header of an open session
 * (that session's harness only). It polls GET /api/remote/device-requests while the tab is visible;
 * the list is the server's, so a request decided on the laptop (`y` in the harness) or expired just
 * drops out on the next poll.
 *
 * Approve can fail in ways a person has to act on: 403 reauth_required (the sign-in is too old to
 * approve a device: sign in again), 410 request_expired, 403 amp_approval_disabled (the org approves
 * devices on the laptop only), 409 already_decided. Each gets a sentence on its card.
 */
import { useCallback, useEffect, useState } from 'react'
import { Check, LogIn, Smartphone, X } from 'lucide-react'
import { api, type DeviceRequest, type HttpError } from '../../api/client'
import { useVisibleInterval } from '../../hooks/useVisibleInterval'
import { signInAgainUrl } from '../../lib/session'
import { ago } from '../../remote/toolText'
import { deviceNameFromUA } from '../../remote/deviceName'

/** How often the pending list is read while the tab is visible. A new device waits on this. */
export const DEVICE_REQUEST_POLL_MS = 10_000

type Outcome =
  | { kind: 'approved' }
  | { kind: 'denied' }
  | { kind: 'final'; message: string }
  | { kind: 'error'; message: string; reauth?: boolean }

const clock = (ms: number) => new Date(ms).toLocaleTimeString(undefined, { hour: '2-digit', minute: '2-digit' })

const deviceLabel = (r: DeviceRequest) => r.device_name?.trim() || (r.user_agent ? deviceNameFromUA(r.user_agent) : '') || 'A new browser'

/** What a failed decision means to the person, from the server's stable code. */
function failure(e: unknown): Outcome {
  const err = e as HttpError
  switch (err?.code) {
    case 'reauth_required':
      return { kind: 'error', reauth: true, message: 'Approving a device needs a recent sign-in. Sign in again, then approve it.' }
    case 'request_expired':
      return { kind: 'final', message: 'This request expired before it was decided. Ask again from the new device.' }
    case 'amp_approval_disabled':
      return { kind: 'final', message: 'Your organization approves new devices on the laptop only: press y in the harness there.' }
    case 'already_decided':
      return { kind: 'final', message: 'This request was already decided, on the laptop or in another tab.' }
    default:
      return { kind: 'error', message: err instanceof Error ? err.message : 'The decision failed. Try again.' }
  }
}

function RequestCard({ r, now, bar, onDecided }: {
  r: DeviceRequest; now: number; bar: boolean; onDecided: () => void
}) {
  const [busy, setBusy] = useState<'approve' | 'deny' | null>(null)
  const [outcome, setOutcome] = useState<Outcome | null>(null)
  const host = r.harness.label?.trim() || r.harness.host
  const name = deviceLabel(r)
  const ua = r.user_agent?.trim() ?? ''
  const headingId = `devreq-${r.request_id}`

  const decide = async (approve: boolean) => {
    setBusy(approve ? 'approve' : 'deny')
    try {
      if (approve) await api.approveDeviceRequest(r.request_id)
      else await api.denyDeviceRequest(r.request_id)
      setOutcome({ kind: approve ? 'approved' : 'denied' })
    } catch (e) {
      setOutcome(failure(e))
    } finally {
      setBusy(null)
      onDecided()
    }
  }

  const open = outcome == null || outcome.kind === 'error'
  return (
    <section aria-labelledby={headingId} data-testid="device-request"
      className={bar
        ? 'shrink-0 bg-surface border-b border-line shadow-[inset_0_3px_0_var(--accent)] px-safe-3 sm:px-safe-5 py-3'
        : 'bg-surface border border-line shadow-[inset_0_3px_0_var(--accent)] px-3 sm:px-4 py-3'}>
      <div className={`grid gap-2 ${bar ? 'max-w-[860px] mx-auto' : ''}`}>
        {/* wrap-anywhere, not break-all: a label like t6295-serve-label wraps at its hyphen, and only
            an unbroken token longer than the line is split mid-word (AMP #6365). */}
        <h2 id={headingId} className="m-0 text-[15px] font-semibold text-ink flex items-center gap-2 min-w-0">
          <Smartphone size={16} className="shrink-0" aria-hidden="true" />
          <span className="min-w-0">A new device wants to control <span className="wrap-anywhere" data-testid="device-host">{host}</span></span>
        </h2>
        <p className="m-0 text-[12.5px] text-ink-2">
          {name}
          {r.project && <> · {r.project.name}</>}
          {' · '}asked <span className="amp-num" title={new Date(r.created_at_ms).toLocaleString()}>{clock(r.created_at_ms)}</span> ({ago(r.created_at_ms, now)})
        </p>
        {ua && (
          // The raw user agent, as protocol 7.8.1 asks: the name above is the requester's own claim.
          <p className="m-0 -mt-1 font-mono text-[11.5px] leading-snug text-ink-3 break-all line-clamp-2" title={ua} data-testid="device-user-agent">
            <span className="sr-only">User agent: </span>{ua}
          </p>
        )}
        <div className="grid gap-1 justify-items-start">
          <span className="amp-num inline-flex items-center text-[13px] tracking-[.06em] bg-surface-3 text-ink px-2 py-1 rounded-[var(--radius)]"
            data-testid="device-key" aria-label={`Device key ${r.device_fp_display}`}>{r.device_fp_display}</span>
          <span className="text-[12px] text-ink-3">
            Approve only if the new device shows this same key. <b className="font-semibold text-ink-2">Only approve a device you are holding right now.</b>
          </span>
        </div>
        {open && (
          <div className="flex flex-wrap items-center gap-2 [&_.amp-btn]:min-h-[40px] sm:[&_.amp-btn]:min-h-0">
            <button type="button" className="amp-btn amp-btn-sm amp-btn-primary" disabled={busy != null} onClick={() => { void decide(true) }}>
              <Check size={13} aria-hidden="true" />{busy === 'approve' ? 'Approving…' : 'Approve device'}
            </button>
            <button type="button" className="amp-btn amp-btn-sm amp-btn-danger" disabled={busy != null} onClick={() => { void decide(false) }}>
              {busy === 'deny' ? 'Denying…' : 'Deny'}
            </button>
            <span className="text-[12px] text-ink-3">
              It will be able to read this laptop's sessions, send messages, answer prompts and stop the agent.
            </span>
          </div>
        )}
        <div role="status" className="empty:hidden">
          {outcome?.kind === 'approved' && (
            <p className="m-0 flex items-center gap-1.5 text-[13px] text-success-ink"><Check size={14} aria-hidden="true" />Approved by you. {name} can now open {host}'s sessions.</p>
          )}
          {outcome?.kind === 'denied' && (
            <p className="m-0 flex items-center gap-1.5 text-[13px] text-ink-2"><X size={14} aria-hidden="true" />Denied. {name} can't control {host}.</p>
          )}
          {outcome?.kind === 'final' && <p className="m-0 text-[13px] text-ink-2">{outcome.message}</p>}
        </div>
        {outcome?.kind === 'error' && (
          <p role="alert" className="m-0 flex flex-wrap items-center gap-2 border-l-[3px] border-danger pl-2 text-[13px] text-danger-ink">
            {outcome.message}
            {outcome.reauth && (
              <a href={signInAgainUrl()} className="amp-btn amp-btn-sm amp-btn-primary"><LogIn size={12} aria-hidden="true" />Sign in again</a>
            )}
          </p>
        )}
      </div>
    </section>
  )
}

/**
 * The pending device requests for your harnesses, as approval cards. `harnessId` narrows them to
 * one laptop (an open session's); `bar` lays each card out as a full-width strip under a page
 * header (the session view) instead of a bordered card (the Sessions list). Renders nothing while
 * there is nothing to decide, or when the list can't be read (remote control off, signed out): the
 * page it sits on says that already.
 */
export function DeviceApprovalCards({ harnessId, bar = false, enabled = true }: {
  harnessId?: string; bar?: boolean; enabled?: boolean
}) {
  const [requests, setRequests] = useState<DeviceRequest[]>([])
  // Cards keep showing their outcome after the request leaves the pending list.
  const [decided, setDecided] = useState<Record<string, DeviceRequest>>({})
  const [now, setNow] = useState(() => Date.now())

  const load = useCallback(() => {
    api.listDeviceRequests()
      .then(list => { setRequests(list); setNow(Date.now()) })
      .catch(() => {})
  }, [])

  useEffect(() => { if (enabled) load() }, [enabled, load])
  useVisibleInterval(load, enabled ? DEVICE_REQUEST_POLL_MS : null)

  if (!enabled) return null
  const pending = requests.filter(r => r.state === 'pending' && r.expires_at_ms > now)
  const ids = new Set(pending.map(r => r.request_id))
  const shown = [...pending, ...Object.values(decided).filter(r => !ids.has(r.request_id))]
    .filter(r => !harnessId || r.harness.harness_id === harnessId)
    .sort((a, b) => a.created_at_ms - b.created_at_ms)
  if (!shown.length) return null

  const cards = shown.map(r => (
    <RequestCard key={r.request_id} r={r} now={now} bar={bar}
      onDecided={() => { setDecided(d => ({ ...d, [r.request_id]: r })); load() }} />
  ))
  return bar ? <>{cards}</> : <div role="group" className="grid gap-3" aria-label="Devices waiting for approval">{cards}</div>
}
