/**
 * The new device's side of approval through AMP (protocol 7.8.2, 8.5.2): what it asks amp-api,
 * how it builds the signed request, and the words for every way it can end.
 *
 * amp-api, not the relay, is where both the request and the harness key this browser pins come
 * from (7.8.1): the relay can delay an approval, never cause one.
 */
import { api, type DeviceRequestDetail, type HttpError, type RemoteHarness } from '../api/client'
import { newNonce } from './envelope'
import type { DeviceIdentity } from './crypto'
import type { DeviceRequestBody, DeviceRequestMessage } from './protocol'

/** The requesting page polls its request this often (7.8.2). */
export const DEVICE_REQUEST_POLL_MS = 3_000
/** A request lives 10 minutes on amp-api (7.8.3); used when the 201 doesn't say. */
export const DEVICE_REQUEST_TTL_MS = 10 * 60_000

/** The calls the waiting screen makes to amp-api. Tests and the dev mock swap it. */
export interface DeviceApprovalApi {
  listHarnesses(): Promise<RemoteHarness[]>
  createRequest(msg: DeviceRequestMessage): Promise<{ request_id: string; state: string; expires_at_ms: number }>
  getRequest(id: string): Promise<DeviceRequestDetail>
  /** The caller's requests of the last 7 days (`?state=all`), to take up one of this device's again (AMP #6409). */
  listRequests(): Promise<DeviceRequestDetail[]>
  /** The owner approves a request (8.5.2): from the waiting screen, for this very device (AMP #6409). */
  approveRequest(id: string): Promise<void>
  /** The requester gives up (`DELETE`, best effort). `leaving`: the page is going away, so the call must outlive it. */
  cancelRequest(id: string, leaving?: boolean): Promise<void>
}

export const httpDeviceApproval: DeviceApprovalApi = {
  listHarnesses: () => api.listRemoteHarnesses(),
  createRequest: msg => api.createDeviceRequest(msg),
  getRequest: id => api.getDeviceRequest(id),
  listRequests: () => api.listRecentDeviceRequests(),
  approveRequest: async id => { await api.approveDeviceRequest(id) },
  async cancelRequest(id, leaving) {
    if (leaving) {
      // A normal fetch is cut off by the unload; keepalive lets the DELETE finish (7.8.2: leaving cancels).
      await fetch(`/api/remote/device-requests/${encodeURIComponent(id)}`, { method: 'DELETE', keepalive: true, redirect: 'manual' }).catch(() => {})
      return
    }
    await api.cancelDeviceRequest(id)
  },
}

/** The 10 members of 7.8.2, for this device and session. `request_id` has a pairing_id's format (section 2). */
export function buildDeviceRequest(i: {
  session_id: string; harness_id: string; device: DeviceIdentity; device_name: string; ts?: number
}): DeviceRequestBody {
  return {
    type: 'device_request', v: 1,
    request_id: newNonce(),
    session_id: i.session_id, harness_id: i.harness_id,
    device_id: i.device.device_id, device_pub: i.device.device_pub,
    device_name: i.device_name,
    ts: i.ts ?? Date.now(), nonce: newNonce(),
  }
}

/** The error code amp-api sent, if any. */
export const errorCode = (e: unknown): string | undefined => (e as HttpError | undefined)?.code

/**
 * Why AMP approval can't be used for this laptop, so the page offers link pairing instead:
 * the laptop has no record in AMP, the org or laptop approves at the keyboard only, or AMP's
 * device approval couldn't be reached.
 */
export type NoApproval = 'unregistered' | 'disabled' | 'unavailable'

/** Refusals of POST /api/remote/device-requests that mean "pair from the laptop instead". */
export function noApprovalFor(code: string | undefined): NoApproval | null {
  if (code === 'amp_approval_disabled') return 'disabled'
  if (code === 'harness_unknown') return 'unregistered'
  return null
}

/** Words for a refused create (8.5.2) that isn't a NoApproval; `retry` when trying again can help. */
export function createRefusalText(code: string | undefined, fallback: string): { message: string; retry: boolean } {
  const m: Record<string, { message: string; retry: boolean }> = {
    stale_ts: { message: 'This device\'s clock is more than a minute off. Fix the clock and try again.', retry: true },
    rate_limited: { message: 'Too many device requests for this laptop right now. Wait a minute, then try again.', retry: true },
    audit_unavailable: { message: 'AMP couldn\'t record the request, so it stopped. Try again in a moment.', retry: true },
    duplicate_request: { message: 'AMP already has a request with that id. Try again.', retry: true },
    session_ended: { message: 'This session has ended.', retry: false },
    not_found: { message: 'No such session, or it belongs to someone else.', retry: false },
    wrong_harness: { message: 'AMP says this session runs on another laptop.', retry: false },
    bad_signature: { message: 'AMP couldn\'t check this device\'s signature.', retry: true },
    malformed: { message: 'AMP couldn\'t read this device\'s request. Update AMP and try again.', retry: true },
  }
  return (code && m[code]) || { message: fallback || 'AMP refused the request.', retry: true }
}

/** Words for a request that ended without this device being pinned (7.8.3 states, 7.8.5 codes). */
export function requestEndText(state: string, code?: string | null): { title: string; message: string } {
  if (state === 'denied' || code === 'rejected') return { title: 'Not approved', message: 'The request was denied. Nothing was paired. Ask again only if you meant to use this device.' }
  if (state === 'expired' || code === 'request_expired') return { title: 'The request expired', message: 'Nobody approved it within 10 minutes. Ask again, then approve it in AMP or at the laptop.' }
  if (state === 'revoked') return { title: 'This device was revoked', message: 'It was approved, then revoked in AMP. Ask again only if you meant to use this device.' }
  if (state === 'cancelled') return { title: 'Request cancelled', message: 'Nothing was paired. You can ask again, or pair from the laptop.' }
  const why: Record<string, string> = {
    wrong_user: 'The laptop is signed in to AMP as someone else. Only the person who started the session can add a device.',
    wrong_session: 'The laptop says this request is for another session.',
    wrong_harness: 'The laptop says this request is for another laptop.',
    device_id_mismatch: 'The laptop couldn\'t match this device\'s key to its id.',
    bad_signature: 'The laptop couldn\'t check this device\'s signature.',
    replayed_request: 'The laptop had already seen this request.',
    malformed: 'The laptop couldn\'t read this request.',
    unsupported_version: 'The laptop runs a different harness version. Update AMP and the harness.',
    amp_approval_disabled: 'This laptop only takes new devices paired at its keyboard.',
  }
  return { title: 'Not paired', message: (code && why[code]) || `The laptop couldn't add this device (${code ?? 'failed'}).` }
}

/**
 * Words for an approval whose signed result this page never got (AMP #6409): amp-api says the
 * laptop pinned this device, but the page pins only on the laptop's own signed `pair_result`
 * (7.8.5), and the relay no longer holds it.
 */
export function missedResultText(): { title: string; message: string } {
  return { title: 'Approval not confirmed here', message: 'The laptop added this device, but this page missed its signed confirmation. Ask again and approve once more to finish pairing.' }
}

/** How an owner's approve or deny ended, as an approval card or the waiting screen shows it. */
export type DecisionOutcome =
  | { kind: 'approved' }
  | { kind: 'denied' }
  | { kind: 'final'; message: string }
  | { kind: 'error'; message: string; reauth?: boolean }

/** What a failed decision means to the person, from the server's stable code (also the waiting screen's in-place approve). */
export function decisionFailure(e: unknown): DecisionOutcome {
  const err = e as HttpError
  switch (err?.code) {
    case 'reauth_required':
      return { kind: 'error', reauth: true, message: 'Approving a device needs a recent sign-in. Sign in again, then approve it.' }
    case 'request_expired':
      return { kind: 'final', message: 'This request expired before it was decided. Ask again from the new device.' }
    case 'amp_approval_disabled':
      return { kind: 'final', message: 'Your organization approves new devices on the laptop only: press y in the harness there.' }
    case 'already_decided':
      return { kind: 'final', message: 'This request was already decided, on the laptop or in another tab.' }
    default:
      return { kind: 'error', message: err instanceof Error ? err.message : 'The decision failed. Try again.' }
  }
}
