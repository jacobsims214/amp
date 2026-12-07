import { useEffect, useMemo, useState } from 'react'
import { NavLink, Outlet, useLocation, useMatch } from 'react-router-dom'
import { motion, useReducedMotion } from 'framer-motion'
import * as Tooltip from '@radix-ui/react-tooltip'
import {
  ChevronLeft, Home, Menu, MonitorSmartphone, X, Building2, CalendarDays, FolderKanban, GitCommitHorizontal, GraduationCap, KeyRound, PieChart, ShieldCheck, ScrollText,
} from 'lucide-react'
import { api } from '../../api/client'
import { useAuth } from '../../hooks/useAuth'
import { remoteAvailable, useRemote } from '../../remote/remote-context'
import type { Project } from '../../types'
import { refreshWaitCounts, useWaitCounts } from '../../lib/waitCounts'
import { primeProjects } from '../../lib/projectCache'
import { viewLink } from '../../lib/projectLink'
import { projectAbbreviation } from '../../lib/projectAbbreviation'
import { loadPrefs, sortByOrder } from '../../lib/sidebarPrefs'
import { badged, navCls, PROJECT_VIEWS } from './nav'
import { Badge } from './Badge'
import { ProjectTree } from './ProjectTree'
import { IdentityMenu } from './IdentityMenu'
import { ThemeToggle } from './ThemeToggle'
import { useThemeStore } from '../../lib/themeStore'
import { RecentDevicesBanner } from '../remote/RecentDevicesBanner'

// The frame around every page: one sidebar to get anywhere, the page beside
// it. Projects are a tree (org > project > views) in the sidebar, so nothing
// needs a back button. On desktop the sidebar collapses to an icon rail
// (PR #181, AMP #3308); the phone drawer always opens full width.

const SIDEBAR_WIDE = 232
const SIDEBAR_NARROW = 72
const COLLAPSED_KEY = 'amp-sidebar-collapsed'
const RAIL_PROJECTS = 8 // the rail lists this many other projects; expand for the full tree

/** Icon-only nav items get the same dimensions so the tooltip anchor is square-ish. */
function iconNavCls({ isActive }: { isActive: boolean }) {
  return [
    'group flex items-center justify-center h-8 w-8 rounded-sm text-[13.5px] transition-colors mx-auto',
    isActive
      ? 'bg-surface text-ink font-semibold shadow-[inset_3px_0_0_var(--accent),0_0_0_1px_var(--line)]'
      : 'text-ink-2 hover:bg-surface-3 hover:text-ink',
  ].join(' ')
}

function Group({ children, collapsed }: { children: React.ReactNode; collapsed?: boolean }) {
  if (collapsed) return <div className="amp-label px-2.5 pt-5 pb-2 text-center" aria-hidden="true">·</div>
  return <div className="amp-label px-2.5 pt-5 pb-2">{children}</div>
}

// A motion-enabled nav item. Collapsed, it renders just the icon and wraps it
// in an accessible tooltip. Declared outside AppShell so its React state is
// stable across renders.
/** A project's 3-letter abbreviation chip, the rail's stand-in for its name. */
function ProjectChip({ name }: { name: string }) {
  return (
    <span className="h-[18px] min-w-[26px] px-1 rounded-sm bg-surface-3 border border-line flex items-center justify-center amp-num text-[9px] font-semibold leading-none text-ink-2 select-none" aria-hidden="true">
      {projectAbbreviation(name)}
    </span>
  )
}

function NavItem({ to, label, icon, badge, end = false, title, className, children, rail, shouldReduceMotion }: {
  to: string
  label: string
  icon: React.ReactNode
  badge?: number
  /** match the path exactly (NavLink `end`) */
  end?: boolean
  title?: string
  className?: string
  children?: React.ReactNode
  /** true when the desktop sidebar is collapsed to the icon rail */
  rail: boolean
  shouldReduceMotion: boolean
}) {
  const link = (
    <NavLink to={to} end={end} aria-label={badged(label, badge) ?? (rail ? label : undefined)}
      className={a => `${rail ? iconNavCls(a) : navCls(a)} ${className ?? ''}`}>
      <motion.span
        className="inline-flex"
        whileHover={shouldReduceMotion || !rail ? undefined : { scale: 1.15 }}
        whileTap={shouldReduceMotion ? undefined : { scale: 0.95 }}
        transition={{ type: 'spring', stiffness: 400, damping: 17 }}
      >
        {icon}
      </motion.span>
      {!rail && <span className="truncate">{label}</span>}
      {!rail && <Badge n={badge} />}
      {!rail && children}
    </NavLink>
  )

  if (!rail) return link

  return (
    <Tooltip.Root>
      <Tooltip.Trigger asChild>{link}</Tooltip.Trigger>
      <Tooltip.Portal>
        <Tooltip.Content
          side="right"
          sideOffset={8}
          className="z-50 px-2 py-1 bg-ink text-bg text-[12px] rounded-sm shadow-[0_2px_8px_rgba(22,24,27,0.16)] select-none"
          aria-label={title || label}
        >
          {title || label}
          {badge ? <span className="ml-1.5 amp-num text-[11px] text-bg/80">{badge}</span> : null}
          <Tooltip.Arrow className="fill-ink" width={10} height={5} />
        </Tooltip.Content>
      </Tooltip.Portal>
    </Tooltip.Root>
  )
}

export function AppShell() {
  const { me, isAdmin } = useAuth()
  const location = useLocation()
  const projectMatch = useMatch('/project/:projectId/*')
  const currentId = projectMatch?.params.projectId
  const [projects, setProjects] = useState<Project[]>([])
  const remote = useRemote()
  // Below md the sidebar is a drawer behind a menu button, so pages fit a phone.
  const [navOpen, setNavOpen] = useState(false)
  // Collapse to an icon rail on desktop; the phone drawer stays full width.
  const [collapsed, setCollapsed] = useState(() => {
    try { return localStorage.getItem(COLLAPSED_KEY) === 'true' } catch { return false }
  })
  const shouldReduceMotion = useReducedMotion() ?? false
  const rail = collapsed && !navOpen

  // Refresh the list when moving around (a project may have been created,
  // renamed, or archived on the page just left).
  useEffect(() => {
    api.listProjects()
      .then(list => { setProjects(list); primeProjects(list) })
      .catch(() => setProjects([]))
    refreshWaitCounts()
  }, [location.pathname])
  const wait = useWaitCounts()
  const waitIn = (id: number | string) => wait?.projects[String(id)]?.waiting
  // The phone bar: this project's count inside a project, the total elsewhere.
  const phoneWaiting = (currentId ? waitIn(currentId) : wait?.counts.waiting) ?? 0

  const orgAdmin = (me?.orgs ?? []).some(o => o.my_role === 'owner' || o.my_role === 'admin')
  // The role people know themselves by: org owner or admin, else member.
  const orgRole = (me?.orgs ?? []).find(o => o.my_role === 'owner') ?? (me?.orgs ?? []).find(o => o.my_role === 'admin')
  const orgRoleLabel = orgRole ? `${orgRole.my_role}, ${orgRole.name}` : 'member'

  // The rail's projects: the tree's own order (pinned first), minus the current one.
  const railProjects = useMemo(() => {
    if (!rail) return []
    const prefs = loadPrefs()
    const ordered = sortByOrder(projects, prefs.order)
    const pinned = prefs.pinned.map(id => ordered.find(p => p.id === id)).filter((p): p is Project => !!p)
    const rest = ordered.filter(p => !prefs.pinned.includes(p.id))
    return [...pinned, ...rest].filter(p => String(p.id) !== currentId).slice(0, RAIL_PROJECTS)
  }, [rail, projects, currentId])

  const currentProject = currentId != null ? projects.find(p => String(p.id) === currentId) : undefined

  const widthTransition = useMemo(() => ({
    width: { duration: shouldReduceMotion ? 0 : 0.25, ease: 'easeInOut' as const },
  }), [shouldReduceMotion])

  // Initialize theme on first render (applies persisted/system preference).
  useThemeStore(state => state.init)

  function toggleCollapsed() {
    const next = !collapsed
    setCollapsed(next)
    try { localStorage.setItem(COLLAPSED_KEY, String(next)) } catch { /* storage unavailable */ }
  }

  const item = { rail, shouldReduceMotion }
  return (
    <Tooltip.Provider delayDuration={300}>
      <div className="relative flex h-screen overflow-hidden bg-bg">
        <a href="#main-content" className="amp-skip-link">Skip to main content</a>
        {navOpen && <div className="fixed inset-0 z-30 bg-[var(--scrim)] md:hidden" onClick={() => setNavOpen(false)} aria-hidden="true" />}
        <motion.aside
          id="main-nav"
          initial={false}
          animate={{ width: rail ? SIDEBAR_NARROW : SIDEBAR_WIDE }}
          transition={widthTransition}
          className={`flex-shrink-0 flex-col bg-surface-2 border-r border-line overflow-y-auto overflow-x-hidden fixed inset-y-0 left-0 z-40 md:static md:z-auto md:flex ${navOpen ? 'flex' : 'hidden'}`}
          aria-label="Main"
          onClick={e => { if ((e.target as HTMLElement).closest('a')) setNavOpen(false) }}
        >
          <button type="button" className="md:hidden absolute top-3 right-2 p-1.5 text-ink-3 hover:text-ink" onClick={() => setNavOpen(false)} aria-label="Close menu"><X size={16} /></button>
          <div className={`flex items-center px-4 pt-4 pb-3 ${rail ? 'justify-center' : 'justify-between'}`}>
            <NavLink to="/" className="flex items-center gap-2.5" aria-label="AMP home">
              {/* Relights on every page change (keyed by path). */}
              <span key={location.pathname} className="amp-mark amp-ignite" aria-hidden="true">
                <i className="bg-band-1" /><i className="bg-band-2" /><i className="bg-band-3" /><i className="bg-band-4" />
              </span>
              {!rail && <span className="text-[17px] font-bold tracking-[0.16em] text-ink">AMP</span>}
            </NavLink>
            {!rail && <ThemeToggle />}
          </div>

          <nav className="flex flex-col px-2 pb-4">
            <Group collapsed={rail}>Overview</Group>
            <NavItem {...item} to="/" end label="My work" icon={<Home size={14} />} badge={wait?.counts.waiting} />
            {remoteAvailable(me, remote) && <NavItem {...item} to="/sessions" label="Sessions" icon={<MonitorSmartphone size={14} />} />}
            <NavItem {...item} to="/projects" label="Projects" icon={<FolderKanban size={14} />}>
              <span className="ml-auto amp-num text-[11px] text-ink-3">{projects.length || ''}</span>
            </NavItem>
            <NavItem {...item} to="/reports" label="Day reports" icon={<CalendarDays size={14} />} />
            <NavItem {...item} to="/trace" label="Trace" icon={<GitCommitHorizontal size={14} />} />
            <NavItem {...item} to="/guide" label="AMP guide" icon={<GraduationCap size={14} />} />
            {(me?.orgs?.length ?? 0) > 0 && <NavItem {...item} to="/portfolio" label="Portfolio" icon={<PieChart size={14} />} />}
            {me?.user_id != null && <NavItem {...item} to="/access" label="Agents & tokens" icon={<KeyRound size={14} />} />}

            {!rail && <ProjectTree projects={projects} orgs={me?.orgs ?? []} currentId={currentId} search={location.search} waitIn={waitIn} />}
            {rail && currentId != null && (
              <>
                <Group collapsed>Project</Group>
                {currentProject && (
                  <NavItem {...item} end to={`/project/${currentId}`} label={currentProject.name} title={currentProject.name}
                    icon={<ProjectChip name={currentProject.name} />} />
                )}
                {PROJECT_VIEWS.map(v => (
                  <NavItem {...item} key={v.label} to={viewLink(currentId, v.view, location.search)} label={v.label} icon={v.icon}
                    badge={v.badge ? waitIn(currentId) : undefined} />
                ))}
              </>
            )}
            {rail && railProjects.length > 0 && (
              <>
                <Group collapsed>Projects</Group>
                {railProjects.map(p => (
                  <NavItem {...item} key={p.id} to={`/project/${p.id}`} label={p.name} title={p.name} badge={waitIn(p.id) || undefined}
                    icon={<ProjectChip name={p.name} />} />
                ))}
              </>
            )}

            {(isAdmin || orgAdmin) && (
              <>
                <Group collapsed={rail}>Admin</Group>
                {isAdmin && <NavItem {...item} to="/admin/users" label="People & agents" icon={<ShieldCheck size={14} />} />}
                <NavItem {...item} to="/admin/orgs" label="Teams & orgs" icon={<Building2 size={14} />} />
                {isAdmin && <NavItem {...item} to="/admin/audit" label="Audit log" icon={<ScrollText size={14} />} />}
              </>
            )}
            {!isAdmin && !orgAdmin && me && (
              <>
                <Group collapsed={rail}>Organization</Group>
                <NavItem {...item} to="/admin/orgs" label="Teams & orgs" icon={<Building2 size={14} />} />
                {isAdmin && <NavItem {...item} to="/admin/audit" label="Audit log" icon={<ScrollText size={14} />} />}
              </>
            )}
          </nav>

          {/* Sidebar footer: the one auto top margin in the column, so the toggle sits
              directly above the account button (and the drawer still pins it to the bottom). */}
          <div className="mt-auto">
            {/* Collapse/expand toggle — desktop only, where the persistent sidebar lives. */}
            <div className="hidden md:flex items-center justify-end px-2 py-2 border-t border-line">
              <button
                type="button"
                onClick={toggleCollapsed}
                aria-expanded={!collapsed}
                aria-controls="main-nav"
                aria-label={collapsed ? 'Expand sidebar' : 'Collapse sidebar'}
                className="group flex items-center justify-center h-7 w-7 text-ink-3 hover:text-ink hover:bg-surface-3 transition-colors rounded-sm"
              >
                <motion.span
                  className="inline-flex"
                  animate={{ rotate: collapsed ? 180 : 0 }}
                  transition={{ duration: shouldReduceMotion ? 0 : 0.25, ease: [0.4, 0, 0.2, 1] }}
                >
                  <ChevronLeft size={16} />
                </motion.span>
              </button>
            </div>

            {me && (
              <IdentityMenu
                me={me}
                roleLabel={isAdmin ? 'admin' : me.kind === 'agent' ? 'agent' : orgRoleLabel}
                collapsed={rail}
                shouldReduceMotion={shouldReduceMotion}
              />
            )}
          </div>
        </motion.aside>

        <main id="main-content" tabIndex={-1} className="relative flex-1 min-w-0 h-full overflow-auto">
          <div className="md:hidden sticky top-0 z-20 flex items-center gap-2 h-11 px-2 bg-surface border-b border-line">
            <button type="button" className="p-2 text-ink" onClick={() => setNavOpen(true)} aria-label="Open menu" aria-expanded={navOpen} aria-controls="main-nav"><Menu size={18} /></button>
            <span className="text-[15px] font-bold tracking-[0.16em] text-ink">AMP</span>
            {phoneWaiting > 0 && (
              <NavLink to={currentId ? `/project/${currentId}/my-work` : '/'} className="ml-auto mr-1 amp-num text-[11px] text-white bg-accent px-1.5 py-0.5">
                {phoneWaiting} waiting on you</NavLink>
            )}
          </div>
          {/* Devices approved through AMP in the last 24 hours, with Revoke (#6319). */}
          {me?.kind !== 'agent' && <RecentDevicesBanner enabled={remoteAvailable(me, remote)} />}
          <Outlet />
        </main>
      </div>
    </Tooltip.Provider>
  )
}
