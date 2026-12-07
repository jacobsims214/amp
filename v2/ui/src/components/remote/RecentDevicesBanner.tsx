/**
 * Devices approved through AMP, with one-click Revoke (protocol 8.5.2, AMP #6319).
 *
 * Approving a new device from AMP is one click away from anyone holding your AMP sign-in, so every
 * AMP page says which devices were approved that way in the last 24 hours — if one of them isn't
 * yours, Revoke is right there. The Sessions page lists the last 7 days.
 *
 * The list is GET /api/remote/device-requests?state=all (the caller's requests of the last 7 days,
 * with decided_via): a device counts when it was approved in AMP (`decided_via: 'ui'`) and the
 * approval is standing (`approved`, or `pinned` once the laptop trusted it). Revoke is the relay's
 * DELETE /api/sessions/devices/:device_id: laptops online now unpin the device straight away, an
 * offline one when it reconnects.
 *
 * The list carries `revoked_at_ms` (AMP #6325), so a device revoked from any browser reads
 * "Revoked", with no Revoke button. This browser also remembers, for the session (sessionStorage),
 * the devices it revoked or dismissed: Dismiss hides a device from the banner until the browser
 * session ends, and a revoke made here shows before the next read of the list.
 */
import { useCallback, useEffect, useState } from 'react'
import { ChevronDown, ShieldAlert, ShieldOff, X } from 'lucide-react'
import { api, type HttpError } from '../../api/client'
import { useVisibleInterval } from '../../hooks/useVisibleInterval'
import { ago } from '../../remote/toolText'
import { approvedThroughAmp, type ApprovedDevice } from '../../remote/approvedDevices'

/** The banner's window: devices approved in AMP in the last 24 hours. */
export const BANNER_WINDOW_MS = 24 * 3_600_000
/** The Sessions page's window, which is also how long amp-api keeps decided requests. */
export const LIST_WINDOW_MS = 7 * 24 * 3_600_000
/** How often the list is re-read while the tab is visible. */
export const RECENT_DEVICES_POLL_MS = 60_000

const STORE_KEY = 'amp-recent-devices'
/** Fired on window when this page's marks change, so the banner and the Sessions list agree. */
const MARKS_EVENT = 'amp-recent-devices-marks'

/** What this browser session did to a device: hid it from the banner, revoked it, or both. */
type Mark = { dismissed?: true; revoked?: true }

function readMarks(): Record<string, Mark> {
  try {
    const raw = sessionStorage.getItem(STORE_KEY)
    const v: unknown = raw ? JSON.parse(raw) : {}
    return v && typeof v === 'object' ? v as Record<string, Mark> : {}
  } catch { return {} }
}

function writeMarks(m: Record<string, Mark>) {
  try { sessionStorage.setItem(STORE_KEY, JSON.stringify(m)) } catch { /* storage unavailable: this page only */ }
  window.dispatchEvent(new Event(MARKS_EVENT))
}

/** Below Tailwind's `sm`: the banner shows only the newest device until it is expanded (AMP #6364). */
const PHONE = '(max-width: 639.98px)'
/** How many devices the banner shows on a phone before "Show N more". */
export const PHONE_BANNER_ROWS = 1

/** Whether the viewport is phone-width. False where matchMedia is missing. */
function usePhoneWidth() {
  const get = () => typeof window !== 'undefined' && typeof window.matchMedia === 'function' && window.matchMedia(PHONE).matches
  const [phone, setPhone] = useState(get)
  useEffect(() => {
    if (typeof window.matchMedia !== 'function') return
    const m = window.matchMedia(PHONE)
    const on = () => setPhone(m.matches)
    on()
    m.addEventListener?.('change', on)
    return () => m.removeEventListener?.('change', on)
  }, [])
  return phone
}

const REVOKE_NOTE = 'Revoking unpins the device on laptops that are online now; a laptop that is offline drops it when it reconnects.'

type Outcome = { kind: 'revoked'; n: number } | { kind: 'error'; message: string }

/** The shared state: the list, this session's marks, and revoke/dismiss. */
function useApprovedDevices(windowMs: number, enabled: boolean) {
  const [devices, setDevices] = useState<ApprovedDevice[]>([])
  const [now, setNow] = useState(() => Date.now())
  const [marks, setMarks] = useState<Record<string, Mark>>(readMarks)
  const [busy, setBusy] = useState<string | null>(null)
  const [outcomes, setOutcomes] = useState<Record<string, Outcome>>({})

  const load = useCallback(() => {
    api.listRecentDeviceRequests()
      .then(list => { const t = Date.now(); setDevices(approvedThroughAmp(list, windowMs, t)); setNow(t) })
      .catch(() => {}) // remote off or signed out: the page says so already
  }, [windowMs])
  useEffect(() => { if (enabled) load() }, [enabled, load])
  useVisibleInterval(load, enabled ? RECENT_DEVICES_POLL_MS : null)
  useEffect(() => {
    const sync = () => setMarks(prev => ({ ...prev, ...readMarks() }))
    window.addEventListener(MARKS_EVENT, sync)
    return () => window.removeEventListener(MARKS_EVENT, sync)
  }, [])

  const mark = (id: string, m: Mark) => {
    const all = { ...readMarks(), ...marks }
    const next = { ...all, [id]: { ...all[id], ...m } }
    setMarks(next)
    writeMarks(next)
  }

  const revoke = async (d: ApprovedDevice) => {
    setBusy(d.device_id)
    try {
      const r = await api.revokeRemoteDevice(d.device_id)
      setOutcomes(o => ({ ...o, [d.device_id]: { kind: 'revoked', n: r?.devices_revoked ?? 0 } }))
      mark(d.device_id, { revoked: true })
    } catch (e) {
      const err = e as HttpError
      setOutcomes(o => ({ ...o, [d.device_id]: { kind: 'error', message: err instanceof Error ? err.message : 'Revoke failed. Try again.' } }))
    } finally { setBusy(null) }
  }

  return { devices, now, marks, busy, outcomes, revoke, dismiss: (id: string) => mark(id, { dismissed: true }) }
}

function DeviceLine({ d, now }: { d: ApprovedDevice; now: number }) {
  return (
    <span className="min-w-0 text-[13px] text-ink">
      <span className="font-semibold">{d.name}</span>
      <span className="text-ink-2"> · {d.host}{d.project && <> · {d.project}</>} · approved{' '}
        <span className="amp-num" title={new Date(d.approved_at_ms).toLocaleString()}>{ago(d.approved_at_ms, now)}</span>
      </span>
      {' '}<span className="amp-num text-[12px] tracking-[.06em] text-ink-2 bg-surface-3 px-1.5 py-0.5 rounded-[var(--radius)] whitespace-nowrap"
        aria-label={`Device key ${d.fp}`}>{d.fp}</span>
    </span>
  )
}

function OutcomeLine({ o, name }: { o: Outcome | undefined; name: string }) {
  if (!o) return null
  if (o.kind === 'error') {
    return <p role="alert" className="m-0 border-l-[3px] border-danger pl-2 text-[12.5px] text-danger-ink">{o.message}</p>
  }
  return <p role="status" className="m-0 text-[12.5px] text-ink-2">Revoked {name}. Laptops online now have unpinned it; an offline one will when it reconnects.</p>
}

const RevokeButton = ({ d, busy, onClick }: { d: ApprovedDevice; busy: boolean; onClick: () => void }) => (
  <button type="button" className="amp-btn amp-btn-sm amp-btn-danger" disabled={busy} onClick={onClick}
    aria-label={`Revoke ${d.name}`}>
    <ShieldOff size={12} aria-hidden="true" />{busy ? 'Revoking…' : 'Revoke'}
  </button>
)

const RevokedTag = () => <span className="text-[12px] font-semibold text-ink-2">Revoked</span>

/**
 * The strip at the top of every AMP page: devices approved through AMP in the last 24 hours, each
 * with Revoke and Dismiss. Renders nothing when there are none (or all were dismissed).
 *
 * On a phone it stays short (AMP #6364): one summary line, the newest device with its Revoke, and
 * "Show N more" for the rest, so the page underneath is still on screen.
 */
export function RecentDevicesBanner({ enabled = true }: { enabled?: boolean }) {
  const s = useApprovedDevices(BANNER_WINDOW_MS, enabled)
  const phone = usePhoneWidth()
  const [expanded, setExpanded] = useState(false)
  if (!enabled) return null
  // A device revoked here stays in view with its outcome until dismissed.
  const shown = s.devices.filter(d => !s.marks[d.device_id]?.dismissed
    && (!s.marks[d.device_id]?.revoked || s.outcomes[d.device_id]))
  if (!shown.length) return null
  const capped = phone && !expanded && shown.length > PHONE_BANNER_ROWS
  const rows = capped ? shown.slice(0, PHONE_BANNER_ROWS) : shown
  const more = shown.length - PHONE_BANNER_ROWS
  const heading = shown.length === 1
    ? (phone ? 'A device was approved in AMP in the last 24 h' : 'A device was approved through AMP in the last 24 hours')
    : (phone ? `${shown.length} devices approved in AMP in the last 24 h` : `${shown.length} devices were approved through AMP in the last 24 hours`)
  return (
    <section aria-labelledby="recent-devices-heading" data-testid="recent-devices-banner"
      className="shrink-0 bg-surface border-b border-line shadow-[inset_0_3px_0_var(--accent)] px-3 sm:px-7 py-2 sm:py-2.5">
      <div className="grid gap-1.5 sm:gap-2 max-w-[1100px]">
        <h2 id="recent-devices-heading" className="m-0 flex items-center gap-2 text-[13.5px] font-semibold text-ink">
          <ShieldAlert size={15} className="shrink-0" aria-hidden="true" />
          {heading}
        </h2>
        <ul id="recent-devices-rows" className="m-0 p-0 list-none grid gap-2">
          {rows.map(d => {
            const o = s.outcomes[d.device_id]
            const revoked = o?.kind === 'revoked' || d.revoked_at_ms != null
            return (
              <li key={d.device_id} data-testid="recent-device" className="grid gap-1">
                <div className="flex flex-wrap items-center gap-x-3 gap-y-1.5 [&_.amp-btn]:min-h-[40px] sm:[&_.amp-btn]:min-h-0">
                  <DeviceLine d={d} now={s.now} />
                  <span className="flex items-center gap-1.5 ml-auto">
                    {revoked
                      ? !o && <RevokedTag />
                      : <RevokeButton d={d} busy={s.busy === d.device_id} onClick={() => { void s.revoke(d) }} />}
                    <button type="button" className="amp-btn amp-btn-sm amp-btn-ghost" onClick={() => s.dismiss(d.device_id)}
                      aria-label={`Dismiss ${d.name}`} title="Hide it for this browser session">
                      <X size={12} aria-hidden="true" />Dismiss
                    </button>
                  </span>
                </div>
                <OutcomeLine o={o} name={d.name} />
              </li>
            )
          })}
        </ul>
        <div className="flex flex-wrap items-center gap-x-3 gap-y-1">
          {phone && more > 0 && (
            <button type="button" className="amp-btn amp-btn-sm amp-btn-ghost min-h-[40px] -ml-2"
              aria-expanded={expanded} aria-controls="recent-devices-rows" onClick={() => setExpanded(e => !e)}>
              <ChevronDown size={12} aria-hidden="true" className={expanded ? 'rotate-180' : undefined} />
              {expanded ? 'Show fewer' : `Show ${more} more`}
            </button>
          )}
          <p className="m-0 text-[12px] text-ink-3">Not yours? Revoke it.{capped ? '' : ` ${REVOKE_NOTE}`}</p>
        </div>
      </div>
    </section>
  )
}

/**
 * The Sessions page's list: every device approved through AMP in the last 7 days, with Revoke.
 * Dismissing the banner doesn't hide a device here; a revoked one (from any browser) reads "Revoked".
 */
export function RecentDevicesList({ enabled = true }: { enabled?: boolean }) {
  const s = useApprovedDevices(LIST_WINDOW_MS, enabled)
  if (!enabled || !s.devices.length) return null
  return (
    <section aria-labelledby="approved-devices-heading" data-testid="approved-devices"
      className="bg-surface border border-line">
      <div className="flex items-center gap-2 px-3 sm:px-4 py-2.5 border-b border-line">
        <h2 id="approved-devices-heading" className="m-0 text-[13.5px] font-semibold text-ink">Devices approved through AMP</h2>
        <span className="ml-auto text-[12px] text-ink-3">last 7 days</span>
      </div>
      <ul className="m-0 p-0 list-none">
        {s.devices.map(d => {
          const o = s.outcomes[d.device_id]
          const revoked = !!s.marks[d.device_id]?.revoked || d.revoked_at_ms != null
          return (
            <li key={d.device_id} data-testid="approved-device" className="px-3 sm:px-4 py-2.5 border-t border-line first:border-t-0 grid gap-1">
              <div className="flex flex-wrap items-center gap-x-3 gap-y-1.5 [&_.amp-btn]:min-h-[40px] sm:[&_.amp-btn]:min-h-0">
                <DeviceLine d={d} now={s.now} />
                <span className="ml-auto flex items-center gap-1.5">
                  {revoked
                    ? <RevokedTag />
                    : <RevokeButton d={d} busy={s.busy === d.device_id} onClick={() => { void s.revoke(d) }} />}
                </span>
              </div>
              <OutcomeLine o={o} name={d.name} />
            </li>
          )
        })}
      </ul>
      <p className="m-0 px-3 sm:px-4 py-2 border-t border-line text-[12px] text-ink-3">{REVOKE_NOTE}</p>
    </section>
  )
}
