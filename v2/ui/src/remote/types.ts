/**
 * Remote control protocol v1 types (v2/docs/remote-control/protocol.md), with the additive ops of
 * #6245 (history, 6.6) and #6249 (slash, answer, attach, 5.9).
 * Every number is an integer: money is `cost_usd_micros`, tool arguments travel
 * as `arguments_json` text. Event bodies may grow new members (ignore them);
 * command bodies are exact.
 */

/** The 11-member envelope (protocol 4). */
export interface Envelope<B = unknown> {
  v: number
  alg: string
  session_id: string
  harness_id: string
  device_id: string | null
  seq: number
  ts: number
  nonce: string
  op: string
  body: B
  sig: string
}

export type UnsignedEnvelope<B = unknown> = Omit<Envelope<B>, 'sig'>

// ── Commands (browser → harness, protocol 5.1) ──────────────────────────────

/**
 * `prompt`, `stop`, `detach` are M1's (5.1). `history` (6.6.3) and `slash`, `answer`, `attach` (5.9) are
 * additive within v1: a browser sends one only when the session's latest `hello.ops` lists it.
 */
export type CommandOp = 'prompt' | 'stop' | 'detach' | 'history' | 'slash' | 'answer' | 'attach'
/** The ops a harness may advertise on top of M1's (6.6, 5.9). */
export const OPTIONAL_COMMAND_OPS = ['history', 'slash', 'answer', 'attach'] as const
export type OptionalCommandOp = typeof OPTIONAL_COMMAND_OPS[number]

/**
 * 5.1 / 5.9.5. `attachments` (0..4 ready `upload_id`s of this device) only when the harness advertises
 * `attach`; leave the member out otherwise (an older harness refuses the body). With at least one
 * attachment `text` may be `""`.
 */
export interface PromptBody { text: string; client_msg_id: string; attachments?: string[] }
/** 6.6.3: `before` null for the latest page (the snapshot on attach), else a cursor from a `history_page`. */
export interface HistoryBody { before: string | null; limit: number }
/** 5.9.2: `name` without the `/`; `args` null for none. */
export interface SlashBody { name: string; args: string | null }
/** 5.9.4: at least one of `option` (0-based) and `text` is non-null. */
export interface AnswerBody { question_id: string; option: number | null; text: string | null }
/** 5.9.5, selected by `phase`. */
export interface AttachStartBody { phase: 'start'; upload_id: string; name: string; mime: string; size: number; sha256: string }
export interface AttachChunkBody { phase: 'chunk'; upload_id: string; index: number; data: string }
export interface AttachCancelBody { phase: 'cancel'; upload_id: string }
export type AttachBody = AttachStartBody | AttachChunkBody | AttachCancelBody
export type CommandBody = PromptBody | HistoryBody | SlashBody | AnswerBody | AttachBody | Record<string, never>
/** The body each op takes. */
export interface CommandBodies {
  prompt: PromptBody
  stop: Record<string, never>
  detach: Record<string, never>
  history: HistoryBody
  slash: SlashBody
  answer: AnswerBody
  attach: AttachBody
}
export type UnsignedCommand = UnsignedEnvelope<CommandBody> & { device_id: string }
export type CommandEnvelope = Envelope<CommandBody> & { device_id: string }

// ── Events (harness → browser, protocol 6) ──────────────────────────────────

export interface ProjectRef { id: number; name: string }
export interface DeviceRef { device_id: string; name: string }

export interface SessionStatus {
  model: string | null
  busy: boolean
  context_pct: number | null
  cost_usd_micros: number | null
  project: ProjectRef | null
  ticket_id: number | null
  /** The current ticket's name (#2389). Optional: a harness that predates it omits it. */
  ticket_name?: string | null
  branch: string | null
  queue_len: number
  workers_running: number
  devices: DeviceRef[]
  // #2388 (protocol 6.3): what the TUI's header, footer and status line show besides. Optional: a
  // harness that predates them omits them, which reads as "not known".
  /** The current ticket's board state: `ready`, `in_progress`, `question`, `scheduled`, `waiting`, `done`. */
  ticket_state?: string | null
  epic?: string | null
  story?: string | null
  /** The session's token totals, as the harness counted them (its cost is `cost_usd_micros`). */
  usage?: SessionTokens | null
  /** The thinking level (`off`, `low`, …) and the agent role (`manager`). */
  thinking?: string | null
  role?: string | null
  /** The last component of the working directory only. */
  cwd?: string | null
  board?: BoardCounts | null
  plan_approval?: { yours: number; others: number } | null
  amp_connection?: AmpConnection | null
}

export interface SessionTokens { input_tokens: number; output_tokens: number; cache_read_tokens: number; cache_write_tokens: number }
export interface BoardCounts { in_progress: number; ready: number; question: number; scheduled: number }
/** The harness's own connection to AMP, as the TUI header's dot says it. */
export interface AmpConnection {
  state: 'connecting' | 'connected' | 'slow' | 'degraded' | 'login_needed' | 'disconnected' | string
  latency_ms: number | null
}

export interface HelloBody {
  harness: { harness_id: string; harness_pub: string; host: string; os: string; version: string
    /** #6251 (12.6), additive: an older harness omits them. */
    mode?: 'interactive' | 'daemon' | string
    label?: string }
  user_id: number
  ops: string[]
  started_at_ms: number
  /** null: no lifetime; idle_timeout_s null: no idle limit (the defaults, #2424). */
  expires_at_ms: number | null
  idle_timeout_s: number | null
  status: SessionStatus
}

export interface CommandRef { device_id: string; seq: number }

export interface AckBody {
  ref: CommandRef
  op: string
  result: 'started' | 'queued' | 'done'
  prompt_id: string | null
  queue_position: number | null
  /** A `slash` command's text (5.9.2, #6249), else null. Optional: an older harness omits it. */
  output?: string | null
}

export interface RefusedBody {
  ref: CommandRef | null
  op: string | null
  code: string
  message: string
  last_seq: number | null
}

export interface PairResultBody {
  pairing_id: string
  result: 'accepted' | 'rejected' | 'failed' | 'expired' | 'locked'
  code: string | null
  tries_left: number | null
  pinned_until_ms: number | null
  /** #6251, additive: `amp` for a device approved in the AMP web UI (7.8.5), where `pairing_id` is the request id. */
  via?: 'link' | 'amp' | null
}

/** One row of the `commands` event (5.9.1). */
export interface RemoteCommand { name: string; usage: string; summary: string; args: 'none' | 'optional' | 'required' }
/** The `commands` event (5.9.1): what the browser may run with `slash`, and the names that stay at the laptop. */
export interface CommandsBody { commands: RemoteCommand[]; local_only: string[] }

/** The `history_page` event (6.6.6), for the device that sent the `history` command. */
export interface HistoryPageBody {
  ref: CommandRef
  before: string | null
  /** The latest page's own seq − 1; null on an older page. */
  through_seq: number | null
  events: ChatEvent[]
  cursor: string | null
  start_reached: boolean
  entries: number
  truncated: boolean
}

export interface ByeBody { reason: string }

export interface Usage {
  input_tokens: number
  output_tokens: number
  cache_read_tokens: number
  cache_write_tokens: number
  cost_usd_micros: number
}

export interface QueueItem { prompt_id: string; origin: 'local' | 'remote'; device_id: string | null; preview: string }
export type WorkerState = 'running' | 'done' | 'failed' | 'stopped' | 'blocked'
export interface WorkerInfo {
  task_id: number; name: string; role: string; state: WorkerState; model: string | null; started_at_ms: number | null
  // #2388 (protocol 6.4): what the TUI's chip shows besides. Optional: an older harness omits them.
  ended_at_ms?: number | null
  usage?: Usage | null
  context_tokens?: number | null
  context_window?: number | null
  epic?: string | null
  story?: string | null
  ticket_state?: string | null
}

/** An upload a prompt named, as `user_message.attachments` lists it (5.9.5). The page draws it by name only. */
export interface MessageAttachment { upload_id: string; name: string; mime: string; size: number; image: boolean }

export interface QuestionOption { label: string; consequence: string | null }
/** One open question (5.9.4). Only a `ticket_question` is `answerable`; a `local_confirm` waits at the laptop. */
export interface QuestionItem {
  question_id: string
  kind: 'ticket_question' | 'local_confirm' | string
  answerable: boolean
  task_id: number | null
  title: string | null
  text: string
  options: QuestionOption[]
  recommended: number | null
  asked_at_ms: number | null
}

/** ChatEvent (protocol 6.4), selected by `type`. */
export type ChatEvent =
  | { type: 'user_message'; prompt_id: string; text: string; origin: 'local' | 'remote'; device_id: string | null; device_name: string | null
      /** #6249 (5.9.5), additive: null without attachments; an older harness omits it. */
      attachments?: MessageAttachment[] | null }
  | { type: 'run_start'; run_id: string; prompt_id: string }
  | { type: 'message_start'; message_id: string; model: string; provider: string }
  | { type: 'text_delta'; message_id: string; delta: string }
  | { type: 'thinking_delta'; message_id: string; delta: string }
  | { type: 'tool_start'; message_id: string; tool_call_id: string; name: string; arguments_json: string; truncated: boolean }
  | { type: 'tool_end'; tool_call_id: string; name: string; is_error: boolean; text: string; truncated: boolean; full_bytes: number
      /** #2388: the TUI's line for a call AMP refused for a person's step. */
      refused_line?: string | null }
  | { type: 'message_end'; message_id: string; stop_reason: string; error: string | null; model: string; provider: string; usage: Usage
      /** #2388: the TUI's one sentence for `error` (which stays the raw detail). */
      error_summary?: string | null }
  | { type: 'retry'; attempt: number; max_retries: number; delay_ms: number; error: string }
  | { type: 'run_end'; run_id: string; outcome: 'completed' | 'aborted' | 'failed' | 'suspended'; error: string | null }
  | { type: 'notice'; level: 'info' | 'warn' | 'error'; code: string | null; text: string }
  | { type: 'queue'; items: QueueItem[] }
  | { type: 'worker_status'; workers: WorkerInfo[] }
  /** #2388: the harness started (`active`) or finished compacting the context. */
  | { type: 'compaction'; active: boolean; manual: boolean }
  /** #6249 (5.9.4): the open questions, a snapshot like `queue` (`items: []` when none). */
  | { type: 'questions'; items: QuestionItem[] }

export const CHAT_EVENT_TYPES = [
  'user_message', 'run_start', 'message_start', 'text_delta', 'thinking_delta', 'tool_start', 'tool_end',
  'message_end', 'retry', 'run_end', 'notice', 'queue', 'worker_status', 'compaction', 'questions',
] as const

/** Event ops (6.2). `history_page` is #6245's, `commands` #6249's. */
export const EVENT_OPS = ['hello', 'status', 'chat_event', 'ack', 'refused', 'pair_result', 'bye', 'history_page', 'commands'] as const
export type EventOp = typeof EVENT_OPS[number]

// ── Relay frames (unsigned status from AMP, protocol 8.3) ───────────────────

export type RelayFrame =
  | { type: 'attached'; online: boolean; oldest_seq: number | null; latest_seq: number | null }
  | { type: 'gap'; requested_seq: number; oldest_seq: number }
  | { type: 'online' }
  | { type: 'offline' }
  /** This tab's stream was replaced by a newer one of the same person (#6413); the relay closes it next. */
  | { type: 'replaced'; reason?: string }
  | { type: 'ended'; reason: string }

// ── HTTP (browser leg, protocol 8.3) ────────────────────────────────────────

export interface SessionSummary {
  session_id: string
  harness_id: string
  harness_fp_display: string
  host: string
  os: string
  harness_version: string
  project: ProjectRef | null
  online: boolean
  viewers: number
  /**
   * How many workers the harness's last status counted (#4898). Optional: a relay that predates it,
   * or a harness that has sent no status, leaves it out, which reads as "not known" rather than 0.
   */
  workers_running?: number
  started_at_ms: number
  /** null: the session has no lifetime, the default (#2424); it lasts until someone ends it. */
  expires_at_ms: number | null
  last_activity_at_ms: number
  protocol_version: number
  // Added by #2389 (protocol 8.3). Optional, because a relay that predates them leaves them out.
  /** `active`, or `ended` for a session that ended in the last 7 days. */
  state?: 'active' | 'ended'
  /** Why it ended (protocol 12.2), for an ended session. */
  end_reason?: string | null
  ended_at_ms?: number | null
  /** The last model the harness's status named. */
  model?: string | null
  /** The current ticket from the harness's status; `name` is null when neither the harness nor AMP has it. */
  ticket?: { id: number; name: string | null } | null
  /** Browsers paired with this harness install that are neither revoked nor expired. */
  devices?: SessionDevice[]
  // Added by #6251 (protocol 8.3, 12.6). Optional: a relay that predates them leaves them out.
  /** A daemon's row links to `/sessions/h/<harness_id>`. */
  mode?: 'interactive' | 'daemon' | string
  /** `""` when unset. */
  label?: string
  /** The credential of the latest register or refresh. */
  auth?: 'oauth' | 'agent_token' | string
}

/** A browser paired with a harness, as GET /api/sessions lists it (#2389). */
export interface SessionDevice { device_id: string; name: string; paired_at_ms: number; expires_at_ms: number }

export interface SessionDetail extends SessionSummary { harness_pub: string }

/** What this browser holds for a paired harness (protocol 7.7). */
export interface HarnessPin { harness_id: string; harness_pub: string; host?: string; pinned_until_ms: number }

/** Browser-side event verdicts (protocol 9.4). */
export type EventVerdict =
  | 'ok' | 'duplicate' | 'ignored_unknown_op' | 'too_large' | 'malformed' | 'unsupported_version'
  | 'unsupported_alg' | 'wrong_session' | 'wrong_harness' | 'bad_signature'
