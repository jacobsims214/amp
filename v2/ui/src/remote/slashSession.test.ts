import { describe, expect, it } from 'vitest'
import { initialSessionState, sessionReducer, type SessionAction, type SessionState } from './session'
import { MOCK_COMMANDS } from './mock/mockRelay'
import type { Envelope } from './types'

let seq = 0
const env = (op: string, body: unknown, device_id: string | null = null): Envelope =>
  ({ v: 1, alg: 'ES256', session_id: 's', harness_id: 'h', device_id, seq: ++seq, ts: 5, nonce: 'n', op, body, sig: 'x' })
const run = (actions: SessionAction[], from: SessionState = initialSessionState) => actions.reduce(sessionReducer, from)
const ev = (op: string, body: unknown, device_id: string | null = null): SessionAction => ({ type: 'event', env: env(op, body, device_id), myDeviceId: 'me' })
const sentSlash = (s: number, text: string): SessionAction =>
  ({ type: 'outgoing', out: { seq: s, op: 'slash', client_msg_id: null, text, state: 'forwarded', prompt_id: null, problem: null } })
const ack = (s: number, result: 'done' | 'started', output: string | null) =>
  ev('ack', { ref: { device_id: 'me', seq: s }, op: 'slash', result, prompt_id: null, queue_position: null, output }, 'me')

describe('session state: commands and slash output (#6267, protocol 5.9)', () => {
  it('keeps the latest commands event, from the stream or the snapshot, and ignores an older one', () => {
    let s = run([{ type: 'snapshot', env: env('commands', MOCK_COMMANDS) }])
    expect(s.commands?.commands.map(c => c.name)).toContain('compact')
    const older = env('commands', { commands: [], local_only: [] })
    older.seq = 0
    s = run([{ type: 'event', env: older, myDeviceId: 'me' }], s)
    expect(s.commands?.commands).toHaveLength(MOCK_COMMANDS.commands.length)
    // Malformed rows are dropped, not trusted.
    s = run([ev('commands', { commands: [{ name: 'usage', usage: '/usage', summary: 'x', args: 'none' }, { name: 1 }, null], local_only: ['connect', 7] })], s)
    expect(s.commands).toEqual({ commands: [{ name: 'usage', usage: '/usage', summary: 'x', args: 'none' }], local_only: ['connect'] })
  })

  it('shows a printing command\'s output under the command, for this device only, and drops its placeholder', () => {
    let s = run([sentSlash(100, '/usage'), ack(100, 'done', 'Session usage\n  cost $0.18')])
    expect(s.outgoing).toEqual([])
    expect(s.items.at(-1)).toMatchObject({ kind: 'command', text: '/usage', output: 'Session usage\n  cost $0.18' })
    // Another device's ack never lands here.
    const before = s.items.length
    s = run([sentSlash(101, '/plan'),
      ev('ack', { ref: { device_id: 'other', seq: 101 }, op: 'slash', result: 'done', prompt_id: null, queue_position: null, output: 'x' }, 'other')], s)
    expect(s.items).toHaveLength(before)
  })

  it('adds nothing for a command that printed nothing (compact starts, a switch is in the next status)', () => {
    const s = run([sentSlash(200, '/compact'), ack(200, 'started', null), sentSlash(201, '/ticket none'), ack(201, 'done', null)])
    expect(s.items.filter(i => i.kind === 'command')).toEqual([])
    expect(s.outgoing).toEqual([])
  })

  it('keeps a refused command with the refusal in words, as a transcript row (#6340)', () => {
    const s = run([sentSlash(300, '/compact'),
      ev('refused', { ref: { device_id: 'me', seq: 300 }, op: 'slash', code: 'busy', message: 'A run is in progress.', last_seq: null }, 'me')])
    expect(s.outgoing).toEqual([])
    expect(s.items.at(-1)).toMatchObject({ kind: 'command', text: '/compact', problem: 'The agent is busy. Try that command again when the run ends.' })
  })

  it('keeps refused commands where they happened: a later prompt and reply go below them (#6340)', () => {
    const chat = (body: unknown) => ev('chat_event', body)
    const refuse = (s: number, code: string, message: string) =>
      ev('refused', { ref: { device_id: 'me', seq: s }, op: 'slash', code, message, last_seq: null }, 'me')
    const s = run([
      sentSlash(400, '/model manager openrouter/x'), refuse(400, 'local_only', 'That command works only at the laptop.'),
      sentSlash(401, '/ticket abc'), refuse(401, 'invalid_args', 'Bad argument.'),
      { type: 'outgoing', out: { seq: 402, op: 'prompt', client_msg_id: 'm-1', text: 'next', state: 'forwarded', prompt_id: null, problem: null } },
      ev('ack', { ref: { device_id: 'me', seq: 402 }, op: 'prompt', result: 'started', prompt_id: 'p1', queue_position: null }, 'me'),
      chat({ type: 'user_message', prompt_id: 'p1', text: 'next', origin: 'remote', device_id: 'me', device_name: 'Chrome on macOS' }),
      chat({ type: 'run_start', run_id: 'r1', prompt_id: 'p1' }),
      chat({ type: 'message_start', message_id: 'm1', model: 'x', provider: 'y' }),
      chat({ type: 'text_delta', message_id: 'm1', delta: 'Done.' }),
    ])
    expect(s.items.map(i => i.kind === 'command' ? `command:${i.text}` : i.kind))
      .toEqual(['command:/model manager openrouter/x', 'command:/ticket abc', 'user', 'assistant'])
    const refused = s.items.filter(i => i.kind === 'command').map(i => i.kind === 'command' && i.problem)
    expect(refused.every(p => typeof p === 'string' && p.length > 0)).toBe(true)
    // Nothing refused is left in the outbox, which renders after the whole transcript.
    expect(s.outgoing.filter(o => o.state === 'refused')).toEqual([])
  })

  it('draws /help as a command row', () => {
    const s = run([{ type: 'local_command', text: '/help', output: 'Commands you can run from here:' }])
    expect(s.items.at(-1)).toMatchObject({ kind: 'command', text: '/help' })
  })
})
