import { render, screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { MemoryRouter, Route, Routes } from 'react-router-dom'
import { describe, expect, it, vi } from 'vitest'
import { Session } from './Session'
import { AuthContext } from '../contexts/auth-context'
import { RemoteProvider } from '../remote/RemoteProvider'
import { MOCK_SESSION_ID, MockRelay, mockCrypto, mockTransport } from '../remote/mock/mockRelay'
import type { Me } from '../types'

vi.setConfig({ testTimeout: 20_000 })

const me: Me = {
  subject: 's', email: 'jsims@example.com', name: 'Jacob', roles: [], user_id: 1001,
  capabilities: { remote_control: { available: true, org_ids: [3], reason: null } },
}

function renderWith(relay: MockRelay) {
  render(
    <AuthContext.Provider value={{ me, loading: false, error: null, isAdmin: false }}>
      <RemoteProvider deps={{ transport: mockTransport(relay), crypto: mockCrypto(), mock: false }}>
        <MemoryRouter initialEntries={[`/sessions/${MOCK_SESSION_ID}`]}>
          <Routes><Route path="/sessions/:sessionId" element={<Session />} /></Routes>
        </MemoryRouter>
      </RemoteProvider>
    </AuthContext.Provider>,
  )
}

describe('Session page: slash commands against the fake harness (#6267)', () => {
  it('runs a listed command as `slash` and shows its output under it', async () => {
    const relay = new MockRelay({ seed: true, slash: true, stepMs: 150 })
    renderWith(relay)
    const user = userEvent.setup()
    const box = await screen.findByLabelText('Message')
    await waitFor(() => expect(box).toBeEnabled())
    await user.type(box, '/')
    expect(await screen.findByText('Runs on jacobs-mbp')).toBeInTheDocument()
    await user.type(box, 'usa{Enter}{Enter}')
    const out = await screen.findByTestId('command-output')
    expect(out).toHaveTextContent('/usage')
    expect(out).toHaveTextContent('Session usage')
    expect(relay.received.map(c => [c.op, c.body])).toEqual([['slash', { name: 'usage', args: null }]])
    // Every viewer sees what ran, as the harness's notice.
    expect(await screen.findByText('/usage (from Chrome on macOS)')).toBeInTheDocument()
  })

  it('heads the menu with the session label, not the host, when one is set (#6362)', async () => {
    const relay = new MockRelay({ seed: true, slash: true, stepMs: 150, label: 't6295-serve-label' })
    renderWith(relay)
    const user = userEvent.setup()
    const box = await screen.findByLabelText('Message')
    await waitFor(() => expect(box).toBeEnabled())
    await user.type(box, '/')
    expect(await screen.findByText('Runs on t6295-serve-label')).toBeInTheDocument()
    expect(screen.queryByText('Runs on jacobs-mbp')).not.toBeInTheDocument()
  })

  it('falls back to the host in the menu heading when the label is empty (#6362)', async () => {
    const relay = new MockRelay({ seed: true, slash: true, stepMs: 150, label: '' })
    renderWith(relay)
    const user = userEvent.setup()
    const box = await screen.findByLabelText('Message')
    await waitFor(() => expect(box).toBeEnabled())
    await user.type(box, '/')
    expect(await screen.findByText('Runs on jacobs-mbp')).toBeInTheDocument()
  })

  it('sends plain text as a prompt, unchanged', async () => {
    const relay = new MockRelay({ seed: true, slash: true, stepMs: 150 })
    renderWith(relay)
    const user = userEvent.setup()
    const box = await screen.findByLabelText('Message')
    await waitFor(() => expect(box).toBeEnabled())
    await user.type(box, 'hello there{Enter}')
    await waitFor(() => expect(relay.received.map(c => c.op)).toEqual(['prompt']))
    expect(relay.received[0].body).toMatchObject({ text: 'hello there' })
  })
})
