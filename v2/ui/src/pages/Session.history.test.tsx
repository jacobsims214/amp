/**
 * History in the session view (protocol 6.6, AMP #6260): the snapshot on attach, older pages on
 * scroll-up without moving the reader, the jump-to-latest pill, failures, and asking again after
 * the harness dropped events. Against the mock relay's fake harness, which answers `history` from
 * a pretend session file.
 */
import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { MemoryRouter, Route, Routes } from 'react-router-dom'
import { describe, expect, it, vi } from 'vitest'
import { Session } from './Session'
import { AuthContext } from '../contexts/auth-context'
import { RemoteProvider } from '../remote/RemoteProvider'
import type { RemoteDeps } from '../remote/remote-context'
import { MOCK_SESSION_ID, MockRelay, historyEntries, mockCrypto, mockTransport, type MockRelayOptions } from '../remote/mock/mockRelay'
import type { HistoryBody } from '../remote/types'
import type { Me } from '../types'

vi.setConfig({ testTimeout: 20_000 })

const me: Me = {
  subject: 's', email: 'jsims@example.com', name: 'Jacob', roles: [], user_id: 1001,
  capabilities: { remote_control: { available: true, org_ids: [3], reason: null } },
}

function renderSession(opts: Partial<MockRelayOptions> = {}) {
  const relay = new MockRelay({ stepMs: 50, history: { entries: historyEntries(4), pageEntries: 3 }, ...opts })
  const deps: RemoteDeps = { transport: mockTransport(relay), crypto: mockCrypto(), mock: false }
  render(
    <AuthContext.Provider value={{ me, loading: false, error: null, isAdmin: false }}>
      <RemoteProvider deps={deps}>
        <MemoryRouter initialEntries={[`/sessions/${MOCK_SESSION_ID}`]}>
          <Routes><Route path="/sessions/:sessionId" element={<Session />} /></Routes>
        </MemoryRouter>
      </RemoteProvider>
    </AuthContext.Provider>,
  )
  return relay
}

const historyCalls = (relay: MockRelay) => relay.received.filter(c => c.op === 'history').map(c => c.body as HistoryBody)

/**
 * jsdom lays nothing out: give the transcript a 100px viewport and 200px per row of its column,
 * so scrolling reads like a browser's. Returns a way to scroll it as a person would.
 */
function layOut() {
  const el = screen.getByTestId('transcript')
  const col = el.firstElementChild!
  Object.defineProperty(el, 'clientHeight', { configurable: true, get: () => 100 })
  Object.defineProperty(el, 'scrollHeight', { configurable: true, get: () => col.children.length * 200 })
  const scrollTo = (top: number) => { el.scrollTop = top; fireEvent.scroll(el) }
  return { el, col, scrollTo }
}

describe('Session history (6.6)', () => {
  it('asks for the latest page on attach and renders the snapshot in place of the ring', async () => {
    const relay = renderSession({ seed: true })
    await screen.findByText('Earlier answer 4.')
    expect(historyCalls(relay)).toEqual([{ before: null, limit: 200 }])
    // The latest page holds the newest entries and the live tail; what the ring had is replaced, not doubled.
    expect(screen.getAllByText('run the tests and tell me what fails')).toHaveLength(1)
    expect(screen.queryByText('Earlier answer 2.')).toBeNull() // older than this page
    expect(screen.getByRole('separator', { name: 'From the laptop' })).toBeInTheDocument()
    expect(screen.getByRole('button', { name: 'Load older messages' })).toBeInTheDocument()
    expect(screen.getByText('From the session file on jacobs-mbp')).toBeInTheDocument()
  })

  it('never paints the relay\'s replayed tail before the latest page replaces it (#6337)', async () => {
    // Watch every DOM commit: the seeded ring's rows must not show until the page's rows do.
    let flashed = false
    const seen = () => {
      const text = document.body.textContent ?? ''
      if (text.includes('run the tests and tell me what fails') && !text.includes('Earlier answer 4.')) flashed = true
    }
    const watch = new MutationObserver(seen)
    watch.observe(document.body, { childList: true, subtree: true, characterData: true })
    try {
      renderSession({ seed: true })
      await screen.findByText('Earlier answer 4.')
      seen()
      expect(flashed).toBe(false)
      expect(screen.getAllByText('run the tests and tell me what fails')).toHaveLength(1)
    } finally {
      watch.disconnect()
    }
  })

  it('holds the replayed tail behind the skeleton while the page is due, and shows it if none comes (#6337)', async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true })
    try {
      const relay = renderSession({ seed: true, history: { entries: historyEntries(2), answer: 'silent' } })
      await screen.findByTestId('history-loading')
      await waitFor(() => expect(historyCalls(relay)).toHaveLength(1))
      expect(screen.queryByText('run the tests and tell me what fails')).toBeNull()
      expect(screen.queryByText('MCP server "context7" reconnected.')).toBeNull()
      // No page in 10 s: the ring's tail is all there is, so it shows under the error row.
      await act(async () => { await vi.advanceTimersByTimeAsync(10_500) })
      await screen.findByTestId('history-error')
      expect(screen.getByText('run the tests and tell me what fails')).toBeInTheDocument()
    } finally {
      vi.useRealTimers()
    }
  })

  it('marks where the live chat starts', async () => {
    const user = userEvent.setup()
    const relay = renderSession()
    await screen.findByText('Earlier answer 4.')
    await user.type(screen.getByLabelText('Message'), 'hello there{Enter}')
    await screen.findByText(/You said: "hello there"/)
    expect(screen.getByRole('separator', { name: 'Live' })).toBeInTheDocument()
    expect(historyCalls(relay)).toHaveLength(1)
  })

  it('loads an older page when scrolled to the top, keeping what the reader sees in place', async () => {
    const relay = renderSession()
    await screen.findByText('Earlier answer 4.')
    const { el, col, scrollTo } = layOut()
    scrollTo(400)
    const rowsBefore = col.children.length
    scrollTo(20) // up, into the top
    await screen.findByText('Earlier answer 2.')
    expect(historyCalls(relay)).toEqual([{ before: null, limit: 200 }, { before: 'e_5', limit: 200 }])
    // The rows added above pushed the content down by exactly their height: the reader didn't jump.
    const added = col.children.length - rowsBefore
    expect(added).toBeGreaterThan(0)
    expect(el.scrollTop).toBe(20 + added * 200)
    // Older pages follow the cursor until the start of the file.
    scrollTo(10)
    await screen.findByText('Earlier answer 1.')
    await screen.findByTestId('history-start')
    expect(historyCalls(relay).map(b => b.before)).toEqual([null, 'e_5', 'e_2'])
    expect(screen.queryByRole('button', { name: 'Load older messages' })).toBeNull()
  })

  it('loads an older page from the button too', async () => {
    const user = userEvent.setup()
    const relay = renderSession()
    await screen.findByText('Earlier answer 4.')
    await user.click(screen.getByRole('button', { name: 'Load older messages' }))
    await screen.findByText('Earlier answer 2.')
    expect(historyCalls(relay).map(b => b.before)).toEqual([null, 'e_5'])
  })

  it('offers a jump to the latest when the reader is away from the bottom, counting what arrived', async () => {
    const user = userEvent.setup()
    const relay = renderSession()
    await screen.findByText('Earlier answer 4.')
    const { el, scrollTo } = layOut()
    expect(screen.queryByTestId('jump-latest')).toBeNull()
    scrollTo(200) // well above the bottom
    const pill = await screen.findByTestId('jump-latest')
    expect(pill).toHaveTextContent('Latest')
    act(() => { relay.chat({ type: 'notice', level: 'info', code: null, text: 'first new thing' }) })
    act(() => { relay.chat({ type: 'notice', level: 'info', code: null, text: 'second new thing' }) })
    await waitFor(() => expect(screen.getByTestId('jump-latest')).toHaveTextContent('2 new'))
    expect(el.scrollTop).toBe(200) // nobody moved the reader
    await user.click(screen.getByRole('button', { name: 'Jump to latest, 2 new' }))
    expect(el.scrollTop).toBe(el.scrollHeight)
    expect(screen.queryByTestId('jump-latest')).toBeNull()
  })

  it('shows a refusal with Try again, which asks once more', async () => {
    const user = userEvent.setup()
    const relay = renderSession({ history: { entries: historyEntries(2), answer: 'refuse' } })
    const row = await screen.findByTestId('history-error')
    expect(row).toHaveTextContent('Couldn\'t load the history: The laptop couldn\'t read its session file.')
    relay.history = { entries: historyEntries(2) }
    await user.click(within(row).getByRole('button', { name: 'Try again' }))
    await screen.findByText('Earlier answer 2.')
    expect(screen.queryByTestId('history-error')).toBeNull()
    expect(historyCalls(relay).map(b => b.before)).toEqual([null, null])
  })

  it('shows the loading skeleton while the laptop is silent, then "didn\'t answer in 10 s"', async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true })
    try {
      renderSession({ history: { entries: historyEntries(2), answer: 'silent' } })
      await screen.findByTestId('history-loading')
      expect(screen.getByText('Fetching history from jacobs-mbp…')).toBeInTheDocument()
      expect(screen.queryByText(/Nothing here yet/)).toBeNull()
      await act(async () => { await vi.advanceTimersByTimeAsync(10_500) })
      expect(await screen.findByTestId('history-error')).toHaveTextContent('Couldn\'t load the history: jacobs-mbp didn\'t answer in 10 s.')
    } finally {
      vi.useRealTimers()
    }
  })

  it('asks for a fresh latest page after the harness dropped events, replacing older pages', async () => {
    const user = userEvent.setup()
    const relay = renderSession()
    await screen.findByText('Earlier answer 4.')
    await user.click(screen.getByRole('button', { name: 'Load older messages' }))
    await screen.findByText('Earlier answer 2.')
    act(() => { relay.chat({ type: 'notice', level: 'warn', code: 'events_dropped', text: 'Some events were dropped.' }) })
    await waitFor(() => expect(historyCalls(relay).map(b => b.before)).toEqual([null, 'e_5', null]))
    // The new snapshot replaces everything shown: the older page is gone and "Load older" is back.
    await waitFor(() => expect(screen.queryByText('Earlier answer 2.')).toBeNull())
    expect(screen.getByRole('button', { name: 'Load older messages' })).toBeInTheDocument()
  })

  it('sends no history to a harness that does not advertise it', async () => {
    const relay = renderSession({ seed: true, history: undefined })
    await screen.findByText('run the tests and tell me what fails')
    await screen.findByText('Laptop online')
    expect(historyCalls(relay)).toEqual([])
    expect(screen.queryByRole('button', { name: 'Load older messages' })).toBeNull()
  })
})
