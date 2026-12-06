/**
 * "Needs you" on the remote session page (protocol 5.9.4, approved mockup 238 v1 "Needs you" state):
 * a card in the transcript for each open question, and a strip above the composer that counts them.
 *
 * - A worker's ticket question (`ticket_question`, `answerable`) is answered here with an `answer`
 *   command: one of the worker's options, the person's own words, or both.
 * - A self-management confirm (`local_confirm`) only says it is waiting at the laptop. No buttons and
 *   no details: they stay on the laptop, where they can hold config values.
 * - Plan approval is never answered from here: the card links to the plan in the AMP web UI.
 *
 * Question texts come from a worker through the harness (untrusted, R-M10): they are drawn as plain
 * text, and the buttons are this page's own, built from `options`.
 */
import { useId, useState } from 'react'
import { Check, ExternalLink, HelpCircle, Laptop, ListChecks, Shield } from 'lucide-react'
import { CommandInputError } from '../../remote/envelope'
import type { AnsweredQuestion, Outgoing } from '../../remote/session'
import type { QuestionItem } from '../../remote/types'
import { PLAN_CARD_ID, questionCardId, type NeedsItem } from '../../remote/needsYou'

const clock = (ms: number) => new Date(ms).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' })

function waitingFor(asked: number | null, now: number): string | null {
  if (asked == null) return null
  const s = Math.max(0, Math.round((now - asked) / 1000))
  return s < 60 ? `waiting ${s}s` : s < 3600 ? `waiting ${Math.floor(s / 60)}m ${String(s % 60).padStart(2, '0')}s` : `waiting ${Math.floor(s / 3600)}h ${Math.floor(s % 3600 / 60)}m`
}

function CardShell({ id, tone, icon, label, aside, labelledBy, children }: {
  id: string; tone: 'question' | 'warn'; icon: React.ReactNode; label: string; aside?: React.ReactNode; labelledBy: string; children: React.ReactNode
}) {
  const stripe = tone === 'question' ? 'shadow-[inset_3px_0_0_var(--violet)]' : 'shadow-[inset_3px_0_0_var(--warning)]'
  return (
    <section id={id} tabIndex={-1} aria-labelledby={labelledBy} data-testid="needs-card"
      className={`border border-line-str bg-surface ${stripe} pl-4 pr-3.5 py-3 grid gap-2.5 scroll-mt-3 focus-visible:outline-2 focus-visible:outline-accent`}>
      <div className="flex items-center gap-2 flex-wrap">
        {icon}
        <span className={`amp-label !text-[10.5px] ${tone === 'question' ? '!text-violet' : '!text-warning-ink'}`}>{label}</span>
        {aside && <span className="ml-auto amp-num text-[11.5px] text-ink-3">{aside}</span>}
      </div>
      {children}
    </section>
  )
}

/** One open question. `pending` is this device's latest answer to it that the laptop hasn't taken. */
export function AnswerCard({ question: q, answered, pending, projectId, now, offline = false, onAnswer }: {
  question: QuestionItem
  answered: AnsweredQuestion | null
  pending: Outgoing | null
  projectId: number | null
  now: number
  /** The laptop is offline (or the session can't take commands now): nothing can be sent. */
  offline?: boolean
  /** Null: this harness can't take answers from a device (or this browser can't sign). */
  onAnswer: ((option: number | null, text: string | null) => unknown) | null
}) {
  const headingId = useId()
  const textId = useId()
  const [option, setOption] = useState<number | null>(q.recommended)
  const [ownWords, setOwnWords] = useState(q.options.length === 0)
  const [text, setText] = useState('')
  const [problem, setProblem] = useState<string | null>(null)

  if (!q.answerable) {
    // A self-management confirm (5.9.4): the run is paused for the person at the laptop. Our words,
    // not the harness's, and nothing to press.
    return (
      <CardShell id={questionCardId(q.question_id)} tone="warn" labelledBy={headingId}
        icon={<Laptop size={15} className="text-warning-ink" aria-hidden="true" />} label="Needs you · at the laptop" aside={waitingFor(q.asked_at_ms, now)}>
        <h3 id={headingId} className="m-0 text-[15px] font-semibold leading-snug">Waiting at the laptop</h3>
        <p className="m-0 text-[13px] text-ink-2 leading-relaxed" data-testid="local-only-notice">
          The agent is asking to change its own setup. Answer it in the harness on the laptop: the details stay there, and the agent waits until then.
        </p>
      </CardShell>
    )
  }

  const sending = pending?.state === 'sending' || pending?.state === 'forwarded'
  const failed = pending && (pending.state === 'refused' || pending.state === 'no_answer' || pending.state === 'failed') ? pending.problem : null
  const ticketHref = q.task_id != null && projectId != null ? `/project/${projectId}/ticket/${q.task_id}` : null
  const send = () => {
    if (!onAnswer) return
    const words = ownWords && text.trim() ? text.trim() : null
    try {
      setProblem(null)
      void onAnswer(option, words)
    } catch (e) {
      setProblem(e instanceof CommandInputError ? e.message : 'Couldn\'t send that answer.')
    }
  }
  const canSend = !!onAnswer && !offline && !sending && !answered && (option !== null || (ownWords && text.trim() !== ''))

  return (
    <CardShell id={questionCardId(q.question_id)} tone="question" labelledBy={headingId}
      icon={<HelpCircle size={15} className="text-violet" aria-hidden="true" />} label="Needs you · question"
      aside={answered ? null : waitingFor(q.asked_at_ms, now)}>
      <h3 id={headingId} className="m-0 text-[15px] font-semibold leading-snug whitespace-pre-wrap break-words">{q.text}</h3>
      <p className="m-0 text-[12px] text-ink-3 leading-snug break-words">
        From a worker on {ticketHref ? <a className="underline amp-num" href={ticketHref}>#{q.task_id}</a> : q.task_id != null ? <span className="amp-num">#{q.task_id}</span> : 'a ticket'}
        {q.title ? <> · {q.title}</> : null}
      </p>

      {answered ? (
        <p className="m-0 flex items-start gap-1.5 text-[12.5px] text-ink-2" role="status" data-testid="answered">
          <Check size={14} className="text-success-ink shrink-0 mt-0.5" aria-hidden="true" />
          <span className="whitespace-pre-wrap break-words">Answered from this device, {clock(answered.at)}: {answered.choice}</span>
        </p>
      ) : (
        <>
          {q.options.length > 0 && (
            <fieldset className="m-0 p-0 border-0 grid gap-1.5" disabled={!onAnswer || offline || sending}>
              <legend className="sr-only">Choose one</legend>
              {q.options.map((o, i) => (
                <label key={i} className={`flex gap-2.5 items-start border px-2.5 py-2 min-h-11 cursor-pointer rounded-[var(--radius)] ${option === i ? 'border-ink bg-surface-2' : 'border-line'}`}>
                  <input type="radio" name={`${headingId}-opt`} className="mt-[3px] w-4 h-4 accent-[var(--ink)]" checked={option === i} onChange={() => setOption(i)} />
                  <span className="min-w-0">
                    <b className="font-semibold text-[13.5px] break-words">{o.label}</b>
                    {q.recommended === i && <span className="amp-label !text-[10px] !text-success-ink ml-1.5">Recommended</span>}
                    {o.consequence && <span className="block text-[12px] text-ink-2 break-words">{o.consequence}</span>}
                  </span>
                </label>
              ))}
            </fieldset>
          )}
          {ownWords && onAnswer && (
            <div className="grid gap-1">
              <label htmlFor={textId} className="amp-label !text-[10px]">{q.options.length ? 'In your own words (optional with an option)' : 'Your answer'}</label>
              <textarea id={textId} rows={3} className="amp-input !text-[16px] sm:!text-[13.5px] leading-snug resize-y" value={text} disabled={sending}
                onChange={e => setText(e.target.value)} />
            </div>
          )}
          {onAnswer ? (
            <div className="flex flex-wrap gap-2">
              <button type="button" className="amp-btn amp-btn-primary min-h-11 sm:min-h-10" onClick={send} disabled={!canSend}>
                {sending ? 'Sending…' : 'Send answer'}
              </button>
              {q.options.length > 0 && !ownWords && (
                <button type="button" className="amp-btn min-h-11 sm:min-h-10" onClick={() => { setOwnWords(true); setOption(null) }} disabled={sending}>Own words…</button>
              )}
            </div>
          ) : (
            <p className="m-0 text-[12.5px] text-ink-2" data-testid="answer-elsewhere">
              This laptop's harness can't take answers from a device. Answer with <code className="font-mono">/questions</code> in the harness{ticketHref ? <>, or <a className="underline" href={ticketHref}>on the ticket in AMP</a></> : ' or in AMP'}.
            </p>
          )}
          {offline && onAnswer && <p className="m-0 text-[12.5px] text-ink-3">The laptop is offline: answer when it's back, or in AMP.</p>}
          {(problem || failed) && <p role="alert" className="m-0 text-[12.5px] text-danger-ink leading-snug">{problem ?? failed}</p>}
        </>
      )}
    </CardShell>
  )
}

/** Plans waiting for this person (`status.plan_approval.yours`): approved in AMP, never from here (5.9.4). */
export function PlanApprovalCard({ count, projectId }: { count: number; projectId: number | null }) {
  const headingId = useId()
  return (
    <CardShell id={PLAN_CARD_ID} tone="warn" labelledBy={headingId}
      icon={<ListChecks size={15} className="text-warning-ink" aria-hidden="true" />} label="Needs you · plan approval">
      <h3 id={headingId} className="m-0 text-[15px] font-semibold leading-snug">
        {count === 1 ? 'A plan is waiting for your approval' : `${count} plans are waiting for your approval`}
      </h3>
      <p className="m-0 text-[13px] text-ink-2 leading-relaxed">Plans are approved in AMP, where you can read every ticket first. Nothing is dispatched until you do.</p>
      {projectId != null && (
        <div><a className="amp-btn min-h-11 sm:min-h-10 inline-flex items-center gap-1.5" href={`/project/${projectId}/plan`} data-testid="plan-link">
          Open the plan in AMP<ExternalLink size={13} aria-hidden="true" />
        </a></div>
      )}
    </CardShell>
  )
}

/** "N need you" above the composer (approved mockup): jumps to the first card. */
export function NeedsYouStrip({ items, onShow }: { items: NeedsItem[]; onShow: (id: string) => void }) {
  if (items.length === 0) return null
  return (
    <button type="button" onClick={() => onShow(items[0].id)} data-testid="needs-strip"
      className="shrink-0 w-full flex items-center gap-2 border-0 border-t border-line bg-[color-mix(in_srgb,var(--warning)_10%,var(--surface))] px-safe-3 sm:px-safe-5 py-2 text-left text-[12.5px] text-warning-ink cursor-pointer focus-visible:outline-2 focus-visible:outline-accent">
      <Shield size={14} className="shrink-0" aria-hidden="true" />
      <span className="min-w-0 truncate"><b className="text-ink">{items.length} need{items.length === 1 ? 's' : ''} you</b> · {items.map(i => i.label).join(' · ')}</span>
      <span className="ml-auto amp-label !text-[10.5px] !text-warning-ink whitespace-nowrap">Show</span>
    </button>
  )
}
