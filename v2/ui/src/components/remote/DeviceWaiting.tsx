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
 */
import type { ReactNode } from 'react'
import { ShieldAlert, ShieldCheck } from 'lucide-react'
import { useDeviceRequest } from '../../remote/useDeviceRequest'
import { ago } from '../../remote/toolText'
import { useNow } from '../../remote/transcriptView'
import type { SessionDetail } from '../../remote/types'
import { BandLoader } from '../brand/BandLoader'

export function DeviceWaiting({ detail, onPaired, keyboardPairing }: {
  detail: SessionDetail
  onPaired: () => void
  /** Link pairing (paste or scan the laptop's link), offered when AMP approval isn't available. */
  keyboardPairing: ReactNode
}) {
  const { state, untrusted, laptopFp, cancel, askAgain } = useDeviceRequest(detail, onPaired)
  const now = useNow(state.kind === 'waiting', 15_000)
  const host = detail.label || detail.host
  const daemon = detail.mode === 'daemon'

  return (
    <div className="py-5 px-[calc(1.25rem+env(safe-area-inset-left))] sm:p-8 max-w-[560px] w-full" data-testid="device-waiting">
      <span className="amp-label">Remote control</span>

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
              Approve it from AMP on a device you already use (it shows up on <a className="underline" href="/">My work</a>,
              on <a className="underline" href="/sessions">Sessions</a> and on any open session of {host}){daemon ? '.' : <>, or press <code className="font-mono">y</code> in the harness on the laptop.</>}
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
                {state.approved ? 'Approved. Waiting for the laptop to add this device…'
                  : state.asked_at_ms == null ? 'Sending the request to AMP…'
                  : <>Waiting… asked {ago(state.asked_at_ms, now)}</>}
              </span>
            </div>
            <p className="m-0 text-[12.5px] text-ink-3">This browser shows as <b className="text-ink-2">{state.device_name}</b>.</p>
            <div><button type="button" className="amp-btn amp-btn-sm amp-btn-ghost" onClick={cancel}>Cancel request</button></div>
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
        <p className="m-0 mt-4 amp-num text-[12px] text-ink-3" data-testid="laptop-key">Laptop key {laptopFp}</p>
      )}

      {untrusted > 0 && (
        <div className="mt-4 flex items-start gap-2 border border-danger bg-surface px-2.5 py-2 text-[12.5px] text-danger-ink" role="alert">
          <ShieldAlert size={15} className="shrink-0 mt-0.5" aria-hidden="true" />
          <span>Untrusted data from the relay was dropped ({untrusted}). Only messages signed by the laptop AMP has on record are used.</span>
        </div>
      )}
    </div>
  )
}
