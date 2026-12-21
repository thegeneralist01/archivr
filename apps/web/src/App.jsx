import { useState, useEffect, useCallback, useRef, useMemo, useDeferredValue, startTransition, createContext, lazy, Suspense } from 'react'
import { fetchArchives, fetchEntries, searchEntries, fetchRuns, fetchTags, checkSetup, fetchMe, fetchEntryDetail, listCollections, listActiveCaptureJobs, cancelCaptureJob, logout as apiLogout } from './api'
import { NAV_VIEWS, SEQUENCE_TIMEOUT_MS, cycle, isEditableTarget, resolveShortcut, stepIndex } from './keyboard'
import { entryPrefetch, prefetchEntry, neighborOffsets } from './entryPrefetch'
import LoginPage from './components/LoginPage.jsx'
import SetupPage from './components/SetupPage.jsx'

import Topbar from './components/Topbar'
import EntriesView from './components/EntriesView'
import ContextRail from './components/ContextRail'
import AudioBar from './components/AudioBar'
import ContextMenu from './components/ContextMenu'
import MobileNav from './components/MobileNav'
import { COMPACT_QUERY, useMediaQuery, useOnline } from './layout'
import { isTouchContextMenu } from './longPress'
import { useTheme } from './useTheme'
import { displayPath, copyText, entryOpenKind, valueText } from './utils'
import { entryMenuItems, entryLink } from './entryMenu'
import ToastStack from './components/ToastStack'
import { HighlightTermsContext } from './components/Highlight'
import { searchTerms } from './highlight'
import { watchForeignCaptures } from './capturePolling'
import { parseCaptureLink, parseShareTarget, resolveCaptureLink, makeCaptureLinkRequest } from './captureRequests'

export const AuthContext = createContext(null);

const viewLoaders = {
  runs: () => import('./components/RunsView.jsx'),
  admin: () => import('./components/AdminView.jsx'),
  tags: () => import('./components/TagsView.jsx'),
  collections: () => import('./components/CollectionsView.jsx'),
  settings: () => import('./components/SettingsView.jsx'),
}
const RunsView = lazy(viewLoaders.runs)
const AdminView = lazy(viewLoaders.admin)
const TagsView = lazy(viewLoaders.tags)
const CollectionsView = lazy(viewLoaders.collections)
const SettingsView = lazy(viewLoaders.settings)
const PreviewModal = lazy(() => import('./components/PreviewModal.jsx'))
const PreviewPage = lazy(() => import('./components/PreviewPage.jsx'))
const CaptureDialog = lazy(() => import('./components/CaptureDialog.jsx'))
const ShortcutHelp = lazy(() => import('./components/ShortcutHelp.jsx'))
const CrawlMonitor = lazy(() => import('./components/crawl/CrawlMonitor.jsx'))
const preloadView = (name) => { viewLoaders[name]?.() }
const preloadCapture = () => { import('./components/CaptureDialog.jsx') }
const VIEW_FALLBACK = <div role="status" aria-live="polite" style={{ padding: '24px', color: 'var(--muted)' }}>Loading…</div>
const VIEWS = ['archive','tags','collections','runs','admin','settings']
const SETTINGS_TABS = ['profile','tokens','sessions','instance','cookies','extensions','storage','transfer']

// Detect /preview/:archiveId/:entryUid at load time (static — no navigation)
const PREVIEW_ROUTE = (() => {
  const path = typeof window !== 'undefined' ? window.location?.pathname ?? '' : ''
  const m = path.match(/^\/preview\/([^/]+)\/([^/]+)/)
  return m ? { archiveId: m[1], entryUid: m[2] } : null
})()

// Entry points of the installed app (manifest.webmanifest): /share is the Web
// Share Target, /capture the Capture shortcut. Read once at load and the URL
// reset to /, so Back and the URL sync effects never see them again.
const INCOMING = (() => {
  const loc = typeof window !== 'undefined' ? window.location : null
  if (!loc?.pathname || typeof history === 'undefined') return null
  const share = parseShareTarget(loc.pathname, loc.search)
  const dialog = loc.pathname.replace(/\/+$/, '') === '/capture'
  if (!share && !dialog) return null
  history.replaceState(null, '', '/')
  return share ? { link: share } : { dialog: true }
})()

function parseLocation() {
  const parts = window.location.pathname.split('/').filter(Boolean)
  const view = VIEWS.includes(parts[0]) ? parts[0] : 'archive'
  const settingsTab = (view === 'settings' && SETTINGS_TABS.includes(parts[1])) ? parts[1] : 'profile'
  const params = new URLSearchParams(window.location.search)
  const q = params.get('q') ?? ''
  const tag = view === 'archive' ? (params.get('tag') ?? null) : null
  const entry = view === 'archive' ? (params.get('entry') ?? null) : null
  // 'main' is the user-facing alias for the default collection; normalize to null
  // so the collection dropdown shows "All entries" and no ?collection param is needed.
  const rawColl = view === 'archive' ? (params.get('collection') ?? null) : null
  const collection = rawColl === 'main' ? null : rawColl
  // ?archive=<id> pins a specific archive for public-collection sharing in multi-archive
  // setups; without it the bootstrap tries archives[0] which may be the wrong one.
  const archive = params.get('archive') ?? null
  const job = view === 'archive' ? params.get('job') : null
  return { view, settingsTab, q, tag, entry, collection, archive, job }
}

function locationPath(view, settingsTab) {
  if (view === 'archive') return '/'
  if (view === 'settings') return `/settings/${settingsTab}`
  return `/${view}`
}

export default function App() {
  const [authState, setAuthState] = useState('loading');
  const [currentUser, setCurrentUser] = useState(null);

  // 'unreachable': the server could not be reached (offline, or down). The
  // installed app's cached shell lands here; it retries when the browser
  // reports a connection again, or on Retry.
  const [bootAttempt, setBootAttempt] = useState(0)
  useEffect(() => {
    (async () => {
      let needsSetup
      try {
        needsSetup = await checkSetup();
      } catch {
        setAuthState('unreachable');
        return;
      }
      if (needsSetup) { setAuthState('setup'); return; }
      const user = await fetchMe();
      if (!user) {
        // Captures need a signed-in session even when the archive can be read publicly.
        if (parseCaptureLink(window.location.search) || INCOMING) { setAuthState('login'); return; }
        // Before showing login: check whether the active collection is publicly accessible.
        // fetchArchives is unauthenticated. ?archive=<id> pins the archive for multi-archive
        // setups; without it we try archives[0] (works for the common single-archive case).
        const { collection, archive: archiveParam } = parseLocation();
        try {
          const archiveList = await fetchArchives();
          const aid = archiveParam
            ? (archiveList.find(a => a.id === archiveParam)?.id ?? archiveList[0]?.id)
            : archiveList[0]?.id;
          if (aid) {
            const initialEntries = await fetchEntries(aid, collection); // 401 if collection requires auth
            initialEntriesRef.current = { aid, collection, entries: initialEntries };
            setArchives(archiveList);
            setArchivesLoaded(true);
            setArchiveId(aid);
            setSelectedCollectionUid(collection);
            setAuthState('authenticated');
            return;
          }
        } catch { /* not public or error — fall through to login */ }
        setAuthState('login');
        return;
      }
      setCurrentUser(user);
      setAuthState('authenticated');
    })();
  }, [bootAttempt]);
  useEffect(() => {
    if (authState !== 'unreachable') return
    const retry = () => { setAuthState('loading'); setBootAttempt(n => n + 1) }
    window.addEventListener('online', retry)
    return () => window.removeEventListener('online', retry)
  }, [authState]);

  // Suppress auth:expired redirect when browsing as a public guest (no currentUser).
  // Without this, incidental 401s on auth-required tabs would kick guests to login.
  useEffect(() => {
    const handler = () => {
      if (!currentUser) return;
      setCurrentUser(null); setAuthState('login');
    };
    window.addEventListener('auth:expired', handler);
    return () => window.removeEventListener('auth:expired', handler);
  }, [currentUser]);

  // Sync URL → state on back/forward
  useEffect(() => {
    const handler = () => {
      // Back closes the innermost compact overlay (detail sheet, preview)
      // instead of navigating. An overlay that already closed some other way
      // left a stale entry; skip it so one press still does something.
      const overlay = overlaysRef.current.pop()
      if (overlay) {
        if (!overlayClosersRef.current[overlay]?.()) history.back()
        return
      }
      const { view, settingsTab, q, tag, entry, collection, archive, job } = parseLocation()
      setCrawlJobUid(job)
      if (archive) setArchiveId(archive)
      setPendingCaptureLink(parseCaptureLink(window.location.search))
      setView(view)
      setSettingsTab(settingsTab)
      setSearchQuery(q)
      setTagFilter(tag)
      setSelectedEntryUid(entry)
      setSelectedEntry(null)
      setSelectedUids(entry ? new Set([entry]) : new Set())
      setSelectedCollectionUid(collection)
    }
    window.addEventListener('popstate', handler)
    return () => window.removeEventListener('popstate', handler)
  }, [])

  const [archives, setArchives] = useState([])
  const [archivesLoaded, setArchivesLoaded] = useState(false)
  const [archiveId, setArchiveId] = useState(null)
  const [crawlJobUid, setCrawlJobUid] = useState(() => parseLocation().job)
  const handleOpenCrawl = useCallback(({ archiveId: aid, jobUid }) => {
    const params = new URLSearchParams()
    params.set('archive', aid)
    params.set('job', jobUid)
    history.pushState({ archivrCrawl: true }, '', `/?${params}`)
    setArchiveId(aid)
    setView('archive')
    setCrawlJobUid(jobUid)
    setCaptureDialogOpen(false)
  }, [])
  const handleCloseCrawl = useCallback(() => {
    if (history.state?.archivrCrawl) history.back()
    else {
      const params = new URLSearchParams(window.location.search)
      params.delete('job')
      history.replaceState(null, '', `/${params.size ? `?${params}` : ''}`)
      setCrawlJobUid(null)
    }
  }, [])
  const [selectedCollectionUid, setSelectedCollectionUid] = useState(() => parseLocation().collection)
  const [collections, setCollections] = useState([])
  const [entries, setEntries] = useState([])
  const [visibleEntries, setVisibleEntries] = useState([])
  const visibleEntriesRef = useRef([])
  const entriesViewRef = useRef(null)
  const handleVisibleEntriesChange = useCallback((items) => {
    visibleEntriesRef.current = items
    setVisibleEntries(items)
  }, [])
  const initialEntriesRef = useRef(null)
  const entriesRequestRef = useRef(0)
  const [deletedUids, setDeletedUids] = useState(() => new Set())
  // Renames made in this session, keyed by entry_uid. Child rows live in each
  // EntryRow's private state (not `entries`), so they read titles through this.
  const [renamedTitles, setRenamedTitles] = useState(() => new Map())
  const [selectedEntryUid, setSelectedEntryUid] = useState(() => parseLocation().entry)
  const [selectedEntry, setSelectedEntry] = useState(null)
  const [selectedUids, setSelectedUids] = useState(() => {
    const e = parseLocation().entry
    return e ? new Set([e]) : new Set()
  })
  const [tagFilter, setTagFilter] = useState(() => parseLocation().tag)
  const [view, setView] = useState(() => parseLocation().view)
  const [settingsTab, setSettingsTab] = useState(() => parseLocation().settingsTab)
  const [searchQuery, setSearchQuery] = useState(() => parseLocation().q)
  const highlightTerms = useMemo(() => searchTerms(searchQuery), [searchQuery])
  const deferredHighlightTerms = useDeferredValue(highlightTerms)
  const lastSearchQueryRef = useRef(searchQuery)
  const [resultCount, setResultCount] = useState('')
  const [searchBusy, setSearchBusy] = useState(false)
  const [runs, setRuns] = useState([])
  const [tagNodes, setTagNodes] = useState([])
  const [captureDialogOpen, setCaptureDialogOpen] = useState(() => {
    const saved = sessionStorage.getItem('captureDialogOpen')
    return saved === 'true'
  })
  const [pendingCaptureLink, setPendingCaptureLink] = useState(() => parseCaptureLink(window.location.search) ?? INCOMING?.link ?? null)
  const [captureRequest, setCaptureRequest] = useState(null)

  const [toasts, setToasts] = useState([])
  const toastIdRef = useRef(0)
  const [pendingCaptures, setPendingCaptures] = useState(() => {
    try {
      const saved = JSON.parse(sessionStorage.getItem('pendingCaptures') || '[]')
      if (Array.isArray(saved)) return saved
    } catch {}
    return []
  })

  useEffect(() => {
    sessionStorage.setItem('pendingCaptures', JSON.stringify(pendingCaptures))
  }, [pendingCaptures])

  // Active jobs this session didn't submit: other tabs for users, any user for admins.
  // Poll every 3 s so their in-progress skeletons stay visible here too.
  const [foreignCaptures, setForeignCaptures] = useState([])
  const pendingCapturesRef = useRef(pendingCaptures)
  useEffect(() => { pendingCapturesRef.current = pendingCaptures }, [pendingCaptures])
  // Keep the capture dialog mounted once opened so in-flight job pollers
  // survive closing it; before first use it is a lazy chunk, not boot cost.
  const [captureMounted, setCaptureMounted] = useState(() =>
    captureDialogOpen || !!captureRequest || pendingCaptures.length > 0)
  useEffect(() => {
    if (captureDialogOpen || captureRequest || pendingCaptures.length > 0) setCaptureMounted(true)
  }, [captureDialogOpen, captureRequest, pendingCaptures.length])
  const handleCapturedRef = useRef(null)

  useEffect(() => {
    const clearCaptures = () => setForeignCaptures(prev => prev.length ? [] : prev)
    clearCaptures()
    if (!archiveId || !currentUser) return
    return watchForeignCaptures({
      archiveId,
      fetchJobs: listActiveCaptureJobs,
      getOwnJobs: () => pendingCapturesRef.current,
      updateCaptures: setForeignCaptures,
      onSettled: () => handleCapturedRef.current?.(),
    })
  }, [archiveId, !currentUser])

  const [ublockWarningIgnored, setUblockWarningIgnored] = useState(
    () => sessionStorage.getItem('ublockWarningIgnored') === 'true'
  )


  // ── Entry detail (shared between PreviewPanel and ContextRail) ──────────
  const [entryDetail, setEntryDetail] = useState(null)
  const detailSeqRef = useRef(0)
  const searchInputRef = useRef(null)
  const pendingSearchFocus = useRef(false)
  const firstArchiveLoad = useRef(true)
  const lastAnchorIndexRef = useRef(null)
  // Moving end of a keyboard (J/K) or shift-click range; the anchor is lastAnchorIndexRef.
  const cursorUidRef = useRef(null)
  // Monotonic token for j/k keyboard navigation; cancels stale fetchEntryDetail calls.
  const jkSeqRef = useRef(0)
  // uid → entry object cache; populated on every row click so ctrl/shift
  // selections can resolve child entries that aren't in the root entries array.
  const entryCacheRef = useRef(new Map())

  const humanizeTags = currentUser?.humanize_slugs ?? false;

  // Fetch entry detail whenever selected entry changes.
  // The backend gates by public accessibility, so guests get detail for public entries too.
  // A prefetched detail is shown without a loading state.
  useEffect(() => {
    const seq = ++detailSeqRef.current
    if (!selectedEntry || !archiveId) {
      setEntryDetail(null)
      return
    }
    const pre = entryPrefetch.take('detail', archiveId, selectedEntry.entry_uid)
    if (pre?.state === 'done') {
      setEntryDetail(pre.value)
      return
    }
    setEntryDetail(null)
    ;(pre?.promise ?? fetchEntryDetail(archiveId, selectedEntry.entry_uid)).then(det => {
      if (seq !== detailSeqRef.current) return
      setEntryDetail(det)
    }).catch(() => {})
  }, [selectedEntry, archiveId])

  // Warm the rows around the single selection, nearest first and the row in
  // the direction of travel ahead of the one behind.
  const prevSelectedIndexRef = useRef(-1)
  useEffect(() => {
    if (view !== 'archive' || !archiveId || !selectedEntryUid) return
    const items = visibleEntriesRef.current
    const index = items.findIndex(item => item.entry.entry_uid === selectedEntryUid)
    if (index === -1) return
    const prev = prevSelectedIndexRef.current
    prevSelectedIndexRef.current = index
    for (const offset of neighborOffsets(prev === -1 ? 1 : index - prev)) {
      const item = items[index + offset]
      if (!item) continue
      const uid = item.entry.entry_uid
      prefetchEntry(archiveId, uid, { signedIn: !!currentUser, hasChildren: !!item.entry.child_count })
    }
  }, [selectedEntryUid, visibleEntries, archiveId, view, !currentUser])

  // Rows the pointer rests on or heads towards (EntriesView → pointerIntent.js).
  // The selected row is skipped: its data is already shown.
  const selectedEntryUidRef = useRef(selectedEntryUid)
  useEffect(() => { selectedEntryUidRef.current = selectedEntryUid }, [selectedEntryUid])
  const handleEntryIntent = useCallback((uid) => {
    if (!archiveId || uid === selectedEntryUidRef.current) return
    const entry = visibleEntriesRef.current.find(item => item.entry.entry_uid === uid)?.entry
      ?? entryCacheRef.current.get(uid)
      ?? entries.find(e => e.entry_uid === uid)
    prefetchEntry(archiveId, uid, { signedIn: !!currentUser, hasChildren: !!entry?.child_count })
  }, [archiveId, entries, !currentUser])

  // Persist captureDialogOpen to sessionStorage
  useEffect(() => {
    sessionStorage.setItem('captureDialogOpen', captureDialogOpen)
  }, [captureDialogOpen])

  const loadEntries = useCallback(async (aid, q, tag, collUid) => {
    if (!aid) return
    const request = ++entriesRequestRef.current
    setSearchBusy(true)
    try {
      let results
      const initial = initialEntriesRef.current
      initialEntriesRef.current = null
      if (initial?.aid === aid && initial.collection === collUid && !q && !tag) {
        results = initial.entries
      } else if (q || tag) {
        results = await searchEntries(aid, q, tag, collUid)
      } else {
        results = await fetchEntries(aid, collUid)
      }
      if (request !== entriesRequestRef.current) return
      // A reload follows captures and child deletes; drop warmed rows with it.
      entryPrefetch.invalidate(aid)
      startTransition(() => setEntries(results))
      // Prune multi-selection to only entries still visible after load.
      // Single-select (size 1) survives naturally; bulk-select is clipped to visible rows.
      setSelectedUids(prev => {
        if (prev.size < 2) return prev  // single-select persists across search/filter
        const visible = new Set(results.map(e => e.entry_uid))
        const pruned = new Set([...prev].filter(uid => visible.has(uid)))
        return pruned.size === prev.size ? prev : pruned
      })
      setResultCount(results.length === 0 ? 'No results' : `${results.length} result${results.length === 1 ? '' : 's'}`)
    } catch {
      if (request !== entriesRequestRef.current) return
      setEntries([])
      setResultCount('Search failed. Try again.')
    } finally {
      if (request === entriesRequestRef.current) setSearchBusy(false)
    }
  }, [])

  const refreshAfterStoreImport = useCallback(() => {
    if (!archiveId) return
    loadEntries(archiveId, searchQuery, tagFilter, selectedCollectionUid)
    fetchRuns(archiveId).then(setRuns).catch(() => {})
    fetchTags(archiveId).then(setTagNodes).catch(() => {})
    listCollections(archiveId, { force: true }).then(setCollections).catch(() => {})
  }, [archiveId, searchQuery, tagFilter, selectedCollectionUid, loadEntries])

  // Load archives once authenticated. Public-session auth also pre-sets archiveId in the auth
  // useEffect; this effect handles the normal authenticated path and page refreshes.
  useEffect(() => {
    if (authState !== 'authenticated') return
    if (archiveId) return // already set (public-session path set it synchronously)
    fetchArchives().then(list => {
      setArchives(list)
      setArchivesLoaded(true)
      if (list.length > 0) {
        const { archive: archiveParam } = parseLocation()
        const preferred = archiveParam ? list.find(a => a.id === archiveParam) : null
        // An invalid capture target is resolved below with a visible error.
        setArchiveId(preferred?.id ?? (parseCaptureLink(window.location.search) ? null : list[0].id))
      }
    })
  }, [authState, archiveId])

  // Archive change: reset selection and load runs/tags for signed-in users.
  // Entry fetching is owned solely by the filter effect below.
  useEffect(() => {
    if (!archiveId) return
    const isGuest = !currentUser
    if (firstArchiveLoad.current) {
      firstArchiveLoad.current = false
      const tasks = []
      if (!isGuest) {
        tasks.push(fetchRuns(archiveId).then(setRuns))
        tasks.push(fetchTags(archiveId).then(setTagNodes))
      }
      if (tasks.length) Promise.all(tasks)
      return
    }
    setTagFilter(null)
    setSelectedEntry(null)
    setSelectedEntryUid(null)
    setSelectedUids(new Set())
    setSelectedCollectionUid(null)
    const tasks = []
    if (!isGuest) {
      tasks.push(fetchRuns(archiveId).then(setRuns))
      tasks.push(fetchTags(archiveId).then(setTagNodes))
    }
    Promise.all(tasks)
  }, [archiveId, !currentUser]) // distinguishes guest vs authenticated without firing on preference changes

  // One fetch path for boot, archive/collection switches and debounced search.
  // Only typing is debounced; archive/collection/tag switches load immediately.
  useEffect(() => {
    if (authState !== 'authenticated' || archiveId === null) return
    const searchChanged = lastSearchQueryRef.current !== searchQuery
    lastSearchQueryRef.current = searchQuery
    const timer = setTimeout(() => {
      loadEntries(archiveId, searchQuery, tagFilter, selectedCollectionUid)
    }, searchChanged ? 300 : 0)
    return () => {
      clearTimeout(timer)
      // Invalidate a request whose filters are no longer current.
      entriesRequestRef.current++
    }
  }, [authState, searchQuery, tagFilter, archiveId, selectedCollectionUid, loadEntries])

  useEffect(() => {
    if (tagFilter !== null) setView('archive')
  }, [tagFilter])

  const handleArchiveChange = useCallback((id) => {
    setCrawlJobUid(null)
    setArchiveId(id)
    setSelectedCollectionUid(null)
    // Update URL so refresh/share reopens the correct archive.
    const params = new URLSearchParams(window.location.search)
    params.set('archive', id)
    params.delete('collection')
    const qs = params.toString()
    history.replaceState(null, '', window.location.pathname + (qs ? '?' + qs : ''))
  }, [])

  // Load collection list for the switcher — listCollections is now public so guests get it too.
  useEffect(() => {
    if (!archiveId) { setCollections([]); return }
    listCollections(archiveId).then(setCollections).catch(() => setCollections([]))
  }, [archiveId])

  const handleCollectionChange = useCallback((uid) => {
    // Resolve which collection record applies: named uid or the _default_ collection.
    // If the guest would land on an auth-required collection, redirect to login.
    if (!currentUser) {
      const coll = uid
        ? collections.find(c => c.collection_uid === uid)
        : collections.find(c => c.slug === '_default_')
      if (coll?.requires_auth) { setAuthState('login'); return }
    }
    setSelectedCollectionUid(uid)
    setSelectedEntry(null)
    setSelectedEntryUid(null)
    setSelectedUids(new Set())
    const params = new URLSearchParams(window.location.search)
    if (uid) { params.set('collection', uid); params.set('archive', archiveId) }
    else { params.delete('collection'); if (archiveId) params.set('archive', archiveId) }
    const qs = params.toString()
    history.replaceState(null, '', window.location.pathname + (qs ? '?' + qs : ''))
  }, [archiveId, currentUser, collections])

  const handleViewChange = useCallback((name) => {
    setCrawlJobUid(null)
    startTransition(() => setView(name))
    if (name === 'tags' && archiveId) {
      fetchTags(archiveId).then(setTagNodes)
    }
  }, [archiveId])

  // Sync view + settingsTab → URL (skip when serving a standalone preview page)
  // Preserve existing search params so ?q/tag/entry survive view navigation.
  useEffect(() => {
    if (PREVIEW_ROUTE) return
    const path = locationPath(view, settingsTab)
    if (window.location.pathname !== path) {
      history.pushState(null, '', path + window.location.search)
    }
  }, [view, settingsTab])

  const selectEntry = useCallback((entry) => {
    setSelectedEntryUid(entry ? entry.entry_uid : null)
    setSelectedEntry(entry)
  }, [])

  // ── Compact layout (≤760px, docs/design/2026-12-20-mobile-pwa.md) ──────
  const compact = useMediaQuery(COMPACT_QUERY)
  const online = useOnline()
  // Compact overlays each own a history entry so the back gesture closes
  // them; innermost last. Closers return whether they closed anything.
  const overlaysRef = useRef([])
  const overlayClosersRef = useRef({})
  const pushOverlay = useCallback((name) => {
    overlaysRef.current.push(name)
    history.pushState({ archivrOverlay: name }, '', window.location.href)
  }, [])
  const closeOverlay = useCallback((name) => {
    const stack = overlaysRef.current
    if (stack[stack.length - 1] === name) {
      history.back() // the popstate handler runs the closer
      return
    }
    const i = stack.lastIndexOf(name)
    if (i !== -1) stack.splice(i, 1)
    overlayClosersRef.current[name]?.()
  }, [])

  // The rail as a full-screen detail sheet.
  const [sheetOpen, setSheetOpen] = useState(false)
  const sheetOpenRef = useRef(false)
  sheetOpenRef.current = sheetOpen
  const openSheet = useCallback(() => {
    if (!compact || sheetOpenRef.current) return
    sheetOpenRef.current = true
    setSheetOpen(true)
    pushOverlay('sheet')
  }, [compact, pushOverlay])
  const closeSheet = useCallback(() => closeOverlay('sheet'), [closeOverlay])
  overlayClosersRef.current.sheet = () => {
    const wasOpen = sheetOpenRef.current
    sheetOpenRef.current = false
    setSheetOpen(false)
    return wasOpen
  }
  useEffect(() => {
    if (compact) return
    setSheetOpen(false)
    overlaysRef.current = []
  }, [compact])
  // An emptied selection (Escape, delete) has nothing left to show.
  useEffect(() => {
    if (sheetOpen && selectedUids.size === 0) closeSheet()
  }, [sheetOpen, selectedUids, closeSheet])

  // More (compact tab bar): the destinations and account actions the topbar
  // shows on wider layouts.
  const [moreOpen, setMoreOpen] = useState(false)
  const { resolved: resolvedTheme, toggleTheme } = useTheme()
  const closeMore = useCallback(() => setMoreOpen(false), [])
  const moreItems = [
    { id: 'view:runs', label: 'Runs' },
    { id: 'view:admin', label: 'Admin' },
    { id: 'view:settings', label: 'Settings' },
    { separator: true },
    { id: 'theme', label: resolvedTheme === 'dark' ? 'Use light theme' : 'Use dark theme' },
    { id: 'logout', label: 'Log out' },
  ]
  async function runMoreAction(id) {
    setMoreOpen(false)
    if (id.startsWith('view:')) handleViewChange(id.slice('view:'.length))
    else if (id === 'theme') toggleTheme()
    else if (id === 'logout') {
      await apiLogout()
      setCurrentUser(null)
      window.location.reload()
    }
  }

  // Select one row alone, as a plain click does.
  const selectOnly = useCallback((entry) => {
    entryCacheRef.current.set(entry.entry_uid, entry)
    cursorUidRef.current = entry.entry_uid
    lastAnchorIndexRef.current = entry.entry_uid
    // Invalidate any in-flight j/k uncached-child fetch.
    ++jkSeqRef.current
    setSelectedUids(new Set([entry.entry_uid]))
    selectEntry(entry)
  }, [selectEntry])

  const handleRowClick = useCallback((entry, e) => {
    // Cache every clicked entry so shift/ctrl can resolve child entries
    // that are not present in the root `entries` array.
    entryCacheRef.current.set(entry.entry_uid, entry)
    cursorUidRef.current = entry.entry_uid
    // Invalidate any in-flight j/k uncached-child fetch.
    ++jkSeqRef.current

    if (e.shiftKey && lastAnchorIndexRef.current !== null) {
      e.preventDefault()
      // Use the flattened visible order so child rows (not in the root
      // `entries` array) participate even when the list is virtualized.
      const allUids = (visibleEntriesRef.current.length
        ? visibleEntriesRef.current
        : entries.map(entry => ({ entry }))).map(item => item.entry.entry_uid)
      const anchorIdx = allUids.indexOf(lastAnchorIndexRef.current)
      const clickIdx = allUids.indexOf(entry.entry_uid)
      if (anchorIdx === -1 || clickIdx === -1) {
        lastAnchorIndexRef.current = entry.entry_uid
        setSelectedUids(new Set([entry.entry_uid]))
        selectEntry(entry)
        return
      }
      const lo = Math.min(anchorIdx, clickIdx)
      const hi = Math.max(anchorIdx, clickIdx)
      const uids = new Set(allUids.slice(lo, hi + 1))
      setSelectedUids(uids)
      if (uids.size === 1) selectEntry(entry)
    } else if (e.ctrlKey || e.metaKey) {
      lastAnchorIndexRef.current = entry.entry_uid
      const next = new Set(selectedUids)
      if (next.has(entry.entry_uid)) next.delete(entry.entry_uid)
      else next.add(entry.entry_uid)
      setSelectedUids(next)
      if (next.size === 0) {
        selectEntry(null)
      } else if (next.size === 1) {
        // Resolve the remaining UID — may be a child not in the root entries array
        // and not yet cached (e.g. picked up via shift-range without a direct click).
        const [remainingUid] = next
        const cached = entryCacheRef.current.get(remainingUid)
            ?? entries.find(x => x.entry_uid === remainingUid)
            ?? null
        if (cached) {
          selectEntry(cached)
        } else {
          showUncachedEntry(remainingUid, ++jkSeqRef.current)
        }
      } else {
        selectEntry(null)
      }
    } else {
      selectOnly(entry)
      openSheet()
    }
  }, [entries, selectedUids, selectEntry, selectOnly, openSheet, archiveId])

  // ── Entry context menu ────────────────────────────────────────────────
  // The first right-click on a row opens archivr's menu; a second one while
  // it is open falls through to the browser's own menu.
  const [entryMenu, setEntryMenu] = useState(null) // { x, y, entry, bulk, expanded, focusFirst, anchor }
  // Set synchronously, so the second right-click sees the menu as open even
  // before React re-renders.
  const entryMenuOpenRef = useRef(false)
  const entryMenuAnchorRef = useRef(null)
  // Rail actions wait for the rail to show the entry they target.
  const [pendingRailAction, setPendingRailAction] = useState(null) // { action, uid } (uid null: the multi-selection)

  const closeEntryMenu = useCallback((restoreFocus = false) => {
    if (!entryMenuOpenRef.current) return
    entryMenuOpenRef.current = false
    const anchor = entryMenuAnchorRef.current
    entryMenuAnchorRef.current = null
    if (restoreFocus && anchor?.isConnected && document.activeElement?.closest?.('.context-menu')) {
      anchor.focus({ preventScroll: true })
    }
    setEntryMenu(null)
  }, [])

  // The menu is only rendered in the Archive view; leaving it closes the menu.
  useEffect(() => { closeEntryMenu() }, [view, archiveId, closeEntryMenu])

  const handleRowContextMenu = useCallback((entry, e) => {
    // A touch long press opens the menu as a sheet; Android follows our
    // synthetic event with its own for the same press, which is absorbed.
    const touch = isTouchContextMenu(e.nativeEvent)
    if (touch) {
      e.preventDefault()
      if (entryMenuOpenRef.current) return
    } else if (entryMenuOpenRef.current) {
      closeEntryMenu()
      return
    }
    e.preventDefault()
    const uid = entry.entry_uid
    const bulk = selectedUids.size >= 2 && selectedUids.has(uid)
    if (!bulk && !(selectedUids.size === 1 && selectedUids.has(uid))) selectOnly(entry)
    const anchor = e.currentTarget
    const toggle = anchor.closest('[data-entry-uid]')?.querySelector(':scope > .entry-row-main .entry-expand-btn')
    // The context-menu key and Shift+F10 report no pointer position.
    const fromKeyboard = e.clientX === 0 && e.clientY === 0
    const rect = fromKeyboard ? anchor.getBoundingClientRect() : null
    entryMenuOpenRef.current = true
    entryMenuAnchorRef.current = anchor
    setEntryMenu({
      x: fromKeyboard ? rect.left + 24 : e.clientX,
      y: fromKeyboard ? rect.bottom : e.clientY,
      entry,
      bulk,
      expanded: toggle ? toggle.getAttribute('aria-expanded') === 'true' : null,
      focusFirst: fromKeyboard,
      touch,
      anchor,
    })
  }, [selectedUids, selectOnly, closeEntryMenu])

  // Selected entries in list order, resolved to entry objects where known.
  function orderedSelectedEntries() {
    const items = visibleEntriesRef.current.length
      ? visibleEntriesRef.current
      : entries.map(entry => ({ entry, parentUid: null }))
    return items
      .map(item => item.entry)
      .filter(entry => selectedUids.has(entry.entry_uid))
      .map(entry => entryCacheRef.current.get(entry.entry_uid)
        ?? entries.find(x => x.entry_uid === entry.entry_uid)
        ?? entry)
  }

  async function copyWithToast(text, headline, locator = text) {
    try {
      await copyText(text)
      handleToast('', locator, 'success', headline)
    } catch (err) {
      handleToast(err.message, null, 'error', 'Copy failed')
    }
  }

  function runEntryMenuAction(id) {
    const menu = entryMenu
    if (!menu) return
    closeEntryMenu(true)
    const { entry, bulk } = menu
    const uid = entry.entry_uid
    switch (id) {
      case 'open':
      case 'rename':
      case 'tag':
      case 'export':
      case 'delete':
        // On the compact layout the rail is the detail sheet; show it first.
        openSheet()
        setPendingRailAction({ action: id, uid: bulk ? null : uid })
        return
      case 'preview-tab':
        window.open(`/preview/${encodeURIComponent(archiveId)}/${encodeURIComponent(uid)}`, '_blank', 'noopener')
        return
      case 'original':
        window.open(entry.original_url, '_blank', 'noopener,noreferrer')
        return
      case 'copy-link':
        copyWithToast(entryLink(window.location.origin, archiveId, uid), 'Link copied')
        return
      case 'copy-original':
        copyWithToast(entry.original_url, 'Copied')
        return
      case 'copy-links': {
        const links = orderedSelectedEntries().map(e => entryLink(window.location.origin, archiveId, e.entry_uid))
        copyWithToast(links.join('\n'), `${links.length} links copied`, null)
        return
      }
      case 'copy-originals': {
        const urls = orderedSelectedEntries().map(e => e.original_url).filter(Boolean)
        copyWithToast(urls.join('\n'), `${urls.length} original URL${urls.length === 1 ? '' : 's'} copied`, null)
        return
      }
      case 'expand':
      case 'collapse':
        menu.anchor.closest('[data-entry-uid]')?.querySelector(':scope > .entry-row-main .entry-expand-btn')?.click()
        return
    }
  }

  useEffect(() => {
    const pending = pendingRailAction
    if (!pending) return
    if (pending.uid) {
      if (selectedEntryUid !== pending.uid) { setPendingRailAction(null); return }
      if (entryDetail?.summary.entry_uid !== pending.uid) return
    } else if (selectedUids.size < 2) {
      setPendingRailAction(null)
      return
    }
    setPendingRailAction(null)
    if (pending.action === 'tag') document.querySelector('.context-rail [data-shortcut="tag"]')?.focus()
    else clickRail(pending.action)
  }, [pendingRailAction, entryDetail, selectedEntryUid, selectedUids])

  const handleTagFilterSet = useCallback((fullPath) => {
    setTagFilter(fullPath)
  }, [])

  const handleClearTagFilter = useCallback(() => {
    setTagFilter(null)
  }, [])

  const handleTagsRefresh = useCallback(() => {
    if (archiveId) fetchTags(archiveId).then(setTagNodes)
  }, [archiveId])

  // Resolve an entry that is neither cached nor a root row (an unexpanded
  // child) from its detail, and keep that detail for the selection's detail
  // fetch. The token drops a slow fetch that settles after the user moved on.
  function showUncachedEntry(uid, tok) {
    const pre = entryPrefetch.take('detail', archiveId, uid)
    ;(pre?.promise ?? fetchEntryDetail(archiveId, uid))
      .then(det => {
        if (tok !== jkSeqRef.current || !det?.summary) return
        entryCacheRef.current.set(uid, det.summary)
        entryPrefetch.prime('detail', archiveId, uid, det)
        selectEntry(det.summary)
      })
      .catch(() => {})
  }

  const handleTagRenamed = useCallback((oldFullPath, newFullPath) => {
    if (tagFilter === oldFullPath) {
      setTagFilter(newFullPath);
    } else if (tagFilter?.startsWith(oldFullPath + '/')) {
      setTagFilter(newFullPath + tagFilter.slice(oldFullPath.length));
    }
  }, [tagFilter]);

  const handleTagDeleted = useCallback((deletedFullPath) => {
    if (tagFilter === deletedFullPath || tagFilter?.startsWith(deletedFullPath + '/')) {
      setTagFilter(null);
    }
  }, [tagFilter]);

  const handleEntryTitleChange = useCallback((entryUid, newTitle) => {
    // Bulk title generation renames rows that are not selected and may be warm.
    entryPrefetch.invalidate(archiveId, new Set([entryUid]))
    setRenamedTitles(prev => new Map(prev).set(entryUid, newTitle))
    const cached = entryCacheRef.current.get(entryUid)
    if (cached) entryCacheRef.current.set(entryUid, { ...cached, title: newTitle })
    setEntries(prev => prev.map(e =>
      e.entry_uid === entryUid ? { ...e, title: newTitle } : e
    ))
    setSelectedEntry(prev =>
      prev && prev.entry_uid === entryUid ? { ...prev, title: newTitle } : prev
    )
    setEntryDetail(prev =>
      prev && prev.summary.entry_uid === entryUid
        ? { ...prev, summary: { ...prev.summary, title: newTitle } }
        : prev
    )
  }, [archiveId])

  const handleDetailRefresh = useCallback(() => {
    if (!archiveId || !selectedEntry) return
    const seq = ++detailSeqRef.current
    fetchEntryDetail(archiveId, selectedEntry.entry_uid, { force: true }).then(det => {
      if (seq !== detailSeqRef.current) return
      entryPrefetch.prime('detail', archiveId, selectedEntry.entry_uid, det)
      setEntryDetail(det)
    }).catch(() => {})
  }, [archiveId, selectedEntry])

  const handleEntryDeleted = useCallback((entryUid) => {
    const isRoot = entries.some(e => e.entry_uid === entryUid)
    setDeletedUids(prev => { const n = new Set(prev); n.add(entryUid); return n })
    setEntries(prev => prev.filter(e => e.entry_uid !== entryUid))
    setSelectedEntry(prev => prev?.entry_uid === entryUid ? null : prev)
    setSelectedEntryUid(prev => prev === entryUid ? null : prev)
    setSelectedUids(prev => { const n = new Set(prev); n.delete(entryUid); return n })
    // Child delete: parent row's child_count/size are stale — reload after state updates.
    if (!isRoot) loadEntries(archiveId, searchQuery, tagFilter, selectedCollectionUid)
  }, [entries, archiveId, searchQuery, tagFilter, selectedCollectionUid, loadEntries])

  const handleBulkDeleted = useCallback((uids) => {
    const rootUids = new Set(entries.map(e => e.entry_uid))
    const hasChildDelete = [...uids].some(u => !rootUids.has(u))
    entryPrefetch.invalidate(archiveId, uids)
    setDeletedUids(prev => { const n = new Set(prev); uids.forEach(u => n.add(u)); return n })
    setEntries(prev => prev.filter(e => !uids.has(e.entry_uid)))
    setSelectedUids(new Set())
    setSelectedEntry(null)
    setSelectedEntryUid(null)
    if (hasChildDelete) loadEntries(archiveId, searchQuery, tagFilter, selectedCollectionUid)
  }, [entries, archiveId, searchQuery, tagFilter, selectedCollectionUid, loadEntries])

  // Auto-snap: drive selectedEntryUid from selectedUids so URL sync and detail
  // panel stay correct. size >= 2 clears single-entry state (bulk panel takes over).
  useEffect(() => {
    if (selectedUids.size >= 2) {
      setSelectedEntryUid(null)
      setSelectedEntry(null)
    } else if (selectedUids.size === 1) {
      const [uid] = selectedUids
      setSelectedEntryUid(uid)
      // selectedEntry object restored by the existing restore effect below
    } else {
      setSelectedEntryUid(null)
      setSelectedEntry(null)
    }
  }, [selectedUids])

  const selectedEntries = useMemo(() => {
    const list = visibleEntries.length ? visibleEntries.map(item => item.entry) : entries
    return list.filter(entry => selectedUids.has(entry.entry_uid))
  }, [visibleEntries, entries, selectedUids])

  // Restore selectedEntry object from selectedEntryUid when entries load.
  // Handles page refresh and back/forward navigation where only the UID is known.
  useEffect(() => {
    if (!selectedEntryUid || selectedEntry) return
    const found = entries.find(e => e.entry_uid === selectedEntryUid)
    if (found) setSelectedEntry(found)
  }, [entries, selectedEntryUid, selectedEntry])

  // Sync search params → URL via replaceState (no new history entry).
  // ?archive=<id> is preserved whenever it was already in the URL (sticky) so that
  // multi-archive public links (?archive=other) survive navigation to the default collection.
  useEffect(() => {
    if (PREVIEW_ROUTE) return
    const existingParams = new URLSearchParams(window.location.search)
    const existingArchive = existingParams.get('archive')
    const params = new URLSearchParams()
    if (crawlJobUid && view === 'archive') {
      params.set('job', crawlJobUid)
      if (archiveId || existingArchive) params.set('archive', archiveId || existingArchive)
    }
    // Keep a pending capture intact through login and archive bootstrap.
    if (existingParams.has('capture')) {
      params.set('capture', existingParams.get('capture'))
      if (existingArchive) params.set('archive', existingArchive)
    }
    if (searchQuery) params.set('q', searchQuery)
    if (view === 'archive' && tagFilter) params.set('tag', tagFilter)
    if (view === 'archive' && selectedEntryUid) params.set('entry', selectedEntryUid)
    if (view === 'archive' && selectedCollectionUid) {
      params.set('collection', selectedCollectionUid)
      if (archiveId && !existingParams.has('capture')) params.set('archive', archiveId)
    } else if (existingArchive && archiveId && !existingParams.has('capture')) {
      // Preserve ?archive when already in the URL (e.g. default collection public link)
      params.set('archive', archiveId)
    }
    const qs = params.toString()
    const url = window.location.pathname + (qs ? '?' + qs : '')
    const current = window.location.pathname + window.location.search
    if (current !== url) history.replaceState(history.state, '', url)
    // sheetOpen: opening and closing the detail sheet moves between history
    // entries, and the one arrived at needs the current params too.
  }, [searchQuery, tagFilter, selectedEntryUid, selectedCollectionUid, archiveId, view, sheetOpen, crawlJobUid])

  // After switching to archive view via ⌘K, focus the search input once rendered.
  useEffect(() => {
    if (view === 'archive' && pendingSearchFocus.current) {
      pendingSearchFocus.current = false
      requestAnimationFrame(() => {
        searchInputRef.current?.focus()
        searchInputRef.current?.select()
      })
    }
  }, [view])

  const handleCaptureClick = useCallback(() => {
    setCaptureRequest(prev => prev ? { ...prev, open: false } : null)
    setCaptureDialogOpen(true)
  }, [])

  const handleCaptureClose = useCallback(() => {
    setCaptureDialogOpen(false)
  }, [])

  const handleCaptured = useCallback(() => {
    if (!archiveId) return
    return Promise.allSettled([
      loadEntries(archiveId, searchQuery, tagFilter, selectedCollectionUid),
      fetchRuns(archiveId).then(setRuns),
    ])
  }, [archiveId, searchQuery, tagFilter, selectedCollectionUid, loadEntries])
  useEffect(() => { handleCapturedRef.current = handleCaptured }, [handleCaptured])

  const handleToast = useCallback((text, locator, type = 'error', headline = null, options = {}) => {
    // Only suppress per-item ublock/cookie warnings (those carry a locator).
    // Batch summary warnings (locator = null) must always show.
    if (type === 'warning' && ublockWarningIgnored && locator) return
    const id = ++toastIdRef.current
    setToasts(prev => [...prev, { id, text, locator, type, headline, action: options.action }])
  }, [ublockWarningIgnored])

  useEffect(() => {
    if (!pendingCaptureLink || PREVIEW_ROUTE || authState !== 'authenticated') return
    if (!currentUser) { setAuthState('login'); return }
    if (!archivesLoaded) return
    const resolved = resolveCaptureLink(pendingCaptureLink, archives)
    // Consume only after auth and archive lookup; replaceState also prevents
    // Back/Forward from reopening the same processed request.
    const url = new URL(window.location.href)
    url.searchParams.delete('capture')
    history.replaceState(null, '', url.pathname + url.search + url.hash)
    setPendingCaptureLink(null)
    if (resolved.error) {
      handleToast(resolved.error, null, 'error', 'Capture link could not be opened')
      return
    }
    setArchiveId(resolved.archiveId)
    setCaptureDialogOpen(false)
    setCaptureRequest(makeCaptureLinkRequest(resolved))
  }, [pendingCaptureLink, archivesLoaded, archives, authState, currentUser, handleToast])

  // The installed app's Capture shortcut (/capture) opens the empty dialog.
  const incomingDialogRef = useRef(!!INCOMING?.dialog)
  useEffect(() => {
    if (!incomingDialogRef.current || authState !== 'authenticated') return
    incomingDialogRef.current = false
    if (!currentUser) { setAuthState('login'); return }
    setCaptureDialogOpen(true)
  }, [authState, currentUser])

  const handleDismissToast = useCallback((id) => {
    setToasts(prev => prev.filter(t => t.id !== id))
  }, [])

  const handleChildReorderError = useCallback((message) => {
    handleToast(message, null, 'error', 'Reorder failed')
  }, [handleToast])

  const handleIgnoreUblock = useCallback(() => {
    sessionStorage.setItem('ublockWarningIgnored', 'true')
    setUblockWarningIgnored(true)
    setToasts(prev => prev.filter(t => !(t.type === 'warning' && t.locator)))
  }, [])

  const handleJobStarted = useCallback((record) => {
    setPendingCaptures(prev => [...prev, record])
  }, [])

  const handleJobProgress = useCallback((id, crawl) => {
    setPendingCaptures(prev => prev.map(cap => cap.id === id ? { ...cap, crawl: { ...cap.crawl, ...crawl } } : cap))
  }, [])

  const handleStopCapture = useCallback(async (cap) => {
    try {
      await cancelCaptureJob(cap.archiveId, cap.jobUid)
      const markStopping = prev => prev.map(c => c.id === cap.id ? { ...c, crawl: { ...c.crawl, cancel_requested: true } } : c)
      setPendingCaptures(markStopping)
      setForeignCaptures(markStopping)
    } catch (err) {
      handleToast(err.message, cap.locator)
    }
  }, [handleToast])

  const handleJobSettled = useCallback((id) => {
    setPendingCaptures(prev => prev.filter(c => c.id !== id))
  }, [])

  const [previewEntryUid, setPreviewEntryUid] = useState(null)
  const [previewSeek, setPreviewSeek] = useState(null)
  const [currentAudio, setCurrentAudio] = useState(null)

  const previewEntryUidRef = useRef(null)
  previewEntryUidRef.current = previewEntryUid
  overlayClosersRef.current.preview = () => {
    const wasOpen = previewEntryUidRef.current != null
    setPreviewEntryUid(null)
    setPreviewSeek(null)
    return wasOpen
  }
  const handleOpenPreview = useCallback((seekSecs = null) => {
    if (!selectedEntry) return
    setPreviewSeek(
      typeof seekSecs === 'number' && Number.isFinite(seekSecs)
        ? { time: seekSecs, seq: Date.now() }
        : null
    )
    if (compact && previewEntryUidRef.current == null) pushOverlay('preview')
    setPreviewEntryUid(selectedEntry.entry_uid)
  }, [selectedEntry, compact, pushOverlay])
  const handleClosePreview = useCallback(() => {
    if (compact) closeOverlay('preview')
    else overlayClosersRef.current.preview()
  }, [compact, closeOverlay])
  const handlePlay = useCallback((src, entry, seekTo = null) => {
    setCurrentAudio({
      src,
      entry,
      seekTo: typeof seekTo === 'number' && Number.isFinite(seekTo) ? seekTo : null,
      seekSeq: Date.now(),
    })
  }, [])
  const handleCloseAudio = useCallback(() => setCurrentAudio(null), [])

  // Set by j/k inside the preview so the modal follows the newly selected entry.
  const keepPreviewRef = useRef(false)

  // Close stale modal when selection changes (audio persists intentionally),
  // unless the selection moved from inside the preview.
  useEffect(() => {
    setPreviewSeek(null)
    if (keepPreviewRef.current && selectedEntry) {
      keepPreviewRef.current = false
      setPreviewEntryUid(selectedEntry.entry_uid)
      return
    }
    setPreviewEntryUid(null)
  }, [selectedEntry])

  // ── Keyboard shortcuts ────────────────────────────────────────────────
  // One document listener; the keymap lives in keyboard.js. Row and list
  // movement works on the rendered DOM, like shift-click range selection.
  const [helpOpen, setHelpOpen] = useState(false)
  const pendingKeyRef = useRef(null) // { key, at } while a `g` sequence waits for its second key
  const keyHandlerRef = useRef(null)

  function focusSearch() {
    if (view === 'archive') {
      searchInputRef.current?.focus()
      searchInputRef.current?.select()
    } else {
      pendingSearchFocus.current = true
      setView('archive')
    }
  }

  // Resolve the entry object: visible flattened list, cache, then server.
  function showEntry(uid, tok) {
    const cached = visibleEntriesRef.current.find(item => item.entry.entry_uid === uid)?.entry
      ?? entryCacheRef.current.get(uid)
      ?? entries.find(x => x.entry_uid === uid)
      ?? null
    if (cached) selectEntry(cached)
    else showUncachedEntry(uid, tok)
  }

  function selectEntryUid(uid) {
    lastAnchorIndexRef.current = uid
    cursorUidRef.current = uid
    entriesViewRef.current?.scrollToUid(uid)
    if (selectedUids.size === 1 && selectedUids.has(uid)) return
    const tok = ++jkSeqRef.current
    setSelectedUids(new Set([uid]))
    showEntry(uid, tok)
  }

  function clickRail(name) {
    const el = document.querySelector(`.context-rail [data-shortcut="${name}"]`)
    if (!el) return false
    el.click()
    return true
  }

  // Returns false when the key did nothing, so its default action is kept.
  function runEntryShortcut(action, scope) {
    const items = visibleEntriesRef.current.length
      ? visibleEntriesRef.current
      : entries.map(entry => ({ entry, parentUid: null }))
    const uids = items.map(item => item.entry.entry_uid)
    const cursor = cursorUidRef.current
    const currentUid = cursor && selectedUids.has(cursor) ? cursor
      : selectedUids.size === 1 ? [...selectedUids][0] : null
    const index = currentUid ? uids.indexOf(currentUid) : -1
    const currentItem = index >= 0 ? items[index] : null
    switch (action) {
      case 'down':
      case 'up': {
        const nextUid = uids[stepIndex(uids.length, index, action === 'down' ? 1 : -1)]
        if (!nextUid) return false
        if (nextUid === currentUid && selectedUids.size === 1) return
        if (scope === 'preview') keepPreviewRef.current = true
        selectEntryUid(nextUid)
        return true
      }
      case 'first':
      case 'last': {
        const nextUid = action === 'first' ? uids[0] : uids[uids.length - 1]
        if (!nextUid) return false
        selectEntryUid(nextUid)
        return true
      }
      case 'extend:down':
      case 'extend:up': {
        const delta = action === 'extend:down' ? 1 : -1
        if (!currentUid) return runEntryShortcut(delta > 0 ? 'down' : 'up', scope)
        const nextUid = uids[stepIndex(uids.length, index, delta)]
        if (!nextUid) return false
        let anchor = uids.indexOf(lastAnchorIndexRef.current)
        if (anchor === -1) {
          anchor = index
          lastAnchorIndexRef.current = currentUid
        }
        const to = uids.indexOf(nextUid)
        cursorUidRef.current = nextUid
        const selected = new Set(uids.slice(Math.min(anchor, to), Math.max(anchor, to) + 1))
        const tok = ++jkSeqRef.current
        setSelectedUids(selected)
        if (selected.size === 1) showEntry(nextUid, tok)
        entriesViewRef.current?.scrollToUid(nextUid)
        return true
      }
      case 'expand':
      case 'collapse': {
        if (!currentUid || !currentItem) return false
        if (currentItem.parentUid) {
          // Children have no children of their own; h returns to the parent row.
          if (action === 'expand') return false
          selectEntryUid(currentItem.parentUid)
          return true
        }
        const entry = currentItem.entry
        if (!entry.child_count) return false
        const expanded = entriesViewRef.current?.isExpanded(currentUid) ?? false
        if (action === 'collapse') {
          if (!expanded) return false
          entriesViewRef.current?.collapse(currentUid)
          return true
        }
        if (!expanded) {
          entriesViewRef.current?.expand(currentUid)
          return true
        }
        const child = items.slice(index + 1).find(item => item.parentUid === currentUid)
        if (!child) return false
        selectEntryUid(child.entry.entry_uid)
        return true
      }
      case 'open':
      case 'original':
      case 'rename':
        return clickRail(action)
      case 'tag': {
        const input = document.querySelector('.context-rail [data-shortcut="tag"]')
        if (!input) return false
        input.focus()
        return true
      }
    }
    return false
  }

  // Tags, Collections and Runs mark their rows with data-nav-item (and tree
  // nodes with data-nav-node); keyboard focus is the cursor there.
  function runListShortcut(action) {
    const items = [...document.querySelectorAll('.workspace [data-nav-item]')]
      .filter(el => el.getClientRects().length > 0)
    if (items.length === 0) return false
    const current = document.activeElement?.closest?.('[data-nav-item]') ?? null
    const index = items.indexOf(current)
    const focusItem = (el) => {
      if (!el) return false
      el.focus()
      el.scrollIntoView({ block: 'nearest' })
      // Rows that select on click (Collections) follow the cursor.
      if (el.hasAttribute('data-nav-follow') && !el.classList.contains('is-active')) el.click()
    }
    switch (action) {
      case 'down':
      case 'up':
        return focusItem(items[stepIndex(items.length, index, action === 'down' ? 1 : -1)])
      case 'first':
        return focusItem(items[0])
      case 'last':
        return focusItem(items[items.length - 1])
      case 'open':
        if (!current) return false
        current.click()
        return
      case 'expand':
      case 'collapse': {
        if (!current) return false
        if (current.getAttribute('aria-expanded') === (action === 'expand' ? 'false' : 'true')) {
          current.click()
          return
        }
        const node = current.closest('[data-nav-node]')
        if (!node) return false
        const target = action === 'expand'
          ? [...node.querySelectorAll('[data-nav-item]')].find(el => el !== current)
          : node.parentElement?.closest('[data-nav-node]')?.querySelector('[data-nav-item]')
        return focusItem(target)
      }
    }
    return false
  }

  function runShortcut(action, scope) {
    if (action.startsWith('view:')) {
      const target = action === 'view:prev' ? cycle(NAV_VIEWS, view, -1)
        : action === 'view:next' ? cycle(NAV_VIEWS, view, 1)
        : action.slice('view:'.length)
      handleViewChange(target)
      return
    }
    switch (action) {
      case 'help':
        setHelpOpen(open => !open)
        return
      case 'close':
        if (scope === 'help') setHelpOpen(false)
        else handleClosePreview()
        return
      case 'escape':
        if (scope === 'help') {
          setHelpOpen(false)
          return
        }
        if (scope === 'archive' && selectedUids.size > 0) {
          setSelectedUids(new Set())
          document.activeElement?.blur?.()
          return
        }
        if (document.activeElement && document.activeElement !== document.body) {
          document.activeElement.blur()
          return
        }
        return false
      case 'search':
        focusSearch()
        return
      case 'capture':
        handleCaptureClick()
        return
      case 'tab:prev':
      case 'tab:next': {
        const tabs = [...document.querySelectorAll('.workspace .view-tabs .view-tab')]
        if (tabs.length === 0) return false
        const active = tabs.find(t => t.classList.contains('is-active'))
        cycle(tabs, active, action === 'tab:next' ? 1 : -1).click()
        return
      }
    }
    return scope === 'list' ? runListShortcut(action) : runEntryShortcut(action, scope)
  }

  function handleShortcutKey(e) {
    if (PREVIEW_ROUTE || crawlJobUid || authState !== 'authenticated') return
    // Dialogs without a keyboard scope (Capture, Export, tag picker) own the keyboard.
    const modals = document.querySelectorAll('dialog[open], [aria-modal="true"]')
    const modal = modals[modals.length - 1]
    if (modal && !modal.dataset.kbdScope) return
    const scope = modal ? modal.dataset.kbdScope
      : view === 'archive' ? 'archive'
      : view === 'tags' || view === 'collections' || view === 'runs' ? 'list'
      : 'view'

    // ⌘K / Ctrl+K also works while typing.
    if ((e.metaKey || e.ctrlKey) && !e.altKey && e.key === 'k') {
      if (modal) return
      e.preventDefault()
      focusSearch()
      return
    }
    if (e.metaKey || e.ctrlKey || e.altKey || e.defaultPrevented) return

    if (isEditableTarget(e.target)) {
      // Esc leaves a text field; Esc or Enter leaves the search box for the result list.
      const inSearch = e.target === searchInputRef.current
      if (e.key === 'Escape' || (inSearch && e.key === 'Enter')) {
        if (inSearch) e.preventDefault() // keep the query; type=search clears it on Esc
        e.target.blur()
        if (inSearch && e.key === 'Enter' && selectedUids.size === 0) {
          const first = visibleEntriesRef.current[0]?.entry.entry_uid
          if (first) selectEntryUid(first)
        }
      }
      return
    }

    const prefix = pendingKeyRef.current
    const pending = prefix && Date.now() - prefix.at < SEQUENCE_TIMEOUT_MS ? prefix.key : null
    const { action, pending: next } = resolveShortcut(pending, e.key, scope, { signedIn: !!currentUser })
    pendingKeyRef.current = next ? { key: next, at: Date.now() } : null
    if (next) {
      e.preventDefault()
      return
    }
    if (action && runShortcut(action, scope) !== false) e.preventDefault()
  }

  useEffect(() => { keyHandlerRef.current = handleShortcutKey })
  useEffect(() => {
    const handler = (e) => keyHandlerRef.current?.(e)
    document.addEventListener('keydown', handler)
    return () => document.removeEventListener('keydown', handler)
  }, [])

  // Toggle body class so fixed AudioBar doesn't obscure scrollable content
  useEffect(() => {
    document.body.classList.toggle('has-audio-bar', !!currentAudio)
    return () => document.body.classList.remove('has-audio-bar')
  }, [currentAudio])

  if (PREVIEW_ROUTE)           return <Suspense fallback={VIEW_FALLBACK}><PreviewPage archiveId={PREVIEW_ROUTE.archiveId} entryUid={PREVIEW_ROUTE.entryUid} /></Suspense>;
  if (authState === 'loading') return <div className="auth-loading">Loading…</div>;
  if (authState === 'unreachable') return (
    <div className="auth-loading auth-unreachable" role="alert">
      <p className="auth-unreachable-title">Can’t reach the archivr server</p>
      <p className="auth-unreachable-hint">
        {online ? 'The server did not answer. It may be restarting.' : 'You’re offline. Archivr will reconnect when your connection is back.'}
      </p>
      <button type="button" className="auth-unreachable-retry" onClick={() => { setAuthState('loading'); setBootAttempt(n => n + 1) }}>
        Retry
      </button>
    </div>
  );
  if (authState === 'setup')   return <SetupPage onComplete={() => setAuthState('login')} />;
  if (authState === 'login')   return <LoginPage onLogin={user => { setCurrentUser(user); setAuthState('authenticated'); }} />;

  return (
    <AuthContext.Provider value={{ currentUser, setCurrentUser }}>
      <HighlightTermsContext.Provider value={deferredHighlightTerms}>
        <Topbar
          archives={archives}
          archiveId={archiveId}
          onArchiveChange={handleArchiveChange}
          view={view}
          onViewChange={handleViewChange}
          onCaptureClick={handleCaptureClick}
          collections={collections}
          selectedCollectionUid={selectedCollectionUid}
          onCollectionChange={handleCollectionChange}
          isPublicSession={!currentUser}
          onSignInClick={() => setAuthState('login')}
          onPreloadView={preloadView}
          onPreloadCapture={preloadCapture}
        />
        {!online && (
          <div className="offline-banner" role="status">
            You’re offline. The app still opens, but archived content needs a connection to the server.
          </div>
        )}
        <main className={`app-shell${sheetOpen ? ' is-detail-open' : ''}`}>
          <div className="workspace">
            {view === 'archive' && (
              <div className="toolbar">
                <div className="search-field">
                  <span className="ico" aria-hidden="true">
                    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round">
                      <circle cx="11" cy="11" r="7"/><line x1="16.5" y1="16.5" x2="21" y2="21"/>
                    </svg>
                  </span>
                  <input
                    ref={searchInputRef}
                    className="search-input"
                    type="search"
                    aria-label="Search archive"
                    aria-busy={searchBusy}
                    placeholder="Search titles, contents, transcripts, summaries…"
                    value={searchQuery}
                    onChange={e => setSearchQuery(e.target.value)}
                  />
                  <span className="kbd">⌘K</span>
                  <button
                    type="button"
                    className="kbd kbd-button"
                    onClick={() => setHelpOpen(true)}
                    aria-label="Keyboard shortcuts"
                    title="Keyboard shortcuts (?)"
                  >?</button>
                </div>
                <span className="result-count">
                  {resultCount && <><b>{resultCount.split(' ')[0]}</b>{' '}{resultCount.split(' ').slice(1).join(' ')}</>}
                  {tagFilter && (
                    <button className="tag-filter-badge" onClick={handleClearTagFilter}>
                      × {humanizeTags ? displayPath(tagFilter) : tagFilter}
                    </button>
                  )}
                </span>
              </div>
            )}
            {view === 'archive' && (
            <EntriesView
                ref={entriesViewRef}
                entries={entries}
                selectedUids={selectedUids}
                onRowClick={handleRowClick}
                archiveId={archiveId}
                pendingCaptures={pendingCaptures}
                foreignCaptures={foreignCaptures}
                onStopCapture={handleStopCapture}
                onViewCapture={handleOpenCrawl}
                deletedUids={deletedUids}
                renamedTitles={renamedTitles}
                isPublicSession={!currentUser}
                canReorder={!!currentUser?.can_reorder_children}
                onChildReorderError={handleChildReorderError}
                onEntryIntent={handleEntryIntent}
                onRowContextMenu={handleRowContextMenu}
                onVisibleEntriesChange={handleVisibleEntriesChange}
                compact={compact}
              />
            )}
            {view === 'archive' && entryMenu && (
              <ContextMenu
                variant={entryMenu.touch ? 'sheet' : 'popover'}
                x={entryMenu.x}
                y={entryMenu.y}
                anchor={entryMenu.anchor}
                focusFirst={entryMenu.focusFirst}
                title={entryMenu.bulk ? `${selectedUids.size} selected` : valueText(entryMenu.entry.title) || entryMenu.entry.entry_uid}
                label={entryMenu.bulk ? `${selectedUids.size} selected entries` : `Entry: ${valueText(entryMenu.entry.title) || entryMenu.entry.entry_uid}`}
                items={entryMenuItems({
                  entry: entryMenu.entry,
                  bulkCount: entryMenu.bulk ? selectedUids.size : 0,
                  signedIn: !!currentUser,
                  openKind: entryDetail?.summary.entry_uid === entryMenu.entry.entry_uid ? entryOpenKind(entryDetail) : undefined,
                  expanded: entryMenu.expanded,
                  originalUrlCount: entryMenu.bulk ? orderedSelectedEntries().filter(e => e.original_url).length : 0,
                })}
                onSelect={runEntryMenuAction}
                onClose={closeEntryMenu}
              />
            )}
            {view === 'runs' && <Suspense fallback={VIEW_FALLBACK}><RunsView runs={runs} /></Suspense>}
            {view === 'admin' && <Suspense fallback={VIEW_FALLBACK}><AdminView archives={archives} /></Suspense>}
            {view === 'tags' && (
              <Suspense fallback={VIEW_FALLBACK}>
                <TagsView
                  archiveId={archiveId}
                  tagNodes={tagNodes}
                  tagFilter={tagFilter}
                  onTagFilterSet={handleTagFilterSet}
                  onViewChange={handleViewChange}
                  onTagRenamed={handleTagRenamed}
                  onTagDeleted={handleTagDeleted}
                  onTagsRefresh={handleTagsRefresh}
                  humanizeTags={humanizeTags}
                />
              </Suspense>
            )}
            {view === 'collections' && (
              <Suspense fallback={VIEW_FALLBACK}><CollectionsView archiveId={archiveId} /></Suspense>
            )}
            {view === 'settings' && (
              <Suspense fallback={VIEW_FALLBACK}>
                <SettingsView tab={settingsTab} onTabChange={setSettingsTab} archiveId={archiveId} onStoreImported={refreshAfterStoreImport} />
              </Suspense>
            )}
          </div>
          <ContextRail
            archiveId={archiveId}
            selectedEntry={selectedEntry}
            selectedUids={selectedUids}
            selectedEntries={selectedEntries}
            detail={entryDetail}
            onTagFilterSet={handleTagFilterSet}
            tagNodes={tagNodes}
            onTagsRefresh={handleTagsRefresh}
            onEntryTitleChange={handleEntryTitleChange}
            onEntryDeleted={handleEntryDeleted}
            onBulkDeleted={handleBulkDeleted}
            humanizeTags={humanizeTags}
            onDetailRefresh={handleDetailRefresh}
            onOpenPreview={handleOpenPreview}
            onPlay={handlePlay}
            isPublicSession={!currentUser}
            header={compact ? (
              <div className="sheet-header">
                <button type="button" className="sheet-back" onClick={closeSheet} aria-label="Back to the list">
                  <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true"><path d="M15 5l-7 7 7 7" /></svg>
                  <span>Back</span>
                </button>
                <span className="sheet-title">{selectedUids.size >= 2 ? `${selectedUids.size} selected` : 'Entry'}</span>
              </div>
            ) : null}
          />
        </main>
        {compact && view === 'archive' && selectedUids.size >= 2 && !sheetOpen && (
          <div className="selection-bar" role="region" aria-label="Selection">
            <span className="selection-bar-count"><b>{selectedUids.size}</b> selected</span>
            <button type="button" className="selection-bar-clear" onClick={() => setSelectedUids(new Set())}>Clear</button>
            <button type="button" className="selection-bar-actions" onClick={openSheet}>Actions</button>
          </div>
        )}
        {compact && currentUser && (
          <MobileNav
            view={view}
            onViewChange={handleViewChange}
            onCaptureClick={handleCaptureClick}
            onMoreClick={() => setMoreOpen(open => !open)}
            moreOpen={moreOpen}
            onPreloadView={preloadView}
            onPreloadCapture={preloadCapture}
          />
        )}
        {compact && moreOpen && (
          <ContextMenu
            variant="sheet"
            title={currentUser?.display_name || currentUser?.username}
            label="More"
            items={moreItems}
            onSelect={runMoreAction}
            onClose={closeMore}
          />
        )}
        {previewEntryUid && selectedEntry && selectedEntry.entry_uid === previewEntryUid && (
          <Suspense fallback={null}>
            <PreviewModal
              archiveId={archiveId}
              entry={selectedEntry}
              detail={entryDetail}
              onClose={handleClosePreview}
              onDetailRefresh={handleDetailRefresh}
              initialSeek={previewSeek}
              isPublicSession={!currentUser}
            />
          </Suspense>
        )}
        {currentAudio && (
          <AudioBar
            entry={currentAudio.entry}
            src={currentAudio.src}
            archiveId={archiveId}
            seekTo={currentAudio.seekTo ?? null}
            seekSeq={currentAudio.seekSeq ?? 0}
            onClose={handleCloseAudio}
          />
        )}
        {captureMounted && (
          <Suspense fallback={null}>
            <CaptureDialog
              open={captureDialogOpen}
              archiveId={archiveId}
              onClose={handleCaptureClose}
              onCaptured={handleCaptured}
              onToast={handleToast}
              activeJobs={pendingCaptures}
              onJobStarted={handleJobStarted}
              onJobProgress={handleJobProgress}
              onJobReconnecting={(id, reconnecting) => setPendingCaptures(prev => prev.map(cap => cap.id === id ? { ...cap, reconnecting } : cap))}
              onOpenCrawl={handleOpenCrawl}
              onJobSettled={handleJobSettled}
            />
          </Suspense>
        )}
        {captureRequest && (
          <Suspense fallback={null}>
            <CaptureDialog
              open={captureRequest.open}
              archiveId={captureRequest.archiveId}
              initialItems={captureRequest.initialItems}
              persistenceKey="captureItems:deeplink"
              requestKey={captureRequest.requestKey}
              onClose={() => setCaptureRequest(prev => prev ? { ...prev, open: false } : null)}
              onCaptured={handleCaptured}
              onToast={handleToast}
              onJobStarted={handleJobStarted}
              onJobProgress={handleJobProgress}
              onJobReconnecting={(id, reconnecting) => setPendingCaptures(prev => prev.map(cap => cap.id === id ? { ...cap, reconnecting } : cap))}
              onOpenCrawl={handleOpenCrawl}
              onJobSettled={handleJobSettled}
            />
          </Suspense>
        )}
        {crawlJobUid && archiveId && <Suspense fallback={<div role="status">Loading crawl monitor…</div>}><CrawlMonitor archiveId={archiveId} jobUid={crawlJobUid} onBack={handleCloseCrawl} /></Suspense>}
        {helpOpen && <Suspense fallback={null}><ShortcutHelp signedIn={!!currentUser} onClose={() => setHelpOpen(false)} /></Suspense>}
        <ToastStack toasts={toasts} onDismiss={handleDismissToast} onIgnoreUblock={handleIgnoreUblock} />
      </HighlightTermsContext.Provider>
    </AuthContext.Provider>
  )
}
