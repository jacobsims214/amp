import { cleanup, render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { http, HttpResponse } from 'msw'
import { setupServer } from 'msw/node'
import { afterAll, afterEach, beforeAll, describe, expect, it, vi } from 'vitest'
import { RecentDevicesBanner, RecentDevicesList } from './RecentDevicesBanner'
import { approvedThroughAmp } from '../../remote/approvedDevices'
import type { DeviceRequestDetail } from '../../api/client'

const HOUR = 3_600_000

const req = (over: Partial<DeviceRequestDetail> = {}): DeviceRequestDetail => ({
  request_id: 'dr_pixel', state: 'pinned',
  harness: { harness_id: 'h1', host: 'jacob-mbp', label: '' },
  session_id: 'rs_AAAAAAAAAAAAAAAAAAAAAA', project: { id: 2, name: 'AMP' },
  device_id: 'dev-pixel', device_fp_display: '7F3A 91C2 04BE D5E8', device_name: 'Chrome on Android',
  user_agent: '', created_at_ms: Date.now() - 2 * HOUR - 60_000, expires_at_ms: Date.now() - 2 * HOUR + 9 * 60_000,
  decided_via: 'ui', decided_at_ms: Date.now() - 2 * HOUR, result_code: null, revoked_at_ms: null, ...over,
})

let list: DeviceRequestDetail[] = []
let query = ''
const revoked: string[] = []
const server = setupServer(
  http.get('*/api/remote/device-requests', ({ request }) => {
    query = new URL(request.url).search
    return HttpResponse.json({ requests: list })
  }),
  http.delete('*/api/sessions/devices/:id', ({ params }) => {
    revoked.push(String(params.id))
    return HttpResponse.json({ devices_revoked: 1 })
  }),
)
beforeAll(() => server.listen())
afterEach(() => { cleanup(); vi.unstubAllGlobals(); server.resetHandlers(); list = []; query = ''; revoked.length = 0; sessionStorage.clear() })
afterAll(() => server.close())

describe('approvedThroughAmp', () => {
  it('keeps standing AMP approvals inside the window, newest per device', () => {
    const now = Date.now()
    const out = approvedThroughAmp([
      req(),
      req({ request_id: 'dr_old', decided_at_ms: now - 30 * HOUR }),                       // outside 24h
      req({ request_id: 'dr_kb', device_id: 'dev-kb', decided_via: 'keyboard' }),           // approved on the laptop
      req({ request_id: 'dr_denied', device_id: 'dev-d', state: 'denied' }),                // never stood
      req({ request_id: 'dr_exp', device_id: 'dev-e', state: 'expired' }),
      req({ request_id: 'dr_new', device_id: 'dev-ipad', device_name: 'Safari on iPad', state: 'approved', decided_at_ms: now - HOUR }),
    ], 24 * HOUR, now)
    expect(out.map(d => [d.device_id, d.pinned])).toEqual([['dev-ipad', false], ['dev-pixel', true]])
  })

  it("takes the revoke from the device's newest approval", () => {
    const now = Date.now()
    const out = approvedThroughAmp([
      req({ revoked_at_ms: now - HOUR }),
      req({ request_id: 'dr_old', device_id: 'dev-ipad', decided_at_ms: now - 5 * HOUR, revoked_at_ms: now - 4 * HOUR }),
      req({ request_id: 'dr_again', device_id: 'dev-ipad', decided_at_ms: now - 3 * HOUR }), // approved again after the revoke
    ], 24 * HOUR, now)
    expect(out.map(d => [d.device_id, d.revoked_at_ms])).toEqual([['dev-pixel', now - HOUR], ['dev-ipad', null]])
  })
})

/** Pretend the viewport is phone-width (below `sm`) or wider. */
const viewport = (phone: boolean) => vi.stubGlobal('matchMedia', (q: string) => ({
  matches: phone && q.includes('max-width'), media: q, onchange: null,
  addEventListener: () => {}, removeEventListener: () => {}, addListener: () => {}, removeListener: () => {}, dispatchEvent: () => false,
}))

const six = () => Array.from({ length: 6 }, (_, i) => req({
  request_id: `dr_${i}`, device_id: `dev-${i}`, device_name: `Phone ${i}`, decided_at_ms: Date.now() - (i + 1) * HOUR,
}))

describe('RecentDevicesBanner', () => {
  it('on a phone shows the newest device with Revoke and a "Show N more" toggle for the rest', async () => {
    viewport(true)
    list = six()
    render(<RecentDevicesBanner />)
    const banner = await screen.findByTestId('recent-devices-banner')
    expect(within(banner).getByRole('heading')).toHaveTextContent('6 devices approved in AMP in the last 24 h')
    expect(within(banner).getAllByTestId('recent-device')).toHaveLength(1)
    expect(within(banner).getByTestId('recent-device')).toHaveTextContent('Phone 0')
    expect(within(banner).getByRole('button', { name: 'Revoke Phone 0' })).toBeInTheDocument()
    const toggle = within(banner).getByRole('button', { name: 'Show 5 more' })
    expect(toggle).toHaveAttribute('aria-expanded', 'false')
    expect(toggle).toHaveAttribute('aria-controls', 'recent-devices-rows')
    await userEvent.click(toggle)
    expect(within(banner).getAllByTestId('recent-device')).toHaveLength(6)
    expect(within(banner).getByRole('button', { name: 'Revoke Phone 5' })).toBeInTheDocument()
    expect(within(banner).getByRole('button', { name: 'Show fewer' })).toHaveAttribute('aria-expanded', 'true')
    await userEvent.click(within(banner).getByRole('button', { name: 'Show fewer' }))
    expect(within(banner).getAllByTestId('recent-device')).toHaveLength(1)
  })

  it('on a phone, dismissing the newest device brings up the next one', async () => {
    viewport(true)
    list = six().slice(0, 2)
    render(<RecentDevicesBanner />)
    await userEvent.click(await screen.findByRole('button', { name: 'Dismiss Phone 0' }))
    expect(screen.getByTestId('recent-device')).toHaveTextContent('Phone 1')
    expect(screen.queryByRole('button', { name: /more/ })).toBeNull()
  })

  it('on a wide screen lists every device, with no toggle', async () => {
    viewport(false)
    list = six()
    render(<RecentDevicesBanner />)
    const banner = await screen.findByTestId('recent-devices-banner')
    expect(within(banner).getAllByTestId('recent-device')).toHaveLength(6)
    expect(within(banner).queryByRole('button', { name: /more/ })).toBeNull()
  })


  it('lists devices approved through AMP in the last 24 hours, reading every state', async () => {
    list = [req(), req({ request_id: 'dr_old', device_id: 'dev-old', device_name: 'Old laptop', decided_at_ms: Date.now() - 3 * 24 * HOUR })]
    render(<RecentDevicesBanner />)
    const banner = await screen.findByTestId('recent-devices-banner')
    expect(query).toBe('?state=all')
    expect(within(banner).getByRole('heading')).toHaveTextContent('A device was approved through AMP in the last 24 hours')
    const rows = within(banner).getAllByTestId('recent-device')
    expect(rows).toHaveLength(1)
    expect(rows[0]).toHaveTextContent('Chrome on Android · jacob-mbp · AMP · approved 2h ago')
    expect(rows[0]).toHaveTextContent('7F3A 91C2 04BE D5E8')
    expect(banner).toHaveTextContent('a laptop that is offline drops it when it reconnects')
  })

  it('renders nothing when no device was approved through AMP', async () => {
    list = [req({ decided_via: 'keyboard' })]
    render(<RecentDevicesBanner />)
    await waitFor(() => expect(query).toBe('?state=all'))
    await new Promise(r => setTimeout(r, 20))
    expect(screen.queryByTestId('recent-devices-banner')).toBeNull()
  })

  it('Revoke calls DELETE /api/sessions/devices/:id and says what happens next', async () => {
    list = [req()]
    render(<RecentDevicesBanner />)
    await userEvent.click(await screen.findByRole('button', { name: 'Revoke Chrome on Android' }))
    expect(await screen.findByRole('status')).toHaveTextContent('Revoked Chrome on Android. Laptops online now have unpinned it; an offline one will when it reconnects.')
    expect(revoked).toEqual(['dev-pixel'])
    expect(screen.queryByRole('button', { name: 'Revoke Chrome on Android' })).toBeNull()
  })

  it('shows the server error when Revoke fails, and keeps the button', async () => {
    list = [req()]
    server.use(http.delete('*/api/sessions/devices/:id', () => HttpResponse.json({ error: 'relay unavailable', code: 'unavailable' }, { status: 503 })))
    render(<RecentDevicesBanner />)
    await userEvent.click(await screen.findByRole('button', { name: 'Revoke Chrome on Android' }))
    expect(await screen.findByRole('alert')).toBeInTheDocument()
    expect(screen.getByRole('button', { name: 'Revoke Chrome on Android' })).toBeEnabled()
  })

  it('shows a device revoked in another browser as Revoked, without a Revoke button', async () => {
    list = [req({ revoked_at_ms: Date.now() - HOUR })]
    render(<RecentDevicesBanner />)
    const row = await screen.findByTestId('recent-device')
    expect(within(row).getByText('Revoked')).toBeInTheDocument()
    expect(within(row).queryByRole('button', { name: 'Revoke Chrome on Android' })).toBeNull()
    // Same visible label as a live row's (it read "Close" before AMP #6364).
    expect(within(row).getByRole('button', { name: 'Dismiss Chrome on Android' })).toHaveTextContent(/^Dismiss$/)
    await userEvent.click(within(row).getByRole('button', { name: 'Dismiss Chrome on Android' }))
    expect(screen.queryByTestId('recent-devices-banner')).toBeNull()
    expect(revoked).toEqual([])
  })

  it('Dismiss hides one device for the browser session', async () => {
    list = [req(), req({ request_id: 'dr_ipad', device_id: 'dev-ipad', device_name: 'Safari on iPad' })]
    const { unmount } = render(<RecentDevicesBanner />)
    await userEvent.click(await screen.findByRole('button', { name: 'Dismiss Chrome on Android' }))
    const rows = screen.getAllByTestId('recent-device')
    expect(rows).toHaveLength(1)
    expect(rows[0]).toHaveTextContent('Safari on iPad')
    expect(revoked).toEqual([])
    unmount()
    // A new page in the same browser session remembers it.
    render(<RecentDevicesBanner />)
    await waitFor(() => expect(screen.getAllByTestId('recent-device')).toHaveLength(1))
  })
})

describe('RecentDevicesList', () => {
  it('shows Revoked for a device revoked from the banner on the same page', async () => {
    list = [req()]
    render(<><RecentDevicesBanner /><RecentDevicesList /></>)
    const banner = await screen.findByTestId('recent-devices-banner')
    await userEvent.click(within(banner).getByRole('button', { name: 'Revoke Chrome on Android' }))
    const row = await screen.findByTestId('approved-device')
    expect(await within(row).findByText('Revoked')).toBeInTheDocument()
    expect(screen.queryByRole('button', { name: 'Revoke Chrome on Android' })).toBeNull()
  })

  it('shows a device revoked server-side as Revoked, without a Revoke button', async () => {
    list = [req({ revoked_at_ms: Date.now() - HOUR }), req({ request_id: 'dr_ipad', device_id: 'dev-ipad', device_name: 'Safari on iPad' })]
    render(<RecentDevicesList />)
    const rows = await screen.findAllByTestId('approved-device')
    const pixel = rows.find(r => r.textContent?.includes('Chrome on Android'))!
    const ipad = rows.find(r => r.textContent?.includes('Safari on iPad'))!
    expect(within(pixel).getByText('Revoked')).toBeInTheDocument()
    expect(within(pixel).queryByRole('button')).toBeNull()
    expect(within(ipad).getByRole('button', { name: 'Revoke Safari on iPad' })).toBeInTheDocument()
  })

  it('lists the last 7 days, with Revoke, even for devices dismissed from the banner', async () => {
    sessionStorage.setItem('amp-recent-devices', JSON.stringify({ 'dev-pixel': { dismissed: true } }))
    list = [req(), req({ request_id: 'dr_old', device_id: 'dev-old', device_name: 'Firefox on Linux', decided_at_ms: Date.now() - 3 * 24 * HOUR })]
    render(<RecentDevicesList />)
    const rows = await screen.findAllByTestId('approved-device')
    expect(rows.map(r => r.textContent)).toEqual([expect.stringContaining('Chrome on Android'), expect.stringContaining('Firefox on Linux')])
    expect(rows[1]).toHaveTextContent('approved 3d ago')
    await userEvent.click(within(rows[1]).getByRole('button', { name: 'Revoke Firefox on Linux' }))
    expect(await within(rows[1]).findByText('Revoked')).toBeInTheDocument()
    expect(revoked).toEqual(['dev-old'])
  })
})
