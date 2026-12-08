/**
 * /sessions/:sessionId — control a harness session running on your laptop
 * (remote control M1: chat, Stop, tool calls and status). The laptop does the
 * work; AMP only relays. Standalone (no sidebar) so it works on a phone.
 *
 * Served with a strict CSP (src/remote/csp.ts). Links into this page are
 * full page loads so the header applies.
 */
import { useEffect, useId, useLayoutEffect, useRef, useState } from 'react'
import { useParams } from 'react-router-dom'
import { AlertTriangle, ArrowDown, ArrowLeft, History, MonitorSmartphone, MoreHorizontal, RotateCcw, ScanLine, Unplug } from 'lucide-react'
import { useAuth } from '../hooks/useAuth'
import { remoteAvailable, useRemote } from '../remote/remote-context'
import { acceptPairingLink } from '../remote/pairingLink'
import { useRemoteSession } from '../remote/useRemoteSession'
import { RelayError } from '../remote/transport'
import { endReasonText, isBusy, type HistoryState, type TranscriptItem } from '../remote/session'
import type { SessionDetail, SessionStatus } from '../remote/types'
import { sessionHostAside, sessionName } from '../remote/sessionName'
import { BandLoader } from '../components/brand/BandLoader'
import { PairingPanel } from '../components/remote/PairingPanel'
import { DeviceApprovalCards } from '../components/remote/DeviceApproval'
import { DeviceWaiting } from '../components/remote/DeviceWaiting'
import { AnswerCard, NeedsYouStrip, PlanApprovalCard } from '../components/remote/AnswerCard'
import { needsYou } from '../remote/needsYou'
import { ConfirmButton } from '../components/ui/ConfirmButton'
import { Skeleton } from '../components/ui/Skeleton'
import { useDelayedFlag } from '../hooks/useDelayedFlag'
import {
  AmpConnectionBadge, Banner, Composer, HeaderFacts, OutgoingRow, PresenceBadge, QueueStrip, StatusLine, TicketChip, TicketLine, ToolGroup,
  TranscriptRow, WorkerChips, WorkingLine,
} from '../components/remote/SessionParts'
import { groupRows, useNow, type Row } from '../remote/transcriptView'

const SESSION_ID = /^rs_[A-Za-z0-9_-]{22}$/

/** Where the visible part of the page is while a soft keyboard covers the rest: its height and how
 *  far the browser has panned it down. `null` when no keyboard is up. */
type KeyboardBox = { height: number; top: number } | null

/**
 * Whether a soft keyboard is covering the screen, read the only way a browser reports it:
 * `visualViewport` shrinks while `window.innerHeight` (the layout viewport) does not. A `window`
 * resize listener would never fire — the page size doesn't change when a phone keyboard opens.
 *
 * The layout viewport's width rules it out above 1024px: a desktop has no soft keyboard, so a
 * shrunken visual viewport there can only be a pinch-zoom, which should not cost the status line.
 *
 * It also returns the visible box (#6263, keyboard-aware composer): iOS Safari and Chrome's
 * default `resizes-visual` mode leave the layout viewport — and so `100dvh` — full height under the
 * keyboard, which would put the composer behind it. The frame sizes itself to this box instead, so
 * the dock rides on top of the keyboard and the transcript is what gives up the room.
 */
function useKeyboardOpen(): KeyboardBox {
  const [box, setBox] = useState<KeyboardBox>(null)
  useEffect(() => {
    const vv = window.visualViewport
    if (!vv) return
    const read = () => {
      const layout = window.innerHeight
      // A soft keyboard takes roughly a third of the screen or more; a URL bar or a pinch-zoom by a
      // few percent never crosses this. With no `visualViewport` at all (older browsers), never.
      const open = window.innerWidth <= 1024 && layout > 0 && vv.height < layout * 0.7
      const next = open ? { height: Math.round(vv.height), top: Math.max(0, Math.round(vv.offsetTop)) } : null
      setBox(b => b === next || (b && next && b.height === next.height && b.top === next.top) ? b : next)
    }
    read()
    vv.addEventListener('resize', read)
    // The browser pans the visual viewport to keep the caret in view; the frame follows it.
    vv.addEventListener('scroll', read)
    return () => { vv.removeEventListener('resize', read); vv.removeEventListener('scroll', read) }
  }, [])
  return box
}

/** The header's ⋯ menu: on a phone it is where Disconnect lives, so the header stays one row
 *  (audit #3026 F4: three header rows plus the ticket strip were 157px of chrome). Two steps, as
 *  the header's own Disconnect has always been — a deliberate tap, then the confirm. */
function SessionMenu({ onDisconnect }: { onDisconnect: () => void }) {
  const [open, setOpen] = useState(false)
  const [confirming, setConfirming] = useState(false)
  const wrap = useRef<HTMLDivElement>(null)
  // Close on a tap outside the menu, or Escape. Both listeners exist only while it is open.
  useEffect(() => {
    if (!open) return
    const onDown = (e: MouseEvent) => { if (!wrap.current?.contains(e.target as Node)) setOpen(false) }
    const onKey = (e: KeyboardEvent) => { if (e.key === 'Escape') { e.preventDefault(); setOpen(false) } }
    document.addEventListener('mousedown', onDown)
    document.addEventListener('keydown', onKey)
    return () => { document.removeEventListener('mousedown', onDown); document.removeEventListener('keydown', onKey) }
  }, [open])
  const close = () => { setOpen(false); setConfirming(false) }
  return (
    <div ref={wrap} className="relative shrink-0 sm:hidden">
      <button type="button" onClick={() => setOpen(o => !o)} aria-haspopup="menu" aria-expanded={open}
        aria-label="Session menu" title="More" data-testid="session-menu"
        className="inline-flex items-center justify-center w-9 h-8 border border-line-str bg-surface text-ink-2 hover:bg-surface-3 hover:text-ink focus-visible:outline-2 focus-visible:outline-accent">
        <MoreHorizontal size={15} aria-hidden="true" />
      </button>
      {open && (
        <div role="menu" aria-label="Session actions" data-testid="session-menu-panel"
          className="absolute right-0 top-[calc(100%+4px)] z-30 min-w-[190px] p-1 bg-surface border border-line"
          style={{ borderRadius: 3, boxShadow: '0 8px 24px color-mix(in srgb, var(--ink) 16%, transparent)' }}>
          {!confirming ? (
            <button role="menuitem" type="button" onClick={() => setConfirming(true)}
              className="flex items-center gap-2 w-full min-h-11 text-left px-2.5 py-2 text-[12.5px] text-danger-ink hover:bg-surface-3">
              <Unplug size={13} aria-hidden="true" />Disconnect
            </button>
          ) : (
            <div className="flex gap-1.5 p-1">
              <button type="button" className="amp-btn amp-btn-sm amp-btn-accent flex-1 min-h-11"
                onClick={() => { close(); onDisconnect() }}>Disconnect now</button>
              <button type="button" className="amp-btn amp-btn-sm amp-btn-ghost min-h-11" onClick={() => setConfirming(false)}>Cancel</button>
            </div>
          )}
        </div>
      )}
    </div>
  )
}

/**
 * The page frame. From `sm` up it is the header it has always been: back, host and facts, then the
 * right-hand cluster, wrapping when it must. On a phone it is one row — back, host, the right
 * cluster held on the same line — plus, when there is one, the ticket as a chip on the second row.
 * `sm:contents` hands the row's children back to the header's own flex line, so the desktop header
 * keeps its exact markup and wrapping.
 */
function Frame({ title, children, right, sub, ticket, keyboard = null }: {
  title: React.ReactNode; children: React.ReactNode; right?: React.ReactNode; sub?: React.ReactNode; ticket?: React.ReactNode
  /** The visible box while a phone keyboard is up: the frame takes exactly it (see useKeyboardOpen). */
  keyboard?: KeyboardBox
}) {
  // `data-remote-session` scopes index.css's no-pull-to-refresh rule to this page.
  const box = keyboard ? { height: keyboard.height, transform: keyboard.top ? `translateY(${keyboard.top}px)` : undefined } : undefined
  return (
    <div className="flex flex-col h-dvh bg-bg" style={box} data-remote-session="">
      {/* An installed app (standalone, viewport-fit=cover) draws under the status bar and, in
          landscape, beside the notch: the header pads by the safe-area insets (0 in a browser tab),
          the approved mockup's PWA rule. Only this page does, which is why the status bar style
          stays `default` (KB how-to/ui-pwa-manifest-and-installability-check.md). */}
      <header className="shrink-0 bg-surface border-b border-line px-safe-3 sm:px-safe-5 pt-[calc(0.375rem+env(safe-area-inset-top))] pb-1.5 sm:pt-[calc(0.5rem+env(safe-area-inset-top))] sm:pb-2 flex items-center gap-x-3 gap-y-1 flex-wrap">
        <div className="flex items-center gap-x-2 gap-y-1 min-w-0 w-full sm:contents">
          {/* Full page loads: this page has its own strict CSP, the rest of the app doesn't. */}
          <a href="/sessions" className="amp-btn amp-btn-ghost amp-btn-sm shrink-0 min-h-8 min-w-9" aria-label="All sessions"><ArrowLeft size={14} /><span className="hidden sm:inline">Sessions</span></a>
          <div className="min-w-0 flex-1 flex flex-col gap-x-2.5 gap-y-0 sm:flex-row sm:items-baseline sm:flex-none sm:flex-wrap" data-testid="header-title">
            {/* On a phone the title block is a column: the label on top, the project on its own
                line under it (#6360). Side by side, the project was squeezed to 0-5px — a stray
                "R" — by a long label (#6336 ellipsizes that label instead of running it under the
                status pill). Each line now has the block's full width, so each ellipsizes on its
                own. From `sm` up the block is the row it always was (baseline, wrapping), the host
                keeps `shrink-0` and the facts box is `contents`: the desktop header is unchanged. */}
            <h1 className="amp-heading m-0 text-[15px] sm:text-[17px] text-ink min-w-0 shrink sm:shrink-0 overflow-hidden inline-flex items-center gap-1.5"><MonitorSmartphone size={15} className="shrink-0 self-center" aria-hidden="true" /><span className="truncate min-w-0">{title}</span></h1>
            {sub && <div className="flex items-baseline min-w-0 empty:hidden sm:contents">{sub}</div>}
          </div>
          {right && <div className="ml-auto flex items-center gap-1.5 sm:gap-2 flex-nowrap shrink-0 sm:flex-wrap sm:shrink">{right}</div>}
        </div>
        {ticket && <div className="flex items-center gap-2 min-w-0 w-full pl-[42px] sm:hidden">{ticket}</div>}
      </header>
      {/* The page's one <main> (#6368, Lighthouse landmark-one-main): everything under the header —
          banners, transcript and the composer dock. A flex column that takes the rest of the frame,
          so the transcript's flex-1 and the dock's shrink-0 rows size exactly as they did. */}
      <main className="flex-1 min-h-0 flex flex-col">
        {children}
      </main>
    </div>
  )
}

function Message({ title, children }: { title: string; children: React.ReactNode }) {
  return (
    <Frame title="Remote session">
      <div className="py-5 px-[calc(1.25rem+env(safe-area-inset-left))] sm:p-8 max-w-[560px]">
        <span className="amp-label">Remote control</span>
        <h2 className="amp-heading m-0 mt-2 text-[20px] text-ink">{title}</h2>
        <div className="text-[13.5px] text-ink-2 mt-2 leading-relaxed grid gap-2">{children}</div>
      </div>
    </Frame>
  )
}

export function Session() {
  const { sessionId = '' } = useParams()
  const { me, loading } = useAuth()
  const deps = useRemote()
  if (loading) return <div className="flex justify-center py-16"><BandLoader label="Loading" /></div>
  if (!remoteAvailable(me, deps)) {
    return <Message title="Remote control isn't available">
      <p className="m-0">Remote control of harness sessions is off on this AMP server or for your organization. An org admin can turn it on in the org's settings.</p>
    </Message>
  }
  // The page takes only the session id from its URL (T-UI-8).
  if (!SESSION_ID.test(sessionId)) return <Message title="No such session"><p className="m-0">That isn't a remote session link.</p></Message>
  return <SessionView sessionId={sessionId} />
}

/** A harness id is fp(harness_pub): 32 bytes, b64u (protocol 2). */
const HARNESS_ID = /^[A-Za-z0-9_-]{43}$/

/**
 * /sessions/h/:harnessId — a daemon's stable address (protocol 8.3 `by-harness`, 12.6). A daemon
 * that restarts in a new remote session keeps this address: the page asks the relay for the
 * owner's newest live proven session of that harness and loads it with a full page load (the key
 * gate and the strict CSP, keyGate.ts). A browser that isn't paired with the harness then asks for
 * approval in AMP there (DeviceWaiting, protocol 7.8.2).
 */
export function SessionByHarness() {
  const { harnessId = '' } = useParams()
  const { me, loading } = useAuth()
  const deps = useRemote()
  const [missing, setMissing] = useState<string | null>(null)
  const valid = HARNESS_ID.test(harnessId)
  const available = !loading && remoteAvailable(me, deps)
  useEffect(() => {
    if (!available || !valid) return
    let cancelled = false
    const t = deps.transport
    const lookup = t.sessionByHarness
      ? t.sessionByHarness(harnessId)
      : Promise.reject(new Error('This AMP can\'t look up an agent\'s session yet.'))
    lookup.then(id => {
      if (cancelled) return
      if (!SESSION_ID.test(id)) { setMissing('AMP answered with something that isn\'t a session.'); return }
      window.location.replace(`/sessions/${id}`)
    }, e => {
      if (cancelled) return
      setMissing(e instanceof RelayError && e.status === 404
        ? 'This agent has no live session right now. It may be stopped or still starting; this address works again once it is running.'
        : e instanceof Error ? e.message : 'Couldn\'t look up the agent\'s session.')
    })
    return () => { cancelled = true }
  }, [available, valid, harnessId, deps.transport])

  if (loading) return <div className="flex justify-center py-16"><BandLoader label="Loading" /></div>
  if (!remoteAvailable(me, deps)) {
    return <Message title="Remote control isn't available">
      <p className="m-0">Remote control of harness sessions is off on this AMP server or for your organization. An org admin can turn it on in the org's settings.</p>
    </Message>
  }
  if (!valid) return <Message title="No such agent"><p className="m-0">That isn't an agent's session link.</p></Message>
  if (missing) return <Message title="No live session"><p className="m-0">{missing}</p><p className="m-0"><a className="underline" href="/sessions">All sessions</a></p></Message>
  return <Frame title="Remote session"><div className="flex justify-center py-16"><BandLoader label="Finding the agent's session" /></div></Frame>
}

function SessionView({ sessionId }: { sessionId: string }) {
  const { phase, state, sendPrompt, resend, sendSlash, sendAnswer, attach, showLocal, commands, stop, disconnect, paired, retryLoad, streamPause, reattach, canSign, historyOn, loadOlder, retryHistory } = useRemoteSession(sessionId)
  const scroller = useRef<HTMLDivElement>(null)
  const stick = useRef(true)
  // Mirrors `stick` for the render: the jump-to-latest pill shows while the reader is away from the bottom.
  const [atBottom, setAtBottom] = useState(true)
  /** The last item the reader had seen when they left the bottom: the pill counts what came after it. */
  const [seenKey, setSeenKey] = useState<string | null>(null)
  const items = useRef<TranscriptItem[]>(state.items)
  useLayoutEffect(() => { items.current = state.items })
  /** Where the reader was when they asked for an older page, so the prepend doesn't move what they see. */
  const anchor = useRef<{ height: number; top: number } | null>(null)
  const lastTop = useRef(0)
  const older = useRef(() => {})
  useLayoutEffect(() => {
    older.current = () => {
      const el = scroller.current
      const h = state.history
      if (!el || !historyOn || h.loading || !h.loaded || !h.cursor) return
      anchor.current = { height: el.scrollHeight, top: el.scrollTop }
      loadOlder()
    }
  })
  const busy = isBusy(state)
  // A phone keyboard covers the bottom of the screen; what it covers should be the rows a person is
  // not using while typing (audit #3026 F2/F6, the approved mockup's keyboard state). Called up here
  // with the other hooks: the render has early returns below, and a hook may never come after one.
  const keyboard = useKeyboardOpen()
  // Live timers (thinking, running calls, workers, the working line, uptime) tick once a second.
  const now = useNow(phase.kind === 'ready')

  // Follow the bottom while the reader is there; leave them alone if they scrolled up. An older page
  // lands above what they are reading, so the scroll position moves down by exactly what was added
  // (6.6.5): rows that arrive below while it loads don't move the reader, so the anchor follows them.
  useLayoutEffect(() => {
    const el = scroller.current
    if (!el) return
    if (anchor.current) {
      if (state.history.loading === 'older') { anchor.current = { height: el.scrollHeight, top: el.scrollTop }; return }
      el.scrollTop = anchor.current.top + (el.scrollHeight - anchor.current.height)
      lastTop.current = el.scrollTop
      anchor.current = null
      return
    }
    if (stick.current) el.scrollTop = el.scrollHeight
  }, [state.items, state.outgoing, state.history.loading])
  useEffect(() => {
    const el = scroller.current
    if (!el) return
    const onScroll = () => {
      const near = el.scrollHeight - el.scrollTop - el.clientHeight < 80
      stick.current = near
      setAtBottom(near)
      setSeenKey(k => near ? null : k ?? items.current.at(-1)?.key ?? '')
      // Scrolling up into the top loads the next older page (one per arrival at the top, never a loop).
      const up = el.scrollTop < lastTop.current
      lastTop.current = el.scrollTop
      if (up && el.scrollTop < 48) older.current()
    }
    el.addEventListener('scroll', onScroll, { passive: true })
    return () => el.removeEventListener('scroll', onScroll)
  }, [phase.kind])
  const jumpToLatest = () => {
    const el = scroller.current
    if (!el) return
    stick.current = true
    setSeenKey(null)
    setAtBottom(true)
    el.scrollTop = el.scrollHeight
    lastTop.current = el.scrollTop
  }

  if (phase.kind === 'loading') return <Frame title="Remote session"><div className="flex justify-center py-16"><BandLoader label="Connecting to the session" /></div></Frame>
  if (phase.kind === 'not_found') return <Message title="No such session"><p className="m-0">It may have ended, or it belongs to someone else. Only the person who started a session can open it.</p></Message>
  if (phase.kind === 'gone') return <Message title="This session has ended"><p className="m-0">Run <code className="font-mono">/remote</code> in the harness on your laptop to start a new one.</p></Message>
  if (phase.kind === 'error' && phase.retrying) {
    // A passing failure (relay down, network): the page keeps trying and opens the session by itself (#2455).
    return <Message title="Waiting to open the session">
      <div role="status" className="grid gap-2">
        <p className="m-0">{phase.message}</p>
        <p className="m-0">This page keeps trying and opens the session as soon as it can. Nothing on the laptop is lost.</p>
      </div>
      <div><button type="button" className="amp-btn amp-btn-sm" onClick={retryLoad}>Try now</button></div>
    </Message>
  }
  if (phase.kind === 'error') return <Message title="Couldn't open the session"><p className="m-0">{phase.message}</p></Message>
  if (phase.kind === 'pairing') {
    return <Frame title="Remote session"><PairingPanel detail={phase.detail} link={phase.link} onPaired={paired} /></Frame>
  }
  if (phase.kind === 'unpaired') {
    // No pin and no link: ask AMP to approve this device (protocol 7.8.2, #6318). Where AMP approval
    // isn't available, link pairing is offered instead. `LinkEntry` re-reads the session with the
    // link now held in memory: the same `pairing` phase a page load from the laptop's link reaches
    // (`useRemoteSession`), so both entries pair identically.
    return <Frame title={sessionName(phase.detail)}>
      <DeviceWaiting detail={phase.detail} onPaired={paired} stale={phase.stale} keyboardPairing={<>
        <LinkEntry detail={phase.detail} onAccepted={retryLoad} />
        <p className="m-0 amp-num text-[12px] text-ink-3">{phase.detail.mode === 'daemon' ? 'Agent key' : 'Laptop key'} {phase.detail.harness_fp_display}</p>
      </>} />
    </Frame>
  }

  const { detail } = phase
  const host = state.hello?.harness.host ?? detail.host
  // The header names the session by its label (AMP_HARNESS_LABEL) when it has one, the host
  // otherwise (#6354); `host` stays the machine's name for the history texts below.
  const named = { host, label: state.hello?.harness.label ?? detail.label }
  const online = state.online === true && !state.ended
  const ended = state.ended
  const disabledReason = ended ? endReasonText(ended.reason, state.hello?.idle_timeout_s)
    : streamPause === 'replaced' ? 'Opened in another tab. Use it here to send from this tab.'
    : streamPause === 'too_many_viewers' ? 'This session is open in too many tabs.'
    : state.versionMismatch ? 'Update AMP to talk to this laptop.'
    : !canSign ? 'This browser can\'t sign messages yet. Pair it from the laptop.'
    : state.online === false ? 'The laptop is offline. Messages aren\'t queued while it\'s away.'
    : state.online === null ? 'Connecting…'
    // The mockup's "Reconnecting": the box is held, its draft kept, until the link is back (#6366).
    : state.connection === 'reconnecting' ? 'Reconnecting to AMP… your draft is kept; send it once the link is back.' : null
  const composerDisabled = disabledReason !== null
  // An answer shows on its question's card, not as an outgoing row.
  const visibleOutgoing = state.outgoing.filter(o => o.state !== 'queued' && o.op !== 'answer')
  const rows = groupRows(state.items)
  const history = state.history
  // The first row that arrived live (after the history the laptop sent) carries the "Live" divider.
  const liveRow = history.loaded && history.count > 0 ? firstRowFrom(rows, state.items, history.count) : null
  const seenAt = seenKey === null ? -1 : state.items.findIndex(it => it.key === seenKey)
  const newCount = !atBottom && seenAt >= 0 ? state.items.length - 1 - seenAt : 0
  const waitingForHistory = historyOn && !history.loaded && (history.loading === 'latest' || (history.wanted && !history.error))
  // A retry shows while it is the latest thing that happened in the run (the TUI's status slot).
  const lastItem = state.items.at(-1)
  const retry = busy && lastItem?.kind === 'retry' ? lastItem : null
  const status = state.status ?? (detail.project ? { ...emptyStatus, project: detail.project } : null)
  const hasTicket = status?.ticket_id != null && !!(status.ticket_name || status.ticket_state)
  // Needs you (5.9.4, approved mockup): open questions and plan approval, as cards at the end of the
  // transcript and a strip above the composer that jumps to them.
  const projectId = status?.project?.id ?? null
  const planYours = ended ? 0 : Math.max(0, status?.plan_approval?.yours ?? 0)
  const questions = ended ? [] : state.questions
  const needs = needsYou(questions, state.answered, planYours)
  const showCard = (id: string) => {
    const el = document.getElementById(id)
    if (!el) return
    el.scrollIntoView?.({ block: 'center', behavior: 'smooth' })
    el.focus({ preventScroll: true })
  }

  return (
    <Frame title={sessionName(named)} keyboard={keyboard} sub={<HeaderFacts status={status} host={sessionHostAside(named)} os={state.hello?.harness.os ?? detail.os} />}
      ticket={hasTicket && !keyboard ? <TicketChip status={status} /> : undefined}
      right={<>
        {/* Stale once the laptop is gone or this page is reconnecting (#6361): never a green dot beside `Laptop offline`. */}
        <AmpConnectionBadge status={status} stale={state.connection === 'reconnecting' ? 'reconnecting' : (ended || state.online !== true) ? 'offline' : null} />
        <PresenceBadge online={ended ? false : state.online} connection={state.connection} />
        {/* Two ways to disconnect, one per layout: the button belongs to the desktop header (from
            `sm` up), the ⋯ menu to the phone, where the header has to stay one row. */}
        {!ended && <div className="hidden sm:block"><ConfirmButton label="Disconnect" confirmLabel="Disconnect now" icon={<Unplug size={13} />}
          onConfirm={() => { disconnect().catch(() => {}) }} /></div>}
        {!ended && <SessionMenu onDisconnect={() => { disconnect().catch(() => {}) }} />}
      </>}>
      <TicketLine status={status} />
      {/* A new device asking to control this laptop: a strip under the header (mockup 238, #6275). */}
      {!ended && <DeviceApprovalCards harnessId={detail.harness_id} bar />}
      {ended && <Banner tone="info">{endReasonText(ended.reason, state.hello?.idle_timeout_s)} The laptop session keeps running locally.</Banner>}
      {state.versionMismatch && <Banner tone="danger">This laptop runs a newer harness; update AMP. Nothing more from it is shown.</Banner>}
      {!ended && state.online === false && <Banner tone="warn">Laptop offline. It may be asleep or off the network; this page catches up when it's back.</Banner>}
      {/* The stream stopped and waits for the person (#6414): retrying by itself would only fight
          the other tab for the slot, or meet the same 429. */}
      {!ended && streamPause === 'too_many_viewers' && <Banner tone="warn">
        <span data-testid="stream-pause">This session is open in too many tabs. Close the ones you don't need, then retry.</span>{' '}
        <button type="button" className="amp-btn amp-btn-sm ml-1" onClick={reattach}>Retry</button>
      </Banner>}
      {!ended && streamPause === 'replaced' && <Banner tone="info">
        <span data-testid="stream-pause">Opened in another tab, so this one stopped following the session. Using it here takes over from the other tab.</span>{' '}
        <button type="button" className="amp-btn amp-btn-sm ml-1" onClick={reattach}>Use here</button>
      </Banner>}
      {!ended && !streamPause && state.connection === 'reconnecting' && state.online !== false && <Banner tone="info">Reconnecting to AMP… Nothing is lost: the page picks up where it left off.</Banner>}

      {/* The one region that grows and shrinks: every dock row below is `shrink-0`, so the chat takes
          whatever the dock leaves (audit #3026 F2: the transcript was the row that lost every fight). */}
      <div ref={scroller} className="flex-1 min-h-0 overflow-y-auto overscroll-contain" aria-label="Transcript" aria-live="polite" data-testid="transcript">
        <div className="max-w-[860px] mx-auto px-safe-3 sm:px-safe-5 py-4 grid grid-cols-[minmax(0,1fr)] gap-3.5">
          {historyOn && <HistoryTop history={history} host={host} loading={waitingForHistory} canAsk={online && canSign}
            onOlder={() => older.current()} onRetry={retryHistory} />}
          {state.items.length === 0 && visibleOutgoing.length === 0 && !waitingForHistory && !history.error && (
            <p className="m-0 text-[13px] text-ink-3 text-center py-8">{state.connection === 'live' ? 'Nothing here yet. Send a message to the agent.' : 'Connecting…'}</p>
          )}
          {history.loaded && history.count > 0 && <Divider>From the laptop</Divider>}
          {rows.map(r => {
            const key = r.kind === 'tools' ? r.key : r.item.key
            const row = r.kind === 'tools'
              ? <ToolGroup key={r.key} calls={r.calls} workers={state.workers} now={now} />
              : <TranscriptRow key={r.item.key} item={r.item} now={now} myDeviceId={phase.deviceId} />
            return r === liveRow ? [<Divider key={`live-${key}`} live>Live</Divider>, row] : row
          })}
          {visibleOutgoing.map(o => <OutgoingRow key={`${o.op}-${o.seq}`} out={o} onResend={resend} />)}
          {planYours > 0 && <PlanApprovalCard count={planYours} projectId={projectId} />}
          {questions.map(q => (
            <AnswerCard key={`${q.question_id}-${q.asked_at_ms ?? ''}`} question={q} projectId={projectId} now={now}
              answered={state.answered.find(a => a.question_id === q.question_id && a.asked_at_ms === q.asked_at_ms) ?? null}
              pending={state.outgoing.findLast(o => o.op === 'answer' && o.question_id === q.question_id) ?? null}
              offline={!online} onAnswer={sendAnswer ? (option, text) => sendAnswer(q, option, text) : null} />
          ))}
        </div>
        {/* Jump to latest (approved mockup): held 12px above the transcript's bottom edge while the
            reader is away from it. A zero-height sticky row, so it never adds to what scrolls. */}
        {!atBottom && (
          <div className="sticky bottom-3 h-0 flex justify-center pointer-events-none">
            <button type="button" onClick={jumpToLatest} data-testid="jump-latest" aria-label={newCount > 0 ? `Jump to latest, ${newCount} new` : 'Jump to latest'}
              className="pointer-events-auto -translate-y-full inline-flex items-center gap-1.5 min-h-9 px-3.5 py-2 rounded-full bg-ink amp-label !text-[12px] !tracking-[.1em] !text-bg shadow-[0_6px_18px_color-mix(in_srgb,var(--ink)_22%,transparent)] focus-visible:outline-2 focus-visible:outline-accent">
              <ArrowDown size={14} aria-hidden="true" />{newCount > 0 ? `${newCount} new` : 'Latest'}
            </button>
          </div>
        )}
      </div>

      {/* With a phone keyboard up, only the header's first row, the transcript and the composer keep
          the screen (audit #3026 F2/F6, approved mockup item 5): the ticket chip, the roster, the
          working line, the queue strip and the status line are all still there when the keyboard
          goes away, and until then every pixel belongs to the chat. The room is already known from
          the composer's reason line ("Agent busy — your message joins the queue (2 ahead)") and the
          chat itself. */}
      {!keyboard && <WorkerChips workers={state.workers} now={now} />}
      {!keyboard && <WorkingLine busy={busy && !ended} runStartedAt={state.runStartedAt} retry={retry} compaction={ended ? null : state.compaction} now={now} />}
      {!keyboard && <QueueStrip queue={state.queue} myDeviceId={phase.deviceId} online={online} onClear={stop} />}
      {!keyboard && <NeedsYouStrip items={needs} onShow={showCard} />}
      {/* The bottom dock row carries the safe-area inset, and with the keyboard up that is the
          composer: the status line is hidden then, and padding on a hidden row is no padding at all
          (audit F6 — the inset used to live only on the status line). */}
      <Composer disabled={composerDisabled} disabledReason={disabledReason} busy={busy} queued={state.queue.length}
        online={online && canSign} onSend={sendPrompt} onStop={stop} safeArea={keyboard !== null}
        commands={commands} onSlash={sendSlash} onLocal={showLocal} host={sessionName(named)} historyLoading={waitingForHistory}
        attach={attach} />
      {!keyboard && (
        <div className="pb-[env(safe-area-inset-bottom)] bg-surface-2">
          <StatusLine status={status} totals={state.totals} startedAt={state.hello?.started_at_ms ?? detail.started_at_ms} workers={state.workers} now={now} />
        </div>
      )}
    </Frame>
  )
}

/** The row in which the item at `from` (or the first visible one after it) is drawn. */
function firstRowFrom(rows: Row[], items: TranscriptItem[], from: number): Row | null {
  const at = new Map(items.map((it, i) => [it.key, i]))
  return rows.find(r => (at.get(r.kind === 'tools' ? r.calls[0].key : r.item.key) ?? -1) >= from) ?? null
}

/** A labelled rule across the transcript: where the laptop's history ends and the live chat starts. */
function Divider({ children, live = false }: { children: React.ReactNode; live?: boolean }) {
  return (
    <div role="separator" aria-label={typeof children === 'string' ? children : undefined}
      className={`flex items-center gap-2.5 before:content-[''] before:flex-1 before:h-px before:bg-line after:content-[''] after:flex-1 after:h-px after:bg-line ${live ? 'text-st-prog' : 'text-ink-3'}`}>
      <span className="amp-label !text-[10.5px] whitespace-nowrap" style={{ color: 'inherit' }}>{children}</span>
    </div>
  )
}

/**
 * The top of the transcript when the laptop sends history (protocol 6.6, approved mockup #6246):
 * skeleton rows while the first page loads, "Load older messages" while there is more, an inline
 * row with Try again when a request failed, and a quiet line once the start of the chat is shown.
 */
function HistoryTop({ history, host, loading, canAsk, onOlder, onRetry }: {
  history: HistoryState; host: string; loading: boolean; canAsk: boolean; onOlder: () => void; onRetry: () => void
}) {
  // Skeletons only for a wait you'd notice (design/loading.md: >300 ms), and then long enough to read.
  const skeleton = useDelayedFlag(loading, 300, 400)
  if (history.error) {
    const what = history.error.kind === 'older' ? 'Couldn\'t load older messages' : 'Couldn\'t load the history'
    const why = history.error.text ?? `${host} didn't answer in 10 s.`
    return (
      <div role="alert" data-testid="history-error"
        className="flex flex-wrap items-center justify-center gap-x-2.5 gap-y-1.5 border border-danger border-l-[3px] bg-surface px-2.5 py-2 text-[12.5px] text-danger-ink">
        <AlertTriangle size={14} className="shrink-0" aria-hidden="true" />
        <span>{what}: {why}</span>
        <button type="button" className="amp-btn amp-btn-sm" onClick={onRetry} disabled={!canAsk}><RotateCcw size={13} aria-hidden="true" />Try again</button>
      </div>
    )
  }
  if (loading) {
    if (!skeleton) return null
    return (
      <div className="grid gap-3.5" data-testid="history-loading">
        <div role="status" className="flex items-center justify-center gap-2 text-[12.5px] text-ink-2">Fetching history from {host}…</div>
        <div className="grid justify-items-end"><Skeleton w="58%" h={40} /></div>
        <div className="grid gap-1.5"><Skeleton w="30%" h={12} /><Skeleton w="92%" h={12} /><Skeleton w="84%" h={12} /><Skeleton w="61%" h={12} /></div>
        <div className="grid"><Skeleton w="100%" h={96} /></div>
        <div className="grid justify-items-end"><Skeleton w="44%" h={40} /></div>
      </div>
    )
  }
  if (history.loading === 'older') {
    return <div role="status" className="grid gap-1.5 py-1" data-testid="history-older-loading">
      <span className="sr-only">Loading older messages…</span>
      <Skeleton w="70%" h={12} /><Skeleton w="45%" h={12} />
    </div>
  }
  if (!history.loaded) return null
  if (history.cursor) {
    return (
      <div className="flex flex-col items-center gap-1 pt-1 pb-0.5">
        <button type="button" className="amp-btn amp-btn-sm min-h-9" onClick={onOlder} disabled={!canAsk}><History size={13} aria-hidden="true" />Load older messages</button>
        <p className="m-0 text-[11.5px] text-ink-3 text-center">From the session file on {host}</p>
      </div>
    )
  }
  return history.count > 0 ? <p className="m-0 text-[11.5px] text-ink-3 text-center" data-testid="history-start">Start of the session</p> : null
}

const emptyStatus: SessionStatus = {
  model: null, busy: false, context_pct: null, cost_usd_micros: null, project: null, ticket_id: null, branch: null,
  queue_len: 0, workers_running: 0, devices: [],
}

/**
 * Getting the pairing link into this page by hand (#4902).
 *
 * Pairing normally starts from the fragment of the page load that runs this screen (protocol 7.1),
 * which is what a QR scan by the phone's camera gives you in a browser. An installed app is never
 * handed that page load — no https link can be routed into a home-screen web app on iOS, and this
 * build ships no manifest for Android to verify (discoveries/remote-pairing-pwa-divergence.md) — so
 * the same link can be pasted or scanned here instead. `acceptPairingLink` runs the identical checks
 * and keeps the secret in module memory only; nothing about it is stored.
 */
function LinkEntry({ detail, onAccepted }: { detail: SessionDetail; onAccepted: () => void }) {
  const [text, setText] = useState('')
  const [problem, setProblem] = useState<string | null>(null)
  const [elsewhere, setElsewhere] = useState<{ href: string } | null>(null)
  const inputId = useId()

  const take = (raw: string) => {
    const result = acceptPairingLink(raw, detail.session_id)
    if (result.kind === 'refused') { setProblem(result.message); return }
    // Another session on this AMP: its own URL is a fresh page load, which captures the link there
    // exactly as the laptop's link does in a browser (protocol 7.1).
    if (result.kind === 'other_session') { setProblem(null); setElsewhere(result); return }
    setProblem(null)
    setElsewhere(null)
    setText('') // held in memory now: don't leave the secret sitting in a form field
    onAccepted()
  }

  return (
    <div className="grid gap-2 mt-1">
      <p className="m-0">On the laptop, run <code className="font-mono">/remote</code> in the harness. Then paste the link it prints here — in an installed app the link can't open by itself.</p>
      <form className="grid gap-1.5" onSubmit={e => { e.preventDefault(); take(text) }}>
        <label htmlFor={inputId} className="amp-label">Pairing link</label>
        <input id={inputId} className="amp-input amp-num !text-[16px] sm:!text-[12.5px]" value={text} onChange={e => setText(e.target.value)}
          placeholder="https://…/sessions/rs_…#p=…&h=…" autoComplete="off" autoCapitalize="none" autoCorrect="off" spellCheck={false} inputMode="url" />
        {problem && <p role="alert" className="m-0 text-[12.5px] text-danger-ink leading-snug">{problem}</p>}
        {elsewhere && <p className="m-0 text-[12.5px] text-ink-2 leading-snug">That link is for another session. <a className="underline" href={elsewhere.href}>Open that session</a> to pair it.</p>}
        <div className="flex items-center gap-2 flex-wrap">
          <button type="submit" className="amp-btn amp-btn-primary amp-btn-sm" disabled={!text.trim()}>Pair this device</button>
          <ScanForLink onText={take} />
        </div>
      </form>
      <p className="m-0">Then press <b>y</b> on the laptop when the codes match.</p>
    </div>
  )
}

/** The `BarcodeDetector` shape this build uses, where the platform has it (Chrome on Android does; Safari doesn't). */
interface DetectedBarcode { rawValue: string }
interface BarcodeDetectorLike { detect(source: CanvasImageSource): Promise<DetectedBarcode[]> }
type BarcodeDetectorCtor = new (opts?: { formats?: string[] }) => BarcodeDetectorLike
const barcodeDetector = (): BarcodeDetectorCtor | undefined => (window as unknown as { BarcodeDetector?: BarcodeDetectorCtor }).BarcodeDetector

/**
 * Scanning the QR code with this device's camera, offered only where the platform can decode it —
 * the paste field above is the entry that works everywhere. Nothing is captured anywhere: each frame
 * is read for a QR code and dropped.
 */
function ScanForLink({ onText }: { onText: (text: string) => void }) {
  const [scanning, setScanning] = useState(false)
  const [problem, setProblem] = useState<string | null>(null)
  const video = useRef<HTMLVideoElement>(null)
  // Held in a ref: the parent's handler is a new function each render, and the camera must not
  // restart (or stop) because of that.
  const onTextRef = useRef(onText)
  useEffect(() => { onTextRef.current = onText })
  const supported = !!barcodeDetector() && !!navigator.mediaDevices?.getUserMedia

  useEffect(() => {
    if (!scanning) return
    const Ctor = barcodeDetector()
    let stream: MediaStream | undefined
    let timer: ReturnType<typeof setInterval> | undefined
    let stopped = false
    const stop = () => {
      stopped = true
      clearInterval(timer)
      stream?.getTracks().forEach(t => t.stop())
    }
    const started = navigator.mediaDevices.getUserMedia({ video: { facingMode: 'environment' }, audio: false }).then(s => {
      if (stopped) { s.getTracks().forEach(t => t.stop()); return }
      stream = s
      if (video.current) { video.current.srcObject = s; void video.current.play().catch(() => {}) }
      if (!Ctor) return
      const detector = new Ctor({ formats: ['qr_code'] })
      timer = setInterval(() => {
        const el = video.current
        if (!el || !el.videoWidth) return
        detector.detect(el).then(codes => {
          const found = codes[0]?.rawValue
          if (!found || stopped) return
          stop()
          setScanning(false)
          onTextRef.current(found)
        }).catch(() => { /* a frame that can't be read: try the next one */ })
      }, 250)
    }, () => {
      if (stopped) return
      setScanning(false)
      setProblem('This browser wouldn\'t open the camera. Allow camera access for AMP, or paste the link above.')
    })
    return () => { stopped = true; clearInterval(timer); void started.finally(() => stream?.getTracks().forEach(t => t.stop())) }
  }, [scanning])

  if (!supported) return null
  return (
    <>
      {!scanning && <button type="button" className="amp-btn amp-btn-sm" onClick={() => { setProblem(null); setScanning(true) }}><ScanLine size={13} aria-hidden="true" />Scan the QR code</button>}
      {scanning && <button type="button" className="amp-btn amp-btn-sm" onClick={() => setScanning(false)}>Stop the camera</button>}
      <video ref={video} className={scanning ? 'w-full max-w-[320px] border border-line bg-surface' : 'hidden'} muted playsInline aria-label="Camera, looking for the QR code" />
      {problem && <p role="alert" className="m-0 text-[12.5px] text-danger-ink leading-snug">{problem}</p>}
    </>
  )
}
