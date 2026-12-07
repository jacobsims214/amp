/** The reducer's half of protocol 6.6 (AMP #6260): how `history_page` events change the transcript. */
import { describe, expect, it } from 'vitest'
import { holdsReplayedTail, initialSessionState, sessionReducer, type SessionAction, type SessionState } from './session'
import type { ChatEvent, Envelope, HistoryPageBody } from './types'

const ME = 'dev-me'
let seq = 0
const env = (op: string, body: unknown, device_id: string | null = null): Envelope =>
  ({ v: 1, alg: 'ES256', session_id: 's', harness_id: 'h', device_id, seq: ++seq, ts: 1_000 + seq, nonce: `n${seq}`, op, body, sig: 'x' } as Envelope)
const run = (s: SessionState, ...actions: SessionAction[]) => actions.reduce(sessionReducer, s)
const ev = (e: Envelope): SessionAction => ({ type: 'event', env: e, myDeviceId: ME })
const user = (prompt_id: string, text: string): ChatEvent => ({ type: 'user_message', prompt_id, text, origin: 'local', device_id: null, device_name: null })
const page = (b: Partial<HistoryPageBody> & { ref: { device_id: string; seq: number } }, device = ME) =>
  env('history_page', { before: null, through_seq: seq, events: [], cursor: null, start_reached: true, entries: 0, truncated: false, ...b }, device)
const texts = (s: SessionState) => s.items.flatMap(i => i.kind === 'user' ? [i.text] : [])

describe('history_page', () => {
  it('a latest page replaces the transcript and live state, keeping unanswered outgoing rows', () => {
    let s = run(initialSessionState,
      ev(env('chat_event', user('p1', 'live one'))),
      ev(env('chat_event', { type: 'run_start', run_id: 'r1', prompt_id: 'p1' })),
      { type: 'history_request', seq: 50, before: null },
      { type: 'outgoing', out: { seq: 51, op: 'prompt', client_msg_id: 'c', text: 'mine', state: 'forwarded', prompt_id: null, problem: null } })
    s = run(s, ev(page({ ref: { device_id: ME, seq: 50 }, events: [user('hp_0', 'old'), user('p1', 'live one')], cursor: 'e_0', start_reached: false })))
    expect(texts(s)).toEqual(['old', 'live one'])
    expect(s.running).toBeNull() // the page had no run_start: nothing is running as of the page
    expect(s.outgoing.map(o => o.text)).toEqual(['mine'])
    expect(s.history).toMatchObject({ loaded: true, loading: null, pendingSeq: null, cursor: 'e_0', startReached: false, count: 2 })
  })

  it('ignores another viewer\'s page, apart from the seq', () => {
    const s = run(initialSessionState, ev(env('chat_event', user('p1', 'live'))),
      ev(page({ ref: { device_id: 'other', seq: 1 }, events: [user('hp_0', 'theirs')] }, 'other')))
    expect(texts(s)).toEqual(['live'])
    expect(s.lastAppliedSeq).toBe(seq)
    expect(s.history.loaded).toBe(false)
  })

  it('prepends an older page only when it continues from the cursor shown', () => {
    let s = run(initialSessionState, { type: 'history_request', seq: 1, before: null },
      ev(page({ ref: { device_id: ME, seq: 1 }, events: [user('hp_4', 'four')], cursor: 'e_4', start_reached: false })))
    // A stale page (asked before a re-snapshot) is dropped.
    s = run(s, ev(page({ ref: { device_id: ME, seq: 2 }, before: 'e_9', through_seq: null, events: [user('hp_8', 'stale')] })))
    expect(texts(s)).toEqual(['four'])
    s = run(s, { type: 'history_request', seq: 3, before: 'e_4' },
      ev(page({ ref: { device_id: ME, seq: 3 }, before: 'e_4', through_seq: null, events: [user('hp_3', 'three')], cursor: null })))
    expect(texts(s)).toEqual(['three', 'four'])
    expect(s.history).toMatchObject({ loading: null, cursor: null, startReached: true, count: 2 })
  })

  it('a refusal or a timeout of the pending request is an error of that kind', () => {
    let s = run(initialSessionState, { type: 'history_request', seq: 7, before: null },
      ev(env('refused', { ref: { device_id: ME, seq: 7 }, op: 'history', code: 'history_unavailable', message: 'x', last_seq: null }, ME)))
    expect(s.history.error).toEqual({ kind: 'latest', text: 'The laptop couldn\'t read its session file.' })
    s = run(s, { type: 'history_request', seq: 8, before: 'e_1' }, { type: 'history_failed', seq: 8, problem: null })
    expect(s.history).toMatchObject({ loading: null, error: { kind: 'older', text: null } })
  })

  it('a relay gap, events_dropped and a seq reset each ask for a fresh latest page', () => {
    const fresh = run(initialSessionState, { type: 'history_request', seq: 1, before: null })
    expect(fresh.history.wanted).toBe(false)
    expect(run(fresh, { type: 'relay', frame: { type: 'gap' } as never }).history.wanted).toBe(true)
    expect(run(fresh, ev(env('chat_event', { type: 'notice', level: 'warn', code: 'events_dropped', text: 'dropped' }))).history.wanted).toBe(true)
    expect(run(fresh, { type: 'seq_reset', seq: 1, ts: 5 }).history.wanted).toBe(true)
  })

  it('holds the replayed tail until the first latest page, which supersedes it, ring notices included (#6337)', () => {
    let s = run(initialSessionState, { type: 'history_wanted' },
      ev(env('chat_event', { type: 'notice', level: 'info', code: null, text: 'Remote control is on until you end it.' })),
      ev(env('chat_event', user('p9', 'last browser turn'))))
    expect(holdsReplayedTail(s, true)).toBe(true)
    expect(holdsReplayedTail(s, false)).toBe(false) // can't ask (unpaired, offline, not advertised): show the ring
    s = run(s, { type: 'history_request', seq: 40, before: null })
    expect(holdsReplayedTail(s, true)).toBe(true)
    s = run(s, ev(page({ ref: { device_id: ME, seq: 40 }, events: [user('hp_0', 'old'), user('p9', 'last browser turn')] })))
    expect(holdsReplayedTail(s, true)).toBe(false)
    expect(s.items.map(i => i.kind)).toEqual(['user', 'user'])
    // A later re-snapshot doesn't hide what the reader has.
    s = run(s, { type: 'relay', frame: { type: 'gap' } as never })
    expect(holdsReplayedTail(s, true)).toBe(false)
  })

  it('stops holding when the latest page fails', () => {
    const s = run(initialSessionState, { type: 'history_wanted' }, { type: 'history_request', seq: 3, before: null }, { type: 'history_failed', seq: 3, problem: null })
    expect(holdsReplayedTail(s, true)).toBe(false)
  })
})
