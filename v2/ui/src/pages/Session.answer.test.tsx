import { render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { MemoryRouter, Route, Routes } from 'react-router-dom'
import { describe, expect, it, vi } from 'vitest'
import { Session } from './Session'
import { AuthContext } from '../contexts/auth-context'
import { RemoteProvider } from '../remote/RemoteProvider'
import { MOCK_SESSION_ID, MockRelay, mockCrypto, mockTransport, type MockRelayOptions } from '../remote/mock/mockRelay'
import type { Me } from '../types'

vi.setConfig({ testTimeout: 20_000 })

const me: Me = {
  subject: 's', email: 'jsims@example.com', name: 'Jacob', roles: [], user_id: 1001,
  capabilities: { remote_control: { available: true, org_ids: [3], reason: null } },
}

function renderWith(opts: MockRelayOptions) {
  const relay = new MockRelay({ seed: true, stepMs: 150, ...opts })
  render(
    <AuthContext.Provider value={{ me, loading: false, error: null, isAdmin: false }}>
      <RemoteProvider deps={{ transport: mockTransport(relay), crypto: mockCrypto(), mock: false }}>
        <MemoryRouter initialEntries={[`/sessions/${MOCK_SESSION_ID}`]}>
          <Routes><Route path="/sessions/:sessionId" element={<Session />} /></Routes>
        </MemoryRouter>
      </RemoteProvider>
    </AuthContext.Provider>,
  )
  return relay
}

const questionCard = async () => (await screen.findByRole('heading', { name: 'How much history should "Load older" fetch per tap?' })).closest('section')!

describe('Session page: questions and answers against the fake harness (#6273, protocol 5.9.4)', () => {
  it('sends the chosen option with the question id, then shows it answered', async () => {
    const relay = renderWith({ questions: true })
    const user = userEvent.setup()
    const card = await questionCard()
    // The worker's recommended option starts chosen; pick another one.
    expect(within(card).getByRole('radio', { name: /200 events/ })).toBeChecked()
    expect(within(card).getByText('Recommended')).toBeInTheDocument()
    expect(within(card).getByRole('link', { name: '#6252' })).toHaveAttribute('href', '/project/2/ticket/6252')
    expect(screen.getByTestId('needs-strip')).toHaveTextContent('2 need you · a question on #6252 · waiting at the laptop')

    await user.click(within(card).getByRole('radio', { name: /One whole turn/ }))
    await user.click(within(card).getByRole('button', { name: 'Send answer' }))

    await waitFor(() => expect(relay.received.filter(c => c.op === 'answer')).toHaveLength(1))
    expect(relay.received.find(c => c.op === 'answer')!.body).toEqual({ question_id: 'tq_6252', option: 2, text: null })
    // The harness took it and closed the question: the card goes, a line in the transcript stays.
    expect(await screen.findByText('You answered the question on #6252 from this device: Chose: One whole turn')).toBeInTheDocument()
    await waitFor(() => expect(screen.queryByRole('heading', { name: /Load older/ })).toBeNull())
    expect(screen.getByTestId('needs-strip')).toHaveTextContent('1 needs you · waiting at the laptop')
  })

  it('sends own words, with no option, as text', async () => {
    const relay = renderWith({ questions: true })
    const user = userEvent.setup()
    const card = await questionCard()
    await user.click(within(card).getByRole('button', { name: 'Own words…' }))
    expect(within(card).getByRole('radio', { name: /200 events/ })).not.toBeChecked()
    await user.type(within(card).getByLabelText(/In your own words/), '  100, and say so in the UI  ')
    await user.click(within(card).getByRole('button', { name: 'Send answer' }))
    await waitFor(() => expect(relay.received.find(c => c.op === 'answer')?.body).toEqual({ question_id: 'tq_6252', option: null, text: '100, and say so in the UI' }))
  })

  it('shows a local-only confirm as waiting at the laptop, with no details and nothing to press', async () => {
    const relay = renderWith({ questions: true })
    const heading = await screen.findByRole('heading', { name: 'Waiting at the laptop' })
    const card = heading.closest('section')!
    expect(within(card).getByTestId('local-only-notice')).toHaveTextContent('Answer it in the harness on the laptop')
    expect(within(card).queryByRole('button')).toBeNull()
    expect(within(card).queryByRole('radio')).toBeNull()
    expect(relay.received.filter(c => c.op === 'answer')).toHaveLength(0)
  })

  it('keeps the card open with the reason when the harness refuses the answer', async () => {
    const relay = renderWith({ questions: { fail: 'answer_failed' } })
    const user = userEvent.setup()
    const card = await questionCard()
    await user.click(within(card).getByRole('button', { name: 'Send answer' }))
    expect(await within(card).findByRole('alert')).toHaveTextContent('AMP didn\'t take the answer')
    expect(relay.received.find(c => c.op === 'answer')!.body).toEqual({ question_id: 'tq_6252', option: 1, text: null })
    expect(within(card).getByRole('button', { name: 'Send answer' })).toBeEnabled()
  })

  it('links plan approval to the plan in AMP instead of answering it', async () => {
    renderWith({ questions: { items: [] }, status: { plan_approval: { yours: 2, others: 1 } } })
    expect(await screen.findByRole('heading', { name: '2 plans are waiting for your approval' })).toBeInTheDocument()
    expect(screen.getByTestId('plan-link')).toHaveAttribute('href', '/project/2/plan')
    expect(screen.getByTestId('needs-strip')).toHaveTextContent('1 needs you · plan approval')
  })

  it('a harness without `answer` gets no buttons and is told where to answer', async () => {
    const relay = new MockRelay({ seed: true, stepMs: 150 })
    // The questions event alone, as from a harness that lists questions but takes no answers.
    relay.chat({ type: 'questions', items: [{ question_id: 'tq_1', kind: 'ticket_question', answerable: true, task_id: 1, title: 'T',
      text: 'Which one?', options: [{ label: 'A', consequence: null }], recommended: null, asked_at_ms: null }] })
    render(
      <AuthContext.Provider value={{ me, loading: false, error: null, isAdmin: false }}>
        <RemoteProvider deps={{ transport: mockTransport(relay), crypto: mockCrypto(), mock: false }}>
          <MemoryRouter initialEntries={[`/sessions/${MOCK_SESSION_ID}`]}>
            <Routes><Route path="/sessions/:sessionId" element={<Session />} /></Routes>
          </MemoryRouter>
        </RemoteProvider>
      </AuthContext.Provider>,
    )
    const card = (await screen.findByRole('heading', { name: 'Which one?' })).closest('section')!
    expect(within(card).getByTestId('answer-elsewhere')).toHaveTextContent('/questions')
    expect(within(card).queryByRole('button')).toBeNull()
  })
})
