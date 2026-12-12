/**
 * How the page talks to the relay's browser leg (protocol 8.3). Same-origin
 * only: the page never takes an endpoint from its URL (T-UI-8).
 *
 * The event stream is read with fetch + a small SSE parser rather than
 * EventSource, so the page sees keepalive comments (EventSource hides them and
 * can't notice a silent stream) and controls `from_seq` itself on reconnect.
 */
import { b64uEncode, sha256, type PairMessage } from './protocol'
import type { RemoteCrypto } from './crypto'
import {
  ATTACH_CHUNK_BYTES, MAX_COMMAND_BYTES, answerBody, attachCancelBody, attachChunkBody, attachChunkCount, attachStartBody,
  buildCommand, historyBody, newUploadId, nextSeq, promptBody, slashBody, utf8Length,
} from './envelope'
import type { CommandBodies, CommandEnvelope, CommandOp, RelayFrame, SessionDetail, SessionSummary } from './types'
import { apiErrorMessage, NOT_SIGNED_IN } from '../lib/apiError'
import { isSessionEnded, markSessionEnded, sessionLost } from '../lib/session'

export class RelayError extends Error {
  status: number
  code: string
  /** A 429's `Retry-After` (or body `retry_after_s`), in seconds; null when the relay gave none. */
  retryAfterS: number | null
  constructor(status: number, code: string, message: string, retryAfterS: number | null = null) {
    super(message)
    this.name = 'RelayError'
    this.status = status
    this.code = code
    this.retryAfterS = retryAfterS
  }
}

export interface EventStreamHandlers {
  /** The stream is open (headers received). */
  onOpen(): void
  /** Any bytes arrived, keepalives included. */
  onActivity(): void
  /** `event: envelope` (`id` is the SSE id, the seq). */
  onEnvelope(wire: string): void
  /** `event: snapshot`. */
  onSnapshot(wire: string): void
  /** `event: relay`: unsigned status from AMP. */
  onRelay(frame: RelayFrame): void
  /** The stream ended or failed; `err` is set for HTTP errors. */
  onClose(err?: RelayError): void
}

export interface RelayTransport {
  listSessions(): Promise<SessionSummary[]>
  getSession(id: string): Promise<SessionDetail>
  /** Opens the event stream; returns a function that closes it. */
  openEvents(id: string, fromSeq: number | null, h: EventStreamHandlers): () => void
  /** POSTs one signed command. Resolves on 202; rejects with RelayError otherwise. */
  postCommand(id: string, env: CommandEnvelope): Promise<void>
  disconnect(id: string): Promise<void>
  /** Ends every live session of the caller and forgets their devices (protocol 8.3). */
  revokeAll(): Promise<{ ended: number; devices_revoked: number }>
  /** POSTs a pair request (protocol 7.3). Resolves on 202 with the pairing window's expiry. */
  pair(id: string, msg: PairMessage): Promise<{ expires_at_ms: number | null }>
  /**
   * The caller's newest live proven session of a harness (8.3 `GET /api/sessions/by-harness/:harness_id`,
   * #6251): a daemon's stable address `/sessions/h/<harness_id>`. Rejects with RelayError 404 when there is none.
   */
  sessionByHarness?(harnessId: string, projectId?: number): Promise<string>
}

/** Shown when the relay service isn't running (amp-relay scaled to 0 or not deployed). */
export const RELAY_DOWN_MESSAGE = "Remote control is unavailable right now (the relay service isn't running)."

/**
 * The error for a failed relay call. A 502/503/504 without a relay `code` is
 * the proxy in front of AMP answering for a relay that isn't there (Envoy's
 * "no healthy upstream"), the same rule the harness uses (relay.rs). A 503
 * that the relay itself sends carries a code (relay_unavailable,
 * audit_unavailable) and keeps its own message.
 */
async function errorFrom(res: Response): Promise<RelayError> {
  // The proxy turned this away (#153): the whole app shows "sign in again".
  if (sessionLost(res)) markSessionEnded()
  const raw = await res.text().catch(() => '')
  let body: { error?: string; code?: string; retry_after_s?: unknown } = {}
  try {
    const parsed: unknown = JSON.parse(raw)
    if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) body = parsed as typeof body
  } catch { /* not JSON: a proxy's text page */ }
  if (!body.code && (res.status === 502 || res.status === 503 || res.status === 504)) {
    return new RelayError(res.status, 'relay_down', RELAY_DOWN_MESSAGE)
  }
  const header = Number(res.headers.get('Retry-After') ?? NaN)
  const retryAfterS = Number.isFinite(header) && header >= 0 ? header
    : typeof body.retry_after_s === 'number' && body.retry_after_s >= 0 ? body.retry_after_s : null
  return new RelayError(res.status, body.code ?? `http_${res.status}`, apiErrorMessage(res.status, body.error, `Request failed (${res.status})`), retryAfterS)
}

/** Once the session has ended (#153) no relay call goes out: the app shows "sign in again". */
function refuseIfEnded() {
  if (isSessionEnded()) throw new RelayError(401, 'session_ended', NOT_SIGNED_IN)
}

const enc = encodeURIComponent

/** Feeds SSE text and emits complete events (event name, data, id). */
export class SSEParser {
  private buf = ''
  private event = ''
  private data: string[] = []
  private onEvent: (name: string, data: string) => void
  constructor(onEvent: (name: string, data: string) => void) { this.onEvent = onEvent }

  push(chunk: string) {
    this.buf += chunk
    let nl: number
    while ((nl = this.buf.search(/\r\n|\n|\r/)) >= 0) {
      if (nl === this.buf.length - 1 && this.buf.endsWith('\r')) break // maybe half of a CRLF split across chunks
      const line = this.buf.slice(0, nl)
      this.buf = this.buf.slice(nl + (this.buf.startsWith('\r\n', nl) ? 2 : 1))
      this.line(line)
    }
  }

  private line(line: string) {
    if (line === '') {
      if (this.data.length) this.onEvent(this.event || 'message', this.data.join('\n'))
      this.event = ''
      this.data = []
      return
    }
    if (line.startsWith(':')) return // comment (keepalive)
    const i = line.indexOf(':')
    const field = i < 0 ? line : line.slice(0, i)
    let value = i < 0 ? '' : line.slice(i + 1)
    if (value.startsWith(' ')) value = value.slice(1)
    if (field === 'event') this.event = value
    else if (field === 'data') this.data.push(value)
    // `id` and `retry` are handled by the caller (seq tracking and backoff)
  }
}

export const httpTransport: RelayTransport = {
  async listSessions() {
    refuseIfEnded()
    const res = await fetch('/api/sessions', { headers: { Accept: 'application/json' } })
    if (!res.ok) throw await errorFrom(res)
    const body = await res.json() as { sessions?: SessionSummary[] }
    return body.sessions ?? []
  },

  async sessionByHarness(harnessId, projectId) {
    refuseIfEnded()
    const q = projectId != null ? `?project_id=${projectId}` : ''
    const res = await fetch(`/api/sessions/by-harness/${enc(harnessId)}${q}`, { headers: { Accept: 'application/json' } })
    if (!res.ok) throw await errorFrom(res)
    return ((await res.json()) as { session_id: string }).session_id
  },

  async getSession(id) {
    refuseIfEnded()
    const res = await fetch(`/api/sessions/${enc(id)}`, { headers: { Accept: 'application/json' } })
    if (!res.ok) throw await errorFrom(res)
    return res.json()
  },

  openEvents(id, fromSeq, h) {
    const ctl = new AbortController()
    const url = `/api/sessions/${enc(id)}/events${fromSeq != null ? `?from_seq=${fromSeq}` : ''}`
    const parser = new SSEParser((name, data) => {
      if (name === 'envelope') h.onEnvelope(data)
      else if (name === 'snapshot') h.onSnapshot(data)
      else if (name === 'relay') {
        try { h.onRelay(JSON.parse(data) as RelayFrame) } catch { /* not a frame we know */ }
      }
    })
    let closed = false
    const finish = (err?: RelayError) => { if (!closed) { closed = true; h.onClose(err) } }
    ;(async () => {
      try {
        refuseIfEnded()
        const res = await fetch(url, { headers: { Accept: 'text/event-stream' }, signal: ctl.signal, cache: 'no-store' })
        // Signed out, fetch follows the proxy's redirect to the sign-in page and gets a 200 in
        // HTML. Read as an open stream, that page reset the backoff and ended at once, so the
        // stream reopened every ~2 s, each time starting a sign-in that overwrote the one the
        // person was in the middle of (#153).
        if (res.ok && sessionLost(res)) {
          markSessionEnded()
          finish(new RelayError(401, 'session_ended', NOT_SIGNED_IN))
          return
        }
        if (!res.ok || !res.body) { finish(await errorFrom(res)); return }
        h.onOpen()
        const reader = res.body.pipeThrough(new TextDecoderStream()).getReader()
        for (;;) {
          const { value, done } = await reader.read()
          if (done) break
          h.onActivity()
          parser.push(value)
        }
        finish()
      } catch (e) {
        finish(e instanceof RelayError ? e : undefined)
      }
    })()
    return () => { closed = true; ctl.abort() }
  },

  async postCommand(id, env) {
    refuseIfEnded()
    const res = await fetch(`/api/sessions/${enc(id)}/commands`, {
      method: 'POST', headers: { 'Content-Type': 'application/json; charset=utf-8' }, body: JSON.stringify(env),
    })
    if (res.status !== 202 && !res.ok) throw await errorFrom(res)
  },

  async disconnect(id) {
    refuseIfEnded()
    const res = await fetch(`/api/sessions/${enc(id)}/disconnect`, { method: 'POST' })
    if (!res.ok) throw await errorFrom(res)
  },

  async revokeAll() {
    refuseIfEnded()
    const res = await fetch('/api/sessions/revoke-all', { method: 'POST' })
    if (!res.ok) throw await errorFrom(res)
    const body = await res.json().catch(() => ({})) as { ended?: number; devices_revoked?: number }
    return { ended: body.ended ?? 0, devices_revoked: body.devices_revoked ?? 0 }
  },

  async pair(id, msg) {
    refuseIfEnded()
    const res = await fetch(`/api/sessions/${enc(id)}/pair`, {
      method: 'POST', headers: { 'Content-Type': 'application/json; charset=utf-8' }, body: JSON.stringify(msg),
    })
    if (!res.ok) throw await errorFrom(res)
    const body = await res.json().catch(() => ({})) as { expires_at_ms?: number }
    return { expires_at_ms: typeof body.expires_at_ms === 'number' ? body.expires_at_ms : null }
  },
}

// ── Signed command sending (5.3, 5.9, 6.6.3) ────────────────────────────────

/** Where a signed command goes, and who signs it. */
export interface CommandSenderOptions {
  transport: Pick<RelayTransport, 'postCommand'>
  crypto: Pick<RemoteCrypto, 'signCommand'>
  session_id: string
  harness_id: string
  device_id: string
  /**
   * The device's last sent seq, shared with whatever else sends for this page (5.3: one seq space per
   * device and session). Defaults to a private counter.
   */
  lastSent?: { current: number }
  now?: () => number
}

export interface SentCommand { seq: number; env: CommandEnvelope }

/**
 * Builds, signs and POSTs commands (`buildCommand` → `signCommand` → `postCommand`), taking each `seq` per
 * the browser rule `max(last_sent + 1, now)`. Resolves with the seq on the relay's 202 (only "forwarded",
 * 5.2: the harness's verdict comes on the event stream as `ack`, `refused` or `history_page`). The caller
 * checks the op against `hello.ops` first (`opAdvertised`).
 */
export class CommandSender {
  private readonly o: CommandSenderOptions
  private readonly lastSent: { current: number }
  constructor(o: CommandSenderOptions) {
    this.o = o
    this.lastSent = o.lastSent ?? { current: 0 }
  }

  get session_id() { return this.o.session_id }

  async send<O extends CommandOp>(op: O, body: CommandBodies[O], seq?: number): Promise<SentCommand> {
    const now = (this.o.now ?? Date.now)()
    const s = seq ?? nextSeq(this.lastSent.current, now)
    this.lastSent.current = Math.max(this.lastSent.current, s)
    const env = await this.o.crypto.signCommand(buildCommand({
      session_id: this.o.session_id, harness_id: this.o.harness_id, device_id: this.o.device_id, seq: s, ts: now, op, body,
    }))
    if (utf8Length(JSON.stringify(env)) > MAX_COMMAND_BYTES) throw new RelayError(413, 'too_large', 'That command is too large.')
    await this.o.transport.postCommand(this.o.session_id, env)
    return { seq: s, env }
  }

  /** 6.6.3: `before` null for the latest page (the snapshot on attach, 6.6.4), a cursor for an older one. */
  async history(before: string | null, limit?: number) { return this.send('history', historyBody(before, limit)) }
  /** 5.9.2: only for a name in the latest `commands` event (`slashIntent` routes typed text). */
  async slash(name: string, args: string | null = null) { return this.send('slash', slashBody(name, args)) }
  /** 5.9.4. */
  async answer(questionId: string, option: number | null, text: string | null) { return this.send('answer', answerBody(questionId, option, text)) }
  /** 5.1; `attachments` only when the harness advertises `attach` (5.9.5). */
  async prompt(text: string, clientMsgId: string, attachments?: string[]) { return this.send('prompt', promptBody(text, clientMsgId, attachments)) }
  async stop() { return this.send('stop', {}) }
}

export interface AttachFile { name: string; mime: string; bytes: Uint8Array }

export interface UploadProgress { upload_id: string; sent_bytes: number; size: number; chunk: number; chunks: number }

export interface UploadOptions {
  /** Defaults to a fresh id (`newUploadId`). */
  upload_id?: string
  /** Paces the chunks; defaults to the session's shared pacer (`chunkPacer`). */
  pacer?: ChunkPacer
  /** Abort between chunks (the person cancelled, or a `refused` for this upload arrived): sends `cancel`. */
  signal?: AbortSignal
  onProgress?(p: UploadProgress): void
}

export interface UploadResult {
  upload_id: string
  /** The seq of the `start` command (acked `started`) and of the last chunk (acked `done` once the hash matches). */
  start_seq: number
  last_seq: number
}

export class UploadAbortedError extends Error {
  readonly upload_id: string
  constructor(upload_id: string) {
    super('The upload was cancelled.')
    this.name = 'UploadAbortedError'
    this.upload_id = upload_id
  }
}

// ── Chunk pacing (5.9.5, section 10) ────────────────────────────────────────
//
// The relay (per session) and the harness (per link) each give `attach` chunks a token bucket of 300/min
// with a burst of 20, and the browser sends the next chunk as soon as the last is 202'd (often 50-150 ms):
// unpaced, an upload drains the burst and is refused `429 rate_limited` after ~1-2 MiB. The pacer runs a
// little under that bucket (burst 16, 4.75/s), because the harness measures arrival after the relay's
// jitter and a chunk it rate-limits cancels the whole upload; 10 MiB (256 chunks) still takes ~51 s.

/** Chunks per second the pacer allows once its burst is spent (the spec's 5/s, less 5%). */
export const CHUNK_PACE_PER_S = 4.75
/** Chunks the pacer sends back to back (the spec's 20, less 4 for jitter). */
export const CHUNK_PACE_BURST = 16
/** How many times one chunk is resent after a `429 rate_limited` before the upload gives up. */
export const CHUNK_RATE_RETRIES = 3
/** The wait before resending a rate-limited chunk when the relay gives no Retry-After. */
export const CHUNK_RETRY_DEFAULT_MS = 1000

/** Waits `ms`, or less when `signal` aborts first (it never rejects: the caller checks the signal). */
function pause(ms: number, signal?: AbortSignal): Promise<void> {
  return new Promise(resolve => {
    if (signal?.aborted) return resolve()
    const done = () => { clearTimeout(t); signal?.removeEventListener('abort', done); resolve() }
    const t = setTimeout(done, ms)
    signal?.addEventListener('abort', done, { once: true })
  })
}

/** A token bucket for one session's `attach` chunks. */
export class ChunkPacer {
  private tokens: number
  private at: number
  readonly perSec: number
  readonly burst: number
  private readonly now: () => number
  constructor(perSec = CHUNK_PACE_PER_S, burst = CHUNK_PACE_BURST, now: () => number = () => Date.now()) {
    this.perSec = perSec
    this.burst = burst
    this.now = now
    this.tokens = burst
    this.at = now()
  }

  private refill() {
    const t = this.now()
    this.tokens = Math.min(this.burst, this.tokens + Math.max(0, t - this.at) * this.perSec / 1000)
    this.at = t
  }

  /** Milliseconds until a chunk may go (0: now). */
  waitMs(): number {
    this.refill()
    return this.tokens >= 1 ? 0 : Math.ceil((1 - this.tokens) * 1000 / this.perSec)
  }

  /** Waits for a token and spends it. On an abort it returns early without spending one. */
  async take(signal?: AbortSignal): Promise<void> {
    for (let ms = this.waitMs(); ms > 0; ms = this.waitMs()) {
      await pause(ms, signal)
      if (signal?.aborted) return
    }
    this.tokens -= 1
  }

  /** After a 429 the relay's bucket is empty, whatever this one thinks. */
  drain() {
    this.refill()
    this.tokens = Math.min(this.tokens, 0)
  }
}

const pacers = new Map<string, ChunkPacer>()

/** The pacer every upload in `session_id` shares (the relay's bucket is per session, not per upload). */
export function chunkPacer(session_id: string): ChunkPacer {
  let p = pacers.get(session_id)
  if (!p) {
    if (pacers.size >= 32) pacers.clear() // a page sees a handful of sessions; never grows without bound
    pacers.set(session_id, p = new ChunkPacer())
  }
  return p
}

const isRateLimited = (e: unknown): e is RelayError => e instanceof RelayError && e.status === 429 && e.code === 'rate_limited'

/** b64u(SHA-256(file)), 43 chars (5.9.5). */
export async function fileSha256(bytes: Uint8Array): Promise<string> {
  return b64uEncode(await sha256(bytes))
}

/** The file's chunks (5.9.5): exactly 40 960 bytes each, the last one 1..40 960. Views, not copies. */
export function* attachChunks(bytes: Uint8Array): Generator<{ index: number; bytes: Uint8Array }> {
  for (let i = 0; i * ATTACH_CHUNK_BYTES < bytes.length; i++) {
    yield { index: i, bytes: bytes.subarray(i * ATTACH_CHUNK_BYTES, (i + 1) * ATTACH_CHUNK_BYTES) }
  }
}

/**
 * Uploads one file to the harness (5.9.5): `start`, then the chunks in order, each only after the relay's
 * 202 for the one before (one upload's chunks at a time per device: the caller runs one upload at a time).
 * Chunks are paced to the chunk bucket (`ChunkPacer`); a chunk the relay refuses `429 rate_limited` never
 * reached the harness, so it is resent (same index, fresh seq) after Retry-After, up to
 * `CHUNK_RATE_RETRIES` times. Middle chunks get no ack; the start is acked `started` and the last chunk
 * `done`, on the event stream. On an abort (also mid-wait), or any other failed POST, it sends a
 * best-effort `cancel` and rejects; a refused chunk ends the upload at the harness, so start again with a
 * new `upload_id`.
 */
export async function uploadAttachment(sender: CommandSender, file: AttachFile, opts: UploadOptions = {}): Promise<UploadResult> {
  const upload_id = opts.upload_id ?? newUploadId()
  const size = file.bytes.length
  const start = attachStartBody({ upload_id, name: file.name, mime: file.mime, size, sha256: await fileSha256(file.bytes) })
  const chunks = attachChunkCount(size)
  const aborted = () => opts.signal?.aborted === true
  const pacer = opts.pacer ?? chunkPacer(sender.session_id)
  if (aborted()) throw new UploadAbortedError(upload_id)
  const { seq: start_seq } = await sender.send('attach', start)
  let last_seq = start_seq
  let sent_bytes = 0
  try {
    for (const c of attachChunks(file.bytes)) {
      const body = attachChunkBody(upload_id, c.index, c.bytes)
      for (let retries = 0; ; retries++) {
        await pacer.take(opts.signal)
        if (aborted()) throw new UploadAbortedError(upload_id)
        try {
          last_seq = (await sender.send('attach', body)).seq
          break
        } catch (e) {
          if (!isRateLimited(e) || retries >= CHUNK_RATE_RETRIES) throw e
          pacer.drain()
          await pause(e.retryAfterS != null ? e.retryAfterS * 1000 : CHUNK_RETRY_DEFAULT_MS, opts.signal)
        }
      }
      sent_bytes += c.bytes.length
      opts.onProgress?.({ upload_id, sent_bytes, size, chunk: c.index + 1, chunks })
    }
  } catch (e) {
    await sender.send('attach', attachCancelBody(upload_id)).catch(() => {})
    throw e
  }
  return { upload_id, start_seq, last_seq }
}

/** Drops an upload (in progress, or ready and not yet sent with a prompt), 5.9.5. Acked `done`. */
export function cancelAttachment(sender: CommandSender, upload_id: string) {
  return sender.send('attach', attachCancelBody(upload_id))
}
