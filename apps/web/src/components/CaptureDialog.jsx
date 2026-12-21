import { useId, useRef, useEffect, useState } from 'react'
import * as defaultApi from '../api'
import { capturePersistenceKey, captureDraftItems, applyGeneratedTitle, applyTitleGenerationError, tweetStatusId, tweetStatusMode, applyTweetMode } from '../captureRequests'
import { toRows, validateBrowserData, buildBrowserSessionPayload } from '../browserData.js'
import { BrowserSessionToggle, BrowserDataSection } from './CaptureBrowserData.jsx'
import { isWholeTweetUrl, isVideoSource, isPlaylistSource, isCrawlableLocator, crawlScopeLabels, crawlSummary, createPoller, isAwaitingReview, EXTERNAL_MODES, EXTERNAL_MODE_HINTS, CLASSIFIER_DISCLOSURE } from '../crawl.js'

let nextItemId = 1

function makeItem(locator = '') {
  return {
    id: nextItemId++, locator, quality: 'best',
    // probe: tracks yt-dlp metadata fetch for the locator
    probeState: 'idle',    // 'idle' | 'probing' | 'done'
    probeQualities: null,  // null | string[] when done, e.g. ["1080p","720p","480p"]
    probeHasAudio: false,  // true when probe confirms at least one audio track
    status: 'idle', error: null, jobUid: null, archiveId: null,
    // playlist probe state
    playlistProbeState: 'idle',  // 'idle' | 'probing' | 'done' | 'error'
    playlistProbeError: null,    // server error message when playlistProbeState is 'error'
    playlistInfo: null,          // raw API response or null
    playlistItems: null,         // [{id, url, title, qualities, has_audio, quality}] or null
    playlistQuality: null,       // selected playlist-level quality string or null
    playlistExpanded: false,     // whether per-video list is expanded
    syncEnabled: false,          // sync mode toggle
    crawlEnabled: false, crawlMaxDepth: null, crawlMaxPages: null, crawlScope: 'prefix',
    crawlRespectRobots: null, crawlIncludeFiles: null, crawlMaxFileMib: null,
    crawlExternalMode: 'off', crawlMaxPagesPerExternalHost: null, crawlClassifyExternal: false,
  }
}

function makeFileItem(filename) {
  return {
    id: nextItemId++,
    kind: 'file',
    filename,
    uploadProgress: 0,
    uploadStatus: 'uploading',
    uploadLocator: null,
    uploadError: null,
    // Fields present for submission-logic compatibility
    locator: '',
    quality: 'best',
    probeState: 'idle',
    probeQualities: null,
    probeHasAudio: false,
    playlistProbeState: 'idle',
    playlistInfo: null,
    playlistItems: null,
    playlistQuality: null,
    playlistExpanded: false,
    syncEnabled: false,
    error: null,
    status: 'idle',
  }
}

function makeTextItem() {
  return {
    id: nextItemId++,
    kind: 'text',
    title: '',
    body: '',
    draftRevision: 0, titleRequestId: null, titleBusy: false, titleError: null,
    mime: 'text/markdown',
    // Fields present for submission-logic compatibility
    locator: '',
    quality: 'best',
    probeState: 'idle',
    probeQualities: null,
    probeHasAudio: false,
    playlistProbeState: 'idle',
    playlistInfo: null,
    playlistItems: null,
    playlistQuality: null,
    playlistExpanded: false,
    syncEnabled: false,
    error: null,
    status: 'idle',
  }
}

function applyPlaylistQuality(newQ, currentItems) {
  if (newQ === 'best') {
    return currentItems.map(item => ({ ...item, quality: 'best' }))
  }
  if (newQ === 'audio') {
    return currentItems.map(item => {
      if (item.has_audio) return { ...item, quality: 'audio' }
      // No audio track — same conflict rule as unsupported height:
      // keep a prior selection if one exists, otherwise leave null (blocks archive).
      if (item.quality !== null) return item
      return { ...item, quality: null }
    })
  }
  return currentItems.map(item => {
    // Exact match only: the video must list this quality in its available formats.
    // maxHeight >= newHeight would be a cap (yt-dlp silent fallback), not what
    // the user selected; a video with [2160p, 1080p] does NOT support 1440p.
    if (item.qualities.includes(newQ)) {
      return { ...item, quality: newQ }
    }
    // Quality not available for this item — keep prior selection if one exists,
    // otherwise null (conflict, blocks archive until user picks manually).
    if (item.quality !== null) return item
    return { ...item, quality: null }
  })
}

function hasConflict(item) {
  return Array.isArray(item.playlistItems) && item.playlistItems.some(pi => pi.quality === null)
}

function initialTweetModes(list) {
  const modes = (Array.isArray(list) ? list : [])
    .filter(it => it.kind !== 'file' && it.kind !== 'text')
    .map(it => tweetStatusMode(it.locator))
  const trace = modes.includes('trace')
  return { trace, thread: !trace && modes.includes('thread') }
}
export default function CaptureDialog({ open, archiveId, onClose, onCaptured, onToast, onJobStarted, onJobSettled, onJobProgress = null, onJobReconnecting = null, onOpenCrawl = null, activeJobs = [], api = defaultApi, initialItems, persistenceKey = 'captureItems', requestKey, allowFileUpload = true, browserSession = null }) {
  const draftKey = capturePersistenceKey(persistenceKey, initialItems, requestKey)
  const apiRef = useRef(api)
  apiRef.current = api
  const requestRef = useRef({ requestKey, draftKey })
  const titleRequestCounter = useRef(0)
  const dialogRef = useRef(null)
  const isFirstRenderRef = useRef(true)
  const wasOpenRef = useRef(false)
  // jobUid → poller; survives dialog close since component stays mounted
  const pollers = useRef(new Map())
  // itemId → debounce timeoutId for probe calls
  const probeTimers = useRef(new Map())
  // batchId → { total, archived, warnings, failed }; only populated for multi-URL submits
  const batchRef = useRef(new Map())
  // stable ref so probe callbacks always see the current archiveId
  const archiveIdRef = useRef(archiveId)
  useEffect(() => { archiveIdRef.current = archiveId }, [archiveId])
  const fileInputRef = useRef(null)
  const [dragOver, setDragOver] = useState(false)
  const [note, setNote] = useState('')
  const purposeId = useId()
  const purposeDescId = useId()
  // Mirror of items state kept in a ref so the native 'close' event handler
  // can read the latest items without going stale. Updated every render.
  const itemsRef = useRef([])
  // Set to true in handleArchive before dialog.close() so the 'close' handler
  // skips staged-file cleanup (the capture job will clean those up on success).
  const isSubmittingRef = useRef(false)
  // item.id → abort() function for in-flight XHR uploads
  const uploadXhrs = useRef(new Map())

  // Stable refs so polling callbacks always use the latest prop values
  const onCapturedRef = useRef(onCaptured)
  const onToastRef = useRef(onToast)
  useEffect(() => { onCapturedRef.current = onCaptured }, [onCaptured])
  useEffect(() => { onToastRef.current = onToast }, [onToast])

  const onJobStartedRef = useRef(onJobStarted)
  const onJobSettledRef = useRef(onJobSettled)
  const onJobProgressRef = useRef(onJobProgress)
  useEffect(() => { onJobProgressRef.current = onJobProgress }, [onJobProgress])
  const onJobReconnectingRef = useRef(onJobReconnecting)
  useEffect(() => { onJobReconnectingRef.current = onJobReconnecting }, [onJobReconnecting])
  const onOpenCrawlRef = useRef(onOpenCrawl)
  useEffect(() => { onOpenCrawlRef.current = onOpenCrawl }, [onOpenCrawl])
  useEffect(() => { onJobStartedRef.current = onJobStarted }, [onJobStarted])
  useEffect(() => { onJobSettledRef.current = onJobSettled }, [onJobSettled])

  function loadItems(seed, key, restore = true) {
    let saved = null
    if (restore) {
      try { saved = JSON.parse(sessionStorage.getItem(key) || 'null') } catch {}
    }
    const drafts = captureDraftItems(saved, seed, requestKey)
      .filter(it => it.kind !== 'file' && (!it.status || it.status === 'idle'))
    drafts.forEach(it => { if (it.id >= nextItemId) nextItemId = it.id + 1 })
    const restored = drafts.map(it => ({
      ...(it.kind === 'text' ? makeTextItem() : makeItem(it.locator)), ...it,
      titleBusy: false, titleRequestId: null, titleError: null,
    }))
    return restored.length ? restored : [makeItem()]
  }
  const [items, setItems] = useState(() => loadItems(initialItems, draftKey))
  itemsRef.current = items
  const [tweetThread, setTweetThread] = useState(() => initialTweetModes(items).thread)
  const [tweetTrace, setTweetTrace] = useState(() => initialTweetModes(items).trace)

  // Ignore the transitional render when a new request arrives. Its old rows
  // belong to the previous namespace, and must never leak into the new one.
  useEffect(() => {
    if (requestRef.current.requestKey !== requestKey || requestRef.current.draftKey !== draftKey) {
      probeTimers.current.forEach(id => clearTimeout(id))
      probeTimers.current.clear()
      requestRef.current = { requestKey, draftKey }
      const nextItems = loadItems(initialItems, draftKey, false)
      const nextModes = initialTweetModes(nextItems)
      setItems(nextItems)
      setNote('')
      setTweetThread(nextModes.thread)
      setTweetTrace(nextModes.trace)
      return
    }
    const drafts = items.filter(it => it.kind !== 'file')
    const saved = initialItems != null || requestKey != null ? { requestKey: requestKey ?? null, items: drafts } : drafts
    try { sessionStorage.setItem(draftKey, JSON.stringify(saved)) } catch {}
  }, [items, draftKey, requestKey])

  const providerKey = `${persistenceKey}:titleProvider`
  const [titleProvider, setTitleProvider] = useState(() => {
    try { return sessionStorage.getItem(providerKey) || '' } catch { return '' }
  })
  const providerKeyRef = useRef(providerKey)
  useEffect(() => {
    if (providerKeyRef.current !== providerKey) {
      providerKeyRef.current = providerKey
      try { setTitleProvider(sessionStorage.getItem(providerKey) || '') } catch { setTitleProvider('') }
      return
    }
    try { sessionStorage.setItem(providerKey, titleProvider) } catch {}
  }, [titleProvider, providerKey])

  // Advanced options panel state
  const [advancedOpen, setAdvancedOpen] = useState(false)
  // null = use server default; true/false = per-session override
  const [ublockOverride, setUblockOverride] = useState(null)
  // Server-side global settings (loaded on mount, null until loaded)
  const [globalSettings, setGlobalSettings] = useState(null)
  // Cookie consent: session-level only, initialized from server default
  const [cookieExtEnabled, setCookieExtEnabled] = useState(true)
  const [modalCloserEnabled, setModalCloserEnabled] = useState(true)
  const [freediumEnabled, setFreediumEnabled] = useState(true)
  const [downloadSubtitles, setDownloadSubtitles] = useState(true)

  // Load global settings from server once on mount
  useEffect(() => {
    let cancelled = false
    api.getCaptureOptions()
      .then(s => {
        if (cancelled) return
        setGlobalSettings(s)
        setCookieExtEnabled(s.cookie_ext_enabled ?? true)
        setModalCloserEnabled(s.modal_closer_enabled ?? true)
        setFreediumEnabled(s.via_freedium ?? true)
        setDownloadSubtitles(s.download_subtitles ?? true)
        setReaderMode(s.reader_mode ?? false)
      })
      .catch(() => { if (!cancelled) setGlobalSettings({}) })
    return () => { cancelled = true }
  }, [api])

  // The dialog stays mounted, so reopening refreshes the server defaults (e.g. crawl
  // defaults changed in Settings) without resetting this session's toggles.
  const optionsOpenRef = useRef(open)
  useEffect(() => {
    const reopened = open && !optionsOpenRef.current
    optionsOpenRef.current = open
    if (!reopened) return
    let cancelled = false
    api.getCaptureOptions()
      .then(s => { if (!cancelled) setGlobalSettings(s) })
      .catch(() => {})
    return () => { cancelled = true }
  }, [open, api])

  // Effective uBlock for this session
  const ublockEnabled = ublockOverride !== null ? ublockOverride : (globalSettings?.ublock_enabled ?? true)

  // Reader mode: off by default, per-session only
  const [readerMode, setReaderMode] = useState(false)

  // ── Browser session (extension-only; null in dashboard) ─────────────────────
  // NEVER write cookie or localStorage data to sessionStorage — in the extension
  // content script, that is the *page's* sessionStorage.
  const [browserData, setBrowserData] = useState({
    status: 'idle', cookieAccess: null, cookieRows: [], storageRows: [],
  })
  const cookieAccessRef = useRef(browserData.cookieAccess)
  cookieAccessRef.current = browserData.cookieAccess
  const [useCookies, setUseCookies] = useState(browserSession?.defaults?.cookies ?? false)
  const [includeStorage, setIncludeStorage] = useState(browserSession?.defaults?.localStorage ?? false)

  useEffect(() => {
    if (!browserSession) return
    let cancelled = false
    async function load() {
      setBrowserData(prev => ({ ...prev, status: 'loading' }))
      try {
        const result = await browserSession.load()
        if (cancelled) return
        setBrowserData({
          status: 'ready',
          cookieAccess: result.cookieAccess,
          cookieRows: toRows(result.cookies || [], 'name'),
          storageRows: toRows(result.localStorage || [], 'key'),
        })
        if (result.cookieAccess === 'granted') {
          setUseCookies(browserSession.defaults.cookies)
        }
      } catch {
        if (!cancelled) setBrowserData({ status: 'error', cookieAccess: null, cookieRows: [], storageRows: [] })
      }
    }
    load()
    // Re-check when tab regains focus (user may have granted access in the settings tab)
    function onVisibility() {
      if (document.visibilityState === 'visible' && cookieAccessRef.current === 'missing') {
        load()
      }
    }
    document.addEventListener('visibilitychange', onVisibility)
    return () => {
      cancelled = true
      document.removeEventListener('visibilitychange', onVisibility)
    }
  }, [browserSession]) // eslint-disable-line react-hooks/exhaustive-deps

  // On mount: clean up old single-locator sessionStorage keys; reconnect running bg jobs
  useEffect(() => {
    ;['captureDialogLocator','captureDialogError','captureDialogBusy',
      'captureDialogJobStatus','captureDialogJobUid'].forEach(k => {
        if (draftKey === 'captureItems') { try { sessionStorage.removeItem(k) } catch {} }
      })

    // Reconnect polling for any bg jobs still running from a previous session.
    // activeJobs is read from the initial prop value (App's sessionStorage-seeded state).
    activeJobs.forEach(job => {
      if (job.jobUid && !pollers.current.has(job.jobUid)) {
        startPolling(job.id, job.jobUid, job.locator, job.archiveId, null)
      }
    })
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [])

  // Handle native dialog 'close' event (Escape key or programmatic .close())
  useEffect(() => {
    const dialog = dialogRef.current
    if (!dialog) return
    const handler = () => {
      probeTimers.current.forEach(id => clearTimeout(id))
      probeTimers.current.clear()
      // On cancel (Escape / Cancel button) clean up any staged upload files.
      // Guard against the Archive path: handleArchive sets isSubmittingRef true
      // before dialog.close() so this block is skipped when archiving — the
      // capture job handles staged-file cleanup on success instead.
      if (!isSubmittingRef.current) {
        const aid = archiveIdRef.current
        itemsRef.current.forEach(it => {
          if (it.kind !== 'file') return
          if (it.uploadStatus === 'uploading') {
            // Abort the XHR — 'Upload cancelled' rejection is swallowed in
            // handleFiles so no spurious error row appears after close.
            uploadXhrs.current.get(it.id)?.()
            uploadXhrs.current.delete(it.id)
          } else if (it.uploadStatus === 'done' && it.uploadLocator) {
            apiRef.current.deleteUpload(aid, it.uploadLocator).catch(() => {})
          }
        })
      }
      isSubmittingRef.current = false
      onClose()
    }
    dialog.addEventListener('close', handler)
    return () => dialog.removeEventListener('close', handler)
  }, [onClose])

  // Ordinary captures keep their existing reset-on-reopen behavior. A supplied
  // request is instead reset by requestKey, and survives close/reopen as a draft.
  useEffect(() => {
    const dialog = dialogRef.current
    if (!dialog) return
    if (open) {
      if (!wasOpenRef.current && !isFirstRenderRef.current && initialItems == null && requestKey == null) {
        setItems([makeItem()])
        setNote('')
        setTweetThread(false)
        setTweetTrace(false)
      }
      wasOpenRef.current = true
      isFirstRenderRef.current = false
      if (!dialog.open) dialog.showModal()
    } else {
      wasOpenRef.current = false
      probeTimers.current.forEach(id => clearTimeout(id))
      probeTimers.current.clear()
      if (dialog.open) dialog.close()
    }
  }, [open]) // eslint-disable-line react-hooks/exhaustive-deps

  // Clear all intervals and probe timers on unmount (component teardown)
  useEffect(() => {
    return () => {
      pollers.current.forEach(poller => poller.stop())
      probeTimers.current.forEach(id => clearTimeout(id))
    }
  }, [])

  // Polls every 500 ms; a crawl waiting for review is checked every 2 s. Network
  // errors back off (×1.5, up to 15 s) and the row says "Reconnecting…";
  // 401/403/404 end the job's tracking at once.
  function startPolling(bgJobId, jobUid, locator, aid, batchId = null) {
    if (pollers.current.has(jobUid)) return
    // A crawl that waits for review counts as settled in its batch once; its
    // later completion is still announced on its own.
    let waitingAnnounced = false
    const stopTracking = () => pollers.current.delete(jobUid)
    const poller = createPoller({
      baseMs: 500,
      tick: async () => {
        const updated = await apiRef.current.pollCaptureJob(aid, jobUid)
        if (updated.status === 'completed') {
          stopTracking()
          await Promise.resolve(onCapturedRef.current?.())
          onJobSettledRef.current?.(bgJobId, { status: updated.status })
          const batch = waitingAnnounced ? null : batchId
          try {
            const notes = updated.notes_json ? JSON.parse(updated.notes_json) : null
            if (notes?.crawl) {
              const { text, type, headline } = crawlSummary(notes.crawl)
              if (!batch) onToastRef.current(text, locator, type, headline)
              settleBatch(batch, type === 'warning' ? 'warning' : 'archived', locator)
            } else if (notes?.ublock_skipped || notes?.cookie_ext_skipped) {
              const both = notes.ublock_skipped && notes.cookie_ext_skipped
              const msg = both
                ? 'Captured without ad-blocking or cookie-consent extension. Check ARCHIVR_UBLOCK_EXT and ARCHIVR_COOKIE_EXT in your server config.'
                : notes.ublock_skipped
                  ? 'Captured without ad-blocking. ARCHIVR_UBLOCK=true but ARCHIVR_UBLOCK_EXT is not set or the path is invalid.'
                  : 'Captured without cookie-consent extension. ARCHIVR_COOKIE_EXT is not set or the path is invalid.'
              onToastRef.current(msg, locator, 'warning')
              settleBatch(batch, 'warning', locator)
            } else {
              if (!batch) onToastRef.current(null, locator, 'success')
              settleBatch(batch, 'archived')
            }
          } catch {
            if (!batch) onToastRef.current(null, locator, 'success')
            settleBatch(batch, 'archived')
          }
          return false
        }
        if (updated.status === 'failed') {
          stopTracking()
          onJobSettledRef.current?.(bgJobId, { status: updated.status })
          const errText = updated.error_text || 'Capture failed.'
          onToastRef.current(errText, locator)
          settleBatch(waitingAnnounced ? null : batchId, 'failed', locator)
          return false
        }
        let notes = null
        try { notes = JSON.parse(updated.notes_json || '{}') } catch {}
        if (!notes?.crawl) return 500
        onJobProgressRef.current?.(bgJobId, notes.crawl)
        if (!isAwaitingReview(notes.crawl)) return 500
        if (!waitingAnnounced) {
          waitingAnnounced = true
          const open = onOpenCrawlRef.current
          const pending = notes.crawl.pending_review
          if (!batchId && open) {
            onToastRef.current(
              pending > 0 ? `${pending} ${pending === 1 ? 'link waits' : 'links wait'} for your decision.` : null,
              locator, 'info', 'Waiting for review — open the monitor',
              open ? { action: { label: 'Open', run: () => open({ archiveId: aid, jobUid }) } } : undefined,
            )
          }
          settleBatch(batchId, 'waiting', locator)
        }
        return 2000
      },
      onError: (e, { fatal }) => {
        if (!fatal) {
          onJobReconnectingRef.current?.(bgJobId, true)
          return
        }
        stopTracking()
        onJobSettledRef.current?.(bgJobId, { status: 'failed' })
        onToastRef.current(e.message || 'Network error', locator)
        settleBatch(waitingAnnounced ? null : batchId, 'failed', locator)
      },
      onRecover: () => onJobReconnectingRef.current?.(bgJobId, false),
    })
    pollers.current.set(jobUid, poller)
  }

  // Increments the batch counter for the given outcome and emits a summary
  // toast once all jobs in the batch have settled.
  // 'warning' counts as archived (succeeded with caveats); locator recorded for detail text.
  function settleBatch(batchId, outcome, locator = null) {
    if (!batchId) return
    const batch = batchRef.current.get(batchId)
    if (!batch) return
    if (outcome === 'archived' || outcome === 'warning') {
      batch.archived++
      if (outcome === 'warning') { batch.warnings++; if (locator) batch.warningLocators.push(locator) }
    } else if (outcome === 'waiting') {
      batch.waiting++
    } else {
      batch.failed++
      if (locator) batch.failedLocators.push(locator)
    }
    if (batch.archived + batch.failed + batch.waiting < batch.total) return
    // All settled — build headline + detail text, then emit summary and clean up.
    batchRef.current.delete(batchId)
    const { archived, warnings, failed, waiting, failedLocators, warningLocators } = batch
    const parts = []
    if (archived > 0) parts.push(warnings > 0 ? `${archived} archived (${warnings} with warnings)` : `${archived} archived`)
    if (waiting > 0) parts.push(`${waiting} waiting for review`)
    if (failed > 0) parts.push(`${failed} failed`)
    const headline = parts.join(', ')
    const type = archived + waiting === 0 ? 'error' : (failed > 0 || warnings > 0) ? 'warning' : 'success'
    const details = []
    if (failedLocators.length > 0) details.push(`Failed:\n${failedLocators.map(l => `  ${l}`).join('\n')}`)
    if (warningLocators.length > 0) details.push(`With warnings:\n${warningLocators.map(l => `  ${l}`).join('\n')}`)
    const text = details.length > 0 ? details.join('\n') : null
    onToastRef.current(text, null, type, headline, { batchId })
  }

  async function submitBgJob(submission, batchId) {
    const aid = archiveIdRef.current
    const id = crypto.randomUUID?.() ?? `job-${Date.now()}-${Math.random()}`

    // Text submission
    if (submission.type === 'text') {
      try {
        const job = await apiRef.current.submitTextCapture(aid, { title: submission.title, body: submission.body, mime: submission.mime, ...(submission.note ? { note: submission.note } : {}) })
        const locator = `text:${submission.title}`
        // Notify App to add skeleton + persist
        onJobStartedRef.current?.({ id, jobUid: job.job_uid, locator, archiveId: aid, batchId })
        startPolling(id, job.job_uid, locator, aid, batchId)
      } catch (e) {
        const msg = e.message || 'Submission failed.'
        onToastRef.current(msg, `text:${submission.title}`)
        settleBatch(batchId, 'failed', `text:${submission.title}`)
      }
      return
    }

    // URL/file submission
    const locator = submission.locator
    const quality = submission.quality
    const extraExtensions = submission.extraExtensions || {}
    // Capture session options at call time (synchronous — before first await)
    const extensions = {
      ublock_enabled: ublockEnabled,
      reader_mode: readerMode,
      cookie_ext_enabled: cookieExtEnabled,
      modal_closer_enabled: modalCloserEnabled,
      via_freedium: freediumEnabled,
      download_subtitles: downloadSubtitles,
      ...(submission.note ? { note: submission.note } : {}),
      ...extraExtensions,
    }
    try {
      const job = await apiRef.current.submitCapture(aid, locator, quality, extensions)
      // Notify App to add skeleton + persist
      onJobStartedRef.current?.({ id, jobUid: job.job_uid, locator, archiveId: aid, batchId, crawl: submission.crawl ? { external_mode: submission.externalMode } : null })
      startPolling(id, job.job_uid, locator, aid, batchId)
    } catch (e) {
      const msg = e.message || 'Submission failed.'
      onToastRef.current(msg, locator)
      settleBatch(batchId, 'failed', locator)
      // Only delete the staged file when the server definitively rejected the
      // request (e.status set by submitCapture on non-2xx HTTP responses).
      // A network error (no e.status) means the response may have been lost
      // after the server accepted the job — deleting here would race the
      // in-flight capture and remove its input file.
      if (locator.startsWith('file://') && e.status) {
        apiRef.current.deleteUpload(aid, locator).catch(() => {})
      }
    }
  }

  function handleArchive() {
    if (!archiveIdRef.current) return
    if (browserDataError || browserDataLoading) return
    // Guard against the Enter-key shortcut in CaptureRow bypassing the
    // disabled button — uploads must be complete before archiving starts.
    if (items.some(it => it.kind === 'file' && it.uploadStatus === 'uploading')) return
    const toSubmit = items.filter(it => {
      if (it.kind === 'file') return it.uploadStatus === 'done' && it.uploadLocator
      if (it.kind === 'text') return it.title.trim() && it.body.trim()
      return it.locator.trim()
    })
    if (toSubmit.length === 0) return
    if (toSubmit.some(it => it.kind !== 'file' && it.kind !== 'text' && hasConflict(it))) return
    if (toSubmit.some(it => it.kind !== 'file' && it.kind !== 'text' && (
        (isVideoSource(it.locator) && it.probeState === 'probing') ||
        (isPlaylistSource(it.locator) && it.playlistProbeState !== 'done'))))
      return
    if (toSubmit.some(it => it.kind !== 'file' && it.kind !== 'text' && Array.isArray(it.playlistItems) && it.playlistItems.length === 0)) return
    const batchId = toSubmit.length > 1
      ? (crypto.randomUUID?.() ?? `batch-${Date.now()}`)
      : null
    if (batchId) {
      batchRef.current.set(batchId, { total: toSubmit.length, archived: 0, warnings: 0, failed: 0, waiting: 0, failedLocators: [], warningLocators: [] })
    }
    // Capture all submission data before any state changes
    const captureNote = note.trim()
    const tweetMode = tweetTrace ? 'trace' : tweetThread ? 'thread' : 'post'
    const submissions = toSubmit.map(it => {
      if (it.kind === 'file') {
        return { type: 'file', locator: it.uploadLocator, quality: 'best', extraExtensions: {}, note: captureNote }
      }
      if (it.kind === 'text') {
        return { type: 'text', title: it.title.trim(), body: it.body, mime: it.mime, note: captureNote }
      }
      const rawLocator = it.locator.trim()
      const locator = applyTweetMode(rawLocator, tweetMode)
      // Cookies are host-scoped; localStorage is scoped to the exact origin.
      const sessionPayload = browserSession?.appliesTo(rawLocator)
        ? buildBrowserSessionPayload({
            pageUrl: browserSession.pageUrl,
            useCookies: effectiveUseCookies,
            includeStorage: effectiveIncludeStorage && !!browserSession.storageAppliesTo?.(rawLocator),
            cookieRows: browserData.cookieRows,
            storageRows: browserData.storageRows,
          })
        : null
      const browserSessionExt = sessionPayload ? { browser_session: sessionPayload } : {}
      const crawl = !!it.crawlEnabled && isCrawlableLocator(locator)
      const crawlOptions = resolveCrawlOptions(it, globalSettings)
      const externalMode = crawl ? crawlOptions.externalMode : 'off'
      return {
        type: 'url',
        locator,
        note: captureNote,
        crawl,
        externalMode,
        quality: it.playlistItems !== null ? null : (it.quality || 'best'),
        extraExtensions: {
          ...(it.playlistItems !== null
            ? { per_item_quality: Object.fromEntries(it.playlistItems.map(pi => [pi.id, pi.quality])), sync: it.syncEnabled }
            : {}),
          ...browserSessionExt,
          ...(crawl ? {
            crawl: true,
            crawl_max_depth: crawlOptions.maxDepth,
            crawl_max_pages: crawlOptions.maxPages,
            crawl_scope: it.crawlScope,
            crawl_respect_robots: crawlOptions.respectRobots,
            crawl_include_files: crawlOptions.includeFiles,
            crawl_max_file_mib: crawlOptions.maxFileMib,
            ...(externalMode !== 'off' ? {
              crawl_external_mode: externalMode,
              crawl_max_pages_per_external_host: crawlOptions.maxPagesPerExternalHost,
              ...(crawlOptions.classifyExternal ? { crawl_classify_external: true } : {}),
            } : {}),
          } : {}),
        },
      }
    })
    // Reset form and close dialog immediately.
    // Set isSubmittingRef before close() — the native 'close' event fires
    // synchronously and the handler checks this flag to skip staged-file cleanup.
    isSubmittingRef.current = true
    setItems([makeItem()])
    setNote('')
    setTweetThread(false)
    setTweetTrace(false)
    dialogRef.current?.close()
    // Submit each in background
    submissions.forEach(submission =>
      submitBgJob(submission, batchId)
    )
  }

  function syncTweetShorthands(mode) {
    setItems(prev => prev.map(it => {
      if (it.kind === 'file' || it.kind === 'text') return it
      const curMode = tweetStatusMode(it.locator)
      if (!curMode || curMode === 'post') return it
      const id = tweetStatusId(it.locator)
      if (!id) return it
      return { ...it, locator: mode === 'thread' ? `x:thread:${id}` : `x:tweet:${id}` }
    }))
  }

  function addRow() {
    setItems(prev => [...prev, makeItem()])
  }

  function removeRow(id) {
    clearTimeout(probeTimers.current.get(id))
    probeTimers.current.delete(id)
    const item = itemsRef.current.find(it => it.id === id)
    if (item?.kind === 'file') {
      if (item.uploadStatus === 'uploading') {
        // Abort the in-flight XHR; the server's partial-upload cleanup handles
        // any bytes already written to temp/uploads/.
        uploadXhrs.current.get(id)?.()
        uploadXhrs.current.delete(id)
      } else if (item.uploadStatus === 'done' && item.uploadLocator) {
        // Discard the fully staged file that was never submitted for capture.
        apiRef.current.deleteUpload(archiveIdRef.current, item.uploadLocator).catch(() => {})
      }
    }
    setItems(prev => {
      const next = prev.filter(it => it.id !== id)
      return next.length === 0 ? [makeItem()] : next
    })
  }

  function updateLocator(id, val) {
    // Cancel any in-flight debounce and immediately clear stale probe results.
    // This prevents old qualities from being visible (and submittable) while
    // the debounce is pending for the new URL.
    clearTimeout(probeTimers.current.get(id))
    setItems(prev => prev.map(it =>
      it.id === id
        ? { ...it, locator: val, probeState: 'idle', probeQualities: null, probeHasAudio: false, quality: 'best',
            playlistProbeState: 'idle', playlistProbeError: null, playlistInfo: null, playlistItems: null, playlistQuality: null, playlistExpanded: false }
        : it
    ))

    if (isVideoSource(val)) {
      // Schedule a fresh probe after the user stops typing
      const timer = setTimeout(async () => {
        probeTimers.current.delete(id)
        setItems(prev => prev.map(it => it.id === id ? { ...it, probeState: 'probing' } : it))
        try {
          const result = await apiRef.current.probeCapture(archiveIdRef.current, val.trim())
          setItems(prev => prev.map(it => {
            if (it.id !== id || it.locator !== val) return it // stale — locator changed again
            const qualities = result.qualities ?? []
            const hasAudio = result.has_audio ?? false
            // Audio-only source: no video heights but audio confirmed — force audio mode
            const quality = (qualities.length === 0 && hasAudio) ? 'audio' : 'best'
            return { ...it, probeState: 'done', probeQualities: qualities, probeHasAudio: hasAudio, quality }
          }))
        } catch {
          // Probe failed (network error, etc.) — clear silently; user can still submit
          setItems(prev => prev.map(it =>
            it.id === id ? { ...it, probeState: 'idle', probeQualities: null } : it
          ))
        }
      }, 600)
      probeTimers.current.set(id, timer)
    } else if (isPlaylistSource(val)) {
      // Schedule a playlist probe (playlists are slower — 800ms debounce)
      const timer = setTimeout(async () => {
        probeTimers.current.delete(id)
        setItems(prev => prev.map(it => it.id === id ? { ...it, playlistProbeState: 'probing' } : it))
        try {
          const result = await apiRef.current.probePlaylist(archiveIdRef.current, val.trim())
          setItems(prev => prev.map(it => {
            if (it.id !== id || it.locator !== val) return it // stale — locator changed again
            const playlistItems = result.items.map(pi => ({ ...pi, quality: null }))
            // Audio-only playlist (YouTube Music, Spotify): nothing to choose, preselect audio
            const audioOnly = playlistItems.length > 0 && playlistItems.every(pi => pi.qualities.length === 0 && pi.has_audio)
            return {
              ...it,
              playlistProbeState: 'done',
              playlistInfo: result,
              playlistItems: audioOnly ? applyPlaylistQuality('audio', playlistItems) : playlistItems,
              playlistQuality: audioOnly ? 'audio' : null,
            }
          }))
        } catch (error) {
          setItems(prev => prev.map(it =>
            it.id === id && it.locator === val
              ? { ...it, playlistProbeState: 'error', playlistProbeError: error.message || null }
              : it
          ))
        }
      }, 800)
      probeTimers.current.set(id, timer)
    }
  }

  function updateQuality(id, val) {
    setItems(prev => prev.map(it => it.id === id ? { ...it, quality: val } : it))
  }

  function updatePlaylistQuality(id, q) {
    setItems(prev => prev.map(it => {
      if (it.id !== id) return it
      const newItems = applyPlaylistQuality(q, it.playlistItems)
      return { ...it, playlistQuality: q, playlistItems: newItems }
    }))
  }
  function updatePlaylistItemQuality(id, videoId, q) {
    setItems(prev => prev.map(it => {
      if (it.id !== id) return it
      return { ...it, playlistItems: it.playlistItems.map(pi => pi.id === videoId ? { ...pi, quality: q } : pi) }
    }))
  }
  function togglePlaylistExpanded(id) {
    setItems(prev => prev.map(it => it.id === id ? { ...it, playlistExpanded: !it.playlistExpanded } : it))
  }
  function updateSync(id, val) {
    setItems(prev => prev.map(it => it.id === id ? { ...it, syncEnabled: val } : it))
  }
  function deletePlaylistItem(itemId, videoId) {
    setItems(prev => prev.map(it =>
      it.id !== itemId ? it :
      { ...it, playlistItems: it.playlistItems.filter(pi => pi.id !== videoId) }
    ))
  }

  const titleProviders = globalSettings?.title_providers ?? []
  const effectiveTitleProvider = titleProviders.some(p => p.kind === titleProvider) ? titleProvider : (titleProviders[0]?.kind ?? '')

  function updateText(id, field, value) {
    setItems(prev => prev.map(it => it.id === id
      ? { ...it, [field]: value, draftRevision: (it.draftRevision ?? 0) + 1, titleError: null } : it))
  }

  async function generateTitle(id) {
    const item = itemsRef.current.find(it => it.id === id)
    if (!item || item.kind !== 'text' || item.titleBusy || !item.body.trim() || !effectiveTitleProvider || !archiveIdRef.current) return
    const aid = archiveIdRef.current
    const snapshot = { ...item, titleRequestId: ++titleRequestCounter.current }
    setItems(prev => prev.map(it => it.id === id ? { ...it, titleRequestId: snapshot.titleRequestId, titleBusy: true, titleError: null } : it))
    try {
      const result = await apiRef.current.generateTextTitle(aid, { body: snapshot.body, provider: effectiveTitleProvider })
      if (typeof result.title !== 'string' || !result.title.trim()) throw new Error('Title generation returned an empty title.')
      setItems(prev => prev.map(it => it.id === id
        ? applyGeneratedTitle(it, snapshot, result.title) : it))
    } catch (error) {
      setItems(prev => prev.map(it => it.id === id
        ? applyTitleGenerationError(it, snapshot.titleRequestId, error.message || 'Title generation failed.') : it))
    }
  }

  // Seeded video/playlist rows need the same probes as typed locators. IDs
  // change on every reseed, so a response from an older request cannot match.
  const probedSeedRef = useRef(null)
  useEffect(() => {
    if (initialItems == null || !archiveId || probedSeedRef.current === items[0]?.id) return
    probedSeedRef.current = items[0]?.id
    items.forEach(item => { if (!item.kind && item.locator) updateLocator(item.id, item.locator) })
    return () => { probedSeedRef.current = null }
  }, [requestKey, draftKey, archiveId, items[0]?.id])

  function handleFiles(fileList) {
    if (!allowFileUpload || !archiveIdRef.current) return
    const files = Array.from(fileList)
    if (files.length === 0) return
    files.forEach(file => {
      const newItem = makeFileItem(file.name)
      setItems(prev => {
        // Only a normal URL row can be replaced. Text drafts deliberately use
        // an empty compatibility locator, but their title/body must survive a
        // file attachment and remain independently archivable.
        if (prev.length === 1 && !prev[0].kind && !prev[0].locator.trim()) {
          return [newItem]
        }
        return [...prev, newItem]
      })
      const aid = archiveIdRef.current
      const { promise, abort } = apiRef.current.uploadFile(aid, file, progress => {
        setItems(prev => prev.map(it =>
          it.id === newItem.id ? { ...it, uploadProgress: progress } : it
        ))
      })
      uploadXhrs.current.set(newItem.id, abort)
      promise
        .then(result => {
          uploadXhrs.current.delete(newItem.id)
          setItems(prev => prev.map(it =>
            it.id === newItem.id
              ? { ...it, uploadStatus: 'done', uploadLocator: result.locator, uploadProgress: 100 }
              : it
          ))
        })
        .catch(err => {
          uploadXhrs.current.delete(newItem.id)
          // 'Upload cancelled' means we aborted deliberately (row removed / dialog
          // closed); skip the error-state update since the row is already gone.
          if (err.message === 'Upload cancelled') return
          setItems(prev => prev.map(it =>
            it.id === newItem.id
              ? { ...it, uploadStatus: 'error', uploadError: err.message }
              : it
          ))
        })
    })
  }
  function handleDragOver(e) {
    e.preventDefault()
    e.stopPropagation()
    if (allowFileUpload && e.dataTransfer.types.includes('Files')) setDragOver(true)
  }
  function handleDragLeave(e) {
    // Only clear when leaving the dialog itself, not a child element
    if (!e.currentTarget.contains(e.relatedTarget)) setDragOver(false)
  }
  function handleDrop(e) {
    e.preventDefault()
    e.stopPropagation()
    setDragOver(false)
    handleFiles(e.dataTransfer.files)
  }
  function handleFileInput(e) {
    handleFiles(e.target.files)
    e.target.value = ''
  }


  const anyUploading = items.some(it => it.kind === 'file' && it.uploadStatus === 'uploading')
  const pendingCount = items.filter(it => {
    if (it.kind === 'file') return it.uploadStatus === 'done' && it.uploadLocator
    if (it.kind === 'text') return it.title.trim() && it.body.trim()
    return it.locator.trim()
  }).length
  const anyConflict = items.some(it => it.kind !== 'file' && it.kind !== 'text' && hasConflict(it))
  // True if any playlist row has had all its videos deleted — archive would be a no-op.
  const anyEmptyPlaylist = items.some(it =>
    it.kind !== 'file' && it.kind !== 'text' && Array.isArray(it.playlistItems) && it.playlistItems.length === 0
  )
  const anyProbing = items.some(it =>
    it.kind !== 'file' && it.kind !== 'text' && (
      (isVideoSource(it.locator) && it.probeState === 'probing') ||
      // For playlist sources block unless probe completed successfully:
      // idle = debounce not yet fired; probing = in flight; error = no quality data.
      (isPlaylistSource(it.locator) && it.playlistProbeState !== 'done')
    )
  )

  const tweetCount = items.filter(
    it => it.kind !== 'file' && it.kind !== 'text' && tweetStatusId(it.locator)
  ).length
  useEffect(() => {
    if (tweetCount === 0) {
      setTweetThread(false)
      setTweetTrace(false)
    }
  }, [tweetCount])

  // ── Browser session computed values ─────────────────────────────────────────
  const browserApplicable = !!browserSession && items.some(
    it => it.kind !== 'text' && it.kind !== 'file' && it.locator.trim() && browserSession.appliesTo(it.locator.trim())
  )
  const storageApplicable = !!browserSession && items.some(
    it => it.kind !== 'text' && it.kind !== 'file' && it.locator.trim() && browserSession.storageAppliesTo?.(it.locator.trim())
  )
  const effectiveIncludeStorage = includeStorage && storageApplicable
  const effectiveUseCookies = useCookies && browserData.cookieAccess === 'granted'
  const browserDataError = browserApplicable
    ? validateBrowserData({ useCookies: effectiveUseCookies, includeStorage: effectiveIncludeStorage, cookieRows: browserData.cookieRows, storageRows: browserData.storageRows })
    : null
  const browserDataLoading = browserApplicable && (browserData.status === 'idle' || browserData.status === 'loading')

  return (
    <dialog
      ref={dialogRef}
      className={`capture-dialog${dragOver ? ' capture-dialog--dragover' : ''}`}
      onDragOver={handleDragOver}
      onDragLeave={handleDragLeave}
      onDrop={handleDrop}
    >
      <div className="capture-dialog-inner">
        <div className="capture-dialog-header">
          <h2 className="capture-dialog-title">Capture</h2>
          <button
            type="button"
            className="capture-dialog-close"
            onClick={() => dialogRef.current?.close()}
            aria-label="Close"
          >
            <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round">
              <line x1="3" y1="3" x2="13" y2="13"/><line x1="13" y1="3" x2="3" y2="13"/>
            </svg>
          </button>
        </div>

        <div className="capture-rows">
          {items.map((item, idx) => (
            item.kind === 'file' ? (
              <CaptureFileRow
                key={item.id}
                item={item}
                onRemove={() => removeRow(item.id)}
              />
            ) : item.kind === 'text' ? (
              <CaptureTextRow
                key={item.id}
                item={item}
                autoFocus={idx === items.length - 1}
                onTitleChange={val => updateText(item.id, 'title', val)}
                onBodyChange={val => updateText(item.id, 'body', val)}
                onMimeChange={val => setItems(prev => prev.map(it => it.id === item.id ? { ...it, mime: val } : it))}
                titleProviders={globalSettings?.title_providers ?? []}
                titleProvider={effectiveTitleProvider}
                onProviderChange={setTitleProvider}
                onGenerateTitle={() => generateTitle(item.id)}
                onRemove={() => removeRow(item.id)}
                onSubmit={handleArchive}
              />
            ) : (
              <CaptureRow
                key={item.id}
                item={item}
                autoFocus={idx === items.length - 1}
                onLocatorChange={val => updateLocator(item.id, val)}
                onQualityChange={val => updateQuality(item.id, val)}
                onRemove={() => removeRow(item.id)}
                onSubmit={handleArchive}
                onPlaylistQualityChange={q => updatePlaylistQuality(item.id, q)}
                onPlaylistItemQualityChange={(vid, q) => updatePlaylistItemQuality(item.id, vid, q)}
                onPlaylistToggle={() => togglePlaylistExpanded(item.id)}
                onSyncChange={val => updateSync(item.id, val)}
                globalSettings={globalSettings}
                onCrawlChange={patch => setItems(prev => prev.map(it => it.id === item.id ? { ...it, ...patch } : it))}
                onPlaylistItemDelete={(vid) => deletePlaylistItem(item.id, vid)}
              />
            )
          ))}
        </div>

        {tweetCount > 0 && (
          <div className="capture-tweet-modes">
            <label className="capture-browser-session-row capture-tweet-mode-row">
              <input
                type="checkbox"
                checked={tweetThread || tweetTrace}
                disabled={tweetTrace}
                onChange={e => {
                  const checked = e.target.checked
                  setTweetThread(checked)
                  if (!checked) syncTweetShorthands('post')
                }}
              />
              <span className="capture-tweet-mode-text">
                <span className="capture-browser-session-label">Thread</span>
                <span className="capture-tweet-mode-hint">the reply chain this post belongs to</span>
              </span>
            </label>
            <label className="capture-browser-session-row capture-tweet-mode-row">
              <input
                type="checkbox"
                checked={tweetTrace}
                onChange={e => {
                  const checked = e.target.checked
                  setTweetTrace(checked)
                  if (!checked) syncTweetShorthands(tweetThread ? 'thread' : 'post')
                }}
              />
              <span className="capture-tweet-mode-text">
                <span className="capture-browser-session-label">Trace</span>
                <span className="capture-tweet-mode-hint">the whole reply chain, plus self-replies, quotes and reposts from each included author</span>
              </span>
            </label>
            {tweetTrace && (
              <div className="capture-tweet-mode-note">
                A post where the author later quotes one of their own posts is found only when a reply also connects it.
              </div>
            )}
            {tweetCount > 1 && (
              <div className="capture-tweet-mode-count">Applies to {tweetCount} posts</div>
            )}
          </div>
        )}

        {/* Hidden file input */}
        {allowFileUpload && <input
          ref={fileInputRef}
          type="file"
          multiple
          hidden
          onChange={handleFileInput}
          aria-hidden="true"
          tabIndex={-1}
        />}

        <div className="capture-add-row-group">
          <button type="button" className="capture-add-row" onClick={addRow}>
            <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round">
              <line x1="8" y1="2" x2="8" y2="14"/><line x1="2" y1="8" x2="14" y2="8"/>
            </svg>
            Add URL
          </button>
          {allowFileUpload && <button type="button" className="capture-add-row capture-add-file" onClick={() => fileInputRef.current?.click()}>
            <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.75" strokeLinecap="round" strokeLinejoin="round">
              <rect x="3" y="1" width="10" height="14" rx="1.5"/>
              <line x1="5.5" y1="5.5" x2="10.5" y2="5.5"/>
              <line x1="5.5" y1="8" x2="10.5" y2="8"/>
              <line x1="5.5" y1="10.5" x2="8.5" y2="10.5"/>
            </svg>
            Upload file
          </button>}
          <button type="button" className="capture-add-row capture-add-text" onClick={() => setItems(prev => [...prev, makeTextItem()])}>
            <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.75" strokeLinecap="round" strokeLinejoin="round">
              <path d="M2 3h12M2 7h12M2 11h8"/>
            </svg>
            Add text
          </button>
        </div>

        {/* ── Use my cookies toggle ────────────────────────── */}
        {browserApplicable && (
          <BrowserSessionToggle
            browserSession={browserSession}
            browserData={browserData}
            useCookies={useCookies}
            setUseCookies={setUseCookies}
          />
        )}

        {/* ── Advanced options ────────────────────────────── */}
        <div className="capture-advanced">
          <button
            type="button"
            className="capture-advanced-toggle"
            onClick={() => setAdvancedOpen(v => !v)}
            aria-expanded={advancedOpen}
          >
            <svg
              className={`capture-chevron${advancedOpen ? ' capture-chevron--open' : ''}`}
              viewBox="0 0 16 16" fill="none" stroke="currentColor"
              strokeWidth="2" strokeLinecap="round" strokeLinejoin="round"
            >
              <polyline points="4 6 8 10 12 6"/>
            </svg>
            Advanced options
          </button>
          {advancedOpen && (
            <div className="capture-advanced-panel">
              <div className="capture-purpose-field">
                <label className="capture-ext-name" htmlFor={purposeId}>Purpose</label>
                <span id={purposeDescId} className="capture-ext-desc">
                  Why you are saving this or which part matters — used for search and summaries
                </span>
                <textarea
                  id={purposeId}
                  aria-describedby={purposeDescId}
                  className="capture-text-input capture-note-input"
                  rows={2}
                  maxLength={4000}
                  placeholder="Optional context…"
                  value={note}
                  onChange={e => setNote(e.target.value)}
                />
              </div>
              <label className="capture-ext-row">
                <span className="capture-ext-label">
                  <span className="capture-ext-name">uBlock Origin Lite</span>
                  <span className="capture-ext-desc">Block ads during this capture</span>
                </span>
                <button
                  type="button"
                  role="switch"
                  aria-checked={ublockEnabled}
                  className={`ext-toggle ext-toggle--sm${ublockEnabled ? ' ext-toggle--on' : ''}`}
                  onClick={() => setUblockOverride(v => v === null ? !ublockEnabled : !v)}
                  aria-label="Toggle uBlock for this capture"
                >
                  <span className="ext-toggle-knob" />
                </button>
              </label>
              <label className="capture-ext-row" style={{ marginTop: 8 }}>
                <span className="capture-ext-label">
                  <span className="capture-ext-name">Block cookie banners</span>
                  <span className="capture-ext-desc">Dismiss cookie consent banners during this capture</span>
                  {!globalSettings?.cookie_ext_available && (
                    <span className="capture-ext-hint">Not configured &mdash; set <code>ARCHIVR_COOKIE_EXT</code></span>
                  )}
                </span>
                <button
                  type="button"
                  role="switch"
                  aria-checked={cookieExtEnabled}
                  className={`ext-toggle ext-toggle--sm${cookieExtEnabled ? ' ext-toggle--on' : ''}`}
                  onClick={() => setCookieExtEnabled(v => !v)}
                  aria-label="Toggle cookie banner blocking for this capture"
                >
                  <span className="ext-toggle-knob" />
                </button>
              </label>
              <label className="capture-ext-row" style={{ marginTop: 8 }}>
                <span className="capture-ext-label">
                  <span className="capture-ext-name">Reader mode</span>
                  <span className="capture-ext-desc">Distil to article text via Readability (off by default)</span>
                </span>
                <button
                  type="button"
                  role="switch"
                  aria-checked={readerMode}
                  className={`ext-toggle ext-toggle--sm${readerMode ? ' ext-toggle--on' : ''}`}
                  onClick={() => setReaderMode(v => !v)}
                  aria-label="Toggle reader mode for this capture"
                >
                  <span className="ext-toggle-knob" />
                </button>
              </label>
              <label className="capture-ext-row" style={{ marginTop: 8 }}>
                <span className="capture-ext-label">
                  <span className="capture-ext-name">Close modals and dialogs</span>
                  <span className="capture-ext-desc">Auto-dismiss cookie banners and overlays during this capture</span>
                </span>
                <button
                  type="button"
                  role="switch"
                  aria-checked={modalCloserEnabled}
                  className={`ext-toggle ext-toggle--sm${modalCloserEnabled ? ' ext-toggle--on' : ''}`}
                  onClick={() => setModalCloserEnabled(v => !v)}
                  aria-label="Toggle modal closer for this capture"
                >
                  <span className="ext-toggle-knob" />
                </button>
              </label>
              <label className="capture-ext-row" style={{ marginTop: 8 }}>
                <span className="capture-ext-label">
                  <span className="capture-ext-name">Freedium mirror</span>
                  <span className="capture-ext-desc">Route paywalled articles through a Freedium mirror (Medium, NYT, WaPo, etc.)</span>
                </span>
                <button
                  type="button"
                  role="switch"
                  aria-checked={freediumEnabled}
                  className={`ext-toggle ext-toggle--sm${freediumEnabled ? ' ext-toggle--on' : ''}`}
                  onClick={() => setFreediumEnabled(v => !v)}
                  aria-label="Toggle Freedium mirror for this capture"
                >
                  <span className="ext-toggle-knob" />
                </button>
              </label>
              <label className="capture-ext-row" style={{ marginTop: 8 }}>
                <span className="capture-ext-label">
                  <span className="capture-ext-name">Download subtitles</span>
                  <span className="capture-ext-desc">Save YouTube subtitles (manual preferred, auto-generated fallback) so videos can be summarized</span>
                </span>
                <button
                  type="button"
                  role="switch"
                  aria-checked={downloadSubtitles}
                  className={`ext-toggle ext-toggle--sm${downloadSubtitles ? ' ext-toggle--on' : ''}`}
                  onClick={() => setDownloadSubtitles(v => !v)}
                  aria-label="Toggle subtitle download for this capture"
                >
                  <span className="ext-toggle-knob" />
                </button>
              </label>
              {browserApplicable && (
                <BrowserDataSection
                  browserSession={browserSession}
                  browserData={browserData}
                  setBrowserData={setBrowserData}
                  effectiveUseCookies={effectiveUseCookies}
                  includeStorage={effectiveIncludeStorage}
                  storageApplicable={storageApplicable}
                  setIncludeStorage={setIncludeStorage}
                  browserDataError={browserDataError}
                />
              )}
            </div>
          )}
        </div>

        {/* ── Primary action ──────────────────────────────── */}
        <div className="capture-actions">
          <button
            type="button"
            className="capture-submit"
            onClick={handleArchive}
            disabled={!archiveId || pendingCount === 0 || anyConflict || anyProbing || anyEmptyPlaylist || anyUploading || browserDataLoading || !!browserDataError}
          >
            {pendingCount > 1 ? `Archive ${pendingCount}` : 'Archive'}
          </button>
          <button type="button" className="capture-cancel" onClick={() => dialogRef.current?.close()}>
            Cancel
          </button>
        </div>
      </div>
    </dialog>
  )
}

function CaptureRow({ item, autoFocus, onLocatorChange, onQualityChange, onRemove, onSubmit,
  onPlaylistQualityChange, onPlaylistItemQualityChange, onPlaylistToggle, onSyncChange, onPlaylistItemDelete,
  globalSettings, onCrawlChange }) {
  const inputRef = useRef(null)

  useEffect(() => {
    if (autoFocus) {
      inputRef.current?.focus()
    }
  }, [autoFocus]) // eslint-disable-line react-hooks/exhaustive-deps

  // Quality control shown right of the input
  const qualityEl = (() => {
    // Playlist source handling
    if (isPlaylistSource(item.locator)) {
      if (item.playlistProbeState === 'probing') {
        return <span className="capture-quality-probing" aria-label="Probing playlist…">…</span>
      }
      if (item.playlistProbeState === 'done') {
        const allHeights = [...new Set(
          item.playlistItems.flatMap(pi => pi.qualities.map(q => parseInt(q)))
        )].sort((a, b) => b - a)
        const allHaveAudio = item.playlistItems.every(pi => pi.has_audio)
        const conflictCount = item.playlistItems.filter(pi => pi.quality === null).length
        return (
          <>
            <select
              className="capture-quality"
              value={item.playlistQuality ?? ''}
              onChange={e => onPlaylistQualityChange(e.target.value)}
              aria-label="Playlist quality"
            >
              {!item.playlistQuality && <option value="" disabled>Select quality…</option>}
              <option value="best">Best quality</option>
              {allHeights.map(h => <option key={h} value={`${h}p`}>{h}p</option>)}
              {allHaveAudio && <option value="audio">Audio only</option>}
            </select>
            {conflictCount > 0 && (
              <span className="capture-conflict-badge">{conflictCount} need selection</span>
            )}
          </>
        )
      }
      if (item.playlistProbeState === 'error') {
        return (
          <span className="capture-quality-hint capture-quality-hint--error">
            Probe failed — edit URL to retry
          </span>
        )
      }
      return null
    }

    // Video source handling (unchanged)
    if (!isVideoSource(item.locator)) return null
    if (item.probeState === 'probing') {
      return <span className="capture-quality-probing" aria-label="Checking available qualities">…</span>
    }
    if (item.probeState === 'done') {
      const qualities = item.probeQualities ?? []
      const hasAudio = item.probeHasAudio ?? false
      if (qualities.length === 0 && !hasAudio) {
        return <span className="capture-quality-hint">No media detected</span>
      }
      if (qualities.length === 0 && hasAudio) {
        return (
          <select
            className="capture-quality"
            value="audio"
            onChange={e => onQualityChange(e.target.value)}
            aria-label="Video quality"
          >
            <option value="audio">Audio only</option>
          </select>
        )
      }
      return (
        <select
          className="capture-quality"
          value={item.quality || 'best'}
          onChange={e => onQualityChange(e.target.value)}
          aria-label="Video quality"
        >
          <option value="best">Best quality</option>
          {qualities.map(q => <option key={q} value={q}>{q}</option>)}
          {hasAudio && <option value="audio">Audio only</option>}
        </select>
      )
    }
    return null // probeState === 'idle', debounce not yet fired
  })()

  const syncToggle = isPlaylistSource(item.locator) && item.playlistProbeState === 'done' ? (
    <label className="capture-sync-row">
      <input type="checkbox" checked={item.syncEnabled} onChange={e => onSyncChange(e.target.checked)} />
      <span>Sync — skip already-archived videos</span>
    </label>
  ) : null

  return (
    <div className="capture-row">
      <div className="capture-row-main">
        {isPlaylistSource(item.locator) ? (
          item.playlistProbeState === 'done' ? (
            <button
              type="button"
              className="capture-playlist-toggle capture-playlist-toggle--left"
              onClick={onPlaylistToggle}
              aria-label={item.playlistExpanded ? 'Collapse video list' : 'Expand video list'}
              aria-expanded={item.playlistExpanded}
            >
              {item.playlistExpanded ? '▲' : '▼'}
            </button>
          ) : null
        ) : null}
        <input
          ref={inputRef}
          className="capture-input"
          type="text"
          placeholder="https://… · yt:ID · ytm:ID · tweet:ID · x:ID"
          value={item.locator}
          onChange={e => onLocatorChange(e.target.value)}
          onKeyDown={e => { if (e.key === 'Enter') onSubmit() }}
          autoComplete="off"
          spellCheck={false}
        />
        {qualityEl}
        <button type="button" className="capture-row-action capture-row-remove" onClick={onRemove} aria-label="Remove">
          <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round">
            <line x1="3" y1="3" x2="13" y2="13"/><line x1="13" y1="3" x2="3" y2="13"/>
          </svg>
        </button>
      </div>
      {item.error && (
        <p className="capture-row-error">{item.error}</p>
      )}
      {isPlaylistSource(item.locator) && item.playlistProbeState === 'error' && item.playlistProbeError && (
        <p className="capture-row-error">{item.playlistProbeError}</p>
      )}
      {isPlaylistSource(item.locator) && item.playlistProbeState === 'done' && item.playlistExpanded ? (
        <div className="capture-playlist-items">
          {item.playlistItems.map(pi => (
            <div
              key={pi.id}
              className={`capture-playlist-item${pi.quality === null ? ' capture-playlist-item--conflict' : ''}`}
            >
              <span className="capture-playlist-item-title">{pi.title || pi.url}</span>
              <select
                className="capture-item-quality"
                value={pi.quality ?? ''}
                onChange={e => onPlaylistItemQualityChange(pi.id, e.target.value)}
                aria-label={`Quality for ${pi.title || pi.url}`}
              >
                {pi.quality === null && <option value="" disabled>Choose…</option>}
                <option value="best">Best quality</option>
                {pi.qualities.map(q => <option key={q} value={q}>{q}</option>)}
                {pi.has_audio && <option value="audio">Audio only</option>}
              </select>
              {pi.quality === null && (
                <span className="capture-playlist-conflict-badge">Choose quality</span>
              )}
              <button
                type="button"
                className="capture-playlist-item-remove"
                aria-label={`Remove ${pi.title || pi.url}`}
                onClick={() => onPlaylistItemDelete(pi.id)}
              >
                &times;
              </button>
            </div>
          ))}
          {syncToggle}
        </div>
      ) : syncToggle}
      {isCrawlableLocator(item.locator) && <CrawlControls item={item} globalSettings={globalSettings} onChange={onCrawlChange} />}
    </div>
  )
}
function resolveCrawlOptions(item, settings) {
  return {
    maxDepth: item.crawlMaxDepth ?? settings?.crawl_max_depth ?? 3,
    maxPages: item.crawlMaxPages ?? settings?.crawl_max_pages ?? 100,
    respectRobots: item.crawlRespectRobots ?? settings?.crawl_respect_robots ?? true,
    includeFiles: item.crawlIncludeFiles ?? settings?.crawl_include_files ?? true,
    maxFileMib: item.crawlMaxFileMib ?? settings?.crawl_max_file_mib ?? 0,
    depthCap: settings?.crawl_max_depth_cap ?? 10,
    pagesCap: settings?.crawl_max_pages_cap ?? 1000,
    externalMode: EXTERNAL_MODES.some(([mode]) => mode === item.crawlExternalMode) ? item.crawlExternalMode : 'off',
    maxPagesPerExternalHost: item.crawlMaxPagesPerExternalHost ?? settings?.crawl_max_pages_per_external_host ?? 30,
    classifierAvailable: settings?.crawl_classifier_available === true,
    // Suggestions only help when outside links wait for review.
    classifyExternal: item.crawlExternalMode === 'prompt' && !!item.crawlClassifyExternal && settings?.crawl_classifier_available === true,
  }
}

export function CrawlControls({ item, globalSettings, onChange }) {
  const options = resolveCrawlOptions(item, globalSettings)
  const labels = crawlScopeLabels(item.locator)
  const numberField = (label, key, value, min, max, hint) => (
    <label className="capture-crawl-field">
      {label}
      <input type="number" min={min} max={max} step="1" value={item[key] ?? ''}
        placeholder={String(value)}
        aria-describedby={hint ? `crawl-${key}-hint-${item.id}` : undefined}
        onChange={e => onChange({ [key]: e.target.value === '' ? null : Math.max(min, Math.min(max, Math.trunc(Number(e.target.value)))) })} />
      {hint && <span id={`crawl-${key}-hint-${item.id}`} className="capture-crawl-hint">{hint}</span>}
    </label>
  )
  return (
    <div className="capture-crawl">
      <label className="capture-crawl-toggle">
        <input type="checkbox" checked={!!item.crawlEnabled}
          aria-expanded={!!item.crawlEnabled} aria-controls={`crawl-options-${item.id}`}
          onChange={e => onChange({ crawlEnabled: e.target.checked })} />
        Crawl linked pages
      </label>
      {item.crawlEnabled && (
        <div className="capture-crawl-options" id={`crawl-options-${item.id}`}>
          {numberField('Depth', 'crawlMaxDepth', options.maxDepth, 1, options.depthCap)}
          {numberField('Max pages', 'crawlMaxPages', options.maxPages, 1, options.pagesCap)}
          <label className="capture-crawl-field">Scope
            <select value={item.crawlScope} onChange={e => onChange({ crawlScope: e.target.value })}>
              <option value="prefix">{labels.prefix}</option>
              <option value="host">{labels.host}</option>
            </select>
          </label>
          <label className="capture-crawl-field">External links
            <select value={options.externalMode} aria-describedby={`crawl-external-hint-${item.id}`}
              onChange={e => onChange({ crawlExternalMode: e.target.value })}>
              {EXTERNAL_MODES.map(([mode, label]) => <option key={mode} value={mode}>{label}</option>)}
            </select>
            <span id={`crawl-external-hint-${item.id}`} className="capture-crawl-hint">{EXTERNAL_MODE_HINTS[options.externalMode]}</span>
          </label>
          {options.externalMode !== 'off' && numberField('Pages per external site', 'crawlMaxPagesPerExternalHost', options.maxPagesPerExternalHost, 0, 1000, '0 = only the page limit')}
          {options.externalMode === 'prompt' && options.classifierAvailable && (
            <label className="capture-crawl-toggle capture-crawl-toggle--disclosed">
              <input type="checkbox" checked={!!item.crawlClassifyExternal}
                aria-describedby={`crawl-classify-hint-${item.id}`}
                onChange={e => onChange({ crawlClassifyExternal: e.target.checked })} />
              <span>
                Suggest which links to keep
                <span id={`crawl-classify-hint-${item.id}`} className="capture-crawl-hint">{CLASSIFIER_DISCLOSURE}</span>
              </span>
            </label>
          )}
          <label className="capture-crawl-toggle">
            <input type="checkbox" checked={options.respectRobots} onChange={e => onChange({ crawlRespectRobots: e.target.checked })} />
            Respect robots.txt
          </label>
          <label className="capture-crawl-toggle">
            <input type="checkbox" checked={options.includeFiles} onChange={e => onChange({ crawlIncludeFiles: e.target.checked })} />
            Include linked files
          </label>
          {options.includeFiles && numberField('Max file size (MiB)', 'crawlMaxFileMib', options.maxFileMib, 0, 1048576, '0 = no limit')}
        </div>
      )}
    </div>
  )
}

function CaptureFileRow({ item, onRemove }) {
  const uploading = item.uploadStatus === 'uploading'
  const done = item.uploadStatus === 'done'
  const errored = item.uploadStatus === 'error'

  return (
    <div className="capture-row">
      <div className="capture-row-main">
        <span className="capture-file-icon" aria-hidden="true">
          <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.75" strokeLinecap="round" strokeLinejoin="round" style={{ width: 14, height: 14 }}>
            <rect x="3" y="1" width="10" height="14" rx="1.5"/>
            <line x1="5.5" y1="5.5" x2="10.5" y2="5.5"/>
            <line x1="5.5" y1="8" x2="10.5" y2="8"/>
            <line x1="5.5" y1="10.5" x2="8.5" y2="10.5"/>
          </svg>
        </span>
        <span className={`capture-file-name${errored ? ' capture-file-name--error' : ''}`}>
          {item.filename}
        </span>
        {uploading && (
          <span className="capture-file-progress-wrap" aria-label={`Uploading ${item.uploadProgress}%`}>
            <span className="capture-file-progress-bar">
              <span
                className="capture-file-progress-fill"
                style={{ width: `${item.uploadProgress}%` }}
              />
            </span>
            <span className="capture-file-progress-pct">{item.uploadProgress}%</span>
          </span>
        )}
        {done && (
          <span className="capture-file-badge capture-file-badge--done" aria-label="Upload complete">
            <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="2.5" strokeLinecap="round" strokeLinejoin="round" style={{ width: 11, height: 11 }}>
              <polyline points="3 8.5 6.5 12 13 5"/>
            </svg>
          </span>
        )}
        {errored && (
          <span className="capture-file-badge capture-file-badge--error">!</span>
        )}
        <button
          type="button"
          className="capture-row-action capture-row-remove"
          onClick={onRemove}
          aria-label="Remove"
          disabled={uploading}
        >
          <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round">
            <line x1="3" y1="3" x2="13" y2="13"/><line x1="13" y1="3" x2="3" y2="13"/>
          </svg>
        </button>
      </div>
      {errored && (
        <p className="capture-row-error">{item.uploadError || 'Upload failed'}</p>
      )}
    </div>
  )
}

export function CaptureTextRow({ item, autoFocus, onTitleChange, onBodyChange, onMimeChange, onRemove, titleProviders = [], titleProvider, onProviderChange, onGenerateTitle }) {
  const titleInputRef = useRef(null)

  useEffect(() => {
    if (autoFocus) {
      titleInputRef.current?.focus()
    }
  }, [autoFocus]) // eslint-disable-line react-hooks/exhaustive-deps

  return (
    <div className="capture-row capture-text-row">
      <div className="capture-row-main">
        <span className="capture-text-icon" aria-hidden="true">
          <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.75" strokeLinecap="round" strokeLinejoin="round" style={{ width: 14, height: 14 }}>
            <path d="M2 3h12M2 7h12M2 11h8"/>
          </svg>
        </span>
        <div className="capture-text-inputs">
          <input
            ref={titleInputRef}
            className="capture-text-input capture-text-title"
            type="text"
            placeholder="Title"
            value={item.title}
            onChange={e => onTitleChange(e.target.value)}
            maxLength={500}
          />
          <textarea
            className="capture-text-input capture-text-body"
            placeholder="Body (markdown or plain text)"
            value={item.body}
            onChange={e => onBodyChange(e.target.value)}
            rows={6}
          />
          <div className="capture-text-footer">
            {titleProviders.length > 0 && <>
              <select className="capture-text-mime capture-title-provider" aria-label="Title provider" value={titleProvider} onChange={e => onProviderChange(e.target.value)}>
                {titleProviders.map(provider => <option key={provider.kind} value={provider.kind}>{provider.label}</option>)}
              </select>
              <button type="button" className="capture-generate-title" disabled={item.titleBusy || !item.body.trim()} onClick={onGenerateTitle}>
                {item.titleBusy ? 'Generating…' : 'Generate title'}
              </button>
            </>}
            <select
              className="capture-text-mime"
              value={item.mime}
              onChange={e => onMimeChange(e.target.value)}
            >
              <option value="text/markdown">Markdown</option>
              <option value="text/plain">Plain text</option>
            </select>
          </div>
          {item.titleError && <p className="capture-row-error" role="alert">{item.titleError}</p>}
        </div>
        <button
          type="button"
          className="capture-row-action capture-row-remove"
          onClick={onRemove}
          aria-label="Remove"
        >
          <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round">
            <line x1="3" y1="3" x2="13" y2="13"/><line x1="13" y1="3" x2="3" y2="13"/>
          </svg>
        </button>
      </div>
    </div>
  )
}
