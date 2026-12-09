/**
 * A new device asking to be approved in AMP (protocol 7.8.2, 8.5.2, AMP #6318), end to end on the
 * session page: the real WebCrypto device key on the browser side, an independent fake amp-api
 * (node:crypto checks of the device request's signature) and a fake laptop that signs its events
 * with keys.json harness-1.
 */
import { cleanup, render, screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { MemoryRouter, Route, Routes } from 'react-router-dom'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { Session, SessionByHarness } from './Session'
import { AuthContext } from '../contexts/auth-context'
import { RemoteProvider } from '../remote/RemoteProvider'
import { memoryStore } from '../remote/deviceStore'
import { webRemoteCrypto } from '../remote/webCrypto'
import { forgetPairingLink } from '../remote/pairingLink'
import { b64uDecode, deviceRequestSigningInput, displayFingerprint, envelopeSigningInput, fingerprint, type DeviceRequestMessage } from '../remote/protocol'
import { RelayError, type EventStreamHandlers, type RelayTransport } from '../remote/transport'
import type { DeviceApprovalApi } from '../remote/deviceRequest'
import type { DeviceRequestDetail, RemoteHarness } from '../api/client'
import type { CommandEnvelope, SessionDetail } from '../remote/types'
import { nodeVerifyES256, SignedHarness, testKey } from '../test/signedHarness'
import type { Me } from '../types'

vi.setConfig({ testTimeout: 15_000 })

const SESSION = 'rs_DeviceApprovalAAAAAAAA'
const harnessKey = testKey('harness-1')
const otherKey = testKey('harness-2')
const me: Me = { subject: 's', email: 'jsims@example.com', name: 'Jacob', roles: [], user_id: 1001,
  capabilities: { remote_control: { available: true, org_ids: [3], reason: null } } }

/** The laptop (relay side) and amp-api (approval side), with what each was asked. */
function fakeAmp(opts: {
  detail?: Partial<SessionDetail>
  harnesses?: RemoteHarness[]
  createError?: { status: number; code: string }
  approveError?: { status: number; code: string }
  /** The requester's DELETE never lands (prod, AMP #6406: none reached Envoy when the page was left). */
  cancelLost?: boolean
  /** The relay's early check refuses every command (5.8), as after a revoke (AMP #6497). */
  relayRefuses?: { status: number; code: string }
  /** The harness answers every command from an unpinned device with a signed `refused` of this code. */
  harnessRefuses?: string
} = {}) {
  const h = new SignedHarness(SESSION)
  const listeners = new Set<EventStreamHandlers>()
  const buffer: string[] = []
  const calls: string[] = []
  const commands: { env: CommandEnvelope; sigOk: boolean }[] = []
  const created: { msg: DeviceRequestMessage; sigOk: boolean; idOk: boolean }[] = []
  const requests = new Map<string, DeviceRequestDetail>()
  const cancelled: string[] = []
  let devicePub: string | null = null
  /** `deliver: false`: the relay buffers the event but no open stream gets it (it skipped it). */
  const publish = async (op: string, body: unknown, device: string | null = null, deliver = true) => {
    const wire = await h.event(op, body, device)
    buffer.push(wire)
    if (deliver) for (const l of listeners) l.onEnvelope(wire)
  }
  const detail: SessionDetail = {
    session_id: SESSION, harness_id: harnessKey.fingerprint, harness_pub: harnessKey.public_raw_b64u, harness_fp_display: harnessKey.fingerprint_display,
    host: 'amp-agent-1', os: 'linux', harness_version: '0.4.0', project: { id: 2, name: 'AMP' }, online: true, viewers: 0,
    started_at_ms: 0, expires_at_ms: 0, last_activity_at_ms: 0, protocol_version: 1, mode: 'daemon', label: '', ...opts.detail,
  }
  const transport: RelayTransport = {
    listSessions: async () => [detail],
    revokeAll: async () => ({ ended: 0, devices_revoked: 0 }),
    getSession: async () => { calls.push('getSession'); return detail },
    openEvents: (_id, from, l) => {
      calls.push('openEvents')
      queueMicrotask(() => {
        l.onOpen()
        l.onRelay({ type: 'attached', online: true, oldest_seq: buffer.length ? 1 : null, latest_seq: buffer.length || null })
        buffer.forEach((w, i) => { if (from == null || i + 1 >= from) l.onEnvelope(w) })
        listeners.add(l)
      })
      return () => { listeners.delete(l) }
    },
    postCommand: async (_id, env) => {
      if (opts.relayRefuses) { commands.push({ env, sigOk: false }); throw new RelayError(opts.relayRefuses.status, opts.relayRefuses.code, 'refused') }
      if (opts.harnessRefuses && devicePub == null) {
        commands.push({ env, sigOk: false })
        await publish('refused', { ref: { device_id: env.device_id, seq: env.seq }, op: env.op, code: opts.harnessRefuses, message: 'no', last_seq: null }, env.device_id)
        return
      }
      const sigOk = devicePub != null && nodeVerifyES256(devicePub, envelopeSigningInput(env), env.sig)
      commands.push({ env, sigOk })
      if (sigOk) await publish('ack', { ref: { device_id: env.device_id, seq: env.seq }, op: env.op, result: 'started', prompt_id: 'p_9', queue_position: null }, env.device_id)
    },
    disconnect: async () => {},
    pair: async () => { throw new Error('link pairing not expected') },
  }
  const record: RemoteHarness = {
    harness_id: harnessKey.fingerprint, harness_pub: harnessKey.public_raw_b64u, harness_fp_display: harnessKey.fingerprint_display,
    host: 'amp-agent-1', os: 'linux', label: '', mode: 'daemon', first_seen_at_ms: 0, last_seen_at_ms: 0, live_session: null,
  }
  const approval: DeviceApprovalApi = {
    listHarnesses: async () => { calls.push('listHarnesses'); return opts.harnesses ?? [record] },
    createRequest: async msg => {
      calls.push('createRequest')
      if (opts.createError) throw Object.assign(new Error('refused'), opts.createError)
      // amp-api's own checks (8.5.2), with node:crypto rather than the browser's WebCrypto.
      const r = msg.request
      const idOk = await fingerprint(b64uDecode(r.device_pub)) === r.device_id
      const sigOk = nodeVerifyES256(r.device_pub, deviceRequestSigningInput(r), msg.sig)
      created.push({ msg, sigOk, idOk })
      requests.set(r.request_id, {
        request_id: r.request_id, state: 'pending', harness: { harness_id: r.harness_id, host: 'amp-agent-1', label: '' },
        session_id: r.session_id, project: { id: 2, name: 'AMP' }, device_id: r.device_id,
        device_fp_display: await displayFingerprint(b64uDecode(r.device_pub)), device_name: r.device_name, user_agent: 'test',
        created_at_ms: Date.now(), expires_at_ms: Date.now() + 600_000, decided_via: null, decided_at_ms: null, result_code: null,
      })
      return { request_id: r.request_id, state: 'pending', expires_at_ms: Date.now() + 600_000 }
    },
    getRequest: async id => { calls.push('getRequest'); return requests.get(id)! },
    listRequests: async () => { calls.push('listRequests'); return [...requests.values()] },
    approveRequest: async id => {
      calls.push('approveRequest')
      if (opts.approveError) throw Object.assign(new Error('refused'), opts.approveError)
      const r = requests.get(id)!
      if (r.state !== 'pending') throw Object.assign(new Error('decided'), { status: 409, code: 'already_decided' })
      requests.set(id, { ...r, state: 'approved', decided_via: 'ui', decided_at_ms: Date.now() })
      void laptopPins(id)
    },
    cancelRequest: async id => {
      cancelled.push(id)
      const r = requests.get(id)
      if (r && r.state === 'pending' && !opts.cancelLost) requests.set(id, { ...r, state: 'cancelled' })
    },
  }
  /** The laptop runs 7.8.5 on an approved request: pins the device, says so on the stream, then reports `pinned` to amp-api. */
  const laptopPins = async (id: string, deliver = true) => {
    const r = requests.get(id)!
    devicePub = created.find(c => c.msg.request.request_id === id)!.msg.request.device_pub
    await publish('pair_result', { pairing_id: id, result: 'accepted', code: null, tries_left: null,
      pinned_until_ms: Date.now() + 30 * 86_400_000, via: 'amp' }, r.device_id, deliver)
    requests.set(id, { ...requests.get(id)!, state: 'pinned' })
  }
  /** The owner decides in AMP; on approve the laptop pins the device and says so on the stream (7.8.5). */
  const decide = async (state: 'approved' | 'denied' | 'expired', i = 0, deliver = true) => {
    const { request } = created[i].msg
    requests.set(request.request_id, { ...requests.get(request.request_id)!, state, decided_via: state === 'expired' ? null : 'ui', decided_at_ms: Date.now() })
    if (state === 'approved') await laptopPins(request.request_id, deliver)
  }
  const inject = (wire: string) => { for (const l of listeners) l.onEnvelope(wire) }
  /** The relay's ring loses everything (evicted, or a failover to a replica with an empty buffer). */
  const forgetBuffer = () => { buffer.length = 0 }
  return { transport, approval, calls, created, commands, cancelled, decide, inject, requests, forgetBuffer, publish }
}

function renderPage(amp: ReturnType<typeof fakeAmp>, crypto = webRemoteCrypto(memoryStore())) {
  render(
    <AuthContext.Provider value={{ me, loading: false, error: null, isAdmin: false }}>
      <RemoteProvider deps={{ transport: amp.transport, crypto, mock: false, approval: amp.approval }}>
        <MemoryRouter initialEntries={[`/sessions/${SESSION}`]}>
          <Routes><Route path="/sessions/:sessionId" element={<Session />} /></Routes>
        </MemoryRouter>
      </RemoteProvider>
    </AuthContext.Provider>,
  )
  return crypto
}

afterEach(() => forgetPairingLink())

describe('a new device asks for approval in AMP (protocol 7.8.2)', () => {
  it('sends a request signed by its device key, shows its key, and opens the session once approved', async () => {
    const user = userEvent.setup()
    const amp = fakeAmp()
    const crypto = renderPage(amp)

    expect(await screen.findByText('Waiting for approval')).toBeInTheDocument()
    await waitFor(() => expect(amp.created).toHaveLength(1))
    const { msg, sigOk, idOk } = amp.created[0]
    expect(sigOk).toBe(true)
    expect(idOk).toBe(true)
    expect(Object.keys(msg.request).sort()).toEqual(['device_id', 'device_name', 'device_pub', 'harness_id', 'nonce', 'request_id', 'session_id', 'ts', 'type', 'v'])
    expect(msg.request).toMatchObject({ type: 'device_request', v: 1, session_id: SESSION, harness_id: harnessKey.fingerprint })
    expect(msg.request.request_id).toMatch(/^[A-Za-z0-9_-]{22}$/)
    // The stream was open before the request went out, so the result can't be missed.
    expect(amp.calls.indexOf('openEvents')).toBeLessThan(amp.calls.indexOf('createRequest'))

    // The key it shows is the one AMP's approval card shows (device_fp_display).
    const key = screen.getByTestId('device-key')
    expect(key.textContent).toBe(amp.requests.get(msg.request.request_id)!.device_fp_display)
    await screen.findByText(/Waiting… asked/)
    // A daemon has no keyboard: the page doesn't send anyone to press y.
    expect(screen.queryByText('y')).toBeNull()

    await amp.decide('approved')
    await screen.findByText('Laptop online')
    expect(await crypto.harnessPin(harnessKey.fingerprint)).toMatchObject({ harness_id: harnessKey.fingerprint, harness_pub: harnessKey.public_raw_b64u })

    await user.type(screen.getByLabelText('Message'), 'status?{Enter}')
    await waitFor(() => expect(amp.commands).toHaveLength(1))
    expect(amp.commands[0].sigOk).toBe(true)
    expect(amp.commands[0].env.device_id).toBe(msg.request.device_id)
    expect(amp.cancelled).toEqual([]) // an approved request is never cancelled on the way out
  })

  it('pins the key from AMP\'s harness record, never the relay\'s (7.8.5, T-R-1)', async () => {
    // The relay hands over another key for the right harness id; amp-api's record is the real one.
    const amp = fakeAmp({ detail: { harness_pub: otherKey.public_raw_b64u } })
    const crypto = renderPage(amp)
    await waitFor(() => expect(amp.created).toHaveLength(1))
    await amp.decide('approved')
    await waitFor(async () => expect(await crypto.harnessPin(harnessKey.fingerprint)).not.toBeNull())
    expect((await crypto.harnessPin(harnessKey.fingerprint))!.harness_pub).toBe(harnessKey.public_raw_b64u)
  })

  it('shows the laptop key it pins from AMP\'s record, not the relay\'s display key (AMP #6329)', async () => {
    const amp = fakeAmp({ detail: { harness_pub: otherKey.public_raw_b64u, harness_fp_display: otherKey.fingerprint_display } })
    renderPage(amp)
    expect(await screen.findByTestId('laptop-key')).toHaveTextContent(`Agent key ${harnessKey.fingerprint_display}`) // a daemon (#6497: no laptop wording)
    expect(screen.queryByText(new RegExp(otherKey.fingerprint_display))).toBeNull()
  })

  it('drops a forged pair_result and keeps waiting', async () => {
    const amp = fakeAmp()
    const crypto = renderPage(amp)
    await waitFor(() => expect(amp.created).toHaveLength(1))
    const r = amp.created[0].msg.request
    const forger = new SignedHarness(SESSION, 'harness-2')
    amp.inject(await forger.event('pair_result', { pairing_id: r.request_id, result: 'accepted', code: null, tries_left: null,
      pinned_until_ms: Date.now() + 1e9 }, r.device_id, { harness_id: harnessKey.fingerprint, seq: 1 }))
    expect(await screen.findByText(/Untrusted data from the relay was dropped/)).toBeInTheDocument()
    expect(screen.getByText('Waiting for approval')).toBeInTheDocument()
    expect(await crypto.harnessPin(harnessKey.fingerprint)).toBeNull()
  })

  it('says so when the request is denied, and can ask again', async () => {
    const user = userEvent.setup()
    const amp = fakeAmp()
    const crypto = renderPage(amp)
    await waitFor(() => expect(amp.created).toHaveLength(1))
    await amp.decide('denied')
    expect(await screen.findByText('Not approved', {}, { timeout: 6_000 })).toBeInTheDocument()
    expect(await crypto.harnessPin(harnessKey.fingerprint)).toBeNull()
    await user.click(screen.getByRole('button', { name: 'Ask again' }))
    await waitFor(() => expect(amp.created).toHaveLength(2))
    expect(amp.created[1].msg.request.request_id).not.toBe(amp.created[0].msg.request.request_id)
    expect(amp.created[1].sigOk).toBe(true)
  })

  it('says so when the request expires', async () => {
    const amp = fakeAmp()
    renderPage(amp)
    await waitFor(() => expect(amp.created).toHaveLength(1))
    await amp.decide('expired')
    expect(await screen.findByText('The request expired', {}, { timeout: 6_000 })).toBeInTheDocument()
    expect(screen.getByRole('button', { name: 'Ask again' })).toBeInTheDocument()
  })

  it('cancels the request on Cancel and stops polling', async () => {
    const user = userEvent.setup()
    const amp = fakeAmp()
    renderPage(amp)
    await waitFor(() => expect(amp.created).toHaveLength(1))
    await screen.findByText(/Waiting… asked/)
    await user.click(screen.getByRole('button', { name: 'Cancel request' }))
    expect(await screen.findByText('Request cancelled')).toBeInTheDocument()
    expect(amp.cancelled).toEqual([amp.created[0].msg.request.request_id])
    const polls = amp.calls.filter(c => c === 'getRequest').length
    await new Promise(r => setTimeout(r, 3_500))
    expect(amp.calls.filter(c => c === 'getRequest').length).toBe(polls)
  })

  it('opens the session when it comes back after an approval made while no page listened, with no second request (AMP #6409)', async () => {
    // The same-tab loop: the page is left to approve the device elsewhere in the same tab (its
    // stream closes, and in prod its DELETE never arrived), the laptop's signed result goes to
    // nobody, and the session page opened again used to ask anew.
    const amp = fakeAmp({ cancelLost: true })
    const crypto = renderPage(amp)
    await waitFor(() => expect(amp.created).toHaveLength(1))
    await screen.findByText(/Waiting… asked/)
    cleanup()
    await amp.decide('approved')
    expect(await crypto.harnessPin(harnessKey.fingerprint)).toBeNull()

    renderPage(amp, crypto)
    await screen.findByText('Laptop online')
    expect(amp.created).toHaveLength(1)
    expect(amp.calls).not.toContain('approveRequest')
    // Pinned from the laptop's signed pair_result, read back from the relay's buffer, with AMP's key.
    expect((await crypto.harnessPin(harnessKey.fingerprint))!.harness_pub).toBe(harnessKey.public_raw_b64u)
  })

  it('takes up its own pending request on return instead of asking again', async () => {
    const amp = fakeAmp({ cancelLost: true })
    const crypto = renderPage(amp)
    await waitFor(() => expect(amp.created).toHaveLength(1))
    await screen.findByText(/Waiting… asked/)
    cleanup()
    renderPage(amp, crypto)
    await screen.findByText(/Waiting… asked/)
    await waitFor(() => expect(amp.calls.filter(c => c === 'listRequests')).toHaveLength(2))
    expect(amp.created).toHaveLength(1)
    await amp.decide('approved')
    await screen.findByText('Laptop online')
  })

  it('finishes pairing when the poll says pinned and the stream skipped the result', async () => {
    const amp = fakeAmp()
    const crypto = renderPage(amp)
    await waitFor(() => expect(amp.created).toHaveLength(1))
    await amp.decide('approved', 0, false)
    await screen.findByText('Laptop online', {}, { timeout: 8_000 })
    expect(amp.created).toHaveLength(1)
    expect(await crypto.harnessPin(harnessKey.fingerprint)).not.toBeNull()
  })

  it('never pins on amp-api\'s pinned state alone: without the signed result it asks again (7.8.5)', async () => {
    const amp = fakeAmp()
    const crypto = renderPage(amp)
    await waitFor(() => expect(amp.created).toHaveLength(1))
    await amp.decide('approved', 0, false)
    amp.forgetBuffer()
    expect(await screen.findByText('Approval not confirmed here', {}, { timeout: 10_000 })).toBeInTheDocument()
    expect(await crypto.harnessPin(harnessKey.fingerprint)).toBeNull()
    expect(screen.getByRole('button', { name: 'Ask again' })).toBeInTheDocument()
  })

  it('approves this device from its own waiting screen and opens the session in the same page (AMP #6409)', async () => {
    const user = userEvent.setup()
    const amp = fakeAmp()
    const crypto = renderPage(amp)
    await waitFor(() => expect(amp.created).toHaveLength(1))
    await user.click(await screen.findByRole('button', { name: 'Approve this device' }))
    await screen.findByText('Laptop online')
    expect(amp.calls.filter(c => c === 'approveRequest')).toHaveLength(1)
    expect(amp.created).toHaveLength(1)
    expect(amp.cancelled).toEqual([])
    expect(await crypto.harnessPin(harnessKey.fingerprint)).not.toBeNull()
  })

  it('asks for a fresh sign-in when approving in place needs one (8.5.2 reauth_required)', async () => {
    const user = userEvent.setup()
    const amp = fakeAmp({ approveError: { status: 403, code: 'reauth_required' } })
    renderPage(amp)
    await user.click(await screen.findByRole('button', { name: 'Approve this device' }))
    expect(await screen.findByRole('alert')).toHaveTextContent(/needs a recent sign-in/)
    expect(screen.getByRole('link', { name: 'Sign in again' })).toBeInTheDocument()
    expect(screen.getByText('Waiting for approval')).toBeInTheDocument()
  })

  it('explains keyboard pairing when the org turned AMP approval off', async () => {
    const amp = fakeAmp({ createError: { status: 403, code: 'amp_approval_disabled' } })
    renderPage(amp)
    expect(await screen.findByText('Pair this device from the laptop')).toBeInTheDocument()
    expect(screen.getByTestId('no-approval-reason').textContent).toMatch(/only at the laptop's keyboard/)
    expect(screen.getByLabelText('Pairing link')).toBeInTheDocument()
  })

  it('asks nothing for a laptop AMP has no matching record of', async () => {
    // No record at all, then a record whose key doesn't hash to the id.
    for (const harnesses of [[], [{ ...fakeAmpRecord(), harness_pub: otherKey.public_raw_b64u }]]) {
      const amp = fakeAmp({ harnesses })
      renderPage(amp)
      expect(await screen.findByText(/hasn't registered with AMP/)).toBeInTheDocument()
      expect(amp.calls).not.toContain('createRequest')
      expect(screen.getByLabelText('Pairing link')).toBeInTheDocument()
      cleanup()
    }
  })
})

function fakeAmpRecord(): RemoteHarness {
  return { harness_id: harnessKey.fingerprint, harness_pub: harnessKey.public_raw_b64u, harness_fp_display: harnessKey.fingerprint_display,
    host: 'amp-agent-1', os: 'linux', label: '', mode: 'daemon', first_seen_at_ms: 0, last_seen_at_ms: 0, live_session: null }
}

describe('/sessions/h/:harness_id (protocol 8.3 by-harness)', () => {
  function renderByHarness(transport: Partial<RelayTransport>, harnessId = harnessKey.fingerprint) {
    render(
      <AuthContext.Provider value={{ me, loading: false, error: null, isAdmin: false }}>
        <RemoteProvider deps={{ transport: transport as RelayTransport, crypto: webRemoteCrypto(memoryStore()), mock: false }}>
          <MemoryRouter initialEntries={[`/sessions/h/${harnessId}`]}>
            <Routes><Route path="/sessions/h/:harnessId" element={<SessionByHarness />} /></Routes>
          </MemoryRouter>
        </RemoteProvider>
      </AuthContext.Provider>,
    )
  }

  it('loads the agent\'s newest live session with a full page load', async () => {
    const replace = vi.fn()
    vi.stubGlobal('location', { ...window.location, replace })
    try {
      const asked: string[] = []
      renderByHarness({ sessionByHarness: async id => { asked.push(id); return SESSION } })
      await waitFor(() => expect(replace).toHaveBeenCalledWith(`/sessions/${SESSION}`))
      expect(asked).toEqual([harnessKey.fingerprint])
    } finally { vi.unstubAllGlobals() }
  })

  it('says so when the agent has no live session', async () => {
    renderByHarness({ sessionByHarness: async () => { throw new RelayError(404, 'not_found', 'Not found') } })
    expect(await screen.findByText('No live session')).toBeInTheDocument()
  })
})

/**
 * The browser still holds the harness's pin, but the harness no longer knows the device: the person
 * revoked it and the daemon came back in a new session with devices:0 (prod 2026-12-08, AMP #6497).
 * The page used to stay read-only with "Couldn't load the history: The laptop doesn't know this
 * browser"; an installed PWA can't clear its storage to get out of it.
 */
describe('a stored pin the harness no longer honours (AMP #6497)', () => {
  /** A browser that paired with harness-1 (and harness-2) before; returns the crypto and this device's id. */
  async function pairedBefore() {
    const crypto = webRemoteCrypto(memoryStore())
    const until = Date.now() + 20 * 86_400_000
    await crypto.ensureDevice()
    await crypto.pinHarness({ harness_id: harnessKey.fingerprint, harness_pub: harnessKey.public_raw_b64u, host: 'amp-agent-1', pinned_until_ms: until })
    await crypto.pinHarness({ harness_id: otherKey.fingerprint, harness_pub: otherKey.public_raw_b64u, host: 'amp-agent-2', pinned_until_ms: until })
    return crypto
  }
  const helloWithHistory = (amp: ReturnType<typeof fakeAmp>) => amp.publish('hello', {
    harness: { harness_id: harnessKey.fingerprint, harness_pub: harnessKey.public_raw_b64u, host: 'amp-agent-1', os: 'linux', version: '0.6.0' },
    user_id: 1001, ops: ['prompt', 'stop', 'detach', 'history'], started_at_ms: Date.now(), expires_at_ms: null, idle_timeout_s: null,
    status: { busy: false, model: 'm', provider: 'p', cwd: '/w', ticket: null, context: null },
  })

  it('drops the pin and asks for approval when the relay refuses the history request as unknown_device', async () => {
    const amp = fakeAmp({ relayRefuses: { status: 403, code: 'unknown_device' } })
    await helloWithHistory(amp)
    const crypto = await pairedBefore()
    renderPage(amp, crypto)

    // The page opened as paired, sent its signed history request, and the relay said no.
    await waitFor(() => expect(amp.commands.some(c => c.env.op === 'history')).toBe(true))
    // No read-only dead end: a new signed device request and the waiting screen.
    expect(await screen.findByText('Waiting for approval')).toBeInTheDocument()
    await waitFor(() => expect(amp.created).toHaveLength(1))
    expect(amp.created[0].sigOk).toBe(true)
    expect(amp.created[0].msg.request).toMatchObject({ harness_id: harnessKey.fingerprint, session_id: SESSION })
    expect(screen.queryByText(/Couldn't load the history/)).toBeNull()
    // Only this harness's pin went; the other agent's is untouched.
    expect(await crypto.harnessPin(harnessKey.fingerprint)).toBeNull()
    expect(await crypto.harnessPin(otherKey.fingerprint)).not.toBeNull()

    // A daemon's copy sends the person to AMP, never to a laptop.
    const stale = screen.getByTestId('device-stale')
    expect(stale).toHaveTextContent(/approved again in AMP, on My work or Sessions/)
    expect(screen.getByTestId('device-waiting').textContent).not.toMatch(/laptop/i)

    // Approving it re-pins the harness and opens the session.
    await amp.decide('approved')
    await screen.findByText('Laptop online')
    expect(await crypto.harnessPin(harnessKey.fingerprint)).not.toBeNull()
  })

  it('drops the pin when the harness itself refuses this device (a signed refused unknown_device)', async () => {
    const user = userEvent.setup()
    const amp = fakeAmp({ harnessRefuses: 'unknown_device' })
    const crypto = await pairedBefore()
    renderPage(amp, crypto)
    await screen.findByText('Laptop online')
    await user.type(screen.getByLabelText('Message'), 'status?{Enter}')
    expect(await screen.findByText('Waiting for approval')).toBeInTheDocument()
    await waitFor(() => expect(amp.created).toHaveLength(1))
    expect(await crypto.harnessPin(harnessKey.fingerprint)).toBeNull()
    expect(await crypto.harnessPin(otherKey.fingerprint)).not.toBeNull()
  })

  it('keeps the re-approved pin when the stream replays the old signed refusal (AMP #6500)', async () => {
    // After the drop the stream re-attaches from the oldest buffered event, so the harness's signed
    // `refused` of the old pin's command arrives again once the new pin is ready. It answers a
    // command sent under the dropped pin and must not drop the new one.
    const user = userEvent.setup()
    const amp = fakeAmp({ harnessRefuses: 'unknown_device' })
    const crypto = await pairedBefore()
    renderPage(amp, crypto)
    await screen.findByText('Laptop online')
    await user.type(screen.getByLabelText('Message'), 'status?{Enter}')
    expect(await screen.findByText('Waiting for approval')).toBeInTheDocument()
    await waitFor(() => expect(amp.created).toHaveLength(1))
    await amp.decide('approved')
    await screen.findByText('Laptop online', {}, { timeout: 6_000 })
    // Give the replayed refusal time to arrive and (wrongly) drop the pin again.
    await new Promise(r => setTimeout(r, 300))
    expect(screen.queryByTestId('device-waiting')).toBeNull()
    expect(screen.getByText('Laptop online')).toBeInTheDocument()
    expect(await crypto.harnessPin(harnessKey.fingerprint)).not.toBeNull()
    expect(amp.created).toHaveLength(1)

    // A reload replays the whole ring too: still the new pin, still ready.
    cleanup()
    renderPage(amp, crypto)
    await screen.findByText('Laptop online')
    await new Promise(r => setTimeout(r, 300))
    expect(screen.queryByTestId('device-waiting')).toBeNull()
    expect(await crypto.harnessPin(harnessKey.fingerprint)).not.toBeNull()
    expect(amp.created).toHaveLength(1)
  })

  it('on an interactive laptop session, points to the laptop as well (device_expired)', async () => {
    const user = userEvent.setup()
    const amp = fakeAmp({ harnessRefuses: 'device_expired', detail: { mode: 'interactive' } })
    const crypto = await pairedBefore()
    renderPage(amp, crypto)
    await screen.findByText('Laptop online')
    await user.type(screen.getByLabelText('Message'), 'status?{Enter}')
    expect(await screen.findByTestId('device-stale')).toHaveTextContent(/The laptop no longer knows this browser: its pairing ran out/)
    await waitFor(() => expect(amp.created).toHaveLength(1))
  })

  it('keeps the pin on refusals that don\'t mean the device is unknown', async () => {
    const user = userEvent.setup()
    const amp = fakeAmp({ relayRefuses: { status: 429, code: 'rate_limited' } })
    const crypto = await pairedBefore()
    renderPage(amp, crypto)
    await screen.findByText('Laptop online')
    await user.type(screen.getByLabelText('Message'), 'status?{Enter}')
    await screen.findByText(/Too many messages too quickly/)
    expect(screen.queryByText('Waiting for approval')).toBeNull()
    expect(await crypto.harnessPin(harnessKey.fingerprint)).not.toBeNull()
  })
})
