/**
 * Drives one remote session: loads it, checks the pin, keeps the event stream
 * open (reconnecting with from_seq, reopening after 60 s of silence), runs every
 * frame through the event check in order, and sends signed commands.
 */
import { useCallback, useEffect, useLayoutEffect, useMemo, useReducer, useRef, useState } from 'react'
import { useRemote } from './remote-context'
import { answerBody, buildCommand, checkEvent, CommandInputError, historyBody, isSecurityVerdict, newClientMsgId, nextSeq, opAdvertised, type EventCheck } from './envelope'
import { NotPairedError } from './crypto'
import { KeyGateError } from './keyGate'
import { cancelAttachment, CommandSender, RelayError, uploadAttachment, UploadAbortedError, type AttachFile, type UploadProgress } from './transport'
import { isSessionEnded } from '../lib/session'
import { forgetPairingLink, pairingLinkFor, type PairingLink } from './pairingLink'
import { answerChoice, DEVICE_UNKNOWN_CODES, holdsReplayedTail, initialSessionState, refusalText, sessionReducer, type SessionState } from './session'
import type { AckBody, RelayFrame, CommandBody, CommandOp, CommandsBody, HarnessPin, PromptBody, QuestionItem, RefusedBody, SessionDetail, SlashBody } from './types'

/** Reopen the stream after this long without a byte (keepalives come every 20 s). */
export const SILENCE_MS = 60_000
/** Show "no answer from the laptop" after this long without an ack or refusal (5.2). */
export const ACK_TIMEOUT_MS = 10_000
/** Opening the session is retried after a passing failure: first after about this long, doubling… */
export const LOAD_RETRY_FIRST_MS = 1_000
/** …up to this long between tries (the event stream's reconnect uses the same 30 s cap). */
export const LOAD_RETRY_MAX_MS = 30_000

/**
 * Whether a failure to open the session can pass by itself: the relay isn't there (the proxy's
 * 502/503/504, or the relay's own 503 relay_unavailable), any other 5xx, 408 or 429, or the network
 * (fetch throws a TypeError). A 4xx refusal, or a local key error, won't pass by retrying.
 */
export function isTransientLoadError(e: unknown): boolean {
  if (e instanceof RelayError) return e.status >= 500 || e.status === 408 || e.status === 429 || e.status === 0
  return e instanceof TypeError
}

/** The relay's refusal when the session already has its maximum of viewer streams (protocol 8.3). */
export const TOO_MANY_VIEWERS = 'too_many_viewers'
/**
 * The relay frame telling this tab it was replaced by a newer viewer of the same person (#6413): the
 * relay closes this stream right after it: `event: relay`, `{"type":"replaced","reason":"newer_viewer"}`.
 * Reconnecting on it would evict the newer tab in turn, so the page waits for "Use here".
 */
export const REPLACED_FRAME_TYPE = 'replaced' satisfies RelayFrame['type']

/**
 * Why the event stream stopped and waits for the person instead of reconnecting by itself:
 * `too_many_viewers`, the relay refused the attach (429) because the session's viewer slots are full;
 * `replaced`, the session was opened in another tab, which took this tab's slot.
 */
export type StreamPause = 'too_many_viewers' | 'replaced'

/** How long an upload waits for the harness's `done` on its last chunk (it hashes the file first, 5.9.5). */
export const ATTACH_DONE_TIMEOUT_MS = 30_000

/** Human words for the harness's attach refusals (5.9.5, protocol 9.2). */
export function attachRefusalText(code: string, message?: string | null): string {
  const known: Record<string, string> = {
    upload_too_large: 'The laptop takes files of 10 MiB at most.',
    upload_quota: 'The laptop is holding too many uploads. Send or remove some first.',
    bad_chunk: 'Part of the file arrived out of order. Try again.',
    unknown_upload: 'The laptop dropped this upload. Try again.',
    upload_mismatch: 'The file arrived damaged. Try again.',
  }
  return known[code] ?? refusalText(code, message)
}

/** An upload failed for a reason to show on its chip. */
export class UploadFailedError extends Error {
  constructor(message: string) { super(message); this.name = 'UploadFailedError' }
}

/** A ready upload named by a prompt (5.9.5). */
export interface AttachedFile { upload_id: string; name: string }

/** What the composer needs to attach files, when the harness advertises `attach` and this device can sign. */
export interface AttachApi {
  /** Uploads one file; resolves once the harness has it whole (`done` on the last chunk), rejects with
   *  `UploadAbortedError` after `signal` aborts (a `cancel` is sent) or `UploadFailedError` for a refusal. */
  upload(file: AttachFile, opts: { upload_id: string; signal?: AbortSignal; onProgress?: (p: UploadProgress) => void }): Promise<void>
  /** Drops a ready upload that no prompt has named yet (best effort). */
  cancel(upload_id: string): void
}

type CommandReply = { op: 'ack'; body: AckBody } | { op: 'refused'; body: RefusedBody }

export type Phase =
  | { kind: 'loading' }
  | { kind: 'not_found' }
  | { kind: 'gone'; reason: string }
  /** `retrying`: the failure can pass (relay down, network, 5xx) and the page tries again by itself. */
  | { kind: 'error'; message: string; retrying: boolean }
  /**
   * No usable pin: the page asks for approval (DeviceWaiting). `stale` is set when this page dropped
   * the pin itself because the harness or relay refused this device with that code (AMP #6497).
   */
  | { kind: 'unpaired'; detail: SessionDetail; stale?: string }
  /** Not paired yet, but the page was opened from a pairing link (protocol 7.1). */
  | { kind: 'pairing'; detail: SessionDetail; link: PairingLink }
  | { kind: 'ready'; detail: SessionDetail; pin: HarnessPin; deviceId: string | null }

interface Sent { op: CommandOp; body: CommandBody; retried: boolean }

export function useRemoteSession(sessionId: string) {
  const { transport, crypto } = useRemote()
  const [phase, setPhase] = useState<Phase>({ kind: 'loading' })
  const [state, dispatch] = useReducer(sessionReducer, initialSessionState)
  const stateRef = useRef<SessionState>(state)
  useLayoutEffect(() => { stateRef.current = state })
  const lastApplied = useRef(0)
  /** The envelope ts of the newest applied event (5.7, #6304): a hello signed later may reset the seq. */
  const lastAppliedTs = useRef<number | null>(null)
  const lastSent = useRef(0)
  const sent = useRef(new Map<number, Sent>())
  const ackTimers = useRef(new Map<number, ReturnType<typeof setTimeout>>())
  /** Uploads in flight watch this device's acks and refusals (5.9.5). */
  const replyListeners = useRef(new Set<(r: CommandReply) => void>())
  /** The pin this page dropped after an `unknown_device` (AMP #6497): never trusted again on a reload,
   *  even if deleting it from the store failed. A new pairing writes a different pin. */
  const disowned = useRef<HarnessPin | null>(null)
  /** The seqs this page signed and posted under the current pin (prompts, resends and history alike).
   *  Only a refusal of one of them may drop the pin (AMP #6500): after a drop the stream re-attaches
   *  from the relay ring's oldest event and replays the old pin's signed `refused`, and a reloaded
   *  page meets it too. Neither answers a command sent under the new pin. */
  const pinSeqs = useRef(new Set<number>())
  /** Bumped after a pairing succeeds, to load the new pin. */
  const [loads, setLoads] = useState(0)
  /** Set while the event stream waits for the person (too many tabs, or replaced by another tab). */
  const [streamPause, setStreamPause] = useState<StreamPause | null>(null)
  /** Bumped by `reattach` to open the event stream again after a pause. */
  const [attaches, setAttaches] = useState(0)

  // ── Load the session and the pin ──────────────────────────────────────────
  // A failure that can pass (the relay down or restarting, a network blip, a 5xx) is retried with
  // backoff until it works, so a page opened during a relay outage opens the session by itself once
  // the relay is back (#2455), as a page that was already open does. 404, 410 and other refusals are
  // final. A retry that comes due while the tab is hidden is held, not sent, and runs once as soon as
  // the tab is shown again (#2549): background tabs make no loads, even during a relay outage.
  useEffect(() => {
    let cancelled = false
    let timer: ReturnType<typeof setTimeout> | undefined
    /** A retry came due while the tab was hidden: it runs when the tab is shown. */
    let held = false
    let backoff = LOAD_RETRY_FIRST_MS
    const load = async () => {
      clearTimeout(timer)
      timer = undefined // set again only while a retry is pending
      held = false
      try {
        const detail = await transport.getSession(sessionId)
        const [pin, deviceId] = await Promise.all([crypto.harnessPin(detail.harness_id), crypto.deviceId()])
        if (cancelled) return
        // Only a pin for exactly this harness counts; a relay-supplied key is never trusted (7.7, T-R-1).
        const d = disowned.current
        const dead = !!pin && !!d && pin.harness_id === d.harness_id && pin.harness_pub === d.harness_pub && pin.pinned_until_ms === d.pinned_until_ms
        if (!pin || dead || pin.harness_id !== detail.harness_id || pin.pinned_until_ms <= Date.now()) {
          const link = pairingLinkFor(sessionId)
          setPhase(link ? { kind: 'pairing', detail, link } : { kind: 'unpaired', detail })
        } else {
          // Already paired with this laptop: a pairing link isn't needed (pins last up to 30 days, D1).
          forgetPairingLink()
          setPhase({ kind: 'ready', detail, pin, deviceId })
        }
      } catch (e) {
        if (cancelled) return
        if (e instanceof RelayError && e.status === 404) setPhase({ kind: 'not_found' })
        else if (e instanceof RelayError && e.status === 410) setPhase({ kind: 'gone', reason: 'session_ended' })
        else {
          const message = e instanceof Error ? e.message : 'Failed to load the session'
          const retrying = isTransientLoadError(e)
          setPhase({ kind: 'error', message, retrying })
          if (retrying) {
            timer = setTimeout(retry, backoff * (0.8 + Math.random() * 0.4))
            backoff = Math.min(backoff * 2, LOAD_RETRY_MAX_MS)
          }
        }
      }
    }
    // A retry is due: load now if the tab is visible, otherwise hold it for when it is shown.
    const retry = () => {
      clearTimeout(timer)
      timer = undefined
      if (document.visibilityState === 'hidden') held = true
      else void load()
    }
    // Back online while a retry is pending: try at once instead of waiting out the backoff (held
    // instead, while the tab is hidden).
    const onOnline = () => {
      if (cancelled || timer === undefined) return
      backoff = LOAD_RETRY_FIRST_MS
      retry()
    }
    // Shown again with a retry held: try once, straight away, with the backoff starting over.
    const onVisibility = () => {
      if (cancelled || !held || document.visibilityState === 'hidden') return
      backoff = LOAD_RETRY_FIRST_MS
      void load()
    }
    window.addEventListener('online', onOnline)
    document.addEventListener('visibilitychange', onVisibility)
    void load()
    return () => {
      cancelled = true
      clearTimeout(timer)
      window.removeEventListener('online', onOnline)
      document.removeEventListener('visibilitychange', onVisibility)
    }
  }, [sessionId, transport, crypto, loads])

  const paired = useCallback(() => setLoads(n => n + 1), [])
  /** Try opening the session again now (the backoff starts over). */
  const retryLoad = paired

  // ── A pin the harness disowned (AMP #6497) ─────────────────────────────────
  // The device was revoked (or its pin ran out) while this browser still holds the harness's key:
  // every command, the history request first, is refused `unknown_device` — by the relay's early
  // check (403) or by the harness itself (a signed `refused`). Staying in the ready phase is a
  // read-only dead end (an installed PWA can't even clear its storage), so the page drops the pin
  // for this harness only, starts the session view over, and asks for approval again.
  const phaseRef = useRef(phase)
  useLayoutEffect(() => { phaseRef.current = phase })
  const dropPin = useCallback((code: string) => {
    const p = phaseRef.current
    if (p.kind !== 'ready') return
    const next: Phase = { kind: 'unpaired', detail: p.detail, stale: code }
    phaseRef.current = next // once: later refusals of the same burst are ignored
    disowned.current = p.pin
    void (async () => {
      try { await crypto.forgetHarness?.(p.pin.harness_id) } catch { /* `disowned` still keeps it out */ }
      for (const t of ackTimers.current.values()) clearTimeout(t)
      ackTimers.current.clear()
      sent.current.clear()
      pinSeqs.current.clear()
      lastApplied.current = 0
      lastAppliedTs.current = null
      dispatch({ type: 'reset' })
      setStreamPause(null)
      setPhase(next)
    })()
  }, [crypto])
  /** A relay refusal of one of this device's commands that means the pin is dead. */
  const relayDisowned = useCallback((e: unknown) => {
    if (e instanceof RelayError && e.status === 403 && DEVICE_UNKNOWN_CODES.has(e.code)) dropPin(e.code)
  }, [dropPin])

  const deviceId = phase.kind === 'ready' ? phase.deviceId : null
  const pin = phase.kind === 'ready' ? phase.pin : null
  const harnessId = phase.kind === 'ready' ? phase.detail.harness_id : null

  // ── Sending ───────────────────────────────────────────────────────────────
  const post = useCallback(async (seq: number, op: CommandOp, body: CommandBody) => {
    if (!deviceId || !harnessId) throw new NotPairedError()
    const env = await crypto.signCommand(buildCommand({ session_id: sessionId, harness_id: harnessId, device_id: deviceId, seq, ts: Date.now(), op, body }))
    pinSeqs.current.add(seq)
    await transport.postCommand(sessionId, env)
    dispatch({ type: 'outgoing_update', seq, patch: { state: 'forwarded' } })
    clearTimeout(ackTimers.current.get(seq))
    ackTimers.current.set(seq, setTimeout(() => dispatch({ type: 'outgoing_timeout', seq }), ACK_TIMEOUT_MS))
  }, [crypto, transport, sessionId, deviceId, harnessId])

  const sendCommand = useCallback(async (op: CommandOp, body: CommandBody, text: string | null = null, question_id?: string) => {
    const seq = nextSeq(lastSent.current, Date.now())
    lastSent.current = seq
    const client_msg_id = op === 'prompt' ? (body as { client_msg_id: string }).client_msg_id : null
    const base = { seq, op, client_msg_id, text, prompt_id: null, ...(question_id ? { question_id } : {}) }
    sent.current.set(seq, { op, body, retried: false })
    if (stateRef.current.online === false) {
      // Never queued for later (R-M8): refuse straight away. Nothing went out, so it can be sent again.
      dispatch({ type: 'outgoing', out: { ...base, state: 'refused', problem: refusalText('harness_offline'), resendable: op === 'prompt' } })
      return
    }
    dispatch({ type: 'outgoing', out: { ...base, state: 'sending', problem: null } })
    try {
      await post(seq, op, body)
    } catch (e) {
      // Send again must never run a prompt twice (#6366). Signing failed, or the relay answered with
      // an error: the relay never took it. A network failure (or a gateway timeout) leaves that open:
      // the POST may have arrived. Such a row waits for the stream to show no answer before it offers
      // Send again (see below); a late ack moves it on instead.
      const unsure = op === 'prompt' && !(typeof navigator !== 'undefined' && navigator.onLine === false)
        && (e instanceof RelayError ? e.status === 504 || e.status === 0 : !(e instanceof NotPairedError || e instanceof KeyGateError || e instanceof CommandInputError))
      const problem = e instanceof NotPairedError ? 'This browser isn\'t paired with the laptop yet.'
        : e instanceof KeyGateError ? e.message
        : e instanceof RelayError ? refusalText(e.code, e.message)
        : unsure ? 'Couldn\'t reach AMP, so it may not have arrived. Checking once the link is back…'
        : 'Couldn\'t reach AMP. Check your connection.'
      dispatch({ type: 'outgoing_update', seq, patch: { state: 'failed', problem, resendable: op === 'prompt' && !unsure, unsure } })
      relayDisowned(e)
    }
  }, [post, relayDisowned])

  /**
   * Send again on a prompt that certainly never ran (#6366): a new signed command, so a fresh seq, ts
   * and nonce (5.3), and a new client_msg_id for its new row. The old row goes. One go per row.
   */
  const resend = useCallback((seq: number) => {
    const out = stateRef.current.outgoing.find(o => o.seq === seq)
    const orig = sent.current.get(seq)
    if (!out || !orig || orig.op !== 'prompt' || !out.resendable || (out.state !== 'failed' && out.state !== 'refused')) return
    sent.current.delete(seq)
    dispatch({ type: 'outgoing_remove', seq })
    void sendCommand('prompt', { ...(orig.body as PromptBody), client_msg_id: newClientMsgId() }, out.text)
  }, [sendCommand])

  // A prompt whose POST failed on the network may still have reached the relay. Once the stream has
  // been live for the ack timeout (it replays from from_seq, so an answer would have come by then)
  // and nothing moved the row, it never ran: it can be sent again.
  const unsureSeqs = state.outgoing.filter(o => o.unsure && o.state === 'failed').map(o => o.seq).join(',')
  useEffect(() => {
    if (!unsureSeqs || state.connection !== 'live') return
    const t = setTimeout(() => {
      for (const seq of unsureSeqs.split(',').map(Number)) {
        if (!stateRef.current.outgoing.some(o => o.seq === seq && o.unsure && o.state === 'failed')) continue
        dispatch({ type: 'outgoing_update', seq, patch: { unsure: false, resendable: true, problem: 'Not sent: the laptop never got it.' } })
      }
    }, ACK_TIMEOUT_MS)
    return () => clearTimeout(t)
  }, [unsureSeqs, state.connection])

  const attachOn = opAdvertised(state.hello, 'attach')
  /** A prompt; `attachments` (ready uploads) only reach a harness that advertises `attach` (5.9.5). */
  const sendPrompt = useCallback((text: string, attachments?: AttachedFile[]) => {
    const body: PromptBody = attachOn && attachments?.length
      ? { text, client_msg_id: newClientMsgId(), attachments: attachments.map(a => a.upload_id) }
      : { text, client_msg_id: newClientMsgId() }
    return sendCommand('prompt', body, text || (attachments ?? []).map(a => a.name).join(', '))
  }, [sendCommand, attachOn])
  const stop = useCallback(() => sendCommand('stop', {}), [sendCommand])
  /** A `slash` command (5.9.2), built by `slashIntent`; `text` is the line as typed, shown with its output. */
  const sendSlash = useCallback((body: SlashBody, text: string) => sendCommand('slash', body, text), [sendCommand])
  const answerOn = opAdvertised(state.hello, 'answer')
  /**
   * Answer an open ticket question (5.9.4): the chosen option's index and/or the person's own words.
   * Null when the harness doesn't advertise `answer` or this browser can't sign. Throws
   * `CommandInputError` (words for people) for an answer that can't be sent.
   */
  const sendAnswer = useMemo(() => !answerOn || !deviceId ? null
    : (q: QuestionItem, option: number | null, text: string | null) => {
        if (!q.answerable) throw new CommandInputError('Answer this one at the laptop.')
        if (option !== null && option >= q.options.length) throw new CommandInputError('Bad option.')
        const body = answerBody(q.question_id, option, text)
        return sendCommand('answer', body, answerChoice(q, option, text), q.question_id)
      }, [answerOn, deviceId, sendCommand])
  /** Output this page produced itself (`/help`, 5.9.1), shown as a command's output. */
  const showLocal = useCallback((text: string, output: string) => dispatch({ type: 'local_command', text, output }), [])

  // ── History (6.6) ─────────────────────────────────────────────────────────
  // A `history` command shows no outgoing row: its answer is a `history_page` (or a `refused`), and
  // the transcript's own history rows show that it is loading or failed.
  const requestHistory = useCallback(async (before: string | null) => {
    if (!deviceId || !harnessId) return
    const seq = nextSeq(lastSent.current, Date.now())
    lastSent.current = seq
    dispatch({ type: 'history_request', seq, before })
    try {
      const env = await crypto.signCommand(buildCommand({ session_id: sessionId, harness_id: harnessId, device_id: deviceId, seq, ts: Date.now(),
        op: 'history', body: historyBody(before) }))
      pinSeqs.current.add(seq)
      await transport.postCommand(sessionId, env)
      clearTimeout(ackTimers.current.get(seq))
      // The 10 s "no answer from the laptop" timer (5.2) applies; the page or a refusal clears it.
      ackTimers.current.set(seq, setTimeout(() => dispatch({ type: 'history_failed', seq, problem: null }), ACK_TIMEOUT_MS))
    } catch (e) {
      const problem = e instanceof KeyGateError ? e.message
        : e instanceof RelayError ? refusalText(e.code, e.message)
        : e instanceof CommandInputError ? e.message
        : 'Couldn\'t reach AMP. Check your connection.'
      dispatch({ type: 'history_failed', seq, problem })
      relayDisowned(e)
    }
  }, [crypto, transport, sessionId, deviceId, harnessId, relayDisowned])

  const history = state.history
  const historyOn = opAdvertised(state.hello, 'history')
  const canRequestHistory = historyOn && !!deviceId && state.connection === 'live' && state.online === true && !state.ended && !state.versionMismatch
  // The snapshot on attach, and again after a gap, events_dropped or a seq reset (6.6.4): sent once
  // the stream is live, the hello advertises `history` and this device can sign.
  useEffect(() => {
    if (history.wanted && history.loading !== 'latest' && canRequestHistory) void requestHistory(null)
  }, [history.wanted, history.loading, canRequestHistory, requestHistory])

  /** The next older page, on the reader's action (the control, or scrolling to the top), one at a time (6.6.5). */
  const loadOlder = useCallback(() => {
    const h = stateRef.current.history
    if (!canRequestHistory || h.loading || !h.loaded || !h.cursor) return
    void requestHistory(h.cursor)
  }, [canRequestHistory, requestHistory])
  /** "Try again" on a failed history row. */
  const retryHistory = useCallback(() => {
    const h = stateRef.current.history
    if (!canRequestHistory || h.loading) return
    void requestHistory(h.error?.kind === 'older' && h.cursor ? h.cursor : null)
  }, [canRequestHistory, requestHistory])

  /** Handles a refused `seq_not_increasing` by re-signing once with last_seq + 1 (5.3). */
  const maybeResend = useCallback((b: RefusedBody) => {
    if (b.code !== 'seq_not_increasing' || !b.ref || b.last_seq == null) return false
    const orig = sent.current.get(b.ref.seq)
    if (!orig || orig.retried) return false
    const seq = Math.max(b.last_seq + 1, lastSent.current + 1)
    lastSent.current = seq
    sent.current.set(seq, { ...orig, retried: true })
    dispatch({ type: 'outgoing_update', seq: b.ref.seq, patch: { seq, state: 'sending' } })
    post(seq, orig.op, orig.body).catch(() => dispatch({ type: 'outgoing_update', seq, patch: { state: 'failed', problem: 'Couldn\'t resend.' } }))
    return true
  }, [post])

  // ── The event stream ──────────────────────────────────────────────────────
  useEffect(() => {
    if (!pin) return
    let stopped = false
    let close: (() => void) | null = null
    let silence: ReturnType<typeof setTimeout> | undefined
    let retry: ReturnType<typeof setTimeout> | undefined
    let backoff = 1000
    let chain: Promise<void> = Promise.resolve()
    const enqueue = (fn: () => Promise<void> | void) => { chain = chain.then(fn).catch(() => {}) }
    const rx = () => ({ session_id: sessionId, pinned_harness: pin, last_applied_seq: lastApplied.current, last_applied_ts: lastAppliedTs.current })

    const halt = () => { stopped = true; clearTimeout(silence); clearTimeout(retry); close?.(); close = null }
    // Stop for good until the person acts (reattach): no reconnect loop that only meets the same answer.
    const pause = (why: StreamPause) => { halt(); setStreamPause(why) }

    const handle = (r: EventCheck) => {
      if (stopped) return
      if (r.verdict === 'ok' && r.env) {
        const env = r.env
        if (r.seqReset) dispatch({ type: 'seq_reset', seq: env.seq, ts: env.ts })
        lastApplied.current = env.seq
        lastAppliedTs.current = env.ts
        if ((env.op === 'ack' || env.op === 'refused' || env.op === 'history_page') && env.device_id === deviceId) {
          const ref = (env.body as { ref?: { device_id: string; seq: number } | null }).ref
          if (ref && ref.device_id === deviceId) {
            clearTimeout(ackTimers.current.get(ref.seq))
            if (env.op !== 'history_page') {
              const reply = { op: env.op, body: env.body } as CommandReply
              for (const l of replyListeners.current) l(reply)
            }
            if (env.op === 'refused' && (env.body as RefusedBody).op !== 'history' && maybeResend(env.body as RefusedBody)) return dispatch({ type: 'skip', seq: env.seq })
          }
        }
        dispatch({ type: 'event', env, myDeviceId: deviceId })
        if (env.op === 'bye') halt()
        // Signed by the pinned harness: it no longer knows this device (AMP #6497).
        if (env.op === 'refused' && deviceId && env.device_id === deviceId) {
          const b = env.body as RefusedBody
          // Only a refusal of a command this page sent under this pin: the ring may replay the old pin's (AMP #6500).
          if (b.ref?.device_id === deviceId && pinSeqs.current.has(b.ref.seq) && DEVICE_UNKNOWN_CODES.has(b.code)) { halt(); dropPin(b.code) }
        }
      } else if (r.verdict === 'ignored_unknown_op' && r.env) {
        lastApplied.current = r.env.seq
        lastAppliedTs.current = r.env.ts
        dispatch({ type: 'skip', seq: r.env.seq })
      } else if (r.verdict === 'unsupported_version') {
        dispatch({ type: 'version_mismatch' })
        halt()
      } else if (isSecurityVerdict(r.verdict)) {
        dispatch({ type: 'untrusted', verdict: r.verdict })
      }
      // 'duplicate' is dropped silently
    }

    const armSilence = () => {
      clearTimeout(silence)
      silence = setTimeout(() => { close?.(); close = null; reconnect() }, SILENCE_MS)
    }

    const connect = () => {
      // One stream per tab, always: whatever opened before is closed first, so a reconnect never
      // holds two of the session's viewer slots (#6412).
      close?.()
      close = null
      if (stopped) return
      const from = lastApplied.current > 0 ? lastApplied.current + 1 : null
      // No resume point: what this page knew was in memory only, so it asks the laptop again (6.6.4).
      if (from === null) dispatch({ type: 'history_wanted' })
      close = transport.openEvents(sessionId, from, {
        onOpen: () => { backoff = 1000; armSilence() },
        onActivity: armSilence,
        onEnvelope: wire => enqueue(async () => handle(await checkEvent(wire, rx(), crypto.verifyEvent))),
        onSnapshot: wire => enqueue(async () => {
          const r = await checkEvent(wire, rx(), crypto.verifyEvent, { snapshot: true })
          if (stopped) return
          if (r.verdict === 'ok' && r.env) dispatch({ type: 'snapshot', env: r.env })
          else if (r.verdict === 'unsupported_version') { dispatch({ type: 'version_mismatch' }); halt() }
          else if (isSecurityVerdict(r.verdict)) dispatch({ type: 'untrusted', verdict: r.verdict })
        }),
        onRelay: frame => {
          // Replaced by another tab: stop now, before the relay's close can start a reconnect that
          // would take the slot back from the newer tab.
          if (frame.type === REPLACED_FRAME_TYPE) { if (!stopped) pause('replaced'); return }
          enqueue(() => {
          if (stopped) return
          dispatch({ type: 'relay', frame })
          if (frame.type === 'ended') halt()
          })
        },
        onClose: err => {
          clearTimeout(silence)
          if (stopped) return
          if (err && (err.status === 404 || err.status === 410)) {
            enqueue(() => { dispatch({ type: 'ended', reason: err.status === 404 ? 'session_ended' : err.code }) })
            halt()
            return
          }
          // Every viewer slot is taken (#6412): retrying by itself only gets the same 429, so say so.
          if (err && err.status === 429 && err.code === TOO_MANY_VIEWERS) { pause('too_many_viewers'); return }
          reconnect()
        },
      })
    }

    const reconnect = () => {
      // The sign-in session ended (#153): wait for "sign in again", don't retry.
      if (stopped || isSessionEnded()) return
      dispatch({ type: 'connection', connection: 'reconnecting' })
      clearTimeout(retry)
      retry = setTimeout(connect, backoff * (0.8 + Math.random() * 0.4))
      backoff = Math.min(backoff * 2, 30_000)
    }

    dispatch({ type: 'connection', connection: 'connecting' })
    connect()
    return halt
  }, [pin, sessionId, transport, crypto, deviceId, maybeResend, attaches, dropPin])

  /** Open the event stream again after a pause; it resumes from the last applied event. */
  const reattach = useCallback(() => {
    setStreamPause(null)
    setAttaches(n => n + 1)
  }, [])

  useEffect(() => {
    const timers = ackTimers.current
    return () => { for (const t of timers.values()) clearTimeout(t) }
  }, [])

  /** Disconnect: a signed `detach` first when we can, then the relay endpoint (8.3). */
  const disconnect = useCallback(async () => {
    if (stateRef.current.online && deviceId) await sendCommand('detach', {}).catch(() => {})
    try {
      await transport.disconnect(sessionId)
      dispatch({ type: 'ended', reason: 'disconnected' })
    } catch (e) {
      if (e instanceof RelayError && (e.status === 404 || e.status === 410)) dispatch({ type: 'ended', reason: 'disconnected' })
      else throw e
    }
  }, [transport, sessionId, deviceId, sendCommand])

  // ── Attachments (5.9.5) ──────────────────────────────────────────────────
  // One upload at a time per device (the composer queues them). Signed with the page's seq counter.
  const attach = useMemo<AttachApi | null>(() => {
    if (!attachOn || !deviceId || !harnessId) return null
    const sender = () => new CommandSender({ transport, crypto, session_id: sessionId, harness_id: harnessId, device_id: deviceId, lastSent })
    return {
      async upload(file, { upload_id, signal, onProgress }) {
        if (stateRef.current.online === false) throw new UploadFailedError(refusalText('harness_offline'))
        // Every seq this upload signs is above the floor; a refusal of an `attach` above it is this
        // upload's (only one is in flight per device; an older one's best-effort cancel is below it).
        const floor = lastSent.current + 1
        const acked = new Map<number, AckBody['result']>()
        let refusal: RefusedBody | null = null
        let wake = () => {}
        const inner = new AbortController()
        const onAbort = () => { inner.abort(); wake() }
        const listener = (r: CommandReply) => {
          if (r.body.op !== 'attach' || !r.body.ref || r.body.ref.seq < floor) return
          if (r.op === 'ack') acked.set(r.body.ref.seq, r.body.result)
          else if (!refusal) { refusal = r.body; inner.abort() }
          wake()
        }
        const failed = () => new UploadFailedError(attachRefusalText(refusal!.code, refusal!.message))
        if (signal?.aborted) throw new UploadAbortedError(upload_id)
        signal?.addEventListener('abort', onAbort)
        replyListeners.current.add(listener)
        let timer: ReturnType<typeof setTimeout> | undefined
        try {
          let last_seq: number
          try {
            ({ last_seq } = await uploadAttachment(sender(), file, { upload_id, signal: inner.signal, onProgress }))
          } catch (e) {
            if (refusal) throw failed()
            if (e instanceof UploadAbortedError || e instanceof UploadFailedError) throw e
            relayDisowned(e)
            throw new UploadFailedError(e instanceof KeyGateError ? e.message
              : e instanceof RelayError ? refusalText(e.code, e.message)
              : e instanceof CommandInputError ? e.message
              : 'Couldn\'t reach AMP. Check your connection.')
          }
          // Every chunk is through; the harness checks the hash and acks the last one `done`.
          await new Promise<void>((resolve, reject) => {
            wake = () => {
              if (refusal) reject(failed())
              else if (signal?.aborted) {
                void cancelAttachment(sender(), upload_id).catch(() => {})
                reject(new UploadAbortedError(upload_id))
              } else if (acked.get(last_seq) === 'done') resolve()
            }
            timer = setTimeout(() => reject(new UploadFailedError('No answer from the laptop.')), ATTACH_DONE_TIMEOUT_MS)
            wake()
          })
        } finally {
          clearTimeout(timer)
          replyListeners.current.delete(listener)
          signal?.removeEventListener('abort', onAbort)
        }
      },
      cancel(upload_id) { void cancelAttachment(sender(), upload_id).catch(() => {}) },
    }
  }, [attachOn, deviceId, harnessId, transport, crypto, sessionId, relayDisowned])

  // What the composer may run (5.9.1): null when the harness doesn't advertise `slash` (a typed `/…` is
  // then prompt text, as with an older harness); an empty list until its `commands` event arrives.
  const commands: CommandsBody | null = opAdvertised(state.hello, 'slash') ? (state.commands ?? { commands: [], local_only: [] }) : null

  // While the first latest page is due, the relay's replayed tail isn't painted (#6337): the page
  // replaces it (6.6.4), so the view shows the history skeleton instead of rows that would vanish.
  const held = holdsReplayedTail(state, canRequestHistory)
  const shown = useMemo(() => held ? { ...state, items: [] } : state, [held, state])

  return { phase, state: shown, sendPrompt, resend, sendSlash, sendAnswer, attach, showLocal, commands, stop, disconnect, paired, retryLoad, streamPause, reattach, canSign: !!deviceId, historyOn, loadOlder, retryHistory }
}
