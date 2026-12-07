import { render, screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { MemoryRouter, Route, Routes } from 'react-router-dom'
import { describe, expect, it, vi } from 'vitest'
import { Session } from './Session'
import { AuthContext } from '../contexts/auth-context'
import { RemoteProvider } from '../remote/RemoteProvider'
import { MOCK_SESSION_ID, MockRelay, mockCrypto, mockTransport } from '../remote/mock/mockRelay'
import type { AttachBody, PromptBody } from '../remote/types'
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

async function ready() {
  const box = await screen.findByLabelText('Message')
  await waitFor(() => expect(box).toBeEnabled())
  await waitFor(() => expect(screen.getByRole('button', { name: 'Attach files or photos' })).toBeEnabled())
  return box
}

describe('Session page: attachments against the fake harness (#6270)', () => {
  it('uploads a picked file in 40 KiB chunks and names it in the next prompt', async () => {
    const relay = new MockRelay({ seed: true, attach: true, stepMs: 150 })
    renderWith(relay)
    const user = userEvent.setup()
    const box = await ready()
    await user.upload(screen.getByTestId('attach-input'), new File([new Uint8Array(100_000).fill(7)], 'dump.bin', { type: 'application/octet-stream' }))
    await waitFor(() => expect(screen.getByTestId('attachment-chip')).toHaveAttribute('data-status', 'ready'))
    const attach = relay.received.filter(c => c.op === 'attach').map(c => c.body as AttachBody)
    expect(attach.map(b => b.phase)).toEqual(['start', 'chunk', 'chunk', 'chunk'])
    const upload_id = attach[0].upload_id
    expect(attach[0]).toMatchObject({ name: 'dump.bin', mime: 'application/octet-stream', size: 100_000 })

    await user.type(box, 'what is in this?{Enter}')
    await waitFor(() => expect(relay.received.at(-1)?.op).toBe('prompt'))
    expect(relay.received.at(-1)!.body as PromptBody).toMatchObject({ text: 'what is in this?', attachments: [upload_id] })
    expect(screen.queryByTestId('attachment-chip')).toBeNull()
    expect(await screen.findByText('what is in this?')).toBeInTheDocument()
    expect(relay.uploads.has(upload_id)).toBe(false) // claimed by the prompt
  })

  it('shows the harness refusal on the chip', async () => {
    const relay = new MockRelay({ seed: true, attach: { refuse_start: 'upload_quota' }, stepMs: 150 })
    renderWith(relay)
    const user = userEvent.setup()
    await ready()
    await user.upload(screen.getByTestId('attach-input'), new File(['hello'], 'a.txt', { type: 'text/plain' }))
    await waitFor(() => expect(screen.getByTestId('attachment-chip')).toHaveAttribute('data-status', 'failed'))
    expect(screen.getByRole('alert')).toHaveTextContent('a.txt: The laptop is holding too many uploads. Send or remove some first.')
  })

  it('a harness without attach gets no clip button and plain prompts', async () => {
    const relay = new MockRelay({ seed: true, stepMs: 150 })
    renderWith(relay)
    const user = userEvent.setup()
    const box = await screen.findByLabelText('Message')
    await waitFor(() => expect(box).toBeEnabled())
    expect(screen.queryByRole('button', { name: 'Attach files or photos' })).toBeNull()
    await user.type(box, 'hi{Enter}')
    await waitFor(() => expect(relay.received.map(c => c.op)).toEqual(['prompt']))
    expect(relay.received[0].body).not.toHaveProperty('attachments')
  })
})
