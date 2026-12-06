/**
 * My Work → My sessions: the caller's live remote-controlled harness sessions.
 * Rendered only when the capability flag says remote control is available.
 */
import { useEffect, useState } from 'react'
import { Link } from 'react-router-dom'
import { MonitorSmartphone } from 'lucide-react'
import { Panel } from '../ui/PageHeader'
import { useRemote } from '../../remote/remote-context'
import { useVisibleInterval } from '../../hooks/useVisibleInterval'
import type { SessionSummary } from '../../remote/types'
import { sessionHostAside, sessionName } from '../../remote/sessionName'

function since(ms: number): string {
  const d = Date.now() - ms
  if (d < 3_600_000) return `${Math.max(1, Math.round(d / 60_000))}m`
  return `${Math.round(d / 3_600_000)}h`
}

export function MySessionsPanel() {
  const { transport } = useRemote()
  const [sessions, setSessions] = useState<SessionSummary[] | null>(null)
  const [error, setError] = useState<string | null>(null)

  // Refresh every 30 s by bumping `refresh`, which reruns the load below. The
  // hook skips it while the tab is hidden (the home page often sits in a
  // background tab) and runs it once when the tab is shown.
  const [refresh, setRefresh] = useState(0)
  useVisibleInterval(() => setRefresh(n => n + 1), 30_000)

  useEffect(() => {
    let live = true
    transport.listSessions()
      // The list also carries sessions that ended in the last 7 days (for the
      // Sessions page's "ended" section); this panel shows only live ones.
      .then(s => { if (live) { setSessions(s.filter(x => x.state !== 'ended')); setError(null) } })
      .catch(e => { if (live) setError(e instanceof Error ? e.message : 'Failed to load sessions') })
    return () => { live = false }
  }, [transport, refresh])

  return (
    <Panel label="My sessions" title={sessions?.length ? 'Remote control' : 'No live sessions'} right={<>{sessions && <span>{sessions.length} live</span>}<Link to="/sessions" className="text-link hover:underline font-sans text-[12px]">All sessions</Link></>}>
      {error && <p className="m-0 px-4 py-3 text-[13px] text-danger-ink">{error}</p>}
      {!error && sessions?.length === 0 && (
        <p className="m-0 px-4 py-4 text-[13px] text-ink-2">Run <code className="font-mono">/remote</code> in the harness on your laptop to drive that session from here or from your phone.</p>
      )}
      {sessions?.map(s => (
        // A full page load (not client-side routing), so the session page gets its strict CSP header.
        <a key={s.session_id} href={`/sessions/${encodeURIComponent(s.session_id)}`}
          className="grid grid-cols-[auto_1fr_auto] gap-x-2.5 gap-y-0.5 items-center px-4 py-2.5 border-t border-line first:border-t-0 hover:bg-surface-2">
          <MonitorSmartphone size={18} className="row-span-2 text-ink" aria-hidden="true" />
          <span className="text-[13px] font-semibold text-ink truncate">{sessionName(s)}</span>
          <span className={`amp-num text-[11px] ${s.online ? 'text-success-ink' : 'text-danger-ink'}`}>{s.online ? 'online' : 'offline'}</span>
          <span className="col-start-2 col-span-2 text-[11.5px] text-ink-2 truncate">
            {sessionHostAside(s) && `${sessionHostAside(s)} · `}{s.project ? s.project.name : 'no project'} · started {since(s.started_at_ms)} ago · key {s.harness_fp_display}
          </span>
        </a>
      ))}
    </Panel>
  )
}
