/**
 * amp-api's device-approval routes (protocol 8.5.1, 8.5.2) for the dev mock: the harness record
 * of the mock laptop and an in-memory device request that the mock "owner" decides.
 *
 * `scenario` picks what happens after the request is made:
 *  - `approve` (default): approved in AMP after 6 s; the mock laptop then sends `pair_result`
 *    accepted with `pairing_id` = the request id, and the page opens the session;
 *  - `wait`: stays pending (to look at the waiting screen);
 *  - `deny` / `expire`: denied / expired after 6 s;
 *  - `disabled`: the org approves at the keyboard only (403 amp_approval_disabled);
 *  - `unregistered`: amp-api has no record of the laptop.
 *
 * Dev only: `VITE_REMOTE_MOCK=1 VITE_MOCK_DEVICE=<scenario> npm run dev`, then /sessions/rs_MockSessionAAAAAAAAAAA.
 */
import type { DeviceRequestDetail, RemoteHarness } from '../../api/client'
import type { DeviceApprovalApi } from '../deviceRequest'
import { b64uDecode, displayFingerprint } from '../protocol'
import { MOCK_HARNESS_ID, MOCK_HARNESS_PUB, type MockRelay } from './mockRelay'

export type MockDeviceScenario = 'approve' | 'wait' | 'deny' | 'expire' | 'disabled' | 'unregistered'

const refused = (status: number, code: string, message: string) => Object.assign(new Error(message), { status, code })

export function mockDeviceApproval(relay: MockRelay, scenario: MockDeviceScenario = 'approve', decideAfterMs = 6_000): DeviceApprovalApi & { requests: Map<string, DeviceRequestDetail> } {
  const requests = new Map<string, DeviceRequestDetail>()
  const harness: RemoteHarness = {
    harness_id: MOCK_HARNESS_ID, harness_pub: MOCK_HARNESS_PUB, harness_fp_display: '29CA-E6B5-00C2-66CB',
    host: 'jacobs-mbp', os: 'macos', label: '', mode: 'daemon', first_seen_at_ms: Date.now() - 86_400_000, last_seen_at_ms: Date.now(),
    live_session: { session_id: relay.sessionId, project: { id: 2, name: 'AMP' }, online: true },
  }
  return {
    requests,
    listHarnesses: async () => scenario === 'unregistered' ? [] : [harness],
    async createRequest({ request }) {
      if (scenario === 'disabled') throw refused(403, 'amp_approval_disabled', 'Device approval in AMP is turned off for this organization.')
      if (scenario === 'unregistered') throw refused(409, 'harness_unknown', 'AMP has no record of this harness.')
      const now = Date.now()
      const r: DeviceRequestDetail = {
        request_id: request.request_id, state: 'pending',
        harness: { harness_id: harness.harness_id, host: harness.host, label: harness.label },
        session_id: request.session_id, project: { id: 2, name: 'AMP' },
        device_id: request.device_id, device_fp_display: await displayFingerprint(b64uDecode(request.device_pub)), device_name: request.device_name,
        user_agent: navigator.userAgent, created_at_ms: now, expires_at_ms: now + 10 * 60_000,
        decided_via: null, decided_at_ms: null, result_code: null,
      }
      requests.set(r.request_id, r)
      const decide = (state: string) => {
        const cur = requests.get(r.request_id)
        if (!cur || cur.state !== 'pending') return
        requests.set(r.request_id, { ...cur, state, decided_via: state === 'expired' ? null : 'ui', decided_at_ms: Date.now() })
        if (state === 'approved') {
          // The mock laptop reads the approval and pins the device (7.8.5).
          setTimeout(() => {
            requests.set(r.request_id, { ...requests.get(r.request_id)!, state: 'pinned' })
            relay.emit('pair_result', { pairing_id: r.request_id, result: 'accepted', code: null, tries_left: null,
              pinned_until_ms: Date.now() + 30 * 86_400_000, via: 'amp' }, r.device_id)
          }, 1_500)
        }
      }
      if (scenario === 'approve') setTimeout(() => decide('approved'), decideAfterMs)
      if (scenario === 'deny') setTimeout(() => decide('denied'), decideAfterMs)
      if (scenario === 'expire') setTimeout(() => decide('expired'), decideAfterMs)
      return { request_id: r.request_id, state: 'pending', expires_at_ms: r.expires_at_ms }
    },
    async getRequest(id) {
      const r = requests.get(id)
      if (!r) throw refused(404, 'not_found', 'Not found')
      return r
    },
    listRequests: async () => [...requests.values()],
    async approveRequest(id) {
      const r = requests.get(id)
      if (!r) throw refused(404, 'not_found', 'Not found')
      if (r.state !== 'pending') throw refused(409, 'already_decided', 'Already decided.')
      requests.set(id, { ...r, state: 'approved', decided_via: 'ui', decided_at_ms: Date.now() })
      setTimeout(() => {
        requests.set(id, { ...requests.get(id)!, state: 'pinned' })
        relay.emit('pair_result', { pairing_id: id, result: 'accepted', code: null, tries_left: null,
          pinned_until_ms: Date.now() + 30 * 86_400_000, via: 'amp' }, r.device_id)
      }, 1_500)
    },
    async cancelRequest(id) {
      const r = requests.get(id)
      if (r?.state === 'pending') requests.set(id, { ...r, state: 'cancelled' })
    },
  }
}
