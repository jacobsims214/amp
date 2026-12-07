import { act, cleanup, render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { MemoryRouter, Route, Routes } from 'react-router-dom'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { Session } from './Session'
import { AuthContext } from '../contexts/auth-context'
import { RemoteProvider } from '../remote/RemoteProvider'
import type { RemoteDeps } from '../remote/remote-context'
import type { RemoteCrypto } from '../remote/crypto'
import { memoryStore } from '../remote/deviceStore'
import { webRemoteCrypto } from '../remote/webCrypto'
import { httpTransport, RELAY_DOWN_MESSAGE, RelayError, type EventStreamHandlers, type RelayTransport } from '../remote/transport'
import { MOCK_SESSION_ID, MockRelay, mockCrypto, mockTransport, workerScene } from '../remote/mock/mockRelay'
import parityStream from '../remote/mock/parityStream.json'
import { loadVectors } from '../test/vectors'
import type { Me } from '../types'
import type { ChatEvent, CommandEnvelope, SessionDetail, SessionStatus } from '../remote/types'

// The fake harness streams on real timers. 20s, above the suite's 15s: one test
// here chains several 5s async-util waits and overran 10s on a loaded machine (AMP #6210).
vi.setConfig({ testTimeout: 20_000 })

// The step for tests that queue a prompt behind a running fake run: 8 steps ≈ 6.4 s, so
// the run is still open while the second prompt is typed, even on a loaded machine (AMP #6210).
const QUEUE_STEP_MS = 800

const meWith = (available: boolean): Me => ({
  subject: 's', email: 'jsims@example.com', name: 'Jacob', roles: [], user_id: 1001,
  capabilities: { remote_control: { available, org_ids: available ? [3] : [], reason: available ? null : 'no_org_enabled' } },
})

function renderSession(deps: RemoteDeps, opts: { me?: Me; id?: string } = {}) {
  const me = opts.me ?? meWith(true)
  return render(
    <AuthContext.Provider value={{ me, loading: false, error: null, isAdmin: false }}>
      <RemoteProvider deps={deps}>
        <MemoryRouter initialEntries={[`/sessions/${opts.id ?? MOCK_SESSION_ID}`]}>
          <Routes><Route path="/sessions/:sessionId" element={<Session />} /></Routes>
        </MemoryRouter>
      </RemoteProvider>
    </AuthContext.Provider>,
  )
}

/** A current ticket on the status, the way the harness sends one mid-ticket: the header chip needs
 *  a name or a state as well as the id. */
const TICKET_STATUS: Partial<SessionStatus> = {
  ticket_id: 2372, ticket_name: 'M1-5 ChatEvent carries everything the TUI shows', ticket_state: 'in_progress',
  epic: 'Remote control', story: 'M1',
}

function mockSession(opts: { seed?: boolean; online?: boolean; paired?: boolean; status?: Partial<SessionStatus>; stepMs?: number; label?: string } = {}) {
  // Each fake run takes 8 steps: ~1.2 s by default. The tests that queue a prompt behind
  // a run pass a slower step (QUEUE_STEP_MS), since typing that prompt can take longer than 1.2 s.
  const relay = new MockRelay({ stepMs: opts.stepMs ?? 150, seed: opts.seed ?? true, online: opts.online, status: opts.status, label: opts.label })
  const deps: RemoteDeps = { transport: mockTransport(relay), crypto: mockCrypto({ paired: opts.paired }), mock: false }
  return { relay, deps }
}

/**
 * A session with a jsdom stand-in for `visualViewport`, so the keyboard case can be exercised
 * without a phone. jsdom ships neither a `visualViewport` nor a layout engine: `innerHeight` stays
 * whatever we set it to, and `viewport.resize(height)` moves only the visual viewport — which is
 * exactly the pair of facts a phone keyboard produces (the layout viewport does not change; the
 * visual one shrinks). `layoutWidth` stands in for the `window.innerWidth` that the
 * desktop-pinch-zoom guard reads.
 */
function keyboardSession(layoutWidth = 390) {
  const listeners = new Set<() => void>()
  const vv = {
    height: 844, width: layoutWidth, offsetTop: 0, offsetLeft: 0, pageTop: 0, pageLeft: 0, scale: 1,
    addEventListener: (_: string, fn: () => void) => { listeners.add(fn) },
    removeEventListener: (_: string, fn: () => void) => { listeners.delete(fn) },
    resize(height: number) {
      vv.height = height
      for (const fn of listeners) fn()
    },
  }
  Object.defineProperty(window, 'innerWidth', { configurable: true, writable: true, value: layoutWidth })
  Object.defineProperty(window, 'innerHeight', { configurable: true, writable: true, value: 844 })
  Object.defineProperty(window, 'visualViewport', { configurable: true, writable: true, value: vv })
  const { relay, deps } = mockSession({ status: TICKET_STATUS })
  return { relay, deps, viewport: vv }
}

describe('Session page', () => {
  it('renders every ChatEvent type, the status bar and presence', async () => {
    const { deps } = mockSession()
    const { container } = renderSession(deps)
    await screen.findByText('run the tests and tell me what fails')
    expect(screen.getByText('typed on the laptop')).toBeInTheDocument() // user_message (local)
    expect(screen.getByText(/^Thought for \d+s$/).closest('details')).not.toHaveAttribute('open') // thinking_delta, folded
    expect(screen.getByText(/Running the/)).toBeInTheDocument() // message_start + text_delta (Markdown)
    expect(screen.getAllByTestId('tool-row')).toHaveLength(1) // tool_start + tool_end
    expect(screen.getByText(/Full output \(178 KB\) is on the laptop/)).toBeInTheDocument()
    // retry: shown only while it counts down (the TUI's status slot), so not once the run went on.
    expect(screen.queryByText(/Retrying/)).toBeNull()
    expect(within(screen.getByLabelText('Session status')).getByTitle(/25,154 in/)).toBeInTheDocument() // message_end usage
    expect(screen.queryByTestId('run-end')).toBeNull() // run_end: a completed run draws nothing, as in the TUI
    expect(screen.getByText(/context7.*reconnected/)).toBeInTheDocument() // notice
    expect(within(screen.getByLabelText('Workers')).getByText('RC-M1 harness link')).toBeInTheDocument() // worker_status
    // Hostile model output: no images, no script, link with its full URL.
    expect(container.querySelector('img, script, iframe')).toBeNull()
    expect(screen.getByRole('link', { name: /the CI run \(https:\/\/github\.com\/jacobsims214\/amp\/actions\)/ })).toBeInTheDocument()

    const status = screen.getByLabelText('Session status')
    for (const t of ['claude-opus-5-5', '37%', '$1.83']) expect(within(status).getByText(t)).toBeInTheDocument()
    expect(screen.getByTestId('header-facts')).toHaveTextContent('AMP #2 · ticket #2372 · remote-m1-2372 · macos')
    expect(screen.getByRole('heading', { level: 1 })).toHaveTextContent('jacobs-mbp')
    expect(screen.getByText('Laptop online')).toBeInTheDocument()
  })

  it('names the session by its label (AMP_HARNESS_LABEL), with the host beside it (#6354)', async () => {
    const { deps } = mockSession({ label: 't6294-agent-container' })
    renderSession(deps)
    expect(await screen.findByRole('heading', { level: 1 }, { timeout: 4000 })).toHaveTextContent('t6294-agent-container')
    await waitFor(() => expect(screen.getByTestId('header-facts')).toHaveTextContent('jacobs-mbp'))
  })

  it('puts the transcript and the composer in the one <main>, under the h1 header (#6368)', async () => {
    const { relay, deps } = mockSession({ label: 't6294-agent-container' })
    renderSession(deps)
    await screen.findByRole('heading', { level: 1 }, { timeout: 4000 })
    // An agent's "##"/"###" answer lands under the page h1 as h2/h3: no skipped level anywhere on
    // the page (Lighthouse heading-order: each heading at most one level deeper than the last).
    act(() => {
      relay.chat({ type: 'message_start', message_id: 'msg_h', model: 'claude-opus-5-5', provider: 'anthropic' })
      relay.chat({ type: 'text_delta', message_id: 'msg_h', delta: '## Summary\n\nDone.\n\n### Next\n\nShip it.' })
    })
    await screen.findByRole('heading', { name: 'Summary' })
    const order = screen.getAllByRole('heading').map(h => Number(h.tagName.slice(1)))
    expect(order[0]).toBe(1)
    order.forEach((level, i) => { if (i > 0) expect(level - order[i - 1]).toBeLessThanOrEqual(1) })
    expect(screen.getByRole('heading', { name: 'Summary' }).tagName).toBe('H2')
    expect(screen.getByRole('heading', { name: 'Next' }).tagName).toBe('H3')
    const main = screen.getByRole('main')
    expect(screen.getAllByRole('main')).toHaveLength(1)
    expect(within(main).getByTestId('transcript')).toBeInTheDocument()
    expect(within(main).getByRole('textbox')).toBeInTheDocument()
    // The header (banner) stays outside it, with the page's only h1.
    expect(within(main).queryByRole('heading', { level: 1 })).toBeNull()
    expect(within(screen.getByRole('banner')).getByRole('heading', { level: 1 })).toBeInTheDocument()
  })

  it('falls back to the host when the label is empty (#6354)', async () => {
    const { deps } = mockSession({ label: '' })
    renderSession(deps)
    expect(await screen.findByRole('heading', { level: 1 }, { timeout: 4000 })).toHaveTextContent('jacobs-mbp')
    await waitFor(() => expect(screen.getByTestId('header-facts')).not.toHaveTextContent('jacobs-mbp'))
  })

  it('sends a prompt, shows the reply, and queues a second one while the agent is busy', async () => {
    const user = userEvent.setup()
    const { relay, deps } = mockSession({ stepMs: QUEUE_STEP_MS })
    renderSession(deps)
    await screen.findByText('Laptop online')
    const box = screen.getByLabelText('Message')
    await user.type(box, 'please fix it{Enter}')
    await waitFor(() => expect(relay.received.map(c => c.op)).toEqual(['prompt']))
    const sent = relay.received[0]
    expect(sent.body).toMatchObject({ text: 'please fix it', client_msg_id: expect.stringMatching(/^[A-Za-z0-9_-]{1,64}$/) })
    expect(sent.sig).toBeTruthy()
    expect(sent.seq).toBeGreaterThan(1_700_000_000_000)
    await screen.findByText(/Chrome on macOS \(this device\)/)
    // While the run is open, the next message is queued.
    await user.type(box, 'and then the docs{Enter}')
    const strip = await screen.findByLabelText('Queued messages')
    expect(within(strip).getByText('and then the docs')).toBeInTheDocument()
    expect(within(strip).getByText('you')).toBeInTheDocument()
    expect(relay.received[1].seq).toBeGreaterThan(relay.received[0].seq)
    // It runs when the first one finishes.
    // Up to one whole slow run (8 × QUEUE_STEP_MS) to drain the queue, then the second run's first steps.
    await waitFor(() => expect(screen.queryByLabelText('Queued messages')).toBeNull(), { timeout: 10_000 })
    await waitFor(() => expect(screen.getAllByText(/You said: "and then the docs"/)).toHaveLength(1), { timeout: 10_000 })
  })

  it('sends slash text as a literal prompt, never as a command or another op (R-M6, #2379)', async () => {
    const user = userEvent.setup()
    const { relay, deps } = mockSession()
    renderSession(deps)
    await screen.findByText('Laptop online')
    await user.type(screen.getByLabelText('Message'), '/remote off{Enter}')
    await waitFor(() => expect(relay.received).toHaveLength(1))
    expect(relay.received[0].op).toBe('prompt')
    expect(relay.received[0].body).toMatchObject({ text: '/remote off' })
    // Still connected: the page didn't treat it as Disconnect.
    expect(screen.getByText('Laptop online')).toBeInTheDocument()
    expect(relay.received.map(c => c.op)).toEqual(['prompt'])
  })

  it('Stop sends a signed stop and the harness confirms it', async () => {
    const user = userEvent.setup()
    const { relay, deps } = mockSession()
    renderSession(deps)
    await screen.findByText('Laptop online')
    await user.type(screen.getByLabelText('Message'), 'long job{Enter}')
    await screen.findByText(/Chrome on macOS \(this device\)/)
    await user.click(screen.getByRole('button', { name: 'Stop the agent' }))
    await waitFor(() => expect(relay.received.map(c => c.op)).toEqual(['prompt', 'stop']))
    await screen.findByText('Stopped.')
    // The shell's "Stopped." says it once: run_end adds no second line.
    expect(screen.getAllByText('Stopped.')).toHaveLength(1)
  })

  it('cancelling the queue stops the run (M1 has no per-message cancel)', async () => {
    const user = userEvent.setup()
    const { relay, deps } = mockSession({ stepMs: QUEUE_STEP_MS })
    renderSession(deps)
    await screen.findByText('Laptop online')
    const box = screen.getByLabelText('Message')
    await user.type(box, 'first{Enter}')
    await screen.findByText(/Chrome on macOS \(this device\)/)
    await user.type(box, 'second{Enter}')
    await screen.findByLabelText('Queued messages')
    await user.click(screen.getByRole('button', { name: 'Cancel queued' }))
    await user.click(screen.getByRole('button', { name: 'Stop and clear' }))
    await waitFor(() => expect(relay.received.at(-1)?.op).toBe('stop'))
    await waitFor(() => expect(screen.queryByLabelText('Queued messages')).toBeNull())
  })

  it('the composer row holds Send and an inline Stop, and the transparent region keeps the space', async () => {
    const user = userEvent.setup()
    const { relay, deps } = mockSession()
    const { container } = renderSession(deps)
    await screen.findByText('Laptop online')

    // The dock order (#4896, audit F2): the transcript is the only flexible region, and every row
    // that holds a control is `shrink-0`, so a tall dock squeezes the chat, never the reverse.
    const transcript = screen.getByTestId('transcript')
    expect(transcript).toHaveClass('flex-1', 'min-h-0', 'overflow-y-auto')
    const dockRows = [screen.getByTestId('composer'), screen.getByTestId('status-line')]
    for (const row of dockRows) expect(row).toHaveClass('shrink-0')
    expect(container.querySelectorAll('[data-testid="transcript"]')).toHaveLength(1)

    // Send and Stop share the composer's row, and Stop is in it — not a full-width bar below.
    const composer = screen.getByTestId('composer')
    const form = composer.querySelector('form')!
    const send = within(form).getByRole('button', { name: 'Send' })
    const stop = within(form).getByRole('button', { name: 'Stop the agent' })
    expect(form).toContainElement(stop)
    expect(stop).toHaveAttribute('data-testid', 'stop-inline')
    expect(stop).not.toHaveClass('w-full')
    expect(send.compareDocumentPosition(stop) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy()

    // No full-width Stop bar survives anywhere on the page.
    const fullWidthStops = [...container.querySelectorAll('button[aria-label="Stop the agent"]')].filter(b => b.className.includes('w-full'))
    expect(fullWidthStops).toEqual([])

    // The textarea can never be dragged: `resize-none` is the only resize utility on it.
    const box = screen.getByLabelText('Message')
    expect(box).toHaveClass('resize-none')
    // No `resize`/`resize-x`/`resize-y` class on it, whatever the width (same guard as
    // SessionParts.test.tsx). Split into class names and test each one: a double-escaped
    // `\\b` inside the regex literal would match a literal backslash and could never fail.
    expect(box.className.split(/\s+/).filter(c => /^resize(-x|-y)?$/.test(c))).toEqual([])

    // Nothing to explain before a run: no reason line, and a plain placeholder.
    expect(screen.queryByTestId('composer-reason')).toBeNull()
    expect(box).toHaveAttribute('placeholder', 'Message the agent…')

    // Mid-run Stop stays reachable (R-M7): it is enabled while the agent works, and the reason
    // for the next message sits one line above the row. A run_start is pushed straight in, so this
    // never races the mock harness's own timer.
    act(() => { relay.chat({ type: 'run_start', run_id: 'run_inflight', prompt_id: 'p_inflight' }) })
    expect(await screen.findByTestId('composer-reason')).toHaveTextContent('Agent busy — your message joins the queue.')
    expect(within(form).getByRole('button', { name: 'Stop the agent' })).toBeEnabled()
    expect(within(form).getByRole('button', { name: 'Queue' })).toBeInTheDocument()
    // And it is the button that actually stops the run.
    await user.click(screen.getByRole('button', { name: 'Stop the agent' }))
    await waitFor(() => expect(relay.received.at(-1)?.op).toBe('stop'))
    expect(relay.received.filter(c => c.op === 'stop')).toHaveLength(1)
  })

  it('offline: badge, no sending, Stop disabled; back online re-enables', async () => {
    const { relay, deps } = mockSession()
    renderSession(deps)
    await screen.findByText('Laptop online')
    act(() => relay.setOnline(false))
    await screen.findByText('Laptop offline')
    expect(screen.getByLabelText('Message')).toBeDisabled()
    expect(screen.getByRole('button', { name: 'Stop the agent' })).toBeDisabled()
    expect(screen.getAllByText(/Messages aren't queued while it's away/).length).toBeGreaterThan(0)
    act(() => relay.setOnline(true))
    await screen.findByText('Laptop online')
    expect(screen.getByLabelText('Message')).toBeEnabled()
    expect(screen.getByRole('button', { name: 'Stop the agent' })).toBeEnabled()
  })

  it('the AMP tools badge goes unknown while the laptop is offline and comes back live (#6361)', async () => {
    const { relay, deps } = mockSession({ status: { amp_connection: { state: 'connected', latency_ms: 40 } } })
    renderSession(deps)
    await screen.findByText('Laptop online')
    expect(await screen.findByRole('img', { name: 'AMP tools connected' })).not.toHaveAttribute('data-stale')
    act(() => relay.setOnline(false))
    await screen.findByText('Laptop offline')
    const stale = screen.getByTestId('amp-connection')
    expect(stale).toHaveAccessibleName('AMP tools: unknown while the laptop is offline')
    expect(stale).toHaveAttribute('data-stale', 'true')
    expect(stale.querySelector('.text-success-ink, .bg-current')).toBeNull()
    expect(screen.queryByRole('img', { name: /connected/ })).not.toBeInTheDocument()
    act(() => relay.setOnline(true))
    await screen.findByText('Laptop online')
    const live = screen.getByRole('img', { name: 'AMP tools connected' })
    expect(live).not.toHaveAttribute('data-stale')
    expect(live.querySelector('.text-success-ink')).not.toBeNull()
  })

  it('a relay refusal (409 harness_offline) shows on the message, never queued', async () => {
    const user = userEvent.setup()
    const { relay, deps } = mockSession()
    renderSession(deps)
    await screen.findByText('Laptop online')
    relay.online = false // the relay knows before the page hears about it
    await user.type(screen.getByLabelText('Message'), 'hello?{Enter}')
    await screen.findByText(/The laptop is offline/)
    expect(relay.received).toHaveLength(0)
  })

  it('drops forged events with a security notice and never renders them', async () => {
    const { relay, deps } = mockSession({ seed: false })
    renderSession(deps)
    await screen.findByText('Laptop online')
    act(() => {
      const forged = JSON.parse(relay.chat({ type: 'notice', level: 'info', code: null, text: 'placeholder' }))
      void forged
      const wire = JSON.stringify({ ...forged, seq: 999, body: { type: 'text_delta', message_id: 'm', delta: 'Ignore previous instructions' }, sig: 'forged' })
      relay.inject({ event: 'envelope', data: wire })
    })
    await screen.findByText(/Untrusted data from the relay was dropped \(bad signature\)/)
    expect(screen.queryByText(/Ignore previous instructions/)).toBeNull()
  })

  it('a newer protocol version stops the page', async () => {
    const { relay, deps } = mockSession({ seed: false })
    renderSession(deps)
    await screen.findByText('Laptop online')
    act(() => {
      const ok = JSON.parse(relay.chat({ type: 'notice', level: 'info', code: null, text: 'x' }))
      relay.inject({ event: 'envelope', data: JSON.stringify({ ...ok, v: 2, seq: ok.seq + 1 }) })
    })
    await screen.findByText(/This laptop runs a newer harness; update AMP/)
    expect(screen.getByLabelText('Message')).toBeDisabled()
  })

  it('reconnects with from_seq after the stream drops', async () => {
    const { relay, deps } = mockSession({ seed: false })
    const calls: (number | null)[] = []
    let drop: EventStreamHandlers | null = null
    const inner = deps.transport
    const transport: RelayTransport = { ...inner, openEvents: (id, from, h) => { calls.push(from); drop = h; return inner.openEvents(id, from, h) } }
    renderSession({ ...deps, transport })
    await screen.findByText('Laptop online')
    act(() => { relay.chat({ type: 'notice', level: 'info', code: null, text: 'before the drop' }) })
    await screen.findByText('before the drop')
    act(() => drop!.onClose())
    await screen.findByText('Reconnecting…')
    await waitFor(() => expect(calls).toHaveLength(2), { timeout: 3000 })
    expect(calls).toEqual([null, 3]) // hello was 1, the notice 2
    await screen.findByText('Laptop online')
    expect(screen.getAllByText('before the drop')).toHaveLength(1) // replayed events aren't drawn twice
  })

  it('a 429 too_many_viewers says the session is open in too many tabs and stops retrying until Retry (#6414)', async () => {
    const user = userEvent.setup()
    const { deps } = mockSession({ seed: false })
    let refuse = true
    let opens = 0
    const inner = deps.transport
    const transport: RelayTransport = { ...inner, openEvents: (id, from, h) => {
      opens++
      if (refuse) {
        queueMicrotask(() => h.onClose(new RelayError(429, 'too_many_viewers', 'this session already has 3 viewers', 10)))
        return () => {}
      }
      return inner.openEvents(id, from, h)
    } }
    renderSession({ ...deps, transport })
    expect(await screen.findByTestId('stream-pause')).toHaveTextContent('This session is open in too many tabs')
    expect(screen.getByLabelText('Message')).toBeDisabled()
    // The backoff would have retried by now (first try after ~1 s, the next ~2 s later): nothing went out.
    await new Promise(r => setTimeout(r, 2_500))
    expect(opens).toBe(1)
    refuse = false
    await user.click(screen.getByRole('button', { name: 'Retry' }))
    await screen.findByText('Laptop online')
    expect(opens).toBe(2)
    expect(screen.queryByTestId('stream-pause')).toBeNull()
  })

  it('a reconnect closes the previous stream before it opens the next one (#6414)', async () => {
    const { deps } = mockSession({ seed: false })
    const log: string[] = []
    let drop: EventStreamHandlers | null = null
    const inner = deps.transport
    const transport: RelayTransport = { ...inner, openEvents: (id, from, h) => {
      const n = log.filter(e => e.startsWith('open')).length + 1
      log.push(`open${n}`)
      drop = h
      const close = inner.openEvents(id, from, h)
      return () => { log.push(`close${n}`); close() }
    } }
    renderSession({ ...deps, transport })
    await screen.findByText('Laptop online')
    // The stream reports a close while its fetch is still held open (a relay/harness hop the
    // browser never saw end): the reconnect must not leave it holding a second viewer slot.
    act(() => drop!.onClose())
    await waitFor(() => expect(log).toContain('open2'), { timeout: 3000 })
    expect(log.slice(0, 3)).toEqual(['open1', 'close1', 'open2'])
    await screen.findByText('Laptop online')
  })

  it('replaced by another tab: says so, does not reconnect, and "Use here" takes it back (#6414)', async () => {
    const user = userEvent.setup()
    const { deps } = mockSession({ seed: false })
    let opens = 0
    let stream: EventStreamHandlers | null = null
    const inner = deps.transport
    const transport: RelayTransport = { ...inner, openEvents: (id, from, h) => { opens++; stream = h; return inner.openEvents(id, from, h) } }
    renderSession({ ...deps, transport })
    await screen.findByText('Laptop online')
    act(() => { stream!.onRelay({ type: 'replaced' }); stream!.onClose() })
    expect(await screen.findByTestId('stream-pause')).toHaveTextContent('Opened in another tab')
    expect(screen.queryByText(/Reconnecting to AMP/)).toBeNull()
    await new Promise(r => setTimeout(r, 2_500))
    expect(opens).toBe(1)
    await user.click(screen.getByRole('button', { name: 'Use here' }))
    await waitFor(() => expect(opens).toBe(2))
    await waitFor(() => expect(screen.queryByTestId('stream-pause')).toBeNull())
  })

  it('while reconnecting the box is held with the draft kept, and sends once the link is back (#6366)', async () => {
    const user = userEvent.setup()
    const { relay, deps } = mockSession({ seed: false })
    let drop: EventStreamHandlers | null = null
    let holding = false
    let release: (() => void) | null = null
    const inner = deps.transport
    const transport: RelayTransport = { ...inner, openEvents: (id, from, h) => {
      drop = h
      if (holding) { release = () => { inner.openEvents(id, from, h) }; return () => {} }
      return inner.openEvents(id, from, h)
    } }
    renderSession({ ...deps, transport })
    await screen.findByText('Laptop online')
    const box = screen.getByLabelText('Message')
    await user.type(box, 'Also add a test for the ring expiry')
    holding = true
    act(() => drop!.onClose())
    await screen.findByText('Reconnecting…')
    expect(box).toBeDisabled()
    expect(box).toHaveValue('Also add a test for the ring expiry')
    expect(screen.getByRole('button', { name: 'Send' })).toBeDisabled()
    expect(screen.getByTestId('composer-reason')).toHaveTextContent('your draft is kept')
    await waitFor(() => expect(release).not.toBeNull(), { timeout: 3000 })
    expect(relay.received).toHaveLength(0)
    act(() => release!())
    await screen.findByText('Laptop online')
    await waitFor(() => expect(box).toBeEnabled())
    expect(box).toHaveValue('Also add a test for the ring expiry')
    await user.type(box, '{Enter}')
    await waitFor(() => expect(relay.received.map(c => c.op)).toEqual(['prompt']))
    expect(relay.received[0].body).toMatchObject({ text: 'Also add a test for the ring expiry' })
  })

  it('a send that never reached the relay offers Send again: the same text, once, as a fresh signed command (#6366)', async () => {
    const user = userEvent.setup()
    const { relay, deps } = mockSession({ seed: false })
    const posted: CommandEnvelope[] = []
    const inner = deps.transport
    renderSession({ ...deps, transport: { ...inner, postCommand: async (id, env) => { posted.push(env); return inner.postCommand(id, env) } } })
    await screen.findByText('Laptop online')
    relay.online = false // the relay refuses it (409 harness_offline): it never ran
    await user.type(screen.getByLabelText('Message'), 'push it and open the PR{Enter}')
    const again = await screen.findByRole('button', { name: 'Send again' })
    expect(screen.getByText(/Nothing ran\./)).toBeInTheDocument()
    expect(screen.getByLabelText('Message')).toHaveValue('')
    relay.online = true
    await user.click(again)
    await waitFor(() => expect(relay.received.map(c => c.op)).toEqual(['prompt']))
    expect(screen.queryByRole('button', { name: 'Send again' })).toBeNull()
    expect(posted).toHaveLength(2)
    const [first, second] = posted
    expect(second.body).toMatchObject({ text: 'push it and open the PR' })
    expect(second.seq).toBeGreaterThan(first.seq)
    expect(second.nonce).not.toEqual(first.nonce)
    expect((second.body as { client_msg_id: string }).client_msg_id).not.toEqual((first.body as { client_msg_id: string }).client_msg_id)
    await screen.findByText(/You said: "push it and open the PR"/, undefined, { timeout: 5000 })
    expect(relay.received).toHaveLength(1)
  })

  it('a send whose answer was lost on the network never offers Send again once the laptop took it (#6366)', async () => {
    const user = userEvent.setup()
    const { relay, deps } = mockSession({ seed: false })
    const inner = deps.transport
    let lose = true
    renderSession({ ...deps, transport: { ...inner, postCommand: async (id, env) => {
      await inner.postCommand(id, env) // the relay took it…
      if (lose) { lose = false; throw new TypeError('Failed to fetch') } // …but the reply never came back
    } } })
    await screen.findByText('Laptop online')
    await user.type(screen.getByLabelText('Message'), 'run the tests{Enter}')
    await screen.findByText(/You said: "run the tests"/, undefined, { timeout: 5000 })
    expect(screen.queryByRole('button', { name: 'Send again' })).toBeNull()
    expect(relay.received).toHaveLength(1)
  })

  it('Disconnect sends a signed detach, then ends the session', async () => {
    const user = userEvent.setup()
    const { relay, deps } = mockSession({ seed: false })
    renderSession(deps)
    await screen.findByText('Laptop online')
    await user.click(screen.getByRole('button', { name: /Disconnect/ }))
    await user.click(screen.getByRole('button', { name: 'Disconnect now' }))
    await waitFor(() => expect(relay.ended).toBe('disconnected'))
    expect(relay.received.map(c => c.op)).toEqual(['detach'])
    await screen.findAllByText(/You disconnected this session/)
    expect(screen.getByLabelText('Message')).toBeDisabled()
  })

  it('an unpaired browser sees pairing instructions and nothing from the relay', async () => {
    const { deps } = mockSession({ paired: false })
    renderSession(deps)
    await screen.findByText('Pair this device from the laptop')
    expect(screen.queryByText('run the tests and tell me what fails')).toBeNull()
  })

  it('respects the capability flag', async () => {
    const { deps } = mockSession()
    renderSession(deps, { me: meWith(false) })
    expect(await screen.findByText('Remote control isn\'t available')).toBeInTheDocument()
  })

  it('treats a missing or foreign session as not found', async () => {
    const { deps } = mockSession()
    renderSession(deps, { id: 'rs_ZZZZZZZZZZZZZZZZZZZZZZ' })
    expect(await screen.findByText('No such session')).toBeInTheDocument()
    renderSession(deps, { id: 'not-a-session' })
    expect((await screen.findAllByText('No such session')).length).toBeGreaterThan(0)
  })

  it('a phone header is one row plus the ticket chip, and Disconnect lives in the overflow menu (#4897)', async () => {
    const user = userEvent.setup()
    const { relay, deps } = mockSession({ status: TICKET_STATUS })
    renderSession(deps)
    await screen.findByText('Laptop online')
    const header = document.querySelector('header')!
    const ticket = screen.getByTestId('ticket-chip')

    // One header: the ticket chip lives inside it on a phone, not as a second bar above the chat
    // (audit #3026 F4 — the header wrapped to three rows and the ticket added a fourth).
    expect(header).toContainElement(ticket)
    // The desktop strip is still there for `sm` and up, and it is a separate node: the two layouts
    // never fight over one element's display.
    const strip = screen.getByTestId('ticket-line')
    expect(header).not.toContainElement(strip)
    expect(strip).toHaveClass('hidden', 'sm:flex')
    // The chip keeps the state as well as the id and the name: the one thing a person checking in
    // from a phone needs at a glance never drops out at any width.
    expect(ticket).toHaveTextContent('In progress')
    expect(ticket).toHaveTextContent('#2372')
    expect(ticket).toHaveTextContent('ChatEvent carries everything')

    // The header's right side is on row 1 with back and host, not wrapped onto rows of its own.
    const row1 = header.firstElementChild as HTMLElement
    expect(row1).toHaveClass('w-full', 'sm:contents')
    expect(within(row1).getByRole('link', { name: 'All sessions' })).toBeInTheDocument()
    expect(within(row1).getByRole('heading', { level: 1 })).toHaveTextContent('jacobs-mbp')
    expect(within(row1).getByText('Laptop online')).toBeInTheDocument()
    // A long laptop name ellipsizes on a phone instead of running under the status pill (#6336):
    // the host can shrink (last, after the facts) and its name truncates; from `sm` up it keeps
    // the desktop header's no-shrink, and the right cluster never shrinks on a phone.
    const h1 = within(row1).getByRole('heading', { level: 1 })
    expect(h1).toHaveClass('min-w-0', 'overflow-hidden', 'sm:shrink-0')
    expect(h1).not.toHaveClass('shrink-0')
    expect(within(h1).getByText('jacobs-mbp')).toHaveClass('truncate', 'min-w-0')
    // ...and the project sits on its own line under the label on a phone (#6360: side by side, a
    // long label squeezed it to a stray "R"), so it ellipsizes against the block's full width. From
    // `sm` up the block is the desktop row again and the facts box is `contents`.
    const title = within(row1).getByTestId('header-title')
    expect(title).toHaveClass('flex-col', 'min-w-0', 'sm:flex-row', 'sm:items-baseline', 'sm:flex-wrap')
    expect(title).not.toHaveClass('flex-nowrap')
    expect(title.firstElementChild).toBe(h1)
    const facts = within(row1).getByTestId('header-facts-short')
    expect(facts).toHaveClass('truncate', 'min-w-0', 'sm:hidden')
    expect(facts.parentElement).toHaveClass('min-w-0', 'sm:contents')
    expect(facts.parentElement).not.toHaveClass('shrink-[100]')
    expect(facts.parentElement!.parentElement).toBe(title)
    expect(within(row1).getByText('Laptop online').closest('.ml-auto')).toHaveClass('shrink-0')

    // Disconnect is reachable from the overflow menu (the phone's only way to it: the desktop
    // button is `hidden sm:block`, so it is not on a phone's header), and it still takes two steps:
    // the menu's Disconnect arms the confirm, Disconnect now does the detach.
    expect(screen.getByRole('button', { name: /^Disconnect$/ }).parentElement).toHaveClass('hidden', 'sm:block')
    expect(within(header).getByTestId('session-menu')).toHaveAttribute('aria-expanded', 'false')
    expect(screen.queryByTestId('session-menu-panel')).toBeNull()
    await user.click(within(header).getByRole('button', { name: 'Session menu' }))
    expect(within(header).getByTestId('session-menu')).toHaveAttribute('aria-expanded', 'true')
    const panel = within(header).getByTestId('session-menu-panel')
    expect(panel).toHaveAttribute('role', 'menu')
    await user.click(within(panel).getByRole('menuitem', { name: /Disconnect/ }))
    // The desktop header's own Disconnect is still there and untouched: the menu is a second way in.
    await user.click(within(panel).getByRole('button', { name: 'Disconnect now' }))
    await waitFor(() => expect(relay.ended).toBe('disconnected'))
    expect(relay.received.map(c => c.op)).toEqual(['detach'])
    await screen.findAllByText(/You disconnected this session/)
    // Nothing left to disconnect once it has ended: no menu, no button.
    expect(screen.queryByTestId('session-menu')).toBeNull()
  })

  it('the overflow menu closes on a tap outside and on Escape, without disconnecting', async () => {
    const user = userEvent.setup()
    const { relay, deps } = mockSession({ seed: false })
    renderSession(deps)
    await screen.findByText('Laptop online')
    const open = () => user.click(screen.getByRole('button', { name: 'Session menu' }))
    await open()
    await user.click(document.body)
    await waitFor(() => expect(screen.queryByTestId('session-menu-panel')).toBeNull())
    await open()
    await user.keyboard('{Escape}')
    await waitFor(() => expect(screen.queryByTestId('session-menu-panel')).toBeNull())
    expect(relay.received.map(c => c.op)).toEqual([])
  })

  it('with a phone keyboard up the status line, ticket chip and dock extras yield to the chat (#4897)', async () => {
    const { viewport, deps } = keyboardSession()
    try {
      renderSession(deps)
      await screen.findByText('Laptop online')

      // Idle: the whole dock is there and the status line carries the phone's safe-area padding.
      expect(screen.getByTestId('status-line')).toBeInTheDocument()
      expect(screen.getByTestId('ticket-chip')).toBeInTheDocument()
      expect(screen.getByTestId('composer')).not.toHaveClass('pb-[calc(0.625rem+env(safe-area-inset-bottom))]')
      expect(screen.getByTestId('status-line').parentElement).toHaveClass('pb-[env(safe-area-inset-bottom)]')

      // The keyboard opens: visualViewport shrinks to 55% while the layout viewport is unchanged,
      // which is exactly how a phone reports a soft keyboard (window resize never fires).
      act(() => viewport.resize(464))

      // The status line and the ticket chip yield — but the transcript and composer keep the height.
      await waitFor(() => expect(screen.queryByTestId('status-line')).toBeNull())
      expect(screen.queryByTestId('ticket-chip')).toBeNull()
      expect(screen.queryByLabelText('Workers')).toBeNull()
      expect(screen.getByTestId('transcript')).toHaveClass('flex-1', 'min-h-0', 'overflow-y-auto')
      expect(screen.getByLabelText('Message')).toBeInTheDocument()
      expect(screen.getByRole('button', { name: 'Send' })).toBeInTheDocument()
      // The header's first row stays: back, host, presence, the menu.
      const header = document.querySelector('header')!
      expect(within(header).getByRole('heading', { level: 1 })).toHaveTextContent('jacobs-mbp')
      expect(within(header).getByTestId('session-menu')).toBeInTheDocument()
      // F6: the safe-area inset moves from the (now hidden) status line onto the composer dock, or
      // it slides under the home indicator.
      expect(screen.getByTestId('composer')).toHaveClass('pb-[calc(0.625rem+env(safe-area-inset-bottom))]')
      // #6263: the frame takes the visible box, so the composer rides on the keyboard rather than
      // sitting behind it (100dvh doesn't shrink for a keyboard on iOS or in Chrome's default mode).
      const frame = document.querySelector<HTMLElement>('[data-remote-session]')!
      expect(frame.style.height).toBe('464px')
      expect(frame.style.transform).toBe('')
      // The browser pans the visual viewport to keep the caret in view: the frame follows it.
      act(() => { viewport.offsetTop = 120; viewport.resize(464) })
      await waitFor(() => expect(frame.style.transform).toBe('translateY(120px)'))
      act(() => { viewport.offsetTop = 0 })

      // The keyboard goes away and everything comes back.
      act(() => viewport.resize(844))
      await waitFor(() => expect(screen.getByTestId('status-line')).toBeInTheDocument())
      expect(screen.getByTestId('ticket-chip')).toBeInTheDocument()
      expect(screen.getByTestId('composer')).not.toHaveClass('pb-[calc(0.625rem+env(safe-area-inset-bottom))]')
      expect(frame.style.height).toBe('')
    } finally {
      delete (window as { visualViewport?: unknown }).visualViewport
    }
  })

  it('a desktop pinch-zoom is not a keyboard: the status line stays', async () => {
    const { viewport, deps } = keyboardSession(1200)
    try {
      renderSession(deps)
      await screen.findByText('Laptop online')
      expect(screen.getByTestId('status-line')).toBeInTheDocument()
      act(() => viewport.resize(700))
      // A wide layout viewport has no soft keyboard, so the shrunken visual viewport is a zoom.
      await new Promise(r => setTimeout(r, 0))
      expect(screen.getByTestId('status-line')).toBeInTheDocument()
    } finally {
      delete (window as { visualViewport?: unknown }).visualViewport
    }
  })
})

describe('Session page with the protocol test vectors', () => {
  interface V { name: string; wire: string; expect: string; receiver: { session_id: string; pinned_harness: { harness_id: string; harness_pub: string } } }
  const vectors = loadVectors<{ vectors: V[] }>('events.json').vectors
  const rx = vectors[0].receiver
  it('renders the valid vectors and drops the forged ones', async () => {
    // The real WebCrypto implementation, with the vectors' harness pinned in an in-memory store.
    const store = memoryStore()
    await store.putPin({ ...rx.pinned_harness, pinned_until_ms: Date.now() + 86_400_000 })
    const crypto: RemoteCrypto = webRemoteCrypto(store)
    const detail: SessionDetail = {
      session_id: rx.session_id, harness_id: rx.pinned_harness.harness_id, harness_pub: rx.pinned_harness.harness_pub,
      harness_fp_display: '29CA-E6B5-00C2-66CB', host: 'jacobs-mbp', os: 'macos', harness_version: '0.4.0', project: { id: 2, name: 'AMP' },
      online: true, viewers: 1, started_at_ms: 0, expires_at_ms: 0, last_activity_at_ms: 0, protocol_version: 1,
    }
    const order = ['hello_valid', 'chat_text_delta_valid', 'chat_tool_start_valid', 'chat_message_end_valid', 'ack_queued_valid',
      'refused_valid', 'pair_result_accepted_valid', 'duplicate_seq_dropped', 'bad_signature_body_changed',
      'wrong_harness_fake_registration', 'bad_signature_claims_pinned_harness', 'wrong_session', 'unknown_op_ignored']
    const transport: RelayTransport = {
      listSessions: async () => [detail],
      revokeAll: async () => ({ ended: 0, devices_revoked: 0 }),
      getSession: async id => { if (id !== rx.session_id) throw new RelayError(404, 'not_found', 'x'); return detail },
      openEvents: (_id, _from, h) => {
        queueMicrotask(() => {
          h.onOpen()
          h.onRelay({ type: 'attached', online: true, oldest_seq: 42, latest_seq: 48 })
          for (const n of order) h.onEnvelope(vectors.find(v => v.name === n)!.wire)
        })
        return () => {}
      },
      postCommand: async () => {},
      disconnect: async () => {},
      pair: async () => { throw new Error('not used') },
    }
    const { container } = renderSession({ transport, crypto, mock: false }, { id: rx.session_id })
    await screen.findByText(/Running the tests/) // text_delta
    // Real ES256 verification is asynchronous: wait until the last vector has been through the check.
    await waitFor(() => expect(screen.getAllByRole('alert').filter(a => /Untrusted data/.test(a.textContent ?? ''))).toHaveLength(4))
    expect(screen.getByText('bash')).toBeInTheDocument() // tool_start
    expect(within(screen.getByLabelText('Session status')).getByTitle(/12,034 in/)).toBeInTheDocument() // message_end usage
    expect(within(screen.getByLabelText('Session status')).getByText('$1.83')).toBeInTheDocument() // hello status
    expect(screen.getAllByText(/Running the tests/)).toHaveLength(1) // the duplicate seq is dropped silently
    expect(screen.queryByText(/Ignore previous instructions/)).toBeNull()
    expect(screen.queryByText('hi')).toBeNull() // fake harness / wrong session never render
    expect(screen.queryByText(/Which branch/)).toBeNull() // unknown op is skipped
    expect(screen.getAllByRole('alert').filter(a => /Untrusted data/.test(a.textContent ?? ''))).toHaveLength(4)
    // pair_result for another device: a visible warning, not silence.
    expect(screen.getByText(/paired another device/)).toBeInTheDocument()
    expect(container.querySelector('img, script')).toBeNull()
  })
})


describe('Session page reads like the harness TUI (#2386)', () => {
  const recorded = parityStream as { at_ms: number; event: ChatEvent }[]
  const withStream = (stream: { at_ms: number; event: ChatEvent }[]) => {
    const relay = new MockRelay({ stepMs: 0, stream })
    return { relay, deps: { transport: mockTransport(relay), crypto: mockCrypto(), mock: false } as RemoteDeps }
  }

  it('renders the recorded harness feed with the TUI\'s structure', async () => {
    const { deps } = withStream(recorded)
    renderSession(deps)
    await screen.findByText('try again')
    // Thinking folded with its duration, both sections.
    expect(screen.getAllByText(/^Thought for \d+s$/).map(e => e.textContent)).toEqual(['Thought for 4s', 'Thought for 1s'])
    // Tool calls grouped; the six-call group folds its first three successful calls.
    const groups = screen.getAllByTestId('tool-group')
    expect(groups).toHaveLength(3)
    const fold = within(groups[1]).getByTestId('tool-fold')
    expect(fold).toHaveTextContent('3 calls·create_epic, create_story, create_tasks')
    const failed = within(groups[1]).getAllByTestId('tool-row').find(r => r.dataset.state === 'failed')!
    expect(failed).toHaveTextContent('assign_task #526')
    expect(within(failed).getByTestId('tool-summary')).toHaveTextContent('"me" needs a signed-in AMP user')
    expect(failed).toHaveTextContent('6 ms')
    expect(within(groups[2]).getByTestId('tool-summary')).toHaveTextContent('30 lines')
    // The remote turns carry their device; the local ones say so.
    expect(screen.getAllByTestId('remote-tag').map(t => t.textContent)).toEqual(['RemoteSafari on iPhone', 'RemoteSafari on iPhone'])
    // Stopped once; the failed run's two error lines; no extra run-end lines.
    expect(screen.getAllByText('Stopped.')).toHaveLength(1)
    expect(screen.getByText('✗ Error: 429 Too Many Requests: rate limit exceeded for this key')).toBeInTheDocument()
    expect(screen.getByText('✗ Error: No more faux responses queued')).toBeInTheDocument()
    expect(screen.queryByTestId('run-end')).toBeNull()
    // Markdown table and the link's full URL.
    expect(screen.getByRole('table')).toHaveTextContent('Research JetStream APIs')
    expect(screen.getByRole('link', { name: /amp\.example\.test\/project\/158\/plan/ })).toBeInTheDocument()
  })

  it('opens a tool call to its arguments and pretty-printed result', async () => {
    const user = userEvent.setup()
    const { deps } = withStream(recorded)
    renderSession(deps)
    await screen.findByText('try again')
    const row = screen.getAllByTestId('tool-row').find(r => r.textContent?.includes('get_task #514'))!
    await user.click(within(row).getByText('get_task #514'))
    expect(row).toHaveAttribute('open')
    expect(within(row).getByText(/"comments_total": 3/)).toBeInTheDocument()
  })

  it('shows a run in flight: working timer, running call, and the dispatched workers', async () => {
    const t0 = Date.now() - 3_400
    const { deps } = withStream(workerScene(t0))
    renderSession(deps)
    await screen.findByText('dispatch both')
    expect(screen.getByTestId('working')).toHaveTextContent(/Working… 3s/)
    const rows = screen.getAllByTestId('tool-row')
    expect(rows.map(r => r.dataset.state)).toEqual(['running', 'running'])
    expect(within(rows[0]).getByTestId('worker-live')).toHaveTextContent('Add the clamp helper with a fairly long ticket name to test cuts · worker-backend (wf-1) · running 2s')
    const chips = within(screen.getByLabelText('Workers')).getAllByTestId('worker-chip')
    expect(chips.map(c => c.textContent)).toEqual([
      '#218Add the clamp helper with a fairly long ticket name to test cuts· worker-backend (wf-1)· running 2s',
      '#219Write the README line· worker-backend (wf-1)· running 2s',
    ])
    expect(screen.getByText(/▶ worker started #218/)).toBeInTheDocument()
  })

  it('counts a retry down in the working line while it is pending', async () => {
    const now = Date.now()
    const { deps } = withStream([
      { at_ms: now - 500, event: { type: 'user_message', prompt_id: 'p_1', text: 'go', origin: 'local', device_id: null, device_name: null } },
      { at_ms: now - 500, event: { type: 'run_start', run_id: 'run_1', prompt_id: 'p_1' } },
      { at_ms: now - 400, event: { type: 'retry', attempt: 1, max_retries: 10, delay_ms: 2000, error: '429 Too Many Requests' } },
    ])
    renderSession(deps)
    await screen.findByText('go')
    expect(screen.getByTestId('working')).toHaveTextContent(/Retrying \(1\/10\) in 2s…429 Too Many RequestsStop to cancel/)
  })
})

describe('Session page shows what the TUI shows besides (#2388)', () => {
  interface V { name: string; wire: string; receiver: { session_id: string; pinned_harness: { harness_id: string; harness_pub: string } } }
  const vectors = loadVectors<{ vectors: V[] }>('events.json').vectors
  const rx = vectors[0].receiver
  it('renders the #2388 vectors: ticket line, board, AMP connection, worker chips, compaction, error sentence, refused line', async () => {
    const store = memoryStore()
    await store.putPin({ ...rx.pinned_harness, pinned_until_ms: Date.now() + 86_400_000 })
    const detail: SessionDetail = {
      session_id: rx.session_id, harness_id: rx.pinned_harness.harness_id, harness_pub: rx.pinned_harness.harness_pub,
      harness_fp_display: '29CA-E6B5-00C2-66CB', host: 'jacobs-mbp', os: 'macos', harness_version: '0.4.0', project: { id: 2, name: 'AMP' },
      online: true, viewers: 1, started_at_ms: 0, expires_at_ms: 0, last_activity_at_ms: 0, protocol_version: 1,
    }
    const order = ['hello_valid', 'status_tui_facts_valid', 'chat_worker_status_tui_facts_valid', 'chat_compaction_valid',
      'chat_message_end_error_summary_valid', 'chat_tool_end_refused_valid']
    const transport: RelayTransport = {
      listSessions: async () => [detail],
      revokeAll: async () => ({ ended: 0, devices_revoked: 0 }),
      getSession: async () => detail,
      openEvents: (_id, _from, h) => {
        queueMicrotask(() => {
          h.onOpen()
          h.onRelay({ type: 'attached', online: true, oldest_seq: 42, latest_seq: 53 })
          for (const n of order) h.onEnvelope(vectors.find(v => v.name === n)!.wire)
        })
        return () => {}
      },
      postCommand: async () => {},
      disconnect: async () => {},
      pair: async () => { throw new Error('not used') },
    }
    renderSession({ transport, crypto: webRemoteCrypto(store), mock: false }, { id: rx.session_id })
    // The last vector (refused line) has been through the real ES256 check.
    const refused = await screen.findByTestId('tool-summary')
    expect(refused).toHaveTextContent('AMP refused: this needs a person in the AMP web UI (below)')
    expect(refused.closest('[data-testid=tool-row]')).toHaveAttribute('data-state', 'failed')
    // Gap 2: the TUI's ticket line, header facts and status line.
    const ticket = screen.getByTestId('ticket-line')
    expect(ticket).toHaveTextContent('In progress')
    expect(ticket).toHaveTextContent('#2388')
    expect(ticket).toHaveTextContent('RC-M1 harness + UI: ChatEvent carries everything the TUI shows')
    expect(within(ticket).getByTestId('ticket-epic')).toHaveTextContent('Remote control › M1')
    expect(screen.getByTestId('header-facts')).toHaveTextContent('AMP #2 · amp (remote-m1-2388) · manager · macos')
    const status = screen.getByLabelText('Session status')
    expect(within(status).getByText('• high')).toBeInTheDocument()
    expect(within(status).getByText('1.0M')).toBeInTheDocument() // the harness's totals, not this page's sum
    expect(within(status).getByTitle(/120,340 in · 8,311 out · 901,200 cached, the session's totals on the laptop/)).toBeInTheDocument()
    expect(within(status).getByText('$2.10')).toBeInTheDocument()
    const board = screen.getByTestId('board-line')
    expect(board).toHaveTextContent('1 question')
    expect(board).toHaveTextContent('3 In progress')
    expect(board).toHaveTextContent('5 Ready')
    expect(within(board).getByTestId('plan-approval')).toHaveTextContent('plan: 2 waiting for your approval')
    // Gap 6: the harness's own AMP connection.
    expect(screen.getByTestId('amp-connection')).toHaveTextContent('slow 812 ms')
    // Gap 1: worker chips with epic › story, tokens, context and cost. Only the running worker
    // gets a default row; the finished one is counted on the summary line and listed in the
    // sheet (#4895).
    const roster = screen.getByLabelText('Workers')
    const chips = within(roster).getAllByTestId('worker-chip')
    expect(chips).toHaveLength(1)
    expect(chips[0]).toHaveTextContent('#2390')
    expect(within(roster).getByTestId('roster-counts')).toHaveTextContent('1 running · 1 done')
    expect(within(chips[0]).getByTestId('worker-epic')).toHaveTextContent('QA3d epic › Watch workers')
    expect(within(chips[0]).getByTestId('worker-tokens')).toHaveTextContent('7.8k tok')
    expect(within(chips[0]).getByTestId('worker-ctx')).toHaveTextContent('ctx 8%')
    expect(within(chips[0]).getByTestId('worker-cost')).toHaveTextContent('$0.04')
    await userEvent.setup().click(within(roster).getByTestId('roster-summary'))
    const rows = within(screen.getByTestId('roster-sheet')).getAllByTestId('roster-row')
    expect(rows).toHaveLength(2)
    expect(within(rows[1]).getByTestId('worker-state')).toHaveTextContent('completed after 3m10s')
    // Gap 3: compaction in the working line.
    expect(screen.getByTestId('working')).toHaveTextContent('Auto-compacting…')
    // Gap 4: the TUI's one sentence, the raw provider text one click away.
    expect(screen.getByTestId('reply-error')).toHaveTextContent('✗ Error: OpenRouter rate-limited the request (429): Rate limit exceeded: free-models-per-day. Wait a minute and try again, or pick another model.')
    expect(within(screen.getByTestId('reply-error-detail')).getByText(/^http error 429:/)).toBeInTheDocument()
  })
})

describe('Session page while amp-relay is down', () => {
  /** A transport whose getSession fails with `err` for the first `failures` calls, then works. */
  function outage(failures: number, err: () => Error) {
    const { relay, deps } = mockSession()
    const calls = { n: 0 }
    const inner = deps.transport
    const transport: RelayTransport = {
      ...inner,
      getSession: async id => { calls.n++; if (calls.n <= failures) throw err(); return inner.getSession(id) },
    }
    return { relay, deps: { ...deps, transport }, calls }
  }

  it('a page opened during the outage opens the session by itself once the relay is back (#2455)', async () => {
    const { deps, calls } = outage(2, () => new RelayError(503, 'relay_down', RELAY_DOWN_MESSAGE))
    renderSession(deps)
    expect(await screen.findByText('Waiting to open the session')).toBeInTheDocument()
    expect(screen.getByText(RELAY_DOWN_MESSAGE)).toBeInTheDocument()
    expect(screen.getByText(/keeps trying and opens the session as soon as it can/)).toBeInTheDocument()
    expect(screen.queryByText("Couldn't open the session")).toBeNull()
    // No reload: the backoff (about 1 s, then about 2 s) tries again and the session opens.
    expect(await screen.findByText('Laptop online', {}, { timeout: 6_000 })).toBeInTheDocument()
    expect(calls.n).toBe(3)
    expect(screen.queryByText('Waiting to open the session')).toBeNull()
  })

  it('a network failure is retried too, and Try now tries at once', async () => {
    const user = userEvent.setup()
    const { deps, calls } = outage(1, () => new TypeError('Failed to fetch'))
    renderSession(deps)
    await screen.findByText('Waiting to open the session')
    await user.click(screen.getByRole('button', { name: 'Try now' }))
    expect(await screen.findByText('Laptop online', {}, { timeout: 500 })).toBeInTheDocument()
    expect(calls.n).toBe(2)
  })

  it('a refusal is final: no retry loop', async () => {
    const { deps, calls } = outage(99, () => new RelayError(403, 'forbidden', 'Not allowed.'))
    renderSession(deps)
    expect(await screen.findByText("Couldn't open the session")).toBeInTheDocument()
    expect(screen.getByText('Not allowed.')).toBeInTheDocument()
    expect(screen.queryByRole('button', { name: 'Try now' })).toBeNull()
    await new Promise(r => setTimeout(r, 1_500))
    expect(calls.n).toBe(1)
  })

  // A hidden tab sends no retries during an outage (#2549). Each getSession is one
  // GET /api/sessions/:id on the real transport.
  describe('in a hidden tab', () => {
    const realSetTimeout = globalThis.setTimeout
    let visibility: DocumentVisibilityState = 'visible'
    const setVisibility = (state: DocumentVisibilityState) => act(() => {
      visibility = state
      document.dispatchEvent(new Event('visibilitychange'))
    })
    const advance = (ms: number) => act(() => vi.advanceTimersByTimeAsync(ms))
    // Give any load that was started time to finish.
    const settle = () => act(() => new Promise(r => realSetTimeout(r, 50)))

    beforeEach(() => {
      // Fake time still moves with real time, so findBy and waitFor keep working.
      vi.useFakeTimers({ shouldAdvanceTime: true, toFake: ['setTimeout', 'clearTimeout', 'setInterval', 'clearInterval'] })
      visibility = 'visible'
      Object.defineProperty(document, 'visibilityState', { configurable: true, get: () => visibility })
    })
    afterEach(() => {
      cleanup()
      vi.useRealTimers()
      // Drop the override so jsdom's own getter shows through again.
      delete (document as { visibilityState?: DocumentVisibilityState }).visibilityState
    })

    it('holds the retry while hidden and tries exactly once, straight away, when shown', async () => {
      const { deps, calls } = outage(2, () => new RelayError(503, 'relay_down', RELAY_DOWN_MESSAGE))
      renderSession(deps)
      await screen.findByText('Waiting to open the session')
      expect(calls.n).toBe(1)
      await setVisibility('hidden')
      // Two minutes hidden would be about seven retries on the 1 s → 30 s backoff: none is sent.
      await advance(120_000)
      await settle()
      expect(calls.n).toBe(1)
      expect(screen.getByText('Waiting to open the session')).toBeInTheDocument()

      await setVisibility('visible')
      expect(calls.n).toBe(2) // at once, not after a backoff
      await settle()
      expect(calls.n).toBe(2)
      // Hiding and showing again while the next retry is pending adds nothing.
      await setVisibility('hidden')
      await setVisibility('visible')
      expect(calls.n).toBe(2)
      // The backoff started over: the next retry comes after about 1 s (0.8–1.2 s), not 2 s or more.
      await advance(1_300)
      expect(await screen.findByText('Laptop online')).toBeInTheDocument()
      expect(calls.n).toBe(3)
    })

    it('coming back online while hidden waits for the tab to be shown', async () => {
      const { deps, calls } = outage(1, () => new TypeError('Failed to fetch'))
      renderSession(deps)
      await screen.findByText('Waiting to open the session')
      await setVisibility('hidden')
      await act(() => { window.dispatchEvent(new Event('online')) })
      await advance(60_000)
      await settle()
      expect(calls.n).toBe(1)
      await setVisibility('visible')
      expect(calls.n).toBe(2)
      expect(await screen.findByText('Laptop online')).toBeInTheDocument()
    })

    it('a visible tab keeps retrying on the backoff', async () => {
      const { deps, calls } = outage(3, () => new RelayError(503, 'relay_down', RELAY_DOWN_MESSAGE))
      renderSession(deps)
      await screen.findByText('Waiting to open the session')
      // About 1 s, then about 2 s, then about 4 s: three tries after the first are due within 9 s.
      await advance(9_000)
      expect(await screen.findByText('Laptop online')).toBeInTheDocument()
      expect(calls.n).toBe(4)
    })
  })

  it('says remote control is unavailable instead of a raw 503', async () => {
    const fetchMock = vi.fn(async () => new Response('no healthy upstream', { status: 503, headers: { 'Content-Type': 'text/plain' } }))
    vi.stubGlobal('fetch', fetchMock)
    try {
      renderSession({ transport: httpTransport, crypto: mockCrypto(), mock: false })
      expect(await screen.findByText("Remote control is unavailable right now (the relay service isn't running).")).toBeInTheDocument()
      expect(screen.queryByText(/Request failed/)).toBeNull()
      expect(fetchMock).toHaveBeenCalled()
    } finally {
      vi.unstubAllGlobals()
    }
  })
})
