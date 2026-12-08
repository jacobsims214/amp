/**
 * The new device's own screen while it waits to be approved in AMP (protocol 7.8.2, AMP #6318;
 * approved mockup 238 v1, state "New device waiting"). Shown on /sessions/:id when this browser
 * has no pin for the session's laptop and wasn't opened from a pairing link: a headless daemon has
 * no keyboard to show a link at, so its owner approves the device in AMP instead.
 *
 * The page asks by itself (useDeviceRequest) and shows this device's key, the same key the owner's
 * approval card shows ("Approve only if the new device shows this same key"). It opens the session
 * by itself once the laptop has pinned the device. Its "Laptop key" is the key from AMP's record that
 * it pins, not the one the relay reports. When AMP approval can't be used for this laptop
 * (not registered with AMP, or the org or laptop approves at the keyboard only), it says why and
 * shows `keyboardPairing`, the link-pairing entry.
 *
 * The owner is usually holding this very device, so the screen can approve it in place ("Approve
 * this device", AMP #6409): leaving the page to approve it elsewhere in the same tab would close
 * the stream the laptop's result arrives on. It is the approval card's call and errors (a sign-in
 * older than 12 h gets "Sign in again"); the page stays and opens the session itself.
 *
 * `stale` (AMP #6497): the page held a pin, but the harness or relay refused this device as
 * `unknown_device` / `device_expired` (its approval was revoked or ran out), so the page dropped the
 * pin and asks again. The screen says why it is back here. A daemon (`mode: 'daemon'`) has no laptop
 * or keyboard to go to, so its copy names the agent and AMP's My work / Sessions instead.
 */
import { useState, type ReactNode } from 'react'
import { Check, LogIn, ShieldAlert, ShieldCheck } from 'lucide-react'
import { useDeviceRequest } from '../../remote/useDeviceRequest'
import { decisionFailure, type DecisionOutcome } from '../../remote/deviceRequest'
import { ago } from '../../remote/toolText'
import { useNow } from '../../remote/transcriptView'
import type { SessionDetail } from '../../remote/types'
import { BandLoader } from '../brand/BandLoader'
import { signInAgainUrl } from '../../lib/session'

export function DeviceWaiting({ detail, onPaired, keyboardPairing, stale }: {
  detail: SessionDetail
  onPaired: () => void
  /** The refusal code that made the page drop its pin for this harness (AMP #6497), if it did. */
  stale?: string
  /** Link pairing (paste or scan the laptop's link), offered when AMP approval isn't available. */
  keyboardPairing: ReactNode
}) {
  const { state, untrusted, laptopFp, cancel, askAgain, approve } = useDeviceRequest(detail, onPaired)
  const [approving, setApproving] = useState(false)
  const [approveError, setApproveError] = useState<DecisionOutcome | null>(null)
  const approveHere = async () => {
    setApproving(true)
    setApproveError(null)
    const r = await approve()
    setApproving(false)
    if (!r.ok) setApproveError(decisionFailure(r.error))
  }
  const now = useNow(state.kind === 'waiting', 15_000)
  const host = detail.label || detail.host
  const daemon = detail.mode === 'daemon'

  return (
    <div className="py-5 px-[calc(1.25rem+env(safe-area-inset-left))] sm:p-8 max-w-[560px] w-full" data-testid="device-waiting">
      <span className="amp-label">Remote control</span>

      {stale && (
        <div className="mt-3 flex items-start gap-2 border-l-[3px] border-warning bg-surface px-2.5 py-2 text-[13px] text-ink-2" role="status" data-testid="device-stale">
          <ShieldAlert size={15} className="shrink-0 mt-0.5 text-warning-ink" aria-hidden="true" />
          <span>
            {daemon
              ? <><b className="text-ink">{host}</b> no longer has this device: {stale === 'device_expired' ? 'its approval ran out' : 'its approval was revoked or ran out'}. It needs to be approved again in AMP, on <b className="text-ink">My work</b> or <b className="text-ink">Sessions</b>.</>
              : <>The laptop no longer knows this browser: {stale === 'device_expired' ? 'its pairing ran out' : 'its pairing was revoked or ran out'}. Approve it again in AMP, or pair it again from the laptop.</>}
          </span>
        </div>
      )}

      {state.kind === 'checking' && (
        <>
          <h2 className="amp-heading m-0 mt-2 text-[20px] text-ink">Add this device to {host}</h2>
          <div className="py-8"><BandLoader label="Asking AMP for approval" /></div>
        </>
      )}

      {state.kind === 'waiting' && (
        <>
          <h2 className="amp-heading m-0 mt-2 text-[20px] text-ink">Waiting for approval</h2>
          <div className="text-[13.5px] text-ink-2 mt-2 leading-relaxed grid gap-3">
            <p className="m-0">This device isn't paired with <b className="text-ink">{host}</b> yet. It only takes messages from devices its owner approves.</p>
            <p className="m-0">
              Approve it right here if you are holding this device, or from AMP on a device you already use (it shows up on{' '}
              {/* A new tab: leaving this page cancels the request and closes the stream the laptop's
                  result arrives on (AMP #6409). */}
              <a className="underline" href="/" target="_blank" rel="noopener">My work</a>,
              on <a className="underline" href="/sessions" target="_blank" rel="noopener">Sessions</a> and on any open session of {host}){daemon ? '.' : <>, or press <code className="font-mono">y</code> in the harness on the laptop.</>}
            </p>
            <div>
              <span className="amp-label">This device's key</span>
              <div className="mt-1">
                <span className="amp-num inline-block text-[20px] sm:text-[22px] tracking-[0.12em] text-ink bg-surface border border-line px-3.5 py-2.5"
                  data-testid="device-key">{state.fp}</span>
              </div>
            </div>
            <p className="m-0 text-[12.5px] text-ink-3">Check that the same key is shown where you approve. This page opens the session by itself once it's approved.</p>
            <div className="flex items-center gap-2.5 min-h-6">
              <span className="amp-band-loader-seg" aria-hidden="true"><i /><i /><i /><i /></span>
              <span role="status" className="text-ink-2" data-testid="device-waiting-status">
                {state.approved ? (daemon ? <>Approved. Waiting for {host} to add this device…</> : 'Approved. Waiting for the laptop to add this device…')
                  : state.asked_at_ms == null ? 'Sending the request to AMP…'
                  : <>Waiting… asked {ago(state.asked_at_ms, now)}</>}
              </span>
            </div>
            <p className="m-0 text-[12.5px] text-ink-3">This browser shows as <b className="text-ink-2">{state.device_name}</b>.</p>
            {approveError && (
              <p role="alert" className="m-0 flex flex-wrap items-center gap-2 border-l-[3px] border-danger pl-2 text-[13px] text-danger-ink">
                {'message' in approveError ? approveError.message : 'The approval failed. Try again.'}
                {approveError.kind === 'error' && approveError.reauth && (
                  <a href={signInAgainUrl()} className="amp-btn amp-btn-sm amp-btn-primary"><LogIn size={12} aria-hidden="true" />Sign in again</a>
                )}
              </p>
            )}
            <div className="flex flex-wrap items-center gap-2 [&_.amp-btn]:min-h-[40px] sm:[&_.amp-btn]:min-h-0">
              {!state.approved && state.asked_at_ms != null && (
                <button type="button" className="amp-btn amp-btn-sm amp-btn-primary" disabled={approving} onClick={() => { void approveHere() }}>
                  <Check size={13} aria-hidden="true" />{approving ? 'Approving…' : 'Approve this device'}
                </button>
              )}
              <button type="button" className="amp-btn amp-btn-sm amp-btn-ghost" onClick={cancel}>Cancel request</button>
            </div>
            {!state.approved && state.asked_at_ms != null && (
              <p className="m-0 text-[12px] text-ink-3">Approve here only if you are holding this device. It will be able to read {host}'s sessions, send messages, answer prompts and stop the agent.</p>
            )}
          </div>
        </>
      )}

      {state.kind === 'paired' && (
        <div className="mt-3 flex items-center gap-2 text-success-ink text-[15px]" role="status">
          <ShieldCheck size={18} aria-hidden="true" />Approved. Opening the session…
        </div>
      )}

      {state.kind === 'failed' && (
        <>
          <h2 className="amp-heading m-0 mt-2 text-[20px] text-ink">{state.title}</h2>
          <p className="m-0 mt-2 text-[13.5px] text-ink-2 leading-relaxed" role="alert">{state.message}</p>
          {state.canRetry && <button type="button" className="amp-btn amp-btn-primary amp-btn-sm mt-4" onClick={askAgain}>Ask again</button>}
        </>
      )}

      {state.kind === 'no_approval' && (
        <>
          <h2 className="amp-heading m-0 mt-2 text-[20px] text-ink">Pair this device from the laptop</h2>
          <div className="text-[13.5px] text-ink-2 mt-2 leading-relaxed grid gap-2">
            <p className="m-0" data-testid="no-approval-reason">
              {state.why === 'disabled'
                ? <>New devices for <b className="text-ink">{host}</b> are added only at the laptop's keyboard (your organization or the laptop turned approval in AMP off).</>
                : state.why === 'unavailable'
                  ? <>This browser isn't paired with <b className="text-ink">{host}</b> yet, so it can't show or send anything for this session, and AMP's device approval couldn't be reached.</>
                  : <>This browser isn't paired with <b className="text-ink">{host}</b> yet, so it can't show or send anything for this session. The laptop hasn't registered with AMP, so it can't be approved here.</>}
            </p>
            {keyboardPairing}
            {state.why === 'unavailable' && <div><button type="button" className="amp-btn amp-btn-sm" onClick={askAgain}>Ask AMP again</button></div>}
          </div>
        </>
      )}

      {/* The key this page pins, from AMP's record of the laptop (checked against the harness id),
          never the relay's harness_fp_display (AMP #6329). Unknown until that record is read. */}
      {state.kind !== 'no_approval' && laptopFp && (
        <p className="m-0 mt-4 amp-num text-[12px] text-ink-3" data-testid="laptop-key">{daemon ? 'Agent key' : 'Laptop key'} {laptopFp}</p>
      )}

      {untrusted > 0 && (
        <div className="mt-4 flex items-start gap-2 border border-danger bg-surface px-2.5 py-2 text-[12.5px] text-danger-ink" role="alert">
          <ShieldAlert size={15} className="shrink-0 mt-0.5" aria-hidden="true" />
          <span>Untrusted data from the relay was dropped ({untrusted}). Only messages signed by the {daemon ? 'agent' : 'laptop'} AMP has on record are used.</span>
        </div>
      )}
    </div>
  )
}
