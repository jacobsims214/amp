import { cleanup, render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { http, HttpResponse } from 'msw'
import { setupServer } from 'msw/node'
import { afterAll, afterEach, beforeAll, describe, expect, it } from 'vitest'
import { DeviceApprovalCards } from './DeviceApproval'
import type { DeviceRequest } from '../../api/client'

const pending = (over: Partial<DeviceRequest> = {}): DeviceRequest => ({
  request_id: 'dr_pixel', state: 'pending',
  harness: { harness_id: 'h1', host: 'jacob-mbp', label: '' },
  session_id: 'rs_AAAAAAAAAAAAAAAAAAAAAA', project: { id: 2, name: 'AMP' },
  device_id: 'dev1', device_fp_display: '7F3A 91C2 04BE D5E8', device_name: 'Chrome on Android',
  user_agent: 'Mozilla/5.0 (Linux; Android 15; Pixel 9) Chrome/131.0', created_at_ms: Date.now() - 60_000,
  expires_at_ms: Date.now() + 9 * 60_000, ...over,
})

let list: DeviceRequest[] = []
let reads = 0
const calls: string[] = []
const server = setupServer(
  http.get('*/api/remote/device-requests', () => { reads++; return HttpResponse.json({ requests: list }) }),
)
beforeAll(() => server.listen())
afterEach(() => { cleanup(); server.resetHandlers(); list = []; reads = 0; calls.length = 0 })
afterAll(() => server.close())

function decideWith(status: number, body: Record<string, unknown>) {
  server.use(http.post('*/api/remote/device-requests/:id/:verb', ({ params }) => {
    calls.push(`${params.verb} ${params.id}`)
    if (status < 300) list = list.filter(r => r.request_id !== params.id)
    return HttpResponse.json(body, { status })
  }))
}

describe('DeviceApprovalCards', () => {
  it('shows a pending request with its laptop, device and key', async () => {
    list = [pending()]
    render(<DeviceApprovalCards />)
    const card = await screen.findByTestId('device-request')
    expect(within(card).getByRole('heading', { name: /A new device wants to control jacob-mbp/ })).toBeInTheDocument()
    expect(card).toHaveTextContent('Chrome on Android · AMP · asked')
    expect(card).toHaveTextContent('1m ago')
    expect(within(card).getByTestId('device-key')).toHaveTextContent('7F3A 91C2 04BE D5E8')
    expect(card).toHaveTextContent('Approve only if the new device shows this same key.')
    expect(within(card).getByText('Only approve a device you are holding right now.')).toBeInTheDocument()
    const ua = within(card).getByTestId('device-user-agent')
    expect(ua).toHaveTextContent('Mozilla/5.0 (Linux; Android 15; Pixel 9) Chrome/131.0')
    expect(ua).toHaveAttribute('title', 'Mozilla/5.0 (Linux; Android 15; Pixel 9) Chrome/131.0')
    expect(within(card).getByRole('button', { name: /Approve device/ })).toBeEnabled()
    expect(within(card).getByRole('button', { name: 'Deny' })).toBeEnabled()
  })

  it('wraps the laptop name at word or hyphen boundaries, not mid-word', async () => {
    list = [pending({ harness: { harness_id: 'h1', host: 't6295-serve-label', label: '' } })]
    render(<DeviceApprovalCards />)
    const host = await screen.findByTestId('device-host')
    expect(host).toHaveTextContent('t6295-serve-label')
    // overflow-wrap:anywhere keeps normal break points and only splits a token longer than the line.
    expect(host).toHaveClass('wrap-anywhere')
    expect(host).not.toHaveClass('break-all')
  })

  it('leaves the user agent line out when the request has none', async () => {
    list = [pending({ user_agent: '' })]
    render(<DeviceApprovalCards />)
    const card = await screen.findByTestId('device-request')
    expect(within(card).queryByTestId('device-user-agent')).toBeNull()
    expect(within(card).getByText('Only approve a device you are holding right now.')).toBeInTheDocument()
  })

  it('renders nothing with no pending requests, and leaves out expired or other harnesses', async () => {
    list = [pending({ expires_at_ms: Date.now() - 1 }), pending({ request_id: 'dr_other', harness: { harness_id: 'h2', host: 'box', label: '' } })]
    render(<DeviceApprovalCards harnessId="h1" />)
    await waitFor(() => expect(reads).toBe(1))
    // The read has answered; neither request belongs on this session's page.
    await new Promise(r => setTimeout(r, 20))
    expect(screen.queryByTestId('device-request')).toBeNull()
  })

  it('narrows to the harness of the open session', async () => {
    list = [pending(), pending({ request_id: 'dr_other', harness: { harness_id: 'h2', host: 'build-box', label: '' } })]
    render(<DeviceApprovalCards harnessId="h2" bar />)
    const card = await screen.findByTestId('device-request')
    expect(card).toHaveTextContent('build-box')
    expect(screen.getAllByTestId('device-request')).toHaveLength(1)
  })

  it('Approve calls the approve API and confirms', async () => {
    list = [pending()]
    decideWith(200, { request_id: 'dr_pixel', state: 'approved' })
    render(<DeviceApprovalCards />)
    await userEvent.click(await screen.findByRole('button', { name: /Approve device/ }))
    expect(await screen.findByText(/Approved by you\. Chrome on Android can now open jacob-mbp's sessions\./)).toBeInTheDocument()
    expect(calls).toEqual(['approve dr_pixel'])
    expect(screen.queryByRole('button', { name: /Approve device/ })).toBeNull()
  })

  it('Deny calls the deny API and confirms', async () => {
    list = [pending()]
    decideWith(200, { request_id: 'dr_pixel', state: 'denied' })
    render(<DeviceApprovalCards />)
    await userEvent.click(await screen.findByRole('button', { name: 'Deny' }))
    expect(await screen.findByText(/Denied\. Chrome on Android can't control jacob-mbp\./)).toBeInTheDocument()
    expect(calls).toEqual(['deny dr_pixel'])
  })

  it('sends the person to sign in again on reauth_required, keeping the buttons', async () => {
    list = [pending()]
    decideWith(403, { error: 'sign in again to approve a device', code: 'reauth_required', max_auth_age_s: 43200 })
    render(<DeviceApprovalCards />)
    await userEvent.click(await screen.findByRole('button', { name: /Approve device/ }))
    const alert = await screen.findByRole('alert')
    expect(alert).toHaveTextContent('Approving a device needs a recent sign-in.')
    expect(within(alert).getByRole('link', { name: /Sign in again/ })).toHaveAttribute('href', expect.stringMatching(/^\/oauth2\/start\?rd=/))
    expect(screen.getByRole('button', { name: /Approve device/ })).toBeEnabled()
  })

  it.each([
    [410, 'request_expired', 'This request expired before it was decided.'],
    [403, 'amp_approval_disabled', 'Your organization approves new devices on the laptop only'],
    [409, 'already_decided', 'This request was already decided'],
  ])('explains a %i %s and closes the card', async (status, code, text) => {
    list = [pending()]
    decideWith(status, { error: code, code })
    render(<DeviceApprovalCards />)
    await userEvent.click(await screen.findByRole('button', { name: /Approve device/ }))
    expect(await screen.findByText(new RegExp(text))).toBeInTheDocument()
    expect(screen.queryByRole('button', { name: /Approve device/ })).toBeNull()
  })
})
