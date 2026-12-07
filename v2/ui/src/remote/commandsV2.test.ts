/**
 * The #6245 / #6249 wire additions on the browser side: the seq reset of 5.7 step 8 (#6304), the new event
 * ops, the exact command bodies (5.9, 6.6.3), slash routing (5.9.1), and signed sending with attach
 * chunking (5.9.5), signed with a test device key and checked with an independent verifier.
 */
import { describe, expect, it, vi } from 'vitest'
import {
  ATTACH_CHUNK_BYTES, CommandInputError, KNOWN_EVENT_OPS, MAX_COMMAND_BYTES, answerBody, attachChunkCount, attachMime, attachProblem,
  attachStartBody, checkEvent, historyBody, opAdvertised, promptBody, slashBody, slashIntent, type EventReceiver,
} from './envelope'
import { b64uDecode, envelopeSigningInput, signES256, verifyEnvelope } from './protocol'
import { initialSessionState, sessionReducer } from './session'
import {
  CommandSender, RelayError, UploadAbortedError, attachChunks, cancelAttachment, fileSha256, uploadAttachment,
} from './transport'
import type { CommandEnvelope, CommandsBody, Envelope, HistoryPageBody, UnsignedCommand } from './types'
import { importSigningKey, nodeVerifyES256, SignedHarness, testKey } from '../test/signedHarness'

const SESSION = 'rs_YIL0d-r7J-AHLPpZ00o2bA'

// ── 5.7: event ops and the seq reset ─────────────────────────────────────────

describe('browser event check additions (5.7)', () => {
  const harness = () => new SignedHarness(SESSION)
  const rx = (h: SignedHarness, last_applied_seq: number, last_applied_ts?: number | null): EventReceiver => ({
    session_id: SESSION, pinned_harness: { harness_id: h.key.fingerprint, harness_pub: h.key.public_raw_b64u, pinned_until_ms: Date.now() + 1e9 },
    last_applied_seq, last_applied_ts,
  })

  it('applies history_page and commands (6.2) instead of skipping them as unknown', async () => {
    expect([...KNOWN_EVENT_OPS]).toEqual(expect.arrayContaining(['history_page', 'commands']))
    const h = harness()
    const commands: CommandsBody = { commands: [{ name: 'compact', usage: '/compact [instructions]', summary: 'Compact', args: 'optional' }], local_only: ['connect'] }
    expect((await checkEvent(await h.event('commands', commands), rx(h, 0), verifyEnvelope)).verdict).toBe('ok')
    const page: HistoryPageBody = { ref: { device_id: 'd', seq: 5 }, before: null, through_seq: 1, events: [], cursor: null, start_reached: true, entries: 0, truncated: false }
    expect((await checkEvent(await h.event('history_page', page, 'd'), rx(h, 1), verifyEnvelope)).verdict).toBe('ok')
  })

  it('resets on a hello at or below last_applied_seq signed after last_applied_ts (#6304)', async () => {
    const h = harness()
    const wire = await h.event('hello', { ops: [] }, null, { seq: 3, ts: 2_000 })
    const r = await checkEvent(wire, rx(h, 40, 1_999), verifyEnvelope)
    expect(r).toMatchObject({ verdict: 'ok', seqReset: true })
    expect(r.env?.seq).toBe(3)
  })

  it('drops a replayed old hello, any other op, and a hello when ts is untracked, as duplicates', async () => {
    const h = harness()
    const oldHello = await h.event('hello', { ops: [] }, null, { seq: 3, ts: 2_000 })
    expect((await checkEvent(oldHello, rx(h, 40, 2_000), verifyEnvelope)).verdict).toBe('duplicate') // not later: equal
    expect((await checkEvent(oldHello, rx(h, 40, 5_000), verifyEnvelope)).verdict).toBe('duplicate')
    expect((await checkEvent(oldHello, rx(h, 40), verifyEnvelope)).verdict).toBe('duplicate')
    const status = await h.event('status', {}, null, { seq: 3, ts: 9_000 })
    expect((await checkEvent(status, rx(h, 40, 1_000), verifyEnvelope)).verdict).toBe('duplicate')
  })

  it('never resets on a forged hello: the signature check comes first', async () => {
    const h = harness()
    const forged = (await h.event('hello', { ops: [] }, null, { seq: 3, ts: 2_000 })).replace('"ops":[]', '"ops":["slash"]')
    expect((await checkEvent(forged, rx(h, 40, 1_000), verifyEnvelope)).verdict).toBe('bad_signature')
  })

  it('the reducer resyncs on a reset: open run cleared, and the lower-seq hello is shown', () => {
    const env = (op: string, seq: number, ts: number, body: unknown): Envelope =>
      ({ v: 1, alg: 'ES256', session_id: SESSION, harness_id: 'h', device_id: null, seq, ts, nonce: 'n', op, body, sig: 's' })
    let s = sessionReducer(initialSessionState, { type: 'event', env: env('hello', 10, 100, { ops: ['prompt'], status: { busy: true } }), myDeviceId: null })
    s = sessionReducer(s, { type: 'event', env: env('chat_event', 11, 110, { type: 'run_start', run_id: 'r1', prompt_id: 'p1' }), myDeviceId: null })
    s = sessionReducer(s, { type: 'event', env: env('chat_event', 12, 120, { type: 'compaction', active: true, manual: false }), myDeviceId: null })
    expect(s.running).toBe('r1')
    s = sessionReducer(s, { type: 'seq_reset', seq: 2, ts: 200 })
    expect(s).toMatchObject({ running: null, compaction: null, lastAppliedSeq: 1 })
    s = sessionReducer(s, { type: 'event', env: env('hello', 2, 200, { ops: ['prompt', 'history'], status: { busy: false } }), myDeviceId: null })
    expect(s.lastAppliedSeq).toBe(2)
    expect(s.hello?.ops).toEqual(['prompt', 'history'])
    expect(s.status?.busy).toBe(false)
  })
})

// ── Bodies (exact members) ───────────────────────────────────────────────────

describe('command bodies (5.9, 6.6.3)', () => {
  it('only sends an additive op that hello.ops lists', () => {
    expect(opAdvertised(null, 'prompt')).toBe(true)
    expect(opAdvertised(null, 'history')).toBe(false)
    expect(opAdvertised({ ops: ['prompt', 'stop', 'detach'] }, 'slash')).toBe(false)
    expect(opAdvertised({ ops: ['prompt', 'stop', 'detach', 'history', 'slash'] }, 'slash')).toBe(true)
    expect(opAdvertised({ ops: ['prompt', 'stop', 'detach', 'history', 'slash'] }, 'attach')).toBe(false)
  })

  it('history: before null or a cursor; limit 1..500', () => {
    expect(historyBody(null)).toEqual({ before: null, limit: 200 })
    expect(historyBody('e_412', 50)).toEqual({ before: 'e_412', limit: 50 })
    expect(Object.keys(historyBody(null))).toEqual(['before', 'limit'])
    for (const bad of [['bad cursor', 10], ['x'.repeat(129), 10], [null, 0], [null, 501], [null, 1.5]] as const) {
      expect(() => historyBody(bad[0], bad[1])).toThrow(CommandInputError)
    }
  })

  it('slash: name per 5.9.1, args trimmed to null, 256 bytes on one line except compact (4096)', () => {
    expect(slashBody('usage')).toEqual({ name: 'usage', args: null })
    expect(slashBody('model', '  anthropic/claude-opus-5-5 ')).toEqual({ name: 'model', args: 'anthropic/claude-opus-5-5' })
    expect(slashBody('ticket', '   ')).toEqual({ name: 'ticket', args: null })
    expect(() => slashBody('Model')).toThrow(CommandInputError)
    expect(() => slashBody('ticket', 'a\nb')).toThrow(/one line/)
    expect(() => slashBody('ticket', 'x'.repeat(257))).toThrow(/256/)
    expect(slashBody('compact', 'keep the API notes\nand the plan').args).toContain('\n')
    expect(slashBody('compact', 'é'.repeat(2048)).args).toHaveLength(2048) // 4096 bytes
    expect(() => slashBody('compact', 'é'.repeat(2049))).toThrow(/4 KiB/)
  })

  it('answer: option and/or text, at least one', () => {
    expect(answerBody('tq_6249', 1, null)).toEqual({ question_id: 'tq_6249', option: 1, text: null })
    expect(answerBody('tq_6249', null, 'use Stripe')).toEqual({ question_id: 'tq_6249', option: null, text: 'use Stripe' })
    expect(answerBody('tq_6249', 0, 'and ship it').option).toBe(0)
    expect(() => answerBody('tq_6249', null, null)).toThrow(CommandInputError)
    expect(() => answerBody('tq_6249', -1, null)).toThrow(CommandInputError)
    expect(() => answerBody('tq_6249', null, '')).toThrow(CommandInputError)
    expect(() => answerBody('tq 6249', 0, null)).toThrow(CommandInputError)
    expect(() => answerBody('tq_6249', null, 'é'.repeat(2049))).toThrow(/4 KiB/)
  })

  it('prompt: attachments only when given, 0..4, and text may be empty with one', () => {
    expect(promptBody('hi', 'm-1')).toEqual({ text: 'hi', client_msg_id: 'm-1' })
    expect('attachments' in promptBody('hi', 'm-1')).toBe(false)
    expect(promptBody('', 'm-1', ['u-1'])).toEqual({ text: '', client_msg_id: 'm-1', attachments: ['u-1'] })
    expect(promptBody('hi', 'm-1', [])).toEqual({ text: 'hi', client_msg_id: 'm-1', attachments: [] })
    expect(() => promptBody('', 'm-1', [])).toThrow(/Type a message/)
    expect(() => promptBody('', 'm-1')).toThrow(CommandInputError)
    expect(() => promptBody('hi', 'm-1', ['a', 'b', 'c', 'd', 'e'])).toThrow(/4 attachments/)
    expect(() => promptBody('hi', 'm-1', ['a', 'a'])).toThrow(CommandInputError)
  })

  it('attach start: 1..10 MiB, name 1..255 bytes, mime per 5.9.5, 43-char sha256', () => {
    const ok = { upload_id: 'u-1', name: 'shot.png', mime: 'image/png', size: 10, sha256: 'A'.repeat(43) }
    expect(attachStartBody(ok)).toEqual({ phase: 'start', ...ok })
    expect(attachProblem({ ...ok, size: 10_485_760 })).toBeNull()
    expect(attachProblem({ ...ok, size: 10_485_761 })).toMatch(/10 MiB/)
    expect(attachProblem({ ...ok, size: 0 })).toMatch(/empty/)
    expect(attachProblem({ ...ok, name: 'x'.repeat(256) })).toMatch(/name/)
    expect(attachProblem({ ...ok, mime: 'Image/PNG' })).toMatch(/type/)
    expect(() => attachStartBody({ ...ok, sha256: 'short' })).toThrow(CommandInputError)
    expect(attachMime('Image/PNG; charset=binary')).toBe('image/png')
    expect(attachMime('')).toBe('application/octet-stream')
    expect(attachChunkCount(10_485_760)).toBe(256)
    expect(attachChunkCount(40_961)).toBe(2)
  })
})

describe('slash routing (5.9.1)', () => {
  const list: CommandsBody = {
    commands: [
      { name: 'compact', usage: '/compact [instructions]', summary: '', args: 'optional' },
      { name: 'usage', usage: '/usage', summary: '', args: 'none' },
      { name: 'ticket', usage: '/ticket [id|none]', summary: '', args: 'optional' },
      { name: 'mcp', usage: '/mcp', summary: '', args: 'none' },
    ],
    local_only: ['connect', 'remote', 'quit'],
  }

  it('maps /stop and /abort to the stop op, even without a commands list', () => {
    expect(slashIntent('/stop', list)).toEqual({ kind: 'stop' })
    expect(slashIntent('/abort', null)).toEqual({ kind: 'stop' })
  })

  it('sends every line as a prompt to a harness without slash', () => {
    expect(slashIntent('/compact', null)).toEqual({ kind: 'prompt' })
    expect(slashIntent('run the tests', list)).toEqual({ kind: 'prompt' })
    expect(slashIntent('/', list)).toEqual({ kind: 'prompt' })
  })

  it('runs only listed commands; says local-only or unknown otherwise; draws /help itself', () => {
    expect(slashIntent('/compact keep the plan', list)).toMatchObject({ kind: 'slash', body: { name: 'compact', args: 'keep the plan' } })
    expect(slashIntent('/usage', list)).toMatchObject({ kind: 'slash', body: { name: 'usage', args: null } })
    expect(slashIntent('/usage now', list)).toMatchObject({ kind: 'bad_args' })
    expect(slashIntent('/connect', list)).toEqual({ kind: 'local_only', name: 'connect' })
    expect(slashIntent('/frobnicate', list)).toEqual({ kind: 'unknown', name: 'frobnicate' })
    expect(slashIntent('/help', list)).toEqual({ kind: 'help' })
    expect(slashIntent('/ticket a\nb', list)).toMatchObject({ kind: 'bad_args' })
  })

  it('treats /mcp with an action as local-only, not a bad argument (5.9.3, #6342)', () => {
    expect(slashIntent('/mcp', list)).toMatchObject({ kind: 'slash', body: { name: 'mcp', args: null } })
    expect(slashIntent('/mcp restart foo', list)).toEqual({ kind: 'local_only', name: 'mcp' })
    expect(slashIntent('/MCP trust', list)).toEqual({ kind: 'local_only', name: 'mcp' })
  })
})

// ── Signed sending ───────────────────────────────────────────────────────────

const device = testKey('device-a')

/** Signs as the real webRemoteCrypto does (3.2) with the test device key. */
async function deviceCrypto() {
  const key = await importSigningKey(device)
  return { signCommand: async (cmd: UnsignedCommand): Promise<CommandEnvelope> => ({ ...cmd, sig: await signES256(key, envelopeSigningInput(cmd)) }) }
}

function recorder(fail?: (env: CommandEnvelope) => Error | null) {
  const posted: CommandEnvelope[] = []
  return {
    posted,
    transport: {
      postCommand: vi.fn(async (_id: string, env: CommandEnvelope) => {
        const err = fail?.(env)
        if (err) throw err
        posted.push(JSON.parse(JSON.stringify(env)))
      }),
    },
  }
}

async function sender(fail?: (env: CommandEnvelope) => Error | null, now = () => 1_792_948_800_000) {
  const r = recorder(fail)
  const s = new CommandSender({ transport: r.transport, crypto: await deviceCrypto(), session_id: SESSION, harness_id: 'KcrmtQDCZstbc69koLwXJWQvwvQbZAufZBMxCffV6DY', device_id: device.fingerprint, now })
  return { s, ...r }
}

describe('CommandSender', () => {
  it('signs history, slash and answer with the device key over exactly the spec body', async () => {
    const { s, posted } = await sender()
    await s.history(null)
    await s.slash('compact', null)
    await s.answer('tq_1', 0, null)
    expect(posted.map(e => [e.op, e.body])).toEqual([
      ['history', { before: null, limit: 200 }],
      ['slash', { name: 'compact', args: null }],
      ['answer', { question_id: 'tq_1', option: 0, text: null }],
    ])
    for (const e of posted) {
      expect(Object.keys(e).sort()).toEqual(['alg', 'body', 'device_id', 'harness_id', 'nonce', 'op', 'seq', 'session_id', 'sig', 'ts', 'v'])
      expect(nodeVerifyES256(device.public_raw_b64u, envelopeSigningInput(e), e.sig)).toBe(true)
    }
  })

  it('takes seq = max(last_sent + 1, now) across ops, and shares the counter when given', async () => {
    const lastSent = { current: 0 }
    const r = recorder()
    const s = new CommandSender({ transport: r.transport, crypto: await deviceCrypto(), session_id: SESSION, harness_id: 'h', device_id: device.fingerprint, lastSent, now: () => 1000 })
    await s.stop(); await s.history(null); await s.send('stop', {}, 5000)
    expect(r.posted.map(e => e.seq)).toEqual([1000, 1001, 5000])
    expect(lastSent.current).toBe(5000)
    expect(r.posted.map(e => e.ts)).toEqual([1000, 1000, 1000])
  })

  it('refuses a bad body before signing or posting', async () => {
    const { s, transport } = await sender()
    await expect(s.answer('tq_1', null, null)).rejects.toBeInstanceOf(CommandInputError)
    expect(transport.postCommand).not.toHaveBeenCalled()
  })
})

describe('attach chunking (5.9.5)', () => {
  const file = (n: number) => Uint8Array.from({ length: n }, (_, i) => (i * 31 + 7) & 0xff)

  it('splits into 40 960-byte chunks, the last 1..40 960', () => {
    expect([...attachChunks(file(ATTACH_CHUNK_BYTES * 2 + 1))].map(c => [c.index, c.bytes.length])).toEqual([[0, 40_960], [1, 40_960], [2, 1]])
    expect([...attachChunks(file(ATTACH_CHUNK_BYTES))].map(c => c.bytes.length)).toEqual([40_960])
    expect([...attachChunks(file(1))].map(c => c.bytes.length)).toEqual([1])
  })

  it('uploads start then chunks in order, each after the previous 202, and the bytes round-trip', async () => {
    const bytes = file(ATTACH_CHUNK_BYTES * 2 + 100)
    const { s, posted } = await sender()
    const progress: number[] = []
    const r = await uploadAttachment(s, { name: 'log.txt', mime: 'text/plain', bytes }, { upload_id: 'u-1', onProgress: p => progress.push(p.sent_bytes) })
    expect(posted.map(e => (e.body as { phase: string }).phase)).toEqual(['start', 'chunk', 'chunk', 'chunk'])
    expect(posted[0].body).toEqual({ phase: 'start', upload_id: 'u-1', name: 'log.txt', mime: 'text/plain', size: bytes.length, sha256: await fileSha256(bytes) })
    expect(posted.slice(1).map(e => (e.body as { index: number }).index)).toEqual([0, 1, 2])
    const joined = posted.slice(1).flatMap(e => [...b64uDecode((e.body as { data: string }).data)])
    expect(Uint8Array.from(joined)).toEqual(bytes)
    expect(progress).toEqual([40_960, 81_920, bytes.length])
    expect(r).toEqual({ upload_id: 'u-1', start_seq: posted[0].seq, last_seq: posted[3].seq })
    // Every seq increases (5.3), and a full chunk's envelope stays under the 64 KiB command cap.
    expect(posted.every((e, i) => i === 0 || e.seq > posted[i - 1].seq)).toBe(true)
    expect(new TextEncoder().encode(JSON.stringify(posted[1])).length).toBeLessThan(MAX_COMMAND_BYTES)
  })

  it('a failed chunk POST cancels the upload and rejects', async () => {
    const { s, posted } = await sender(env => (env.body as { index?: number }).index === 1 ? new RelayError(409, 'harness_offline', 'offline') : null)
    await expect(uploadAttachment(s, { name: 'a.bin', mime: 'application/octet-stream', bytes: file(ATTACH_CHUNK_BYTES * 3) }, { upload_id: 'u-2' }))
      .rejects.toMatchObject({ code: 'harness_offline' })
    expect(posted.map(e => e.body)).toEqual([
      expect.objectContaining({ phase: 'start' }), expect.objectContaining({ phase: 'chunk', index: 0 }), { phase: 'cancel', upload_id: 'u-2' },
    ])
  })

  it('an abort between chunks sends cancel; cancelAttachment drops a ready upload', async () => {
    const ctl = new AbortController()
    const { s, posted } = await sender()
    const p = uploadAttachment(s, { name: 'a.bin', mime: 'application/octet-stream', bytes: file(ATTACH_CHUNK_BYTES * 3) },
      { upload_id: 'u-3', signal: ctl.signal, onProgress: x => { if (x.chunk === 1) ctl.abort() } })
    await expect(p).rejects.toBeInstanceOf(UploadAbortedError)
    expect(posted.at(-1)?.body).toEqual({ phase: 'cancel', upload_id: 'u-3' })
    expect(posted.filter(e => (e.body as { phase: string }).phase === 'chunk')).toHaveLength(1)
    await cancelAttachment(s, 'u-9')
    expect(posted.at(-1)?.body).toEqual({ phase: 'cancel', upload_id: 'u-9' })
  })

  it('refuses a file over 10 MiB before sending anything', async () => {
    const { s, transport } = await sender()
    await expect(uploadAttachment(s, { name: 'big', mime: 'application/octet-stream', bytes: new Uint8Array(10_485_761) })).rejects.toThrow(/10 MiB/)
    expect(transport.postCommand).not.toHaveBeenCalled()
  })
})
