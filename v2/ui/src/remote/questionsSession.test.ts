import { describe, expect, it } from 'vitest'
import { answerChoice, cleanQuestions, initialSessionState, sessionReducer, type SessionState } from './session'
import { needsYou } from './needsYou'
import type { Envelope, QuestionItem } from './types'

const DEV = 'dev_a'
const q: QuestionItem = {
  question_id: 'tq_9', kind: 'ticket_question', answerable: true, task_id: 9, title: 'Ticket nine', text: 'Which?',
  options: [{ label: 'A', consequence: null }, { label: 'B', consequence: 'costs more' }], recommended: 0, asked_at_ms: 100,
}
let seq = 0
const env = (op: string, body: unknown, device_id: string | null = null): Envelope =>
  ({ v: 1, alg: 'ES256', session_id: 's', harness_id: 'h', device_id, seq: ++seq, ts: 5_000, nonce: `n${seq}`, op, body, sig: 'x' }) as Envelope
const ev = (s: SessionState, op: string, body: unknown, device_id: string | null = null) =>
  sessionReducer(s, { type: 'event', env: env(op, body, device_id), myDeviceId: DEV })

describe('questions (5.9.4)', () => {
  it('drops malformed items and only trusts a true `answerable`', () => {
    const got = cleanQuestions([
      q,
      { ...q, question_id: 'bad id!' },
      { ...q, question_id: 'x', text: 7 },
      { ...q, question_id: 'lc', answerable: 'yes', recommended: 9, options: [{ label: 1 }, ...Array(6).fill({ label: 'o' })] },
      null,
    ])
    expect(got.map(x => x.question_id)).toEqual(['tq_9', 'lc'])
    expect(got[1]).toMatchObject({ answerable: false, recommended: null })
    expect(got[1].options).toHaveLength(4)
  })

  it('an accepted answer marks its card answered, adds a transcript line, and clears when the question closes', () => {
    let s = ev(initialSessionState, 'chat_event', { type: 'questions', items: [q] })
    s = sessionReducer(s, { type: 'outgoing', out: { seq: 50, op: 'answer', client_msg_id: null, text: answerChoice(q, 1, 'and quickly'), state: 'forwarded', prompt_id: null, problem: null, question_id: 'tq_9' } })
    expect(needsYou(s.questions, s.answered, 0)).toHaveLength(1)
    s = ev(s, 'ack', { ref: { device_id: DEV, seq: 50 }, op: 'answer', result: 'done', prompt_id: null, queue_position: null }, DEV)
    expect(s.outgoing).toEqual([])
    expect(s.answered).toEqual([{ question_id: 'tq_9', asked_at_ms: 100, choice: 'Chose: B\nand quickly', at: 5_000 }])
    expect(s.items.at(-1)).toMatchObject({ kind: 'notice', code: 'answered', text: 'You answered the question on #9 from this device: Chose: B and quickly' })
    expect(needsYou(s.questions, s.answered, 0)).toEqual([])
    // Asked again later (same id, new asking): open again.
    s = ev(s, 'chat_event', { type: 'questions', items: [{ ...q, asked_at_ms: 200 }] })
    expect(s.answered).toEqual([])
    expect(needsYou(s.questions, s.answered, 1).map(n => n.label)).toEqual(['plan approval', 'a question on #9'])
  })

  it('a refused answer stays on its card with the reason', () => {
    let s = ev(initialSessionState, 'chat_event', { type: 'questions', items: [q] })
    s = sessionReducer(s, { type: 'outgoing', out: { seq: 51, op: 'answer', client_msg_id: null, text: 'Chose: A', state: 'forwarded', prompt_id: null, problem: null, question_id: 'tq_9' } })
    s = ev(s, 'refused', { ref: { device_id: DEV, seq: 51 }, op: 'answer', code: 'unknown_question', message: null, last_seq: null }, DEV)
    expect(s.outgoing[0]).toMatchObject({ state: 'refused', problem: expect.stringContaining('isn\'t open any more') })
  })

  it('the latest history page carries the open questions, and none means none', () => {
    let s = ev(initialSessionState, 'chat_event', { type: 'questions', items: [q] })
    const page = (events: unknown[]) => ev(s, 'history_page', { ref: { device_id: DEV, seq: 1 }, before: null, through_seq: 3, events, cursor: null, start_reached: true, entries: 0, truncated: false }, DEV)
    expect(page([]).questions).toEqual([])
    s = page([{ type: 'questions', items: [{ ...q, question_id: 'tq_10' }] }])
    expect(s.questions.map(x => x.question_id)).toEqual(['tq_10'])
  })
})
