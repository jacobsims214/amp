// Agent tokens page (AMP #6265, protocol 8.4.5): create shows the aat_ secret exactly once,
// revoke takes the token out of the live list, and each API refusal reads as a sentence.
import { render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { http, HttpResponse } from 'msw'
import { setupServer } from 'msw/node'
import { MemoryRouter } from 'react-router-dom'
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it } from 'vitest'
import { AgentTokens } from './AgentTokens'
import type { AgentToken } from '../api/client'

const DAY = 86_400_000
const tok = (over: Partial<AgentToken>): AgentToken => ({
  id: 1, name: 'homelab container', prefix: 'aat_Xk3p9Q', scope: 'agent',
  created_at_ms: Date.now() - DAY, expires_at_ms: Date.now() + 89 * DAY, last_used_at_ms: null, revoked_at_ms: null,
  live_sessions: 0, harnesses: [], ...over,
})

let store: AgentToken[] = []
let posted: unknown = null
const server = setupServer(
  http.get('*/api/agent-tokens', () => HttpResponse.json({ tokens: store })),
  http.post('*/api/agent-tokens', async ({ request }) => {
    posted = await request.json()
    const b = posted as { name: string; expires_in_days: number }
    const t = tok({ id: 99, name: b.name, prefix: 'aat_NEWNEW', expires_at_ms: b.expires_in_days ? Date.now() + b.expires_in_days * DAY : null })
    store = [t, ...store]
    return HttpResponse.json({ token: t, secret: 'aat_SECRETsecretSECRETsecret0123456789abcdef' }, { status: 201 })
  }),
  http.delete('*/api/agent-tokens/:id', ({ params }) => {
    const id = Number(params.id)
    store = store.map(t => t.id === id ? { ...t, revoked_at_ms: Date.now(), live_sessions: 0 } : t)
    return HttpResponse.json({ token_id: id, revoked: true, sessions_ended: 1 })
  }),
)
beforeAll(() => server.listen({ onUnhandledFrame: 'error' }))
beforeEach(() => { store = []; posted = null })
afterEach(() => server.resetHandlers())
afterAll(() => server.close())

const open = () => render(<MemoryRouter><AgentTokens /></MemoryRouter>)

describe('Agent tokens', () => {
  it('creates a token, shows its secret and env var once, then never again', async () => {
    const user = userEvent.setup()
    open()
    expect(await screen.findByText('No live tokens')).toBeInTheDocument()
    await user.type(screen.getByLabelText(/Name · where it will run/), 'build box')
    expect(screen.getByLabelText(/Expires in \(days\)/)).toHaveValue(90)
    await user.click(screen.getByRole('button', { name: /Create token/ }))

    expect(await screen.findByText('New agent token: build box')).toBeInTheDocument()
    expect(posted).toEqual({ name: 'build box', expires_in_days: 90 })
    expect(screen.getByText('aat_SECRETsecretSECRETsecret0123456789abcdef')).toBeInTheDocument()
    expect(screen.getByText('AMP_AGENT_TOKEN=aat_SECRETsecretSECRETsecret0123456789abcdef')).toBeInTheDocument()
    const table = await screen.findByRole('table', { name: 'Live agent tokens' })
    expect(within(table).getByText('build box')).toBeInTheDocument()

    await user.click(screen.getByRole('button', { name: "I've copied it" }))
    expect(screen.queryByText(/aat_SECRETsecret/)).toBeNull()
    // A reload lists it by prefix only.
    await user.click(screen.getByRole('button', { name: 'Refresh' }))
    await waitFor(() => expect(within(screen.getByRole('table', { name: 'Live agent tokens' })).getByText('aat_NEWNEW…')).toBeInTheDocument())
    expect(document.body.textContent).not.toContain('aat_SECRET')
  })

  it('warns clearly when 0 days means it never expires, and sends 0', async () => {
    const user = userEvent.setup()
    open()
    await screen.findByText('No live tokens')
    const days = screen.getByLabelText(/Expires in \(days\)/)
    await user.clear(days); await user.type(days, '0')
    expect(screen.getByText(/This token will never expire/)).toBeInTheDocument()
    await user.clear(days); await user.type(days, '400')
    expect(screen.getByText(/whole number of days from 0 to 365/)).toBeInTheDocument()
    await user.type(screen.getByLabelText(/Name · where it will run/), 'forever box')
    expect(screen.getByRole('button', { name: /Create token/ })).toBeDisabled()
    await user.clear(days); await user.type(days, '0')
    await user.click(screen.getByRole('button', { name: /Create token/ }))
    await screen.findByText('New agent token: forever box')
    expect(posted).toEqual({ name: 'forever box', expires_in_days: 0 })
  })

  it('revokes after a confirm, says sessions ended, and removes it from the live list', async () => {
    store = [tok({ id: 5, name: 'nas daemon', live_sessions: 1, harnesses: [{ harness_id: 'h1', harness_fp_display: '29CA-E6B5', host: 'nas', label: 'homelab' }] })]
    const user = userEvent.setup()
    open()
    const table = await screen.findByRole('table', { name: 'Live agent tokens' })
    expect(within(table).getByText('nas daemon')).toBeInTheDocument()
    expect(within(table).getByText('1 live session')).toBeInTheDocument()
    await user.click(within(table).getByRole('button', { name: 'Revoke' }))
    await user.click(screen.getByRole('button', { name: 'Revoke and end 1 session' }))

    expect(await screen.findByText(/Revoked "nas daemon". Ended 1 live remote session/)).toBeInTheDocument()
    await waitFor(() => expect(screen.queryByRole('table', { name: 'Live agent tokens' })).toBeNull())
    expect(screen.getByText('No live tokens')).toBeInTheDocument()
    expect(within(screen.getByRole('table', { name: 'Revoked or expired agent tokens' })).getByText('nas daemon')).toBeInTheDocument()
  })

  it.each([
    ['token_limit', 409, /20 live agent tokens, the most AMP allows/],
    ['audit_unavailable', 503, /couldn't record this in the audit log/],
    ['not_ui_channel', 403, /only be managed here in the AMP web app/],
  ])('a %s refusal on create reads as a sentence', async (code, status, text) => {
    server.use(http.post('*/api/agent-tokens', () => HttpResponse.json({ error: code, code }, { status })))
    const user = userEvent.setup()
    open()
    await screen.findByText('No live tokens')
    await user.type(screen.getByLabelText(/Name · where it will run/), 'x')
    await user.click(screen.getByRole('button', { name: /Create token/ }))
    expect(await screen.findByText(text)).toBeInTheDocument()
    expect(screen.queryByText(/New agent token/)).toBeNull()
  })

  it('a not_ui_channel refusal on the list explains instead of showing the code', async () => {
    server.use(http.get('*/api/agent-tokens', () => HttpResponse.json({ error: 'not_ui_channel', code: 'not_ui_channel' }, { status: 403 })))
    open()
    expect(await screen.findByText(/only be managed here in the AMP web app/)).toBeInTheDocument()
  })
})

describe('Agent tokens at phone width (AMP #6359)', () => {
  // jsdom has no layout, so this pins the classes that keep a wide table from widening
  // the page: the page grid's one column is minmax(0,1fr) (a plain `grid` track is
  // `auto`, so a Panel took its table's min-content width and <main> scrolled
  // sideways at 390px), and each table scrolls inside its own overflow-x-auto box.
  it('keeps the page grid to the screen and scrolls each table in its own box', async () => {
    store = [tok({ id: 1 }), tok({ id: 2, name: 'old box', revoked_at_ms: Date.now() - DAY })]
    open()
    const live = await screen.findByRole('table', { name: 'Live agent tokens' })
    const ended = screen.getByRole('table', { name: 'Revoked or expired agent tokens' })
    for (const table of [live, ended]) expect(table.parentElement).toHaveClass('overflow-x-auto')
    expect(screen.getByTestId('agent-tokens-body')).toHaveClass('grid', 'grid-cols-[minmax(0,1fr)]')
    expect(screen.getByTestId('agent-tokens-body')).toContainElement(live)
  })
})
