/**
 * What "Needs you" lists on the remote session page (protocol 5.9.4): kept apart from the cards in
 * components/remote/AnswerCard.tsx so that file exports components only.
 */
import type { AnsweredQuestion } from './session'
import type { QuestionItem } from './types'

/** Where a question card is, so the strip can take the reader there. */
export const questionCardId = (question_id: string) => `needs-${question_id}`
export const PLAN_CARD_ID = 'needs-plan-approval'

export interface NeedsItem { id: string; label: string }

/** What the strip lists: unanswered questions, laptop confirms and plan approval, in transcript order. */
export function needsYou(questions: QuestionItem[], answered: AnsweredQuestion[], planYours: number): NeedsItem[] {
  const open = questions.filter(q => !answered.some(a => a.question_id === q.question_id && a.asked_at_ms === q.asked_at_ms))
  return [
    ...(planYours > 0 ? [{ id: PLAN_CARD_ID, label: 'plan approval' }] : []),
    ...open.map(q => ({ id: questionCardId(q.question_id), label: !q.answerable ? 'waiting at the laptop' : q.task_id != null ? `a question on #${q.task_id}` : 'a question' })),
  ]
}

