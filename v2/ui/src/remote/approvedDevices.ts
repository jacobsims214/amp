/**
 * Which devices were approved through AMP (protocol 8.5.2, AMP #6319), from the caller's device
 * requests of the last 7 days (GET /api/remote/device-requests?state=all). Used by
 * components/remote/RecentDevicesBanner.
 */
import type { DeviceRequestDetail } from '../api/client'
import { deviceNameFromUA } from './deviceName'

/** One device approved in AMP: its newest standing approval. */
export interface ApprovedDevice {
  device_id: string
  name: string
  host: string
  project: string | null
  fp: string
  approved_at_ms: number
  pinned: boolean
  /** Set when the device was revoked after this approval, in any browser (AMP #6325). */
  revoked_at_ms: number | null
}

/**
 * The devices approved through AMP in `windowMs` before `now`, newest approval first, one row per
 * device. Keyboard approvals (`y` on the laptop) and approvals that never stood (denied, expired,
 * failed) are left out. A device revoked since carries `revoked_at_ms`; the revoke stamps every
 * standing approval it had, so one approved again afterwards reads as live.
 */
export function approvedThroughAmp(list: DeviceRequestDetail[], windowMs: number, now: number): ApprovedDevice[] {
  const byDevice = new Map<string, ApprovedDevice>()
  for (const r of list) {
    if (r.decided_via !== 'ui' || (r.state !== 'approved' && r.state !== 'pinned')) continue
    const at = r.decided_at_ms ?? r.created_at_ms
    if (at < now - windowMs) continue
    const seen = byDevice.get(r.device_id)
    if (seen && seen.approved_at_ms >= at) continue
    byDevice.set(r.device_id, {
      device_id: r.device_id,
      name: r.device_name?.trim() || (r.user_agent ? deviceNameFromUA(r.user_agent) : '') || 'A browser',
      host: r.harness.label?.trim() || r.harness.host,
      project: r.project?.name ?? null,
      fp: r.device_fp_display,
      approved_at_ms: at,
      pinned: r.state === 'pinned',
      revoked_at_ms: r.revoked_at_ms ?? null,
    })
  }
  return [...byDevice.values()].sort((a, b) => b.approved_at_ms - a.approved_at_ms)
}
