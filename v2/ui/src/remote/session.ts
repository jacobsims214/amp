/**
 * The session page's state: a reducer over verified events (protocol 6),
 * relay frames (unsigned presence/status from AMP) and this browser's own
 * outgoing commands. Pure, so it is tested without React.
 */
import type {
  AckBody, ByeBody, ChatEvent, CommandOp, CommandsBody, Envelope, EventVerdict, HelloBody, HistoryPageBody, PairResultBody, QuestionItem, QueueItem, RefusedBody, RelayFrame,
  MessageAttachment, SessionStatus, Usage, WorkerInfo,
} from './types'

/** A run of thinking or text inside one assistant message, with when it started and ended
 *  (harness clock, the envelope's `ts`), so thinking reads "Thought for 9s" as in the TUI. */
export interface Block { kind: 'thinking' | 'text'; text: string; startedAt: number; endedAt: number | null }

export type TranscriptItem =
  | { kind: 'user'; key: string; prompt_id: string; text: string; origin: 'local' | 'remote'; device_id: string | null; device_name: string | null; at: number
      /** `user_message.attachments` (5.9.5): the files the prompt named, drawn by name only. */
      attachments?: MessageAttachment[] | null }
  | { kind: 'assistant'; key: string; message_id: string; model: string; provider: string; blocks: Block[];
      done: boolean; stop_reason: string | null; error: string | null; usage: Usage | null; at: number
      /** The TUI's one sentence for `error` (#2388); null from an older harness. */
      error_summary: string | null }
  | { kind: 'tool'; key: string; message_id: string | null; tool_call_id: string; name: string; arguments_json: string; args_truncated: boolean;
      startedAt: number | null; endedAt: number | null;
      result: { text: string; is_error: boolean; truncated: boolean; full_bytes: number; refused_line: string | null } | null }
  /** `covered`: the TUI shows nothing for it (completed), or a notice/error line already said it. */
  | { kind: 'run_end'; key: string; run_id: string; outcome: string; error: string | null; covered: boolean; at: number; startedAt: number | null }
  | { kind: 'notice'; key: string; level: 'info' | 'warn' | 'error'; code: string | null; text: string; at: number }
  | { kind: 'retry'; key: string; attempt: number; max_retries: number; delay_ms: number; error: string; at: number }
  | { kind: 'gap'; key: string }
  | { kind: 'security'; key: string; verdict: EventVerdict }
  /** A slash command this device ran and what it printed (`ack.output`, 5.9.2), or `/help` drawn here.
   *  Only this device sees it: the harness's `remote_slash` notice is what every viewer gets.
   *  `problem`: the laptop refused it (#6340), in words; the row then shows the refusal, not output. */
  | { kind: 'command'; key: string; text: string; output: string; at: number; problem?: string }

/** All the text of one kind in an assistant message. */
export const blockText = (a: { blocks: Block[] }, kind: Block['kind']) => a.blocks.filter(b => b.kind === kind).map(b => b.text).join('')

/** Token totals from the `message_end` events this page has seen. */
export interface Totals { input: number; output: number; cache_read: number; cache_write: number; cost_usd_micros: number; messages: number }
const noTotals: Totals = { input: 0, output: 0, cache_read: 0, cache_write: 0, cost_usd_micros: 0, messages: 0 }

/** A prompt or command this browser sent, until the harness answers. */
export interface Outgoing {
  seq: number
  op: CommandOp
  client_msg_id: string | null
  text: string | null
  state: 'sending' | 'forwarded' | 'started' | 'queued' | 'done' | 'refused' | 'no_answer' | 'failed'
  prompt_id: string | null
  /** Why it failed, in words for people. */
  problem: string | null
  /** An `answer` (5.9.4): the question it answers, so its card shows sending / refused. */
  question_id?: string
  /** A prompt that certainly never ran (refused, or never accepted by the relay): it offers Send again (#6366). */
  resendable?: boolean
  /** A prompt whose POST failed on the network: the relay may have taken it. It becomes resendable only
   *  after the event stream has been live for the ack timeout with no answer for its seq (#6366). */
  unsure?: boolean
}

/** A question this device answered and the harness took (`ack` done), until the question closes. */
export interface AnsweredQuestion { question_id: string; asked_at_ms: number | null; choice: string; at: number }

export type Connection = 'connecting' | 'live' | 'reconnecting'

/**
 * History from the laptop's session file (protocol 6.6). The latest page (the snapshot on attach)
 * replaces the transcript; older pages are prepended one at a time, on the reader's action.
 */
export interface HistoryState {
  /** A fresh latest page is due (6.6.4): attached without a resume point, a relay gap,
   *  `events_dropped`, or a seq reset. The page sends it once `history` is advertised. */
  wanted: boolean
  /** Which request is out, and its command seq (its answer is the `history_page` that refs it). */
  loading: 'latest' | 'older' | null
  pendingSeq: number | null
  /** The last request failed: `text` is the laptop's refusal in words, or null for "no answer in 10 s". */
  error: { kind: 'latest' | 'older'; text: string | null } | null
  /** A latest page has been applied since the page opened. */
  loaded: boolean
  /** Where the next older page ends (null: none, or the start was reached). */
  cursor: string | null
  startReached: boolean
  /** How many items at the top of `items` came from history (the rest arrived live). */
  count: number
}

export const initialHistory: HistoryState = {
  wanted: false, loading: null, pendingSeq: null, error: null, loaded: false, cursor: null, startReached: false, count: 0,
}

/**
 * The first latest page is due (#6337): the transcript the relay's replayed ring built is not
 * shown yet. The page supersedes every live event before it (6.6.4), the ring's notices included
 * (they aren't session-file entries), so painting that tail first only flashes rows that then
 * vanish. `canRequest`: this page can ask for history now (advertised, paired, live, online,
 * not ended). The hold ends with the page, a refusal or the 10 s timeout (the tail then shows
 * under the error row), or when the page can no longer ask. Later re-snapshots (gap,
 * events_dropped) don't hold: the reader already has a transcript to look at.
 */
export function holdsReplayedTail(s: SessionState, canRequest: boolean): boolean {
  const h = s.history
  return canRequest && !h.loaded && !h.error && (h.wanted || h.loading === 'latest')
}

export interface SessionState {
  hello: HelloBody | null
  status: SessionStatus | null
  items: TranscriptItem[]
  queue: QueueItem[]
  workers: WorkerInfo[]
  outgoing: Outgoing[]
  /** From relay frames; null until the stream attaches. */
  online: boolean | null
  connection: Connection
  /** The run the harness is in, from run_start/run_end. */
  running: string | null
  /** When that run started (harness clock). */
  runStartedAt: number | null
  totals: Totals
  /** When the last worker_status arrived (harness clock). */
  workersAt: number | null
  /** The harness is compacting the context (#2388): since when (harness clock), and whether asked for. */
  compaction: { manual: boolean; since: number } | null
  ended: { reason: string } | null
  /** The harness speaks a newer protocol: stop applying events (5.7 step 3). */
  versionMismatch: boolean
  lastAppliedSeq: number
  /** The seq of the envelope the shown `hello` / `status` came from (0: none yet). A snapshot or
   *  event older than what's shown is ignored, so a relay can't replay a stale status (#2393). */
  helloSeq: number
  statusSeq: number
  history: HistoryState
  /** The latest `commands` event (5.9.1), and the seq it came in (an older one is ignored, like status). */
  commands: CommandsBody | null
  commandsSeq: number
  /** The open questions (5.9.4), the latest `questions` snapshot. Untrusted text: drawn as plain text. */
  questions: QuestionItem[]
  /** This device's accepted answers to questions that are still listed as open. */
  answered: AnsweredQuestion[]
}

export const initialSessionState: SessionState = {
  hello: null, status: null, items: [], queue: [], workers: [], outgoing: [], online: null,
  connection: 'connecting', running: null, runStartedAt: null, totals: noTotals, workersAt: null, compaction: null, ended: null, versionMismatch: false, lastAppliedSeq: 0,
  helloSeq: 0, statusSeq: 0, history: initialHistory, commands: null, commandsSeq: 0, questions: [], answered: [],
}

export type SessionAction =
  | { type: 'event'; env: Envelope; myDeviceId: string | null }
  | { type: 'skip'; seq: number }
  | { type: 'snapshot'; env: Envelope }
  | { type: 'relay'; frame: RelayFrame }
  | { type: 'connection'; connection: Connection }
  | { type: 'untrusted'; verdict: EventVerdict }
  | { type: 'version_mismatch' }
  | { type: 'outgoing'; out: Outgoing }
  | { type: 'outgoing_update'; seq: number; patch: Partial<Outgoing> }
  | { type: 'outgoing_timeout'; seq: number }
  /** A row given up for Send again (#6366): the resend is a new row under a new seq. */
  | { type: 'outgoing_remove'; seq: number }
  | { type: 'ended'; reason: string }
  /** The harness's seq went back (5.7 step 8, #6304): `seq` is the resetting hello's, applied next. */
  | { type: 'seq_reset'; seq: number; ts: number }
  /** Attached without a resume point: ask for the latest history page (6.6.4). */
  | { type: 'history_wanted' }
  /** A signed `history` command went out (or is about to). */
  | { type: 'history_request'; seq: number; before: string | null }
  /** It couldn't be sent, or nothing answered it in 10 s (`problem` null). */
  | { type: 'history_failed'; seq: number; problem: string | null }
  /** A command answered by this page itself (`/help`, 5.9.1): shown like a slash command's output. */
  | { type: 'local_command'; text: string; output: string }
  /** Start over: the pin was dropped (AMP #6497), so the page re-pairs and then reads the session afresh. */
  | { type: 'reset' }

let keyCounter = 0
const nextKey = (p: string) => `${p}-${++keyCounter}`

/** Human words for harness refusal codes (protocol 9.2) and relay errors. */
export function refusalText(code: string, message?: string | null): string {
  const known: Record<string, string> = {
    harness_offline: 'The laptop is offline. Messages aren\'t queued while it\'s away.',
    queue_full: 'Five messages are already queued. Wait for the agent, or press Stop.',
    rate_limited: 'Too many messages too quickly. Try again in a minute.',
    unknown_device: 'The laptop doesn\'t know this browser. Pair it again from the laptop.',
    device_expired: 'This browser\'s pairing has expired. Pair it again from the laptop.',
    stale_ts: 'This device\'s clock is off by more than a minute.',
    session_ended: 'This session has ended.',
    too_large: 'That message is too large.',
    history_unavailable: 'The laptop couldn\'t read its session file.',
    bad_cursor: 'The laptop didn\'t recognise where to continue from.',
    local_only: 'That command works only at the laptop.',
    unknown_command: 'The laptop doesn\'t know that command.',
    invalid_args: 'The laptop doesn\'t take that argument for this command.',
    busy: 'The agent is busy. Try that command again when the run ends.',
    unknown_question: 'That question isn\'t open any more: it may have been answered at the laptop or in AMP.',
    answer_failed: 'AMP didn\'t take the answer, or the laptop couldn\'t reach it. Try again, or answer in AMP.',
    invalid_body: 'The laptop didn\'t accept that answer.',
  }
  return known[code] ?? (message ? message : `The laptop refused it (${code}).`)
}

/**
 * Refusal codes that mean the harness (or the relay, on its behalf, 5.8) doesn't know this device any
 * more: it was revoked, or its pin ran out. The browser's pin for that harness is then dead weight,
 * and the page asks for approval again instead of staying read-only (AMP #6497).
 */
export const DEVICE_UNKNOWN_CODES: ReadonlySet<string> = new Set(['unknown_device', 'device_expired'])

/** The harness dropped events here (a relay outage outlasted what it holds, protocol 11, #2438). */
export const GAP_NOTICE = 'events_dropped'

/**
 * A gap notice: what the dropped events would have ended is unknown, so nothing before it is
 * shown as still going. The run, compaction and open thinking are cleared, and a call without
 * its result is shown as "result not available" (`endedAt` set, `result` null) unless its
 * result arrives later. The harness follows with a fresh hello (status), the queue and the newest
 * events, which the page applies as usual.
 */
function resyncAfterGap(s: SessionState, ev: Extract<ChatEvent, { type: 'notice' }>, ts: number): SessionState {
  const items: TranscriptItem[] = s.items.map(it => {
    if (it.kind === 'assistant' && !it.done) {
      return { ...it, blocks: it.blocks.map(b => b.endedAt == null ? { ...b, endedAt: ts } : b) }
    }
    if (it.kind === 'tool' && !it.result && it.endedAt == null) return { ...it, endedAt: ts }
    return it
  })
  return {
    ...s, running: null, runStartedAt: null, compaction: null,
    // The laptop's own transcript fills in what was dropped (6.6.4).
    history: { ...s.history, wanted: true },
    items: [...items, { kind: 'notice', key: nextKey('n'), level: ev.level, code: ev.code ?? null, text: ev.text, at: ts }],
  }
}

function applyChat(s: SessionState, ev: ChatEvent, ts: number): SessionState {
  const items = s.items
  const replaceWhere = <K extends TranscriptItem['kind']>(kind: K, pred: (i: Extract<TranscriptItem, { kind: K }>) => boolean,
    fn: (i: Extract<TranscriptItem, { kind: K }>) => TranscriptItem): TranscriptItem[] | null => {
    for (let n = items.length - 1; n >= 0; n--) {
      const it = items[n]
      if (it.kind === kind && pred(it as Extract<TranscriptItem, { kind: K }>)) {
        const copy = items.slice()
        copy[n] = fn(it as Extract<TranscriptItem, { kind: K }>)
        return copy
      }
    }
    return null
  }
  type Assistant = Extract<TranscriptItem, { kind: 'assistant' }>
  const assistant = (message_id: string, model = '', provider = ''): Assistant => ({
    kind: 'assistant', key: nextKey('a'), message_id, model, provider, blocks: [], done: false,
    stop_reason: null, error: null, usage: null, at: ts, error_summary: null,
  })
  /** Closes the open block (a thinking section ends when anything else starts). */
  const closeBlocks = (blocks: Block[]): Block[] => blocks.map(b => b.endedAt == null ? { ...b, endedAt: ts } : b)

  switch (ev.type) {
    case 'user_message':
      return {
        ...s,
        items: [...items, { kind: 'user', key: nextKey('u'), prompt_id: ev.prompt_id, text: ev.text, origin: ev.origin,
          device_id: ev.device_id ?? null, device_name: ev.device_name ?? null, at: ts, attachments: ev.attachments ?? null }],
        // Our own prompt is now in the transcript: drop its outgoing placeholder.
        outgoing: s.outgoing.filter(o => o.prompt_id !== ev.prompt_id),
      }
    case 'run_start':
      return { ...s, running: ev.run_id, runStartedAt: ts }
    case 'message_start':
      return { ...s, items: [...items, assistant(ev.message_id, ev.model, ev.provider)] }
    case 'text_delta':
    case 'thinking_delta': {
      const kind: Block['kind'] = ev.type === 'text_delta' ? 'text' : 'thinking'
      const add = (a: Assistant): Assistant => {
        const last = a.blocks.at(-1)
        if (last && last.kind === kind && last.endedAt == null) {
          return { ...a, blocks: [...a.blocks.slice(0, -1), { ...last, text: last.text + ev.delta }] }
        }
        return { ...a, blocks: [...closeBlocks(a.blocks), { kind, text: ev.delta, startedAt: ts, endedAt: null }] }
      }
      const next = replaceWhere('assistant', a => a.message_id === ev.message_id, add)
      if (next) return { ...s, items: next }
      // A delta whose message_start was before our buffer (a gap): start the block here.
      return { ...s, items: [...items, add(assistant(ev.message_id))] }
    }
    case 'tool_start': {
      // The message's thinking ends when its first call starts.
      const closed = replaceWhere('assistant', a => a.message_id === ev.message_id, a => ({ ...a, blocks: closeBlocks(a.blocks) })) ?? items
      return { ...s, items: [...closed, { kind: 'tool', key: nextKey('t'), message_id: ev.message_id, tool_call_id: ev.tool_call_id, name: ev.name,
        arguments_json: ev.arguments_json, args_truncated: !!ev.truncated, startedAt: ts, endedAt: null, result: null }] }
    }
    case 'tool_end': {
      const result = { text: ev.text, is_error: !!ev.is_error, truncated: !!ev.truncated, full_bytes: ev.full_bytes,
        refused_line: typeof ev.refused_line === 'string' && ev.refused_line ? ev.refused_line : null }
      const next = replaceWhere('tool', t => t.tool_call_id === ev.tool_call_id, t => ({ ...t, result, endedAt: ts }))
      return { ...s, items: next ?? [...items, { kind: 'tool', key: nextKey('t'), message_id: null, tool_call_id: ev.tool_call_id, name: ev.name,
        arguments_json: '', args_truncated: false, startedAt: null, endedAt: ts, result }] }
    }
    case 'message_end': {
      const patch = { done: true, stop_reason: ev.stop_reason, error: ev.error ?? null, usage: ev.usage ?? null, model: ev.model, provider: ev.provider,
        error_summary: typeof ev.error_summary === 'string' && ev.error_summary ? ev.error_summary : null }
      const next = replaceWhere('assistant', a => a.message_id === ev.message_id, a => ({ ...a, ...patch, blocks: closeBlocks(a.blocks) }))
      const u = ev.usage
      const totals = u ? {
        input: s.totals.input + (u.input_tokens || 0), output: s.totals.output + (u.output_tokens || 0),
        cache_read: s.totals.cache_read + (u.cache_read_tokens || 0), cache_write: s.totals.cache_write + (u.cache_write_tokens || 0),
        cost_usd_micros: s.totals.cost_usd_micros + (u.cost_usd_micros || 0), messages: s.totals.messages + 1,
      } : s.totals
      return { ...s, totals, items: next ?? [...items, { ...assistant(ev.message_id), ...patch }] }
    }
    case 'retry':
      return { ...s, items: [...items, { kind: 'retry', key: nextKey('r'), attempt: ev.attempt, max_retries: ev.max_retries, delay_ms: ev.delay_ms, error: ev.error, at: ts }] }
    case 'run_end': {
      // The TUI shows nothing when a run completes; a stopped or failed run ends with the shell's
      // "Stopped." or error line, which arrives as a notice (or the reply's own error line).
      let said = false
      for (let n = items.length - 1; n >= 0; n--) {
        const it = items[n]
        if (it.kind === 'user') break
        if ((it.kind === 'notice' && (it.level !== 'info' || it.text.trim() === 'Stopped.')) || (it.kind === 'assistant' && it.error && it.stop_reason !== 'aborted')) { said = true; break }
      }
      return { ...s, running: null, runStartedAt: null, compaction: null, items: [...items, { kind: 'run_end', key: nextKey('e'), run_id: ev.run_id, outcome: ev.outcome,
        error: ev.error ?? null, covered: ev.outcome === 'completed' || said, at: ts, startedAt: s.runStartedAt }] }
    }
    case 'notice': {
      if (ev.code === GAP_NOTICE) return resyncAfterGap(s, ev, ts)
      // The shell's run-outcome line may come just after run_end: then it says it, not run_end.
      const last = items.at(-1)
      const base = last?.kind === 'run_end' && !last.covered && (ev.level !== 'info' || ev.text.trim() === 'Stopped.')
        ? [...items.slice(0, -1), { ...last, covered: true }] : items
      return { ...s, items: [...base, { kind: 'notice', key: nextKey('n'), level: ev.level, code: ev.code ?? null, text: ev.text, at: ts }] }
    }
    case 'queue':
      return { ...s, queue: Array.isArray(ev.items) ? ev.items : [] }
    case 'worker_status':
      return { ...s, workers: Array.isArray(ev.workers) ? ev.workers : [], workersAt: ts }
    case 'compaction':
      return { ...s, compaction: ev.active ? { manual: !!ev.manual, since: ts } : null }
    case 'questions': {
      const questions = cleanQuestions(ev.items)
      // An answer is shown on its card only while that question (same id, same asking) is open.
      const answered = s.answered.filter(a => questions.some(q => sameAsking(q, a)))
      return { ...s, questions, answered }
    }
    default:
      return s // unknown types are ignored (6.4)
  }
}

const QUESTION_ID_RE = /^[A-Za-z0-9_-]{1,64}$/
const str = (v: unknown, max: number): string | null => typeof v === 'string' ? v.slice(0, max) : null

/**
 * A `questions` snapshot (5.9.4), checked member by member: the items come from the harness and
 * their texts from a worker, so anything malformed is dropped, and only a `true` `answerable` counts.
 */
export function cleanQuestions(raw: unknown): QuestionItem[] {
  if (!Array.isArray(raw)) return []
  const out: QuestionItem[] = []
  for (const q of raw.slice(0, 32)) {
    if (!q || typeof q !== 'object') continue
    const r = q as Record<string, unknown>
    if (typeof r.question_id !== 'string' || !QUESTION_ID_RE.test(r.question_id) || typeof r.text !== 'string') continue
    const options = (Array.isArray(r.options) ? r.options : [])
      .filter((o): o is { label: string; consequence?: unknown } => !!o && typeof (o as { label?: unknown }).label === 'string')
      .slice(0, 4)
      .map(o => ({ label: o.label.slice(0, 200), consequence: str(o.consequence, 1000) }))
    const rec = r.recommended
    out.push({
      question_id: r.question_id,
      kind: typeof r.kind === 'string' ? r.kind : 'ticket_question',
      answerable: r.answerable === true,
      task_id: Number.isSafeInteger(r.task_id) ? r.task_id as number : null,
      title: str(r.title, 200),
      text: r.text.slice(0, 4096),
      options,
      recommended: Number.isSafeInteger(rec) && (rec as number) >= 0 && (rec as number) < options.length ? rec as number : null,
      asked_at_ms: Number.isSafeInteger(r.asked_at_ms) ? r.asked_at_ms as number : null,
    })
  }
  return out
}

/** The same question, asked the same time: a ticket asked again later keeps its id but not its `asked_at_ms`. */
export const sameAsking = (q: { question_id: string; asked_at_ms: number | null }, a: { question_id: string; asked_at_ms: number | null }) =>
  q.question_id === a.question_id && q.asked_at_ms === a.asked_at_ms

/** What an answer says, as the harness puts it in AMP (5.9.4): `Chose: <label>`, the text, or both. */
export function answerChoice(q: QuestionItem, option: number | null, text: string | null): string {
  const label = option !== null ? q.options[option]?.label : undefined
  return [label !== undefined ? `Chose: ${label}` : null, text].filter(Boolean).join('\n')
}

/**
 * A `hello` or `status`, from the stream or a snapshot, with the same freshness rule for both:
 * nothing older than what's shown replaces it (#2381 info, #2393). Snapshots are signed but carry
 * no seq check of their own (5.7), so without this a relay could replay an old, genuine status.
 * A hello's embedded status counts only when it is newer than the status shown.
 */
function applyHelloOrStatus(s: SessionState, env: Envelope): SessionState {
  if (env.op === 'status') {
    if (env.seq < s.statusSeq) return s
    return { ...s, status: env.body as SessionStatus, statusSeq: env.seq }
  }
  if (env.seq < s.helloSeq) return s
  const hello = env.body as HelloBody
  const newer = !!hello.status && env.seq > s.statusSeq
  return { ...s, hello, helloSeq: env.seq, ...(newer ? { status: hello.status!, statusSeq: env.seq } : {}) }
}

/** A `commands` event or snapshot (5.9.1). Malformed rows are dropped; an older one than shown is ignored. */
function applyCommands(s: SessionState, env: Envelope): SessionState {
  if (env.seq < s.commandsSeq) return s
  const b = env.body as Partial<CommandsBody> | null
  const commands = (Array.isArray(b?.commands) ? b.commands : [])
    .filter(c => c && typeof c.name === 'string' && typeof c.usage === 'string' && typeof c.summary === 'string'
      && (c.args === 'none' || c.args === 'optional' || c.args === 'required'))
    .slice(0, 64)
  const local_only = (Array.isArray(b?.local_only) ? b.local_only : []).filter((n): n is string => typeof n === 'string').slice(0, 64)
  return { ...s, commands: { commands, local_only }, commandsSeq: env.seq }
}

function applyEvent(s: SessionState, env: Envelope, myDeviceId: string | null): SessionState {
  const base = { ...s, lastAppliedSeq: env.seq }
  switch (env.op) {
    case 'hello':
    case 'status':
      return applyHelloOrStatus(base, env)
    case 'chat_event':
      return applyChat(base, env.body as ChatEvent, typeof env.ts === 'number' ? env.ts : Date.now())
    case 'ack': {
      const b = env.body as AckBody
      if (!myDeviceId || env.device_id !== myDeviceId || b.ref?.device_id !== myDeviceId) return base
      // A slash command that printed: its output goes under the command it ran (5.9.2), for this device only.
      const out = base.outgoing.find(o => o.seq === b.ref.seq)
      const printed = out?.op === 'slash' && typeof b.output === 'string' && b.output.trim() !== ''
        ? [{ kind: 'command' as const, key: nextKey('c'), text: out.text ?? `/${b.op}`, output: b.output, at: env.ts }] : []
      if (out?.op === 'answer' && out.question_id && b.result === 'done') return applyAnswered(base, out, env.ts, b.ref.seq)
      return { ...base, items: printed.length ? [...base.items, ...printed] : base.items, outgoing: base.outgoing.map(o => o.seq === b.ref.seq
        ? { ...o, state: b.result, prompt_id: b.prompt_id ?? o.prompt_id, problem: null, resendable: false, unsure: false } : o)
        // stop/detach results need no placeholder once answered
        .filter(o => !(o.seq === b.ref.seq && o.op !== 'prompt')) }
    }
    case 'refused': {
      const b = env.body as RefusedBody
      if (!myDeviceId || env.device_id !== myDeviceId || !b.ref || b.ref.device_id !== myDeviceId) return base
      if (b.op === 'history' || b.ref.seq === base.history.pendingSeq) {
        if (b.ref.seq !== base.history.pendingSeq) return base
        const kind = base.history.loading ?? 'latest'
        return { ...base, history: { ...base.history, loading: null, pendingSeq: null, error: { kind, text: refusalText(b.code, b.message) } } }
      }
      const problem = refusalText(b.code, b.message)
      // A refused slash command is over (#6340): it leaves the outbox, which renders after the
      // transcript, and becomes a transcript row where it happened, so later turns go below it.
      const cmd = base.outgoing.find(o => o.seq === b.ref!.seq && o.op === 'slash')
      if (cmd) return { ...base, outgoing: base.outgoing.filter(o => o !== cmd),
        items: [...base.items, { kind: 'command', key: nextKey('c'), text: cmd.text ?? '/', output: '', at: env.ts, problem }] }
      // A refused command never ran (5.2), so a refused prompt can be sent again (#6366).
      return { ...base, outgoing: base.outgoing.map(o => o.seq === b.ref!.seq
        ? { ...o, state: 'refused', problem, resendable: o.op === 'prompt', unsure: false } : o) }
    }
    case 'bye':
      return { ...base, ended: { reason: (env.body as ByeBody).reason ?? 'harness_ended' } }
    case 'history_page':
      return applyHistoryPage(base, env, myDeviceId)
    case 'commands':
      return applyCommands(base, env)
    case 'pair_result': {
      // This device's own pairing is handled by the pairing screen (usePairing). Here, tell
      // the reader when the laptop accepted another device, so a pairing they didn't make shows.
      const b = env.body as PairResultBody
      if (b.result !== 'accepted' || env.device_id === myDeviceId) return base
      return { ...base, items: [...base.items, { kind: 'notice', key: nextKey('n'), level: 'warn', code: 'device_paired', at: env.ts,
        text: 'The laptop paired another device for remote control. If that wasn\'t you, run /remote off on the laptop.' }] }
    }
    default:
      return base
  }
}

/**
 * The harness took this device's answer (5.9.4, `ack` done, once AMP accepted it): its card shows
 * it as answered until the question closes, and the transcript keeps a line saying so.
 */
function applyAnswered(s: SessionState, out: Outgoing, ts: number, seq: number): SessionState {
  const q = s.questions.find(x => x.question_id === out.question_id)
  const choice = out.text ?? ''
  const where = q?.task_id != null ? ` on #${q.task_id}` : ''
  const answered = q ? [...s.answered.filter(a => !sameAsking(q, a)), { question_id: q.question_id, asked_at_ms: q.asked_at_ms, choice, at: ts }] : s.answered
  return {
    ...s, answered,
    outgoing: s.outgoing.filter(o => o.seq !== seq),
    items: [...s.items, { kind: 'notice', key: nextKey('n'), level: 'info', code: 'answered', at: ts,
      text: `You answered the question${where} from this device: ${choice.replace(/\s+/g, ' ').slice(0, 160)}` }],
  }
}

/** The transcript a history page's events make on their own (6.6.1 types, plus the live tail). */
function replay(events: ChatEvent[], ts: number, outgoing: Outgoing[]): SessionState {
  let s: SessionState = { ...initialSessionState, outgoing }
  for (const ev of Array.isArray(events) ? events : []) s = applyChat(s, ev, ts)
  return s
}

/**
 * A `history_page` (6.6.4, 6.6.5). Only this device's own pages count; another viewer's only
 * advances the seq. The latest page (`through_seq` set) replaces the transcript and the live state
 * it carries, older pages included, and keeps this browser's unanswered outgoing rows. An older
 * page is prepended, but only when it continues from the cursor shown now: one that answers a
 * request made before a re-snapshot is stale.
 */
function applyHistoryPage(s: SessionState, env: Envelope, myDeviceId: string | null): SessionState {
  const b = env.body as HistoryPageBody
  if (!myDeviceId || env.device_id !== myDeviceId || b?.ref?.device_id !== myDeviceId) return s
  const h = s.history
  const answered = b.ref.seq === h.pendingSeq
  const settled = answered ? { loading: null, pendingSeq: null, error: null } : {}
  const cursor = typeof b.cursor === 'string' ? b.cursor : null
  const ts = typeof env.ts === 'number' ? env.ts : Date.now()
  if (b.through_seq != null) {
    const page = replay(b.events, ts, s.outgoing)
    return {
      ...s, items: page.items, outgoing: page.outgoing, running: page.running, runStartedAt: page.runStartedAt, queue: page.queue,
      workers: page.workers, workersAt: page.workersAt, compaction: page.compaction, totals: page.totals,
      // The latest page carries the open questions when there are any (6.6.4 item 3): none means none.
      questions: page.questions, answered: s.answered.filter(a => page.questions.some(q => sameAsking(q, a))),
      history: { ...h, ...settled, loaded: true, cursor, startReached: cursor === null, count: page.items.length },
    }
  }
  if (!h.loaded || b.before == null || b.before !== h.cursor) return answered ? { ...s, history: { ...h, ...settled } } : s
  const older = replay(b.events, ts, []).items
  return {
    ...s, items: [...older, ...s.items],
    history: { ...h, ...settled, cursor, startReached: cursor === null, count: h.count + older.length },
  }
}

export function sessionReducer(s: SessionState, a: SessionAction): SessionState {
  switch (a.type) {
    case 'event':
      if (s.versionMismatch) return s
      return applyEvent(s, a.env, a.myDeviceId)
    case 'skip':
      return { ...s, lastAppliedSeq: Math.max(s.lastAppliedSeq, a.seq) }
    case 'snapshot':
      // Snapshots restore the status bar; they never move lastAppliedSeq (5.7).
      return a.env.op === 'hello' || a.env.op === 'status' ? applyHelloOrStatus(s, a.env)
        : a.env.op === 'commands' ? applyCommands(s, a.env) : s
    case 'relay': {
      const f = a.frame
      if (f.type === 'attached') return { ...s, online: f.online, connection: 'live' }
      if (f.type === 'online') return { ...s, online: true }
      if (f.type === 'offline') return { ...s, online: false, running: null, runStartedAt: null, compaction: null }
      if (f.type === 'gap') return { ...s, history: { ...s.history, wanted: true }, items: [...s.items, { kind: 'gap', key: nextKey('g') }] }
      if (f.type === 'ended') return { ...s, ended: { reason: f.reason } }
      return s
    }
    case 'connection':
      return { ...s, connection: a.connection }
    case 'untrusted':
      return { ...s, items: [...s.items, { kind: 'security', key: nextKey('s'), verdict: a.verdict }] }
    case 'version_mismatch':
      return { ...s, versionMismatch: true }
    case 'outgoing':
      return { ...s, outgoing: [...s.outgoing, a.out] }
    case 'outgoing_update':
      return { ...s, outgoing: s.outgoing.map(o => o.seq === a.seq ? { ...o, ...a.patch } : o)
        .filter(o => !(o.seq === a.seq && a.patch.state === 'done' && o.op !== 'prompt')) }
    case 'outgoing_remove':
      return { ...s, outgoing: s.outgoing.filter(o => o.seq !== a.seq) }
    case 'outgoing_timeout':
      return { ...s, outgoing: s.outgoing.map(o => o.seq === a.seq && (o.state === 'sending' || o.state === 'forwarded')
        ? { ...o, state: 'no_answer', problem: 'No answer from the laptop.' } : o) }
    case 'ended':
      return { ...s, ended: { reason: a.reason } }
    case 'seq_reset': {
      // Resync as on events_dropped (5.7 step 8): nothing open before the reset is still going, and the
      // new hello/status count even though their seqs are below the ones shown.
      const items: TranscriptItem[] = s.items.map(it => {
        if (it.kind === 'assistant' && !it.done) return { ...it, blocks: it.blocks.map(b => b.endedAt == null ? { ...b, endedAt: a.ts } : b) }
        if (it.kind === 'tool' && !it.result && it.endedAt == null) return { ...it, endedAt: a.ts }
        return it
      })
      return { ...s, items, running: null, runStartedAt: null, compaction: null, lastAppliedSeq: a.seq - 1, helloSeq: 0, statusSeq: 0, commandsSeq: 0,
        history: { ...s.history, wanted: true } }
    }
    case 'history_wanted':
      return { ...s, history: { ...s.history, wanted: true } }
    case 'history_request':
      return { ...s, history: { ...s.history, wanted: a.before === null ? false : s.history.wanted,
        loading: a.before === null ? 'latest' : 'older', pendingSeq: a.seq, error: null } }
    case 'local_command':
      return { ...s, items: [...s.items, { kind: 'command', key: nextKey('c'), text: a.text, output: a.output, at: Date.now() }] }
    case 'reset':
      return initialSessionState
    case 'history_failed': {
      const h = s.history
      if (a.seq !== h.pendingSeq) return s
      return { ...s, history: { ...h, loading: null, pendingSeq: null, error: { kind: h.loading ?? 'latest', text: a.problem } } }
    }
  }
}

/** The agent is working: a run is open, or the harness says busy. */
export function isBusy(s: SessionState): boolean {
  return s.running !== null || !!s.status?.busy
}

/** The tokens of the replies this page has seen (the fallback for a harness whose status has no
 *  totals, before #2388). */
export function tokenTotal(t: Totals): number {
  return t.input + t.output + t.cache_read + t.cache_write
}

/** The session's tokens for the status line: the harness's own totals when its status carries
 *  them (#2388), else what this page has seen (which undercounts after a gap). */
export function sessionTokens(status: SessionStatus | null, t: Totals):
  { input: number; output: number; cache_read: number; cache_write: number; total: number; fromHarness: boolean } | null {
  const u = status?.usage
  if (u && typeof u.input_tokens === 'number') {
    const v = { input: u.input_tokens, output: u.output_tokens || 0, cache_read: u.cache_read_tokens || 0, cache_write: u.cache_write_tokens || 0 }
    return { ...v, total: v.input + v.output + v.cache_read + v.cache_write, fromHarness: true }
  }
  const total = tokenTotal(t)
  return total ? { input: t.input, output: t.output, cache_read: t.cache_read, cache_write: t.cache_write, total, fromHarness: false } : null
}

/**
 * People-facing words for end reasons (protocol 12.2). `idleTimeoutS` is the session's idle limit
 * from the harness's hello, when known: an org may set one (5-240 min; none by default, #2424).
 */
export function endReasonText(reason: string, idleTimeoutS?: number | null): string {
  const idleMin = idleTimeoutS ? Math.round(idleTimeoutS / 60) : null
  const m: Record<string, string> = {
    harness_ended: 'Remote control was turned off on the laptop.',
    detached: 'You disconnected this session.',
    disconnected: 'You disconnected this session.',
    revoked: 'All your remote sessions were revoked.',
    access_lost: 'Remote control ended: you no longer have access to this project.',
    deactivated: 'Remote control ended: your AMP account was deactivated.',
    policy_off: 'Remote control was turned off for your organization.',
    idle: idleMin
      ? `The session ended after ${idleMin} minute${idleMin === 1 ? '' : 's'} without remote activity.`
      : 'The session ended after its idle time without remote activity (your org sets it).',
    expired: 'The session reached the time limit your organization set.',
    killed: 'An admin ended this session.',
    token_revoked: 'The agent token this session connected with was revoked.',
    superseded: 'The agent restarted and opened a new session, which replaced this one.',
    unproven: 'The session ended because the harness never proved its key after registering.',
  }
  return m[reason] ?? 'This session has ended.'
}

/** Short words for an end reason (protocol 12.2), for the Sessions page's badge; endReasonText is the full sentence. */
export function endReasonLabel(reason: string | null | undefined): string {
  const m: Record<string, string> = {
    harness_ended: 'Turned off on the laptop',
    detached: 'Detached on the laptop',
    disconnected: 'Disconnected',
    revoked: 'Revoked',
    access_lost: 'Project access removed',
    deactivated: 'Account deactivated',
    policy_off: 'Turned off by your org',
    idle: 'Idle timeout',
    expired: 'Time limit',
    killed: 'Ended by an admin',
    token_revoked: 'Agent token revoked',
    superseded: 'Replaced by a new session',
    unproven: 'Never verified',
  }
  return (reason && m[reason]) || 'Ended'
}

/** Integer micro-USD for people: $1.83, or $12 once it's ten dollars or more. */
export function formatCost(micros: number | null | undefined): string {
  return micros == null ? '—' : `$${(micros / 1_000_000).toFixed(micros < 10_000_000 ? 2 : 0)}`
}
