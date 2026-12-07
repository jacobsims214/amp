/**
 * Asks AMP to approve this browser for a laptop it isn't paired with (protocol 7.8.2), for a page
 * opened without a pairing link: a headless daemon has nobody at its keyboard to show a link to.
 *
 * 1. Reads the laptop's record from amp-api and goes on only if `fp(harness_pub) == harness_id`;
 *    otherwise AMP approval isn't available and the page offers link pairing instead.
 * 2. Creates or reuses the device key and opens the session's event stream (so the result can't
 *    be missed), then POSTs the device request signed by the device key.
 * 3. Shows the device's display fingerprint while it waits, and the laptop's from the record key it
 *    will pin (`laptopFp`; never the relay's `harness_fp_display`); polls the request every 3 s for
 *    `denied`, `expired`, `cancelled` or `failed`, and waits on the stream for the harness's signed
 *    `pair_result` (`pairing_id` = `request_id`).
 * 4. On `accepted`, verified with the key from AMP's record, pins that key (7.8.5: a key is pinned
 *    only from a link's `h` or from amp-api's harness record, never from the relay).
 *
 * Leaving the page, or Cancel, deletes the request (best effort).
 *
 * Approval while no page listens (AMP #6409). The owner often approves on this very device, so the
 * page may be gone when the laptop's `pair_result` comes. Before asking again the page adopts this
 * device's own open or just-approved request for this session (from `GET …?state=all`) instead of
 * POSTing a new one, and reads the session's event stream from its oldest buffered event (the relay
 * keeps 10 minutes, protocol 11), where the signed `pair_result` for that request still is. It is
 * verified and pinned exactly as above. amp-api's `pinned` state alone never pins anything: when a
 * poll says `pinned` but no signed result came, the page re-reads the stream once, then asks again.
 * The waiting screen can also approve the request in place (`approve`), so nobody has to leave it.
 */
import { useCallback, useEffect, useRef, useState } from 'react'
import { useRemote } from './remote-context'
import { checkEvent, isSecurityVerdict } from './envelope'
import { b64uDecode, displayFingerprint, keyMatchesId } from './protocol'
import { deviceNameFromUA } from './deviceName'
import {
  buildDeviceRequest, createRefusalText, DEVICE_REQUEST_POLL_MS, DEVICE_REQUEST_TTL_MS, errorCode, httpDeviceApproval,
  missedResultText, noApprovalFor, requestEndText, type NoApproval,
} from './deviceRequest'
import { MAX_PIN_MS } from './webCrypto'
import { isSessionEnded } from '../lib/session'
import type { DeviceRequestDetail } from '../api/client'
import type { HarnessPin, PairResultBody, SessionDetail } from './types'

export type DeviceRequestState =
  | { kind: 'checking' }
  /** AMP approval can't be used for this laptop: pair from the laptop instead. */
  | { kind: 'no_approval'; why: NoApproval }
  /** `approved`: AMP said yes and the laptop is adding the key. */
  | { kind: 'waiting'; fp: string; device_name: string; asked_at_ms: number | null; approved: boolean }
  | { kind: 'paired' }
  | { kind: 'failed'; title: string; message: string; canRetry: boolean }

/** How far back the relay's ring reaches (protocol 11): an approval older than this has no result left to read. */
const RING_MS = 10 * 60_000

/**
 * This device's request for this session that the page can take up again instead of asking anew:
 * still pending, or approved or pinned within the relay ring's reach and not revoked since. Newest first.
 */
export function adoptableRequest(list: DeviceRequestDetail[], i: {
  device_id: string; harness_id: string; session_id: string; now: number; skip: ReadonlySet<string>
}): DeviceRequestDetail | null {
  const ok = list.filter(r => r.device_id === i.device_id && r.harness?.harness_id === i.harness_id
    && r.session_id === i.session_id && !r.revoked_at_ms && !i.skip.has(r.request_id)
    && (r.state === 'pending' ? r.expires_at_ms > i.now
      : (r.state === 'approved' || r.state === 'pinned') && (r.decided_at_ms ?? r.created_at_ms) > i.now - RING_MS))
  return ok.sort((a, b) => b.created_at_ms - a.created_at_ms)[0] ?? null
}

interface Prepared {
  /** The laptop key from amp-api's record, as a provisional pin to check events with. */
  pin: HarnessPin
  request_id: string
  device_id: string
  device_name: string
  /** When the request was made: now for a new one, its `created_at_ms` for an adopted one. */
  asked_at_ms: number
  /** An earlier request of this device taken up again, with its state when read (AMP #6409). */
  adopted: { state: string } | null
  fp: string
  /** The display fingerprint of `pin`'s key: the laptop key this page checks events with and pins. */
  laptopFp: string
  /** Signs and POSTs the request, once: later calls return the same answer. An adopted request isn't sent again. */
  send(): Promise<{ expires_at_ms: number | null }>
}

/** What an in-place approval (`approve`) came to, for the waiting screen. */
export type ApproveOutcome = { ok: true } | { ok: false; error: unknown }

export function useDeviceRequest(detail: SessionDetail, onPaired: () => void) {
  const { transport, crypto, approval = httpDeviceApproval } = useRemote()
  const [state, setState] = useState<DeviceRequestState>({ kind: 'checking' })
  const [untrusted, setUntrusted] = useState(0)
  /** The laptop key from amp-api's record (checked against the harness id), for people to compare. */
  const [laptopFp, setLaptopFp] = useState<string | null>(null)
  const [attempt, setAttempt] = useState(0)
  /** False after Cancel: nothing is asked until the person asks again. */
  const [active, setActive] = useState(true)
  // One request per attempt, even when React runs the effect twice (StrictMode).
  const prepared = useRef(new Map<number, Promise<Prepared | { none: NoApproval }>>())
  /** The open request: what Cancel and leaving the page delete. */
  const live = useRef<string | null>(null)
  /** A cleanup's cancel, held one tick so StrictMode's re-run can take it back. */
  const pendingCancel = useRef<ReturnType<typeof setTimeout> | undefined>(undefined)
  /** The request this page waits on (sent or adopted), for the in-place approve. */
  const current = useRef<string | null>(null)
  /** Adopted requests whose signed result couldn't be found: never taken up again. */
  const skip = useRef(new Set<string>())
  const onPairedRef = useRef(onPaired)
  useEffect(() => { onPairedRef.current = onPaired })

  useEffect(() => {
    clearTimeout(pendingCancel.current)
    if (!active) return
    let stopped = false
    let close: (() => void) | null = null
    let poll: ReturnType<typeof setTimeout> | undefined
    let expiry: ReturnType<typeof setTimeout> | undefined
    let retry: ReturnType<typeof setTimeout> | undefined
    let chain: Promise<void> = Promise.resolve()
    let lastApplied = 0
    const halt = () => { stopped = true; clearTimeout(poll); clearTimeout(expiry); clearTimeout(retry); close?.(); close = null }
    const finish = (next: DeviceRequestState) => {
      if (stopped) return
      halt()
      live.current = null
      setState(next)
    }
    const fail = (title: string, message: string, canRetry: boolean) => finish({ kind: 'failed', title, message, canRetry })

    ;(async () => {
      let p = prepared.current.get(attempt)
      if (!p) {
        p = (async (): Promise<Prepared | { none: NoApproval }> => {
          // 1. The laptop's key, from amp-api's record and only if it hashes to the session's harness id.
          // A failed read (an AMP without the route, or no network) means AMP approval can't be used now.
          let harnesses
          try { harnesses = await approval.listHarnesses() } catch (e) {
            return { none: errorCode(e) === 'not_found' || (e as { status?: number })?.status === 404 ? 'unregistered' as const : 'unavailable' as const }
          }
          const rec = harnesses.find(h => h.harness_id === detail.harness_id)
          if (!rec || !(await keyMatchesId(rec.harness_pub, detail.harness_id))) return { none: 'unregistered' as const }
          const pin: HarnessPin = { harness_id: rec.harness_id, harness_pub: rec.harness_pub, host: detail.host, pinned_until_ms: Number.MAX_SAFE_INTEGER }
          // 2. The device key, then this device's earlier request if one can be taken up again (it may
          // have been approved while no page listened), else a new signed request (sent once the
          // stream is open, below). A failed read just means a new request.
          const device = await crypto.ensureDevice()
          const fp = await displayFingerprint(b64uDecode(device.device_pub))
          const laptopFp = await displayFingerprint(b64uDecode(rec.harness_pub))
          const mine = await approval.listRequests().catch(() => [] as DeviceRequestDetail[])
          const old = adoptableRequest(mine, { device_id: device.device_id, harness_id: rec.harness_id, session_id: detail.session_id, now: Date.now(), skip: skip.current })
          if (old) {
            const until = old.state === 'pending' ? old.expires_at_ms : null
            return {
              pin, request_id: old.request_id, device_id: device.device_id, device_name: old.device_name,
              asked_at_ms: old.created_at_ms, adopted: { state: old.state }, fp, laptopFp,
              send: () => Promise.resolve({ expires_at_ms: until }),
            }
          }
          const request = buildDeviceRequest({ session_id: detail.session_id, harness_id: rec.harness_id, device, device_name: deviceNameFromUA(navigator.userAgent) })
          let created: Promise<{ expires_at_ms: number | null }> | null = null
          const send = () => created ??= crypto.signDeviceRequest(request).then(sig => approval.createRequest({ request, sig }))
          return { pin, request_id: request.request_id, device_id: request.device_id, device_name: request.device_name, asked_at_ms: request.ts, adopted: null, fp, laptopFp, send }
        })()
        prepared.current.set(attempt, p)
      }
      let prep: Awaited<typeof p>
      try { prep = await p } catch (e) {
        return fail('Couldn\'t ask AMP', e instanceof Error ? e.message : 'This browser couldn\'t create or use its device key.', true)
      }
      if (stopped) return
      if ('none' in prep) return finish({ kind: 'no_approval', why: prep.none })
      const { pin, request_id } = prep
      const adoptedApproved = prep.adopted != null && prep.adopted.state !== 'pending'
      current.current = request_id
      setLaptopFp(prep.laptopFp)
      setState(s => s.kind === 'waiting' ? s : { kind: 'waiting', fp: prep.fp, device_name: prep.device_name, asked_at_ms: null, approved: adoptedApproved })
      /** Polls that saw `pinned` without the signed result having arrived (AMP #6409). */
      let pinnedUnheard = 0

      const onResult = async (b: PairResultBody) => {
        if (b.result !== 'accepted') {
          const end = requestEndText(b.result === 'rejected' ? 'denied' : b.result, b.code)
          return fail(end.title, end.message, true)
        }
        halt()
        try {
          await crypto.pinHarness({ ...pin, pinned_until_ms: b.pinned_until_ms ?? Date.now() + MAX_PIN_MS })
        } catch (e) {
          live.current = null
          setState({ kind: 'failed', title: 'Couldn\'t save the pairing', message: e instanceof Error ? e.message : 'Saving the laptop key failed.', canRetry: false })
          return
        }
        live.current = null
        setState({ kind: 'paired' })
        onPairedRef.current()
      }

      // 3. Poll the request for the outcomes the stream doesn't carry (7.8.2).
      const check = () => {
        clearTimeout(poll)
        if (stopped) return
        if (document.visibilityState === 'hidden') { poll = setTimeout(check, DEVICE_REQUEST_POLL_MS); return }
        approval.getRequest(request_id).then(r => {
          if (stopped) return
          if (r.state === 'approved' || r.state === 'pinned') setState(s => s.kind === 'waiting' && !s.approved ? { ...s, approved: true } : s)
          if ((r.state === 'approved' || r.state === 'pinned') && r.revoked_at_ms) {
            const end = requestEndText('revoked')
            return fail(end.title, end.message, true)
          }
          if (r.state === 'pinned') {
            // The laptop has pinned this device, but its signed result hasn't reached this page (the
            // page wasn't listening, or the stream skipped it). Read the relay's buffer again from
            // its oldest event once; if the result isn't there either, it's gone: ask again rather
            // than pin on amp-api's word alone (7.8.5).
            pinnedUnheard += 1
            if (pinnedUnheard === 1) { close?.(); close = null; clearTimeout(retry); lastApplied = 0; connect() }
            else {
              skip.current.add(request_id)
              const end = missedResultText()
              return fail(end.title, end.message, true)
            }
          }
          if (r.state === 'failed' && noApprovalFor(r.result_code ?? undefined)) return finish({ kind: 'no_approval', why: 'disabled' })
          if (r.state === 'denied' || r.state === 'expired' || r.state === 'cancelled' || r.state === 'failed') {
            const end = requestEndText(r.state, r.result_code)
            return fail(end.title, end.message, true)
          }
          poll = setTimeout(check, DEVICE_REQUEST_POLL_MS)
        }, () => { if (!stopped) poll = setTimeout(check, DEVICE_REQUEST_POLL_MS) })
      }

      const post = () => {
        prep.send().then(r => {
          if (stopped) return
          live.current = request_id
          setState(s => s.kind === 'waiting' ? { ...s, asked_at_ms: s.asked_at_ms ?? prep.asked_at_ms } : s)
          // An adopted request that is already approved or pinned has no 10 minutes left to run out:
          // the poll settles it (above).
          const until = adoptedApproved ? null : r.expires_at_ms ?? prep.asked_at_ms + DEVICE_REQUEST_TTL_MS
          clearTimeout(expiry)
          if (until != null) expiry = setTimeout(() => {
            const end = requestEndText('expired')
            fail(end.title, end.message, true)
          }, Math.max(0, until - Date.now()) + 5_000)
          poll = setTimeout(check, DEVICE_REQUEST_POLL_MS)
        }, e => {
          const code = errorCode(e)
          const none = noApprovalFor(code)
          if (none) return finish({ kind: 'no_approval', why: none })
          const t = createRefusalText(code, e instanceof Error ? e.message : '')
          fail('Couldn\'t ask for approval', t.message, t.retry)
        })
      }

      // The stream is open before the request is sent, so the result can't be missed (as 7.4).
      let sent = false
      const connect = () => {
        close = transport.openEvents(detail.session_id, lastApplied > 0 ? lastApplied + 1 : null, {
          onOpen: () => { if (!sent) { sent = true; post() } },
          onActivity: () => {},
          onEnvelope: wire => { chain = chain.then(async () => {
            const r = await checkEvent(wire, { session_id: detail.session_id, pinned_harness: pin, last_applied_seq: lastApplied }, crypto.verifyEvent)
            if (stopped) return
            if ((r.verdict === 'ok' || r.verdict === 'ignored_unknown_op') && r.env) {
              lastApplied = r.env.seq
              const b = r.env.body as PairResultBody
              if (r.verdict === 'ok' && r.env.op === 'pair_result' && r.env.device_id === prep.device_id && b.pairing_id === request_id) await onResult(b)
            } else if (r.verdict === 'unsupported_version') {
              fail('Update AMP', 'This laptop runs a newer harness; update AMP.', false)
            } else if (isSecurityVerdict(r.verdict)) {
              setUntrusted(n => n + 1)
            }
          }).catch(() => {}) },
          onSnapshot: () => {},
          onRelay: frame => { if (frame.type === 'ended') fail('This session has ended', 'The agent ended this session. Open its new session from the Sessions page.', false) },
          onClose: err => {
            if (stopped) return
            if (err && (err.status === 404 || err.status === 410)) return fail('This session has ended', 'The agent ended this session. Open its new session from the Sessions page.', false)
            if (isSessionEnded()) return // signed out (#153): the app prompts to sign in again
            retry = setTimeout(connect, 2_000)
          },
        })
      }
      connect()
    })()

    // Leaving the page cancels the request (7.8.2). A cleanup (unmount, or StrictMode's rehearsal)
    // cancels one tick later, so a re-run of this same attempt can keep it.
    const onLeave = () => { const id = live.current; if (id) void approval.cancelRequest(id, true).catch(() => {}) }
    window.addEventListener('pagehide', onLeave)
    return () => {
      halt()
      window.removeEventListener('pagehide', onLeave)
      const id = live.current
      if (!id) return
      pendingCancel.current = setTimeout(() => {
        if (live.current === id) live.current = null
        void approval.cancelRequest(id).catch(() => {})
      }, 0)
    }
  }, [active, attempt, crypto, transport, approval, detail])

  const cancel = useCallback(() => {
    const id = live.current
    live.current = null
    if (id) void approval.cancelRequest(id).catch(() => {})
    setState({ kind: 'failed', ...requestEndText('cancelled'), canRetry: true })
    setActive(false) // stops this attempt's stream and polling; nothing starts until asked again
  }, [approval])

  const askAgain = useCallback(() => {
    setState({ kind: 'checking' })
    setActive(true)
    setAttempt(a => a + 1)
  }, [])

  /**
   * The signed-in owner approves this very device from its waiting screen (AMP #6409), with the
   * same call as an approval card (8.5.2: amp-api still requires a sign-in under 12 h). The page
   * keeps listening, so the laptop's signed result opens the session in this tab.
   */
  const approve = useCallback(async (): Promise<ApproveOutcome> => {
    const id = current.current
    if (!id) return { ok: false, error: new Error('There is no request to approve yet.') }
    try {
      await approval.approveRequest(id)
    } catch (error) {
      return { ok: false, error }
    }
    setState(s => s.kind === 'waiting' && !s.approved ? { ...s, approved: true } : s)
    return { ok: true }
  }, [approval])

  return { state, untrusted, laptopFp, cancel, askAgain, approve }
}
