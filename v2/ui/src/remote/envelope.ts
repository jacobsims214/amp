/**
 * The browser's event check (protocol 5.7) and command building (5.3).
 * Signature verification and signing are delegated to RemoteCrypto (crypto.ts,
 * implemented on WebCrypto in webCrypto.ts / protocol.ts).
 */
import type { RemoteCrypto } from './crypto'
import { b64uEncode } from './protocol'
import {
  EVENT_OPS, OPTIONAL_COMMAND_OPS,
  type AnswerBody, type AttachCancelBody, type AttachChunkBody, type AttachStartBody, type CommandBody, type CommandOp,
  type Envelope, type EventVerdict, type HarnessPin, type HelloBody, type HistoryBody, type PromptBody, type RemoteCommand,
  type SlashBody, type UnsignedCommand,
} from './types'

export const MAX_EVENT_BYTES = 1_048_576
export const MAX_PROMPT_BYTES = 49_152
export const ENVELOPE_KEYS = ['v', 'alg', 'session_id', 'harness_id', 'device_id', 'seq', 'ts', 'nonce', 'op', 'body', 'sig'] as const
/** Event ops a v1 browser applies (6.2, with #6245's `history_page` and #6249's `commands`); anything
 *  else is verified and skipped (5.7 step 9). */
export const KNOWN_EVENT_OPS: ReadonlySet<string> = new Set(EVENT_OPS)

const encoder = new TextEncoder()
export const utf8Length = (s: string) => encoder.encode(s).length

/** The receiver state the check needs: the shape of `receiver` in events.json. */
export interface EventReceiver {
  session_id: string
  pinned_harness: HarnessPin
  last_applied_seq: number
  /**
   * The envelope `ts` of the newest event this page applied (5.7, #6304), for the seq-reset test.
   * Omitted or null: nothing applied yet, or not tracked; then no reset is ever detected.
   */
  last_applied_ts?: number | null
}

/**
 * `seqReset`: a `hello` at or below `last_applied_seq` but signed later than `last_applied_ts` (5.7 step 8,
 * #6304): the harness's counter went back. The caller sets `last_applied_seq = seq - 1` before applying it
 * (so applying it lands on `seq`), and afterwards resyncs as on `events_dropped`: clears the open run and,
 * when `history` is advertised, asks for a fresh latest page.
 */
export type EventCheck = { verdict: EventVerdict; env?: Envelope; seqReset?: true }

const LONE_SURROGATE = /[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/

/** Protocol 3.3 as far as the browser can see after JSON.parse: integers only, safe range, no lone surrogates. */
function profileOk(value: unknown): boolean {
  if (typeof value === 'number') return Number.isSafeInteger(value)
  if (typeof value === 'string') return !LONE_SURROGATE.test(value)
  if (value === null || typeof value === 'boolean') return true
  if (Array.isArray(value)) return value.every(profileOk)
  if (typeof value === 'object') {
    return Object.entries(value as Record<string, unknown>).every(([k, v]) => !LONE_SURROGATE.test(k) && profileOk(v))
  }
  return false
}

function isObject(x: unknown): x is Record<string, unknown> {
  return typeof x === 'object' && x !== null && !Array.isArray(x)
}

/** Parses `wire` and checks the envelope shape (5.7 step 2). Returns null if malformed. */
export function parseEnvelope(wire: string): Envelope | null {
  let parsed: unknown
  try { parsed = JSON.parse(wire) } catch { return null }
  if (!isObject(parsed)) return null
  const keys = Object.keys(parsed)
  if (keys.length !== ENVELOPE_KEYS.length || !ENVELOPE_KEYS.every(k => k in parsed)) return null
  const e = parsed
  const int = (x: unknown) => typeof x === 'number' && Number.isSafeInteger(x)
  const str = (x: unknown) => typeof x === 'string'
  if (!int(e.v) || !str(e.alg) || !str(e.session_id) || !str(e.harness_id) || !(e.device_id === null || str(e.device_id))
    || !int(e.seq) || (e.seq as number) < 1 || !int(e.ts) || !str(e.nonce) || !str(e.op) || !isObject(e.body) || !str(e.sig)) return null
  if (!profileOk(parsed)) return null
  return parsed as unknown as Envelope
}

/**
 * Runs the browser event check in the normative order of protocol 5.7.
 * `snapshot` frames stop after step 7 (no seq handling).
 */
export async function checkEvent(
  wire: string,
  rx: EventReceiver,
  verify: RemoteCrypto['verifyEvent'],
  opts: { snapshot?: boolean } = {},
): Promise<EventCheck> {
  if (utf8Length(wire) > MAX_EVENT_BYTES) return { verdict: 'too_large' }
  const env = parseEnvelope(wire)
  if (!env) return { verdict: 'malformed' }
  if (env.v !== 1) return { verdict: 'unsupported_version' }
  if (env.alg !== 'ES256') return { verdict: 'unsupported_alg' }
  if (env.session_id !== rx.session_id) return { verdict: 'wrong_session' }
  if (env.harness_id !== rx.pinned_harness.harness_id) return { verdict: 'wrong_harness' }
  let good = false
  try { good = await verify(env, rx.pinned_harness) } catch { good = false }
  if (!good) return { verdict: 'bad_signature' }
  if (opts.snapshot) return { verdict: 'ok', env }
  if (env.seq <= rx.last_applied_seq) {
    // The seq reset (#6304): only a hello, and only one signed after the newest applied event, so a
    // relay replaying an old genuine hello can't force it.
    const lastTs = rx.last_applied_ts
    if (env.op === 'hello' && typeof lastTs === 'number' && env.ts > lastTs) return { verdict: 'ok', env, seqReset: true }
    return { verdict: 'duplicate' }
  }
  if (!KNOWN_EVENT_OPS.has(env.op)) return { verdict: 'ignored_unknown_op', env }
  return { verdict: 'ok', env }
}

/** Verdicts that mean the relay sent something untrusted (5.7: steps 2-7 are security events). */
export function isSecurityVerdict(v: EventVerdict): boolean {
  return v === 'too_large' || v === 'malformed' || v === 'unsupported_alg' || v === 'wrong_session'
    || v === 'wrong_harness' || v === 'bad_signature'
}

// ── Commands ────────────────────────────────────────────────────────────────

/** Browser seq rule (5.3): clock-based so it survives reloads without storage. */
export function nextSeq(lastSent: number, now: number): number {
  return Math.max(lastSent + 1, now)
}

export function newNonce(): string {
  return b64uEncode(crypto.getRandomValues(new Uint8Array(16)))
}

/** A browser-chosen id matching `^[A-Za-z0-9_-]{1,64}$`. */
export function newClientMsgId(): string {
  return `m-${b64uEncode(crypto.getRandomValues(new Uint8Array(9)))}`
}

/**
 * Builds the 10 unsigned members of a command (4); `RemoteCrypto.signCommand` adds `sig` (3.2). Check the
 * body with the builders below first, and the op with `opAdvertised`.
 */
export function buildCommand(args: {
  session_id: string; harness_id: string; device_id: string; seq: number; ts: number; op: CommandOp; body: CommandBody; nonce?: string
}): UnsignedCommand {
  return {
    v: 1, alg: 'ES256',
    session_id: args.session_id, harness_id: args.harness_id, device_id: args.device_id,
    seq: args.seq, ts: args.ts, nonce: args.nonce ?? newNonce(),
    op: args.op, body: args.body,
  }
}

/** Why a prompt can't be sent, or null if it can (5.1: 1..49152 bytes, not whitespace-only). */
export function promptProblem(text: string): string | null {
  if (!text.trim()) return 'Type a message first.'
  if (utf8Length(text) > MAX_PROMPT_BYTES) return 'That message is too long (48 KiB at most).'
  return null
}

// ── Bodies for #6245 / #6249 ops (5.9, 6.6.3) ────────────────────────────────
// Command bodies are exact (4): the builders below emit exactly the members the spec lists, and refuse
// input the harness would refuse as `invalid_body` / `invalid_args`, with words for people.

/** A command body the harness would refuse; `message` is for people. */
export class CommandInputError extends Error {
  constructor(message: string) {
    super(message)
    this.name = 'CommandInputError'
  }
}

/** `^[A-Za-z0-9_-]{1,64}$` (2): client_msg_id, upload_id, question_id. */
export const ID_RE = /^[A-Za-z0-9_-]{1,64}$/
/** 6.6.2. */
export const CURSOR_RE = /^[A-Za-z0-9_-]{1,128}$/
/** 5.9.1: a slash command's name, without the `/`. */
export const SLASH_NAME_RE = /^[a-z][a-z0-9_-]{0,31}$/
export const MIME_RE = /^[a-z0-9.+-]+\/[a-z0-9.+-]+$/

export const HISTORY_LIMIT_MAX = 500
/** What a browser asks for on attach (6.6.4). */
export const HISTORY_LATEST_LIMIT = 200
export const SLASH_ARGS_MAX_BYTES = 256
export const SLASH_COMPACT_ARGS_MAX_BYTES = 4096
export const ANSWER_TEXT_MAX_BYTES = 4096
export const PROMPT_MAX_ATTACHMENTS = 4
/** 5.9.5: chunk `i` holds bytes `[i × 40960, …)`; every chunk but the last is exactly this long. */
export const ATTACH_CHUNK_BYTES = 40_960
export const ATTACH_MAX_BYTES = 10_485_760
export const ATTACH_NAME_MAX_BYTES = 255
export const ATTACH_MIME_MAX = 100
/** The command envelope cap (5.6 step 1). */
export const MAX_COMMAND_BYTES = 65_536

/**
 * Whether the browser may send `op` to this session: M1's ops always, the additive ones only when the
 * session's latest `hello.ops` lists them (5.1, 5.9, 6.6). No hello yet: M1's only.
 */
export function opAdvertised(hello: Pick<HelloBody, 'ops'> | null | undefined, op: CommandOp): boolean {
  if (!(OPTIONAL_COMMAND_OPS as readonly string[]).includes(op)) return true
  return Array.isArray(hello?.ops) && hello.ops.includes(op)
}

/**
 * A `prompt` body (5.1, 5.9.5). `attachments` is sent only when given (the caller passes it only when
 * `attach` is advertised); with at least one, `text` may be empty.
 */
export function promptBody(text: string, client_msg_id: string, attachments?: string[]): PromptBody {
  if (!ID_RE.test(client_msg_id)) throw new CommandInputError('Bad message id.')
  if (attachments !== undefined) {
    if (attachments.length > PROMPT_MAX_ATTACHMENTS) throw new CommandInputError('At most 4 attachments per message.')
    if (!attachments.every(id => ID_RE.test(id))) throw new CommandInputError('Bad attachment id.')
    if (new Set(attachments).size !== attachments.length) throw new CommandInputError('The same attachment is named twice.')
  }
  const hasFiles = !!attachments?.length
  if (!(hasFiles && text === '')) {
    const problem = promptProblem(text)
    if (problem) throw new CommandInputError(problem)
  } else if (utf8Length(text) > MAX_PROMPT_BYTES) throw new CommandInputError('That message is too long (48 KiB at most).')
  return attachments !== undefined ? { text, client_msg_id, attachments: [...attachments] } : { text, client_msg_id }
}

/** A `history` body (6.6.3): `before` null for the latest page. */
export function historyBody(before: string | null, limit: number = HISTORY_LATEST_LIMIT): HistoryBody {
  if (before !== null && !CURSOR_RE.test(before)) throw new CommandInputError('Bad history cursor.')
  if (!Number.isSafeInteger(limit) || limit < 1 || limit > HISTORY_LIMIT_MAX) throw new CommandInputError('History pages hold 1 to 500 events.')
  return { before, limit }
}

/**
 * A `slash` body (5.9.2). `args`: null, or text that is trimmed (empty → null); ≤ 4096 bytes for `compact`,
 * else ≤ 256 bytes on one line.
 */
export function slashBody(name: string, args: string | null = null): SlashBody {
  if (!SLASH_NAME_RE.test(name)) throw new CommandInputError(`/${name} isn't a command name.`)
  const a = args == null ? null : args.trim() || null
  if (a !== null) {
    if (name === 'compact') {
      if (utf8Length(a) > SLASH_COMPACT_ARGS_MAX_BYTES) throw new CommandInputError('Compaction instructions are 4 KiB at most.')
    } else {
      if (/[\r\n\u2028\u2029]/.test(a)) throw new CommandInputError(`/${name} takes one line.`)
      if (utf8Length(a) > SLASH_ARGS_MAX_BYTES) throw new CommandInputError(`/${name}'s argument is 256 bytes at most.`)
    }
  }
  return { name, args: a }
}

/** An `answer` body (5.9.4): the chosen option (0-based), the text, or both. */
export function answerBody(question_id: string, option: number | null, text: string | null): AnswerBody {
  if (!ID_RE.test(question_id)) throw new CommandInputError('Bad question id.')
  if (option !== null && (!Number.isSafeInteger(option) || option < 0)) throw new CommandInputError('Bad option.')
  if (text !== null) {
    if (text.length === 0) throw new CommandInputError('Type an answer first.')
    if (utf8Length(text) > ANSWER_TEXT_MAX_BYTES) throw new CommandInputError('That answer is too long (4 KiB at most).')
  }
  if (option === null && text === null) throw new CommandInputError('Pick an option or type an answer.')
  return { question_id, option, text }
}

/** Why a file can't be attached, or null (5.9.5 limits the browser can check). */
export function attachProblem(file: { name: string; mime: string; size: number }): string | null {
  if (!Number.isSafeInteger(file.size) || file.size < 1) return 'That file is empty.'
  if (file.size > ATTACH_MAX_BYTES) return 'Files are 10 MiB at most.'
  const n = utf8Length(file.name)
  if (n < 1 || n > ATTACH_NAME_MAX_BYTES) return 'That file name is too long.'
  if (file.mime.length > ATTACH_MIME_MAX || !MIME_RE.test(file.mime)) return 'Unsupported file type.'
  return null
}

/** The media type to send: the browser's, lower-cased without parameters, else `application/octet-stream` (a hint only). */
export function attachMime(type: string | null | undefined): string {
  const t = (type ?? '').split(';')[0].trim().toLowerCase()
  return t.length <= ATTACH_MIME_MAX && MIME_RE.test(t) ? t : 'application/octet-stream'
}

export function attachStartBody(f: { upload_id: string; name: string; mime: string; size: number; sha256: string }): AttachStartBody {
  if (!ID_RE.test(f.upload_id)) throw new CommandInputError('Bad upload id.')
  const problem = attachProblem(f)
  if (problem) throw new CommandInputError(problem)
  if (!/^[A-Za-z0-9_-]{43}$/.test(f.sha256)) throw new CommandInputError('Bad file hash.')
  return { phase: 'start', upload_id: f.upload_id, name: f.name, mime: f.mime, size: f.size, sha256: f.sha256 }
}

export function attachChunkBody(upload_id: string, index: number, bytes: Uint8Array): AttachChunkBody {
  if (bytes.length < 1 || bytes.length > ATTACH_CHUNK_BYTES) throw new CommandInputError('Bad chunk length.')
  return { phase: 'chunk', upload_id, index, data: b64uEncode(bytes) }
}

export function attachCancelBody(upload_id: string): AttachCancelBody {
  return { phase: 'cancel', upload_id }
}

/** How many chunks a file of `size` bytes takes (a 10 MiB file is 256). */
export const attachChunkCount = (size: number) => Math.ceil(size / ATTACH_CHUNK_BYTES)

/** A browser-chosen `upload_id` (5.9.5): unique per device for the session. */
export function newUploadId(): string {
  return `u-${b64uEncode(crypto.getRandomValues(new Uint8Array(12)))}`
}

/** What a typed line that starts with `/` means (5.9.1). */
export type SlashIntent =
  /** Not a slash command at all: send it as a prompt. */
  | { kind: 'prompt' }
  /** `/stop`, `/abort`: the `stop` op, never `slash`. */
  | { kind: 'stop' }
  /** `/help`, `/?`: drawn by the browser from the `commands` event. */
  | { kind: 'help' }
  | { kind: 'slash'; body: SlashBody; command: RemoteCommand }
  /** Listed local-only, or not known: say so, and offer to send the text as a plain prompt. */
  | { kind: 'local_only'; name: string }
  | { kind: 'unknown'; name: string }
  /** Listed, but the argument form isn't allowed (`args: none` with text, `required` without). */
  | { kind: 'bad_args'; name: string; message: string }

/**
 * Listed commands whose every argument form is local-only (5.9.3): `/mcp restart|enable|trust …` start or trust
 * servers on the laptop, so they say "only at the laptop" rather than "takes no argument" (the harness's
 * `slash_check` refuses them `local_only`).
 */
const LOCAL_ONLY_ARG_FORMS = new Set(['mcp'])

/**
 * Routes typed text per 5.9.1. `commands` is the latest `commands` event, or null when the harness doesn't
 * advertise `slash` (then every line is a prompt, as with an older harness).
 */
export function slashIntent(text: string, commands: { commands: RemoteCommand[]; local_only: string[] } | null): SlashIntent {
  const m = /^\/(\S+)(?:\s+([\s\S]*))?$/.exec(text.trim())
  if (!m) return { kind: 'prompt' }
  const name = m[1].toLowerCase()
  if (name === 'stop' || name === 'abort') return { kind: 'stop' }
  if (!commands) return { kind: 'prompt' }
  if (name === 'help' || name === '?') return { kind: 'help' }
  const cmd = commands.commands.find(c => c.name === name)
  if (!cmd) return commands.local_only.includes(name) ? { kind: 'local_only', name } : { kind: 'unknown', name }
  const raw = m[2]?.trim() || null
  if (raw !== null && LOCAL_ONLY_ARG_FORMS.has(name)) return { kind: 'local_only', name }
  if (cmd.args === 'none' && raw !== null) return { kind: 'bad_args', name, message: `/${name} takes no argument.` }
  if (cmd.args === 'required' && raw === null) return { kind: 'bad_args', name, message: `/${name} needs an argument: ${cmd.usage}` }
  try {
    return { kind: 'slash', body: slashBody(name, raw), command: cmd }
  } catch (e) {
    return { kind: 'bad_args', name, message: e instanceof Error ? e.message : 'Bad argument.' }
  }
}
