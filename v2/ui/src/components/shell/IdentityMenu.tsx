import { useEffect, useId, useLayoutEffect, useRef, useState } from 'react'
import type { CSSProperties, KeyboardEvent as ReactKeyboardEvent } from 'react'
import { createPortal } from 'react-dom'
import { Link } from 'react-router-dom'
import { ChevronUp, KeyRound, LogIn, LogOut } from 'lucide-react'
import { motion } from 'framer-motion'
import type { Me } from '../../types'
import { Avatar } from '../ui/Avatar'

// The sidebar footer (#124): who you are, as a small menu. It opens on
// click with the identity's details and, with sign-in on, Sign in or Sign
// out; in local mode it says sign-in is off instead.

/** oauth2-proxy's sign-in, then back to this page (as AuthProvider does). */
function signInHref(): string {
  return `/oauth2/start?rd=${encodeURIComponent(window.location.pathname + window.location.search)}`
}

const FOCUSABLE = 'a[href], button:not([disabled]), [tabindex]:not([tabindex="-1"])'

export function IdentityMenu({
  me,
  roleLabel,
  collapsed = false,
  shouldReduceMotion = false,
}: {
  me: Me
  roleLabel: string
  collapsed?: boolean
  shouldReduceMotion?: boolean
}) {
  const [open, setOpen] = useState(false)
  const root = useRef<HTMLDivElement>(null)
  const button = useRef<HTMLButtonElement>(null)
  const menu = useRef<HTMLDivElement>(null)
  const menuId = useId()
  const focusedIn = useRef(false) // collapsed: focus was moved into the menu (#6172)
  // Collapsed, the 72px rail (overflow-x-hidden) would crush and clip the
  // menu, so it is portaled to <body> and fixed above the account button,
  // starting at the rail's left edge (#6171). Expanded, it stays in place.
  // railPos is only meaningful while open and collapsed, so it is read
  // through placedPos rather than reset in the effect (a sync setState in an
  // effect trips react-hooks/set-state-in-effect). On reopen the layout
  // effect re-measures before paint, so a stale value is never shown.
  const [railPos, setRailPos] = useState<CSSProperties | null>(null)
  const placedPos = open && collapsed ? railPos : null

  useLayoutEffect(() => {
    if (!open || !collapsed) return
    const place = () => {
      const r = button.current?.getBoundingClientRect()
      if (!r) return
      setRailPos({ left: r.left + 8, bottom: window.innerHeight - r.top + 4 })
    }
    place()
    window.addEventListener('resize', place)
    window.addEventListener('scroll', place, true)
    return () => { window.removeEventListener('resize', place); window.removeEventListener('scroll', place, true) }
  }, [open, collapsed])

  useEffect(() => {
    if (!open) return
    const onDown = (e: MouseEvent) => {
      const t = e.target as Node
      if (root.current?.contains(t) || menu.current?.contains(t)) return
      // Collapsed, focus goes back to the button on close (#6172). A click on
      // something focusable keeps focus there; a click on blank page would
      // blur to <body> after we close, so that default is cancelled.
      if (collapsed && focusedIn.current) {
        if ((t as Element).closest?.(`${FOCUSABLE}, input, select, textarea, [contenteditable="true"]`)) focusedIn.current = false
        else e.preventDefault()
      }
      setOpen(false)
    }
    const onKey = (e: KeyboardEvent) => { if (e.key === 'Escape') setOpen(false) }
    document.addEventListener('mousedown', onDown)
    document.addEventListener('keydown', onKey)
    return () => { document.removeEventListener('mousedown', onDown); document.removeEventListener('keydown', onKey) }
  }, [open, collapsed])

  // Collapsed, the portalled menu sits at the end of <body>, far from the
  // button in tab order, so keyboard focus is moved into it on open, kept
  // there while it is open, and handed back to the button on close (#6172).
  // It waits for railPos: until placed, the menu is visibility:hidden and
  // cannot take focus.
  useEffect(() => {
    if (!placedPos || focusedIn.current) return
    focusedIn.current = true
    const first = menu.current?.querySelector<HTMLElement>(FOCUSABLE)
    ;(first ?? menu.current)?.focus()
  }, [placedPos])
  useEffect(() => {
    if (open || !focusedIn.current) return
    focusedIn.current = false
    button.current?.focus()
  }, [open])

  const trapTab = (e: ReactKeyboardEvent<HTMLDivElement>) => {
    if (!collapsed || e.key !== 'Tab' || !menu.current) return
    const items = Array.from(menu.current.querySelectorAll<HTMLElement>(FOCUSABLE))
    if (items.length === 0) { e.preventDefault(); return }
    const first = items[0], last = items[items.length - 1]
    const at = document.activeElement
    if (e.shiftKey && (at === first || at === menu.current)) { e.preventDefault(); last.focus() }
    else if (!e.shiftKey && (at === last || at === menu.current)) { e.preventDefault(); first.focus() }
  }

  const local = !!me.local_dev
  const signedIn = me.user_id != null
  const itemCls = 'flex items-center gap-2 px-3 py-2 text-[13px] text-ink hover:bg-surface-3 no-underline'

  const menuEl = open && (
    <div ref={menu} id={menuId} role="group" aria-label="Your account"
      tabIndex={collapsed ? -1 : undefined} onKeyDown={trapTab}
      style={collapsed ? (placedPos ?? { visibility: 'hidden' }) : undefined}
      className={collapsed
        ? 'fixed w-56 z-50 outline-none bg-surface border border-line shadow-lg py-1'
        : 'absolute bottom-full left-2 right-2 mb-1 z-50 bg-surface border border-line shadow-lg py-1'}>
      <div className="px-3 py-2 grid gap-0.5 border-b border-line">
        <span className="text-[13px] font-semibold text-ink truncate">{me.name || me.email}</span>
        <span className="amp-num text-[11px] text-ink-3 truncate">{me.email}</span>
        <span className="text-[11.5px] text-ink-2">{roleLabel}{me.kind === 'agent' ? ' · agent account' : ''}{me.via_token ? ' · signed in with an API token' : ''}</span>
      </div>
      {local && (
        <p className="m-0 px-3 py-2 text-[12px] text-ink-2 leading-normal border-b border-line">
          Local mode — sign-in is off. Every request is this Local Dev user, an AMP admin.
        </p>
      )}
      {signedIn && (
        <Link to="/access" className={itemCls} onClick={() => setOpen(false)}><KeyRound size={14} aria-hidden="true" />Agents & tokens</Link>
      )}
      {!local && signedIn && !me.via_token && (
        // oauth2-proxy clears the session and sends you to sign in again.
        <a href="/oauth2/sign_out?rd=%2F" className={itemCls}><LogOut size={14} aria-hidden="true" />Sign out</a>
      )}
      {!local && !signedIn && (
        <a href={signInHref()} className={itemCls}><LogIn size={14} aria-hidden="true" />Sign in</a>
      )}
    </div>
  )

  return (
    <div ref={root} className="relative border-t border-line">
      {collapsed && menuEl ? createPortal(menuEl, document.body) : menuEl}
      <button ref={button} type="button" onClick={() => setOpen(o => !o)} aria-expanded={open} aria-controls={open ? menuId : undefined}
        aria-label={`Account: ${me.name || me.email}`}
        className={`w-full flex items-center text-left bg-transparent border-0 cursor-pointer hover:bg-surface-3 ${collapsed ? 'justify-center px-2 py-3' : 'gap-2.5 px-4 py-3'}`}>
        <Avatar name={me.name || me.email} kind={me.kind} />
        {!collapsed && (
          <span className="min-w-0 flex-1">
            <span className="block text-[13px] text-ink truncate">{me.name || me.email}</span>
            <span className="block amp-num text-[10.5px] text-ink-3 truncate">{roleLabel} · {me.email}</span>
          </span>
        )}
        {!collapsed && (
          <motion.span
            animate={{ rotate: open ? 0 : 180 }}
            transition={{ duration: shouldReduceMotion ? 0 : 0.2, ease: [0.4, 0, 0.2, 1] }}
          >
            <ChevronUp size={14} className="shrink-0 text-ink-3" aria-hidden="true" />
          </motion.span>
        )}
      </button>
    </div>
  )
}
