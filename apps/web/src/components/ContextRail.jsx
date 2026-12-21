import { useState, useEffect, useLayoutEffect, useRef, useContext, lazy, Suspense } from 'react'
import { fetchEntryTags, assignTag, removeTag, listEntryCollections, listCollections, addEntryToCollection, updateEntryTitle, generateThreadTitle, deleteEntry, rearchiveEntry, pollCaptureJob, fetchEntrySummary, requestEntrySummary, saveEntrySummary, patchMe } from '../api'
import { AuthContext } from '../App.jsx'
import { entryPrefetch } from '../entryPrefetch'
import { createPoller } from '../crawl'
import EntryNote from './EntryNote.jsx'
import EntryStorageRow from './EntryStorageBadge.jsx'
import TranscriptView from './TranscriptView.jsx'
import { Highlight } from './Highlight.jsx'
import { useEntryTranscription } from '../useEntryTranscription'
import { formatTimestamp, formatBytes, valueText, sourceIconSvg, displayPath, entryOpenKind, primaryMediaIndex } from '../utils'

const ExportDialog = lazy(() => import('./ExportDialog'))

const VIS_LABEL = { 0: 'Private', 1: 'Public', 2: 'Users only', 3: 'Public' }
const ROLE_ADMIN = 4

// Provider labels are display-only; the values are the provider_kind strings
// the server persists in entry_summaries.provider_kind.
const SUMMARY_PROVIDERS = [
  { value: 'anthropic_http', label: 'Anthropic API' },
  { value: 'openai_compatible', label: 'OpenAI-compatible API' },
  { value: 'claude_cli', label: 'Claude CLI' },
  { value: 'codex_cli', label: 'Codex CLI' },
]
const PROVIDER_LABEL = Object.fromEntries(SUMMARY_PROVIDERS.map(p => [p.value, p.label]))
const SUMMARY_SOURCE_LABEL = { ...PROVIDER_LABEL, agent: 'Agent', manual: 'Edited by hand' }
const SUMMARY_PROVIDER_KEY = 'archivr:summary:provider'
const SUMMARY_POLL_MS = 1500
const UNSUPPORTED_SUMMARY_CONTENT_HEADING = 'This entry can’t be summarized yet.'
const UNSUPPORTED_SUMMARY_CONTENT_DETAIL = 'It doesn’t contain archived text that a summary provider can read. Summaries currently support text notes, web pages, X posts and threads, X Articles, and video or audio entries with subtitles or a transcript. Image-only and untranscribed media entries need a transcript or text source.'
const UNSUPPORTED_SUMMARY_CONTENT_MESSAGE = `${UNSUPPORTED_SUMMARY_CONTENT_HEADING}\n\n${UNSUPPORTED_SUMMARY_CONTENT_DETAIL}`

// Summaries are stored as the raw JSON string the model produced (normalized
// server-side to {tldr, summary, tags}). Parsing can still fail for rows written
// by an older prompt version, so fall back to showing the text as-is rather than
// hiding a summary the user can perfectly well read.
function parseSummaryText(text) {
  if (!text) return null
  try {
    const parsed = JSON.parse(text)
    if (parsed && typeof parsed === 'object') {
      return {
        tldr: typeof parsed.tldr === 'string' ? parsed.tldr : '',
        summary: typeof parsed.summary === 'string' ? parsed.summary : '',
        tags: Array.isArray(parsed.tags) ? parsed.tags.filter(t => typeof t === 'string') : [],
      }
    }
  } catch { /* not JSON — fall through */ }
  return { tldr: '', summary: text, tags: [] }
}


const ExternalIcon = () => (
  <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
    <path d="M7 17 17 7M9 7h8v8"/>
  </svg>
)

/// Returns UIDs in the DOM order of `rows`, then any UIDs in `selectedUids`
/// not found in `rows` in Set iteration order.
function orderedSelection(rows, selectedUids) {
  const seen = new Set()
  const result = []
  for (const uid of rows) {
    if (selectedUids.has(uid) && !seen.has(uid)) {
      seen.add(uid)
      result.push(uid)
    }
  }
  for (const uid of selectedUids) {
    if (!seen.has(uid)) result.push(uid)
  }
  return result
}

// `header` replaces the "Context" eyebrow; the compact layout passes the
// detail sheet's Back bar.
export default function ContextRail({ archiveId, selectedEntry, selectedUids, selectedEntries, detail, onTagFilterSet, tagNodes, onTagsRefresh, onEntryTitleChange, onEntryDeleted, onBulkDeleted, humanizeTags, onDetailRefresh, onOpenPreview, onPlay, isPublicSession, header = null }) {
  const { currentUser, setCurrentUser } = useContext(AuthContext) ?? {}
  const [tags, setTags] = useState([])
  const [exportOpen, setExportOpen] = useState(false)
  const [assignInput, setAssignInput] = useState('')
  const [entryCollections, setEntryCollections] = useState([])
  const [assignError, setAssignError] = useState('')
  const selectSeqRef = useRef(0)
  const titleCancelRef = useRef(false)
  const [editingTitle, setEditingTitle] = useState(false)
  const [titleDraft, setTitleDraft] = useState('')
  const [rearchiveState, setRearchiveState] = useState('idle') // 'idle' | 'running' | 'done' | 'error'
  const [rearchiveError, setRearchiveError] = useState('')
  const rearchivePollRef = useRef(null)
  const [titleGenState, setTitleGenState] = useState('idle') // 'idle' | 'running' | 'done' | 'error'
  const [titleGenError, setTitleGenError] = useState('')
  const [fontsOpen, setFontsOpen] = useState(false)
  useEffect(() => { setFontsOpen(false) }, [detail?.summary?.entry_uid])

  // ── Summary state ───────────────────────────────────────────────────────
  // A completed summary and its replacement attempt are intentionally separate:
  // regeneration must not blank or overwrite readable content while it runs.
  const [summary, setSummary] = useState(null)
  const [summaryAttempt, setSummaryAttempt] = useState(null)
  const [summaryError, setSummaryError] = useState('')
  const [summaryBusy, setSummaryBusy] = useState(false)
  const [summaryProvider, setSummaryProvider] = useState(() => {
    if (currentUser?.summary_provider) return currentUser.summary_provider
    try {
      return sessionStorage.getItem(SUMMARY_PROVIDER_KEY) || SUMMARY_PROVIDERS[0].value
    } catch { return SUMMARY_PROVIDERS[0].value }
  })

  useEffect(() => {
    if (currentUser?.summary_provider) {
      setSummaryProvider(currentUser.summary_provider)
      try { sessionStorage.setItem(SUMMARY_PROVIDER_KEY, currentUser.summary_provider) } catch {}
    }
  }, [currentUser?.summary_provider])
  const [includeSummaryImages, setIncludeSummaryImages] = useState(false)
  const transcription = useEntryTranscription({
    archiveId,
    entryUid: detail?.summary?.entry_uid ?? null,
    detail,
    isPublicSession,
    onDetailRefresh,
  })
  const [editingSummary, setEditingSummary] = useState(false)
  const [summaryDraft, setSummaryDraft] = useState({ tldr: '', summary: '', tags: '' })
  const [summarySaving, setSummarySaving] = useState(false)
  const summaryPollRef = useRef(null)
  const summaryPollAbortRef = useRef(null)
  const summaryGenerateAbortRef = useRef(null)
  const summarySelectionRef = useRef(null)
  // Update before effects run from the list selection, not detail: detail can
  // briefly describe the previously selected entry while its replacement loads.
  const summarySelectionKey = archiveId && selectedEntry?.entry_uid
    ? `${archiveId}:${selectedEntry.entry_uid}`
    : null
  summarySelectionRef.current = summarySelectionKey

  // ── Bulk-panel state ────────────────────────────────────────────────────
  const isBulk = selectedUids?.size >= 2
  const [bulkTagInput, setBulkTagInput] = useState('')
  const [bulkTagState, setBulkTagState] = useState('idle') // 'idle'|'running'|'done'|'error'
  const [bulkTagError, setBulkTagError] = useState('')
  const [collections, setCollections] = useState([])
  const [bulkCollUid, setBulkCollUid] = useState('')
  const [bulkCollState, setBulkCollState] = useState('idle') // 'idle'|'running'|'done'|'error'
  const [bulkCollError, setBulkCollError] = useState('')
  const [bulkDeleteState, setBulkDeleteState] = useState('idle') // 'idle'|'running'
  const [singleCollUid, setSingleCollUid] = useState('')
  const [singleCollState, setSingleCollState] = useState('idle')
  const [singleCollError, setSingleCollError] = useState('')
  // Batch thread-title generation; the seq ref invalidates a run whenever the
  // selection (as a set of uids) or archive changes.
  const [bulkTitleState, setBulkTitleState] = useState('idle') // 'idle'|'running'|'done'
  const [bulkTitleProgress, setBulkTitleProgress] = useState({ done: 0, total: 0 })
  const [bulkTitleSummary, setBulkTitleSummary] = useState({ updated: 0, failed: 0, firstError: '' })
  const bulkTitleSeqRef = useRef(0)
  const bulkThreads = (selectedEntries || []).filter(e => e.entity_kind === 'tweet_thread' || e.entity_kind === 'tweet_trace')
  const bulkSkipped = (selectedUids?.size || 0) - bulkThreads.length
  const bulkSelectionKey = selectedUids ? [...selectedUids].sort().join(',') : ''
  useEffect(() => {
    bulkTitleSeqRef.current++
    setBulkTitleState('idle')
    setBulkTitleProgress({ done: 0, total: 0 })
    setBulkTitleSummary({ updated: 0, failed: 0, firstError: '' })
  }, [bulkSelectionKey, archiveId])

  useEffect(() => {
    const seq = ++selectSeqRef.current
    if (rearchivePollRef.current) { rearchivePollRef.current.stop?.(); rearchivePollRef.current = null }
    setRearchiveState('idle')
    setRearchiveError('')
    if (!selectedEntry || !archiveId) {
      setTags([])
      setEntryCollections([])
      return
    }
    // Skip auth-required tag/collection fetches for public guests.
    if (isPublicSession) {
      setTags([])
      setEntryCollections([])
      return
    }
    setEditingTitle(false)
    setTitleDraft('')
    titleCancelRef.current = false
    // Prefetched results (entryPrefetch.js) are shown without a loading state.
    const uid = selectedEntry.entry_uid
    const tagsPre = entryPrefetch.take('tags', archiveId, uid)
    const collectionsPre = entryPrefetch.take('collections', archiveId, uid)
    if (tagsPre?.state === 'done' && collectionsPre?.state === 'done') {
      setTags(tagsPre.value)
      setEntryCollections(collectionsPre.value)
      return
    }
    setTags([])
    Promise.all([
      tagsPre?.promise ?? fetchEntryTags(archiveId, uid),
      collectionsPre?.promise ?? listEntryCollections(archiveId, uid),
    ]).then(([tgs, ecs]) => {
      if (seq !== selectSeqRef.current) return
      setTags(tgs)
      setEntryCollections(ecs)
    }).catch(() => {})
  }, [selectedEntry, archiveId, isPublicSession])

  // F4 state is keyed on entry identity, not the entry object: a successful
  // title generation replaces `selectedEntry` (new title) and must not reset
  // its own "Title updated." confirmation.
  const titleGenSeqRef = useRef(0)
  const selectedEntryUid = selectedEntry?.entry_uid
  useEffect(() => {
    titleGenSeqRef.current++
    setTitleGenState('idle')
    setTitleGenError('')
  }, [selectedEntryUid, archiveId])

  useEffect(() => {
    return () => {
      rearchivePollRef.current?.stop?.()
    }
  }, [])

  // Seed the summary from the entry detail payload and stop any poll left over
  // from the previously selected entry.
  useLayoutEffect(() => {
    summaryPollRef.current?.stop?.()
    summaryPollRef.current = null
    summaryPollAbortRef.current?.abort()
    summaryPollAbortRef.current = null
    summaryGenerateAbortRef.current?.abort()
    summaryGenerateAbortRef.current = null
    const detailMatchesSelection = selectedEntry?.entry_uid != null &&
      detail?.summary?.entry_uid === selectedEntry?.entry_uid
    setSummary(detailMatchesSelection ? detail.latest_summary ?? null : null)
    setSummaryAttempt(detailMatchesSelection ? detail.summary_attempt ?? null : null)
    setSummaryError('')
    setSummaryBusy(false)
    setIncludeSummaryImages(false)
    setEditingSummary(false)
    setSummarySaving(false)
  }, [archiveId, selectedEntry?.entry_uid, detail?.summary?.entry_uid])

  // Poll only while a replacement attempt is non-terminal. Anchoring the effect
  // on its status means a job still running when the user navigates away and
  // back is picked up again without displacing completed content.
  const summaryAttemptStatus = summaryAttempt?.status
  useEffect(() => {
    summaryPollRef.current?.stop?.()
    summaryPollRef.current = null
    if (summaryAttemptStatus !== 'pending' && summaryAttemptStatus !== 'running') return
    if (!archiveId || !detail?.summary?.entry_uid) return
    const entryUid = detail.summary.entry_uid
    const selectionKey = `${archiveId}:${entryUid}`
    if (summarySelectionKey !== selectionKey) return
    const controller = new AbortController()
    summaryPollAbortRef.current = controller
    const poller = createPoller({
      baseMs: SUMMARY_POLL_MS,
      tick: async () => {
        try {
          const res = await fetchEntrySummary(archiveId, entryUid, { signal: controller.signal })
          if (controller.signal.aborted || summarySelectionRef.current !== selectionKey) return false
          setSummary(res.summary ?? null)
          setSummaryAttempt(res.attempt ?? null)
          const st = res.attempt?.status
          if (st !== 'pending' && st !== 'running') {
            setSummaryBusy(false)
            if (st === 'completed' && summarySelectionRef.current === selectionKey) onDetailRefresh?.()
            return false
          }
        } catch {
          if (controller.signal.aborted || summarySelectionRef.current !== selectionKey) return false
          // A transient poll failure is not worth tearing the section down; the
          // next tick retries, and a real failure lands as status === 'failed'.
        }
        return undefined
      },
    })
    summaryPollRef.current = poller
    return () => {
      poller.stop()
      if (summaryPollRef.current === poller) summaryPollRef.current = null
      controller.abort()
      if (summaryPollAbortRef.current === controller) summaryPollAbortRef.current = null
    }
  }, [summaryAttemptStatus, archiveId, selectedEntry?.entry_uid, detail?.summary?.entry_uid, summarySelectionKey])

  useEffect(() => () => {
    summaryPollRef.current?.stop?.()
    summaryPollAbortRef.current?.abort()
    summaryGenerateAbortRef.current?.abort()
  }, [])

  // Offered for any entry with transcribable audio/video (YouTube or local/archived media).
  const transcribeAvailable = transcription.engines.length > 0 && transcription.transcribable

  async function handleGenerateSummary(force = false) {
    if (!archiveId || !detail?.summary?.entry_uid || summaryBusy) return
    const entryUid = detail.summary.entry_uid
    const selectionKey = `${archiveId}:${entryUid}`
    if (summarySelectionRef.current !== selectionKey) return
    const controller = new AbortController()
    summaryGenerateAbortRef.current?.abort()
    summaryGenerateAbortRef.current = controller
    setSummaryBusy(true)
    setSummaryError('')
    try {
      const res = await requestEntrySummary(archiveId, entryUid, {
        provider: summaryProvider,
        force,
        includeImages: includeSummaryImages,
        transcribeEngine: transcribeAvailable ? transcription.selectedEngine : '',
        signal: controller.signal,
      })
      if (controller.signal.aborted || summarySelectionRef.current !== selectionKey) return
      if (res.status === 'completed') {
        // 200 cache hit: the response *is* the row, no polling needed.
        setSummary(res)
        setSummaryAttempt(null)
        setSummaryBusy(false)
        if (summarySelectionRef.current === selectionKey) onDetailRefresh?.()
      } else {
        // 202: seed a local pending row so the poll effect starts immediately
        // rather than waiting a tick for the first GET.
        setSummaryAttempt({ ...(res ?? {}), status: 'pending' })
      }
    } catch (e) {
      if (controller.signal.aborted || summarySelectionRef.current !== selectionKey) return
      setSummaryError(e.message || 'Summary request failed')
      setSummaryBusy(false)
    } finally {
      if (summaryGenerateAbortRef.current === controller) summaryGenerateAbortRef.current = null
    }
  }

  async function handleSaveSummary() {
    if (!archiveId || !detail?.summary?.entry_uid || summarySaving) return
    const entryUid = detail.summary.entry_uid
    const selectionKey = `${archiveId}:${entryUid}`
    if (summarySelectionRef.current !== selectionKey) return
    setSummarySaving(true)
    setSummaryError('')
    try {
      const tags = summaryDraft.tags.split(',').map(t => t.trim()).filter(Boolean)
      const res = await saveEntrySummary(archiveId, entryUid, {
        tldr: summaryDraft.tldr,
        summary: summaryDraft.summary,
        tags,
      })
      if (summarySelectionRef.current !== selectionKey) return
      setSummary(res)
      setSummaryAttempt(null)
      setEditingSummary(false)
      onDetailRefresh?.()
    } catch (e) {
      if (summarySelectionRef.current !== selectionKey) return
      setSummaryError(e.message || 'Summary save failed')
    } finally {
      setSummarySaving(false)
    }
  }


  function handleProviderChange(value) {
    setSummaryProvider(value)
    if (value === 'claude_cli') setIncludeSummaryImages(false)
    try { sessionStorage.setItem(SUMMARY_PROVIDER_KEY, value) } catch { /* private mode */ }
    if (currentUser && currentUser.summary_provider !== value) {
      patchMe({ summary_provider: value })
        .then(() => {
          setCurrentUser?.(prev => prev ? { ...prev, summary_provider: value } : prev)
        })
        .catch(() => {})
    }
  }


  // Fetch available collections whenever archiveId is available
  useEffect(() => {
    if (!archiveId) { setCollections([]); return }
    listCollections(archiveId).then(setCollections).catch(() => setCollections([]))
  }, [archiveId])

  // Reset transient bulk state when selection changes
  useEffect(() => {
    setBulkTagInput('')
    setBulkTagState('idle')
    setBulkTagError('')
    setBulkCollUid('')
    setBulkCollState('idle')
    setBulkCollError('')
    setBulkDeleteState('idle')
    setSingleCollUid('')
    setSingleCollState('idle')
    setSingleCollError('')
  }, [selectedUids])

  async function handleBulkDelete() {
    const n = selectedUids.size
    if (!window.confirm(`Delete ${n} entr${n === 1 ? 'y' : 'ies'}? This cannot be undone.`)) return
    setBulkDeleteState('running')
    const deletedUids = new Set()
    for (const uid of selectedUids) {
      try {
        await deleteEntry(archiveId, uid)
        deletedUids.add(uid)
      } catch {
        // partial failure — skip and continue
      }
    }
    setBulkDeleteState('idle')
    onBulkDeleted?.(deletedUids)
  }

  async function handleBulkTag() {
    const path = bulkTagInput.trim()
    if (!path) return
    setBulkTagState('running')
    setBulkTagError('')
    try {
      for (const uid of selectedUids) {
        await assignTag(archiveId, uid, path)
      }
      setBulkTagInput('')
      setBulkTagState('done')
      onTagsRefresh?.()
      setTimeout(() => setBulkTagState('idle'), 1800)
    } catch (err) {
      setBulkTagError(err.message)
      setBulkTagState('error')
    } finally {
      entryPrefetch.invalidate(archiveId, selectedUids)
    }
  }

  async function handleBulkAddToCollection() {
    if (!bulkCollUid) return
    setBulkCollState('running')
    setBulkCollError('')
    const failed = []
    const coll = collections.find(c => c.collection_uid === bulkCollUid)
    for (const uid of selectedUids) {
      try {
        await addEntryToCollection(archiveId, bulkCollUid, uid, coll?.default_visibility_bits ?? 2)
      } catch (err) {
        failed.push(uid)
      }
    }
    entryPrefetch.invalidate(archiveId, selectedUids)
    if (failed.length > 0) {
      setBulkCollError(`Failed for ${failed.length} entr${failed.length === 1 ? 'y' : 'ies'}.`)
      setBulkCollState('error')
    } else {
      setBulkCollState('done')
      setTimeout(() => setBulkCollState('idle'), 1800)
    }
  }

  async function handleSingleAddToCollection() {
    if (!singleCollUid || !selectedEntry) return
    setSingleCollState('running')
    setSingleCollError('')
    const coll = collections.find(c => c.collection_uid === singleCollUid)
    try {
      await addEntryToCollection(archiveId, singleCollUid, selectedEntry.entry_uid, coll?.default_visibility_bits ?? 2)
      setSingleCollState('done')
      setSingleCollUid('')
      // Refresh collection membership list
      const updated = await listEntryCollections(archiveId, selectedEntry.entry_uid)
      setEntryCollections(updated)
      setTimeout(() => setSingleCollState('idle'), 1800)
    } catch (err) {
      setSingleCollError(err.message)
      setSingleCollState('error')
    }
  }

  async function handleTitleSave() {
    const newTitle = titleDraft.trim() || null
    try {
      await updateEntryTitle(archiveId, selectedEntry.entry_uid, newTitle)
      onEntryTitleChange?.(selectedEntry.entry_uid, newTitle)
    } catch {
      // silently revert
    } finally {
      setEditingTitle(false)
    }
  }

  async function handleAssignTag() {
    const path = assignInput.trim()
    if (!path || !selectedEntry) return
    try {
      await assignTag(archiveId, selectedEntry.entry_uid, path)
      setAssignInput('')
      setAssignError('')
      const updated = await fetchEntryTags(archiveId, selectedEntry.entry_uid)
      setTags(updated)
      onTagsRefresh()
    } catch (e) {
      setAssignError(e.message)
    }
  }

  async function handleRemoveTag(tagUid) {
    if (!selectedEntry) return
    const previous = tags
    setTags(prev => prev.filter(tag => tag.tag_uid !== tagUid))
    try {
      await removeTag(archiveId, selectedEntry.entry_uid, tagUid)
      const updated = await fetchEntryTags(archiveId, selectedEntry.entry_uid)
      setTags(updated)
      onTagsRefresh()
    } catch {
      setTags(previous)
    }
  }

  async function handleDeleteEntry() {
    if (!selectedEntry || !archiveId) return
    if (!window.confirm('Delete this entry? This cannot be undone.')) return
    try {
      await deleteEntry(archiveId, selectedEntry.entry_uid)
      onEntryDeleted?.(selectedEntry.entry_uid)
    } catch {
      // silently ignore — entry stays selected if delete failed
    }
  }

  async function handleRearchive() {
    if (!selectedEntry || !archiveId || rearchiveState === 'running') return
    // Capture identity at start so closure comparisons are stable
    const startSeq = selectSeqRef.current
    const entryUid = selectedEntry.entry_uid
    setRearchiveState('running')
    setRearchiveError('')
    try {
      const { job_uid } = await rearchiveEntry(archiveId, entryUid)
      // If selection changed while waiting for the kick-off response, bail.
      if (selectSeqRef.current !== startSeq) return
      const poller = createPoller({
        baseMs: 500,
        tick: async () => {
          try {
            const job = await pollCaptureJob(archiveId, job_uid)
            if (job.status === 'completed') {
              if (selectSeqRef.current !== startSeq) return false
              setRearchiveState('done')
              const updated = await fetchEntryTags(archiveId, entryUid)
              if (selectSeqRef.current !== startSeq) return false
              setTags(updated)
              onDetailRefresh?.()
              return false
            }
            if (job.status === 'failed') {
              if (selectSeqRef.current !== startSeq) return false
              setRearchiveState('error')
              setRearchiveError(job.error_text || 'Re-archive failed.')
              return false
            }
          } catch {
            if (selectSeqRef.current !== startSeq) return false
            setRearchiveState('error')
            setRearchiveError('Network error while polling.')
            return false
          }
          return undefined
        },
      })
      rearchivePollRef.current = poller
    } catch (e) {
      if (selectSeqRef.current !== startSeq) return
      setRearchiveState('error')
      setRearchiveError(e.message || 'Failed to start re-archive.')
    }
  }

  async function handleGenerateThreadTitle() {
    if (!selectedEntry || !archiveId || titleGenState === 'running') return
    const startSeq = titleGenSeqRef.current
    const entryUid = selectedEntry.entry_uid
    setTitleGenState('running')
    setTitleGenError('')
    try {
      const { title } = await generateThreadTitle(archiveId, entryUid, { provider: summaryProvider })
      // Saved server-side regardless of selection; App's caches are keyed by uid.
      // Done state first (if still on the same entry), then notify App.
      if (titleGenSeqRef.current === startSeq) setTitleGenState('done')
      onEntryTitleChange?.(entryUid, title)
    } catch (e) {
      if (titleGenSeqRef.current !== startSeq) return
      setTitleGenState('error')
      setTitleGenError(e.message || 'Title generation failed.')
    }
  }

  async function handleBulkGenerateTitles() {
    if (!archiveId || bulkTitleState === 'running' || bulkThreads.length === 0) return
    const startSeq = ++bulkTitleSeqRef.current
    const uids = bulkThreads.map(e => e.entry_uid)
    const provider = summaryProvider
    let done = 0, updated = 0, failed = 0, firstError = ''
    setBulkTitleState('running')
    setBulkTitleProgress({ done: 0, total: uids.length })
    setBulkTitleSummary({ updated: 0, failed: 0, firstError: '' })
    let next = 0
    async function worker() {
      while (next < uids.length) {
        if (bulkTitleSeqRef.current !== startSeq) return
        const uid = uids[next++]
        try {
          const { title } = await generateThreadTitle(archiveId, uid, { provider })
          updated++
          // Saved server-side; App's caches are keyed by uid, so always propagate.
          onEntryTitleChange?.(uid, title)
        } catch (e) {
          failed++
          if (!firstError) firstError = e.message || 'Title generation failed.'
        }
        done++
        if (bulkTitleSeqRef.current === startSeq) setBulkTitleProgress({ done, total: uids.length })
      }
    }
    await Promise.all([worker(), worker()])
    if (bulkTitleSeqRef.current !== startSeq) return
    setBulkTitleState('done')
    setBulkTitleSummary({ updated, failed, firstError })
  }

  const metaRows = detail ? [
    ['Added',      formatTimestamp(detail.summary.archived_at)],
    ['Source',     detail.summary.source_kind],
    ['Type',       detail.summary.entity_kind],
    ['Visibility', VIS_LABEL[detail.summary.visibility] ?? detail.summary.visibility],
  ] : []

  const primaryMediaIdx = primaryMediaIndex(detail)
  const openKind = entryOpenKind(detail)
  const isAudio = openKind === 'play'
  const primaryMediaUrl = (primaryMediaIdx >= 0 && selectedEntry)
    ? `/api/archives/${archiveId}/entries/${selectedEntry.entry_uid}/artifacts/${primaryMediaIdx}`
    : null
  const isPreviewable = openKind === 'preview'

  return (
    <aside className="context-rail">
      {header ?? <div className="rail-eyebrow">Context</div>}

      {isBulk ? (
        isPublicSession ? (
          <p className="bulk-count">
            <span className="bulk-count-num">{selectedUids.size}</span>
            {' entries selected'}
          </p>
        ) : (
        <div className="bulk-panel">
          <p className="bulk-count">
            <span className="bulk-count-num">{selectedUids.size}</span>
            {' entries selected'}
          </p>

          <div className="rail-section">
            <div className="rail-section-heading">Assign tag</div>
            {bulkTagError && (
              <p className="form-msg form-msg--err" style={{ margin: '0 0 8px' }}>{bulkTagError}</p>
            )}
            <div className="tag-input-wrap">
              <span className="hash">/</span>
              <input
                className="tag-input"
                type="text"
                placeholder="science/cs"
                autoComplete="off"
                data-shortcut="tag"
                value={bulkTagInput}
                onChange={e => setBulkTagInput(e.target.value)}
                onKeyDown={e => { if (e.key === 'Enter') handleBulkTag() }}
              />
              <button
                className="tag-add-btn"
                onClick={handleBulkTag}
                disabled={bulkTagState === 'running' || !bulkTagInput.trim()}
              >
                {bulkTagState === 'running' ? '…' : bulkTagState === 'done' ? '✓' : 'Add'}
              </button>
            </div>
          </div>

          {collections.length > 0 && (
            <div className="rail-section">
              <div className="rail-section-heading">Add to collection</div>
              <div className="bulk-coll-row">
                <select
                  className="bulk-coll-select"
                  value={bulkCollUid}
                  onChange={e => setBulkCollUid(e.target.value)}
                >
                  <option value="">Pick a collection…</option>
                  {collections.filter(c => c.slug !== '_default_').map(c => (
                    <option key={c.collection_uid} value={c.collection_uid}>{c.name}</option>
                  ))}
                </select>
                <button
                  className="tag-add-btn"
                  onClick={handleBulkAddToCollection}
                  disabled={!bulkCollUid || bulkCollState === 'running'}
                >
                  {bulkCollState === 'running' ? '…' : bulkCollState === 'done' ? '✓' : bulkCollState === 'error' ? '!' : 'Add'}
                </button>
              </div>
              {bulkCollError && (
                <p className="form-msg form-msg--err" style={{ margin: '6px 0 0' }}>{bulkCollError}</p>
              )}
            </div>
          )}

          {bulkThreads.length > 0 && (
            <div className="rail-section">
              <div className="rail-section-heading">Thread titles</div>
              <button
                className="rail-rearchive-btn"
                onClick={handleBulkGenerateTitles}
                disabled={bulkTitleState === 'running'}
                title={`Names each thread with a small model via ${PROVIDER_LABEL[summaryProvider] || summaryProvider} (the Summary provider)`}
              >
                {bulkTitleState === 'running'
                  ? `Generating titles\u2026 ${bulkTitleProgress.done}/${bulkTitleProgress.total}`
                  : `Generate titles for ${bulkThreads.length} thread${bulkThreads.length === 1 ? '' : 's'}`}
              </button>
              {bulkSkipped > 0 && (
                <p className="bulk-title-note">
                  {`${bulkSkipped} non-thread entr${bulkSkipped === 1 ? 'y' : 'ies'} will be skipped.`}
                </p>
              )}
              {bulkTitleState === 'done' && (
                <p className={`form-msg ${bulkTitleSummary.failed ? 'form-msg--err' : 'form-msg--ok'} bulk-title-note`} role="status">
                  {`${bulkTitleSummary.updated} updated${bulkTitleSummary.failed ? `, ${bulkTitleSummary.failed} failed: ${bulkTitleSummary.firstError}` : ''}`}
                </p>
              )}
            </div>
          )}

          <div className="rail-section">
            <div className="rail-section-heading">Actions</div>
            <button
              className="rail-rearchive-btn"
              data-shortcut="export"
              onClick={() => setExportOpen(true)}
            >
              {`Export ${selectedUids.size} entr${selectedUids.size === 1 ? 'y' : 'ies'}\u2026`}
            </button>
          </div>


          <div className="rail-delete-zone">
            <button
              className="rail-delete-btn"
              data-shortcut="delete"
              onClick={handleBulkDelete}
              disabled={bulkDeleteState === 'running'}
            >
              {bulkDeleteState === 'running'
                ? 'Deleting\u2026'
                : `Delete ${selectedUids.size} entr${selectedUids.size === 1 ? 'y' : 'ies'}`}
            </button>
          </div>
        </div>
        )
      ) : !selectedEntry ? (
        <p className="tags-empty">Select an entry.</p>
      ) : !detail ? (
        <p className="tags-empty">Loading\u2026</p>
      ) : (
        <>
          {isPublicSession ? (
            <h2 className="rail-title">
              <Highlight text={valueText(detail.summary.title) || valueText(detail.summary.entry_uid)} />
            </h2>
          ) : editingTitle ? (
            <input
              className="rail-title-input"
              autoFocus
              value={titleDraft}
              onChange={e => setTitleDraft(e.target.value)}
              onKeyDown={e => {
                if (e.key === 'Enter') e.currentTarget.blur()
                if (e.key === 'Escape') { titleCancelRef.current = true; e.currentTarget.blur() }
              }}
              onBlur={() => { if (titleCancelRef.current) { setEditingTitle(false) } else { handleTitleSave() } titleCancelRef.current = false }}
            />
          ) : (
            <h2
              className="rail-title rail-title--editable"
              title="Click to rename"
              data-shortcut="rename"
              onClick={() => {
                setTitleDraft(detail.summary.title ?? '')
                setEditingTitle(true)
              }}
            >
              <Highlight text={valueText(detail.summary.title) || valueText(detail.summary.entry_uid)} />
              <svg className="edit-icon" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
                <path d="M11.5 2.5a1.5 1.5 0 0 1 2 2L5 13l-3 1 1-3 8.5-8.5z"/>
              </svg>
            </h2>
          )}

          {detail.summary.entry_uid === selectedEntry.entry_uid && <EntryNote
            key={`${archiveId}:${selectedEntry.entry_uid}`}
            archiveId={archiveId}
            entryUid={selectedEntry.entry_uid}
            note={detail.note}
            canEdit={!isPublicSession && !!(currentUser?.role_bits & 2)}
          />}

          {detail.summary.original_url && (
            <a
              className="url-tile"
              data-shortcut="original"
              href={detail.summary.original_url}
              target="_blank"
              rel="noopener noreferrer"
            >
              <span className="ico" dangerouslySetInnerHTML={{ __html: sourceIconSvg(detail.summary.source_kind) }} />
              <span className="u-text"><Highlight text={detail.summary.original_url} /></span>
              <span className="ext"><ExternalIcon /></span>
            </a>
          )}

          {isAudio && onPlay && (
            <button className="rail-preview-btn" data-shortcut="open" onClick={() => onPlay(primaryMediaUrl, selectedEntry)}>
              ▶ Play
            </button>
          )}
          {isPreviewable && onOpenPreview && (
            <button className="rail-preview-btn" data-shortcut="open" onClick={() => onOpenPreview()}>
              Preview
            </button>
          )}

          {(() => {
            // Public sessions get read-only treatment: the completed text if the
            // server's visibility gate let the detail through at all, and never
            // the provider selector or Generate button.
            const parsed = summary?.status === 'completed'
              ? parseSummaryText(summary.summary_text)
              : null
            const running = summaryAttempt?.status === 'pending' || summaryAttempt?.status === 'running'
            const unsupportedContent =
              (summaryAttempt?.status === 'failed' && summaryAttempt.error_text === UNSUPPORTED_SUMMARY_CONTENT_MESSAGE) ||
              summaryError === UNSUPPORTED_SUMMARY_CONTENT_MESSAGE
            if (isPublicSession && !parsed) return null
            return (
              <div className="rail-section rail-summary">
                <div className="rail-section-heading">Summary</div>

                {parsed && (
                  <div className="rail-summary-body">
                    {parsed.tldr && <p className="rail-summary-tldr"><Highlight text={parsed.tldr} /></p>}
                    {parsed.summary && <p className="rail-summary-text"><Highlight text={parsed.summary} /></p>}
                    {parsed.tags.length > 0 && (
                      <div className="rail-summary-tags">
                        {parsed.tags.map(t => (
                          <span key={t} className="rail-summary-tag"><Highlight text={t} /></span>
                        ))}
                      </div>
                    )}
                    <p className="rail-summary-provider">
                      {SUMMARY_SOURCE_LABEL[summary.provider_kind] || summary.provider_kind}
                      {summary.resolved_model || summary.provider_model
                        ? ` \u00b7 ${summary.resolved_model || summary.provider_model}`
                        : ''}
                    </p>
                    {!isPublicSession && !running && !editingSummary && (
                      <button
                        className="rail-summary-edit-btn"
                        onClick={() => {
                          setSummaryDraft({
                            tldr: parsed.tldr || '',
                            summary: parsed.summary || '',
                            tags: parsed.tags.join(', '),
                          })
                          setEditingSummary(true)
                        }}
                      >
                        Edit
                      </button>
                    )}
                  </div>
                )}

                {editingSummary && (
                  <div className="rail-summary-editor">
                    <label className="rail-summary-editor__label">
                      TL;DR
                      <input
                        className="rail-summary-editor__input"
                        value={summaryDraft.tldr}
                        maxLength={300}
                        onChange={e => setSummaryDraft(d => ({ ...d, tldr: e.target.value }))}
                      />
                    </label>
                    <label className="rail-summary-editor__label">
                      Summary
                      <textarea
                        className="rail-summary-editor__textarea"
                        rows={8}
                        value={summaryDraft.summary}
                        onChange={e => setSummaryDraft(d => ({ ...d, summary: e.target.value }))}
                      />
                    </label>
                    <label className="rail-summary-editor__label">
                      Tags (comma-separated)
                      <input
                        className="rail-summary-editor__input"
                        value={summaryDraft.tags}
                        onChange={e => setSummaryDraft(d => ({ ...d, tags: e.target.value }))}
                      />
                    </label>
                    <div className="rail-summary-editor__actions">
                      <button
                        className="rail-rearchive-btn"
                        onClick={handleSaveSummary}
                        disabled={summarySaving || !summaryDraft.summary.trim()}
                      >
                        {summarySaving ? '\u2026' : 'Save'}
                      </button>
                      <button
                        className="rail-rearchive-btn"
                        onClick={() => { setEditingSummary(false); setSummaryError('') }}
                        disabled={summarySaving}
                      >
                        Cancel
                      </button>
                    </div>
                  </div>
                )}

                {!editingSummary && running && (
                  <p className="rail-summary-status">
                    <span className="rail-summary-spinner" aria-hidden="true" />
                    {'Generating\u2026'}
                  </p>
                )}

                {unsupportedContent && !isPublicSession && (
                  <div className="rail-summary-info" role="status">
                    <p className="rail-summary-info__heading">{UNSUPPORTED_SUMMARY_CONTENT_HEADING}</p>
                    <p className="rail-summary-info__detail">{UNSUPPORTED_SUMMARY_CONTENT_DETAIL}</p>
                  </div>
                )}
                {summaryAttempt?.status === 'failed' && summaryAttempt.error_text && !unsupportedContent && !isPublicSession && (
                  <p className="form-msg form-msg--err rail-summary-error">
                    {summaryAttempt.error_text}
                  </p>
                )}
                {summaryError && !unsupportedContent && (
                  <p className="form-msg form-msg--err rail-summary-error">
                    {summaryError}
                  </p>
                )}

                {!isPublicSession && !running && !editingSummary && (
                  <div className="rail-summary-controls">
                    <select
                      className="rail-summary-select"
                      value={summaryProvider}
                      onChange={e => handleProviderChange(e.target.value)}
                      aria-label="Summary provider"
                    >
                      {SUMMARY_PROVIDERS.map(p => (
                        <option key={p.value} value={p.value}>{p.label}</option>
                      ))}
                    </select>
                    {transcribeAvailable && (
                      <>
                        <select
                          className="rail-summary-select"
                          value={transcription.selectedEngine}
                          onChange={e => transcription.setSelectedEngine(e.target.value)}
                          aria-label="Local transcription if no subtitles"
                        >
                          <option value="">No local transcription</option>
                          {transcription.engines.map(t => (
                            <option key={t.kind} value={t.kind}>{t.label}{t.english_only ? ' (English only)' : ''}</option>
                          ))}
                        </select>
                        <p className="rail-summary-transcribe-note">Used only if this entry has no subtitles or transcript. Transcription runs on this server and can take several minutes.</p>
                      </>
                    )}
                    <div className={`rail-summary-image-option${summaryProvider === 'claude_cli' ? ' rail-summary-image-option--disabled' : ''}`}>
                      <label className="rail-summary-image-option__label">
                        <input
                          type="checkbox"
                          checked={includeSummaryImages}
                          disabled={summaryProvider === 'claude_cli'}
                          onChange={e => setIncludeSummaryImages(e.target.checked)}
                        />
                        Include attached images
                      </label>
                      <p className="rail-summary-image-option__note">
                        {summaryProvider === 'claude_cli'
                          ? 'Claude CLI cannot attach local images. Choose an HTTP provider or Codex CLI.'
                          : 'Selected archived images are sent to the chosen provider. Up to 4 supported images (5 MiB each, 12 MiB total) can be attached; unsupported or oversized artifacts are skipped.'}
                      </p>
                    </div>
                    <button
                      className="rail-rearchive-btn"
                      onClick={() => handleGenerateSummary(!!parsed)}
                      disabled={summaryBusy}
                    >
                      {summaryBusy ? '\u2026' : parsed ? 'Regenerate' : 'Generate'}
                    </button>
                  </div>
                )}
              </div>
            )
          })()}

          {(transcription.tracks.length > 0 ||
            (!isPublicSession && (transcription.transcribable || transcription.attempt || transcription.latestTranscription))) && (
            <div className="rail-section rail-transcript">
              <div className="rail-section-heading">Transcript</div>
              <TranscriptView
                archiveId={archiveId}
                entryUid={detail.summary.entry_uid}
                tracks={transcription.tracks}
                transcribable={transcription.transcribable}
                attempt={transcription.attempt}
                latestTranscription={transcription.latestTranscription}
                engines={transcription.engines}
                selectedEngine={transcription.selectedEngine}
                onEngineChange={transcription.setSelectedEngine}
                busy={transcription.busy}
                errorText={transcription.errorText}
                onTranscribe={transcription.startTranscription}
                isPublicSession={isPublicSession}
                onSeek={secs => {
                  if (isAudio && onPlay) {
                    onPlay(primaryMediaUrl, selectedEntry, secs)
                  } else {
                    onOpenPreview?.(secs)
                  }
                }}
                compact
              />
            </div>
          )}

          <div className="meta-list">
            {metaRows.filter(([, v]) => v != null && v !== '').map(([label, value]) => (
              <div key={label} className="meta-item">
                <span className="meta-k">{label}</span>
                <span className="meta-v">{valueText(value)}</span>
              </div>
            ))}
            {!isPublicSession && detail.summary.entry_uid === selectedEntry.entry_uid && (
              <EntryStorageRow
                archiveId={archiveId}
                entryUid={selectedEntry.entry_uid}
                canManage={!!(currentUser?.role_bits & ROLE_ADMIN)}
              />
            )}
          </div>

          {detail.artifacts.length > 0 && (() => {
            const indexed = detail.artifacts.map((a, i) => ({ ...a, _idx: i }))
            const fonts = indexed.filter(a => a.artifact_role === 'font')
            const others = indexed.filter(a => a.artifact_role !== 'font')
            const fontTotalBytes = fonts.reduce((s, a) => s + (a.byte_size || 0), 0)
            const entryUid = detail.summary.entry_uid
            const renderRow = (artifact) => (
              <li key={artifact._idx}>
                <a
                  href={`/api/archives/${archiveId}/entries/${entryUid}/artifacts/${artifact._idx}`}
                  target="_blank"
                  rel="noopener noreferrer"
                  className="artifact-link"
                >
                  <span className="artifact-name">
                    {artifact.artifact_role === 'font'
                      ? artifact.relpath.split('/').pop()
                      : artifact.artifact_role.replace(/_/g, ' ')}
                  </span>
                  <span className="artifact-size">
                    {artifact.byte_size != null ? formatBytes(artifact.byte_size) : '—'}
                  </span>
                </a>
              </li>
            )
            return (
              <div className="rail-section">
                <div className="rail-section-heading">
                  Artifacts <span className="num">{detail.artifacts.length}</span>
                </div>
                <ul className="artifact-list">
                  {others.map(renderRow)}
                  {fonts.length > 0 && (
                    <li className="artifact-group">
                      <button
                        type="button"
                        className="artifact-group-header artifact-link"
                        aria-expanded={fontsOpen}
                        onClick={() => setFontsOpen(o => !o)}
                      >
                        <span className="artifact-name">
                          <span aria-hidden="true" className={`artifact-group-chevron${fontsOpen ? ' open' : ''}`}>›</span>
                          {` fonts (${fonts.length})`}
                        </span>
                        <span className="artifact-size">{formatBytes(fontTotalBytes)}</span>
                      </button>
                      {fontsOpen && (
                        <ul className="artifact-list artifact-group-body">
                          {fonts.map(renderRow)}
                        </ul>
                      )}
                    </li>
                  )}
                </ul>
              </div>
            )
          })()}
        </>
      )}
      {selectedEntry && !isBulk && !isPublicSession && (
        <>
          <div className="rail-section">
            <div className="rail-section-heading">Tags</div>
            {tags.length === 0 ? (
              <p className="tags-empty">No tags yet.</p>
            ) : (
              <div className="tags-wrap">
                {tags.map(tag => (
                  <span key={tag.tag_uid} className="tag-pill" title={tag.full_path}>
                    {humanizeTags ? displayPath(tag.full_path) : tag.full_path}
                    <button
                      className="remove"
                      title={`Remove tag ${tag.full_path}`}
                      onClick={() => handleRemoveTag(tag.tag_uid)}
                    >×</button>
                  </span>
                ))}
              </div>
            )}
            {assignError && (
              <p className="form-msg form-msg--err" style={{ margin: '0 0 8px' }}>{assignError}</p>
            )}
            <div className="tag-input-wrap">
              <span className="hash">/</span>
              <input
                className="tag-input"
                type="text"
                placeholder="science/cs"
                autoComplete="off"
                data-shortcut="tag"
                value={assignInput}
                onChange={e => setAssignInput(e.target.value)}
                onKeyDown={e => { if (e.key === 'Enter') handleAssignTag() }}
              />
              <button className="tag-add-btn" onClick={handleAssignTag}>Add</button>
            </div>
          </div>

          {(entryCollections.length > 0 || collections.filter(c => c.slug !== '_default_').length > 0) && (
            <div className="rail-section">
              <div className="rail-section-heading">Collections</div>
              {entryCollections.map(c => (
                <div key={c.collection_uid} className="coll-row">
                  <span className="coll-name">{c.name}</span>
                  <span className="vis-badge">
                    {VIS_LABEL[c.visibility_bits] ?? `bits:${c.visibility_bits}`}
                  </span>
                </div>
              ))}
              {collections.filter(c => c.slug !== '_default_').length > 0 && (
                <div className="bulk-coll-row" style={{ marginTop: 8 }}>
                  <select
                    className="bulk-coll-select"
                    value={singleCollUid}
                    onChange={e => setSingleCollUid(e.target.value)}
                  >
                    <option value="">Add to collection…</option>
                    {collections.filter(c => c.slug !== '_default_').map(c => (
                      <option key={c.collection_uid} value={c.collection_uid}>{c.name}</option>
                    ))}
                  </select>
                  <button
                    className="tag-add-btn"
                    onClick={handleSingleAddToCollection}
                    disabled={!singleCollUid || singleCollState === 'running'}
                  >
                    {singleCollState === 'running' ? '…' : singleCollState === 'done' ? '✓' : singleCollState === 'error' ? '!' : 'Add'}
                  </button>
                </div>
              )}
              {singleCollError && (
                <p className="form-msg form-msg--err" style={{ margin: '4px 0 0' }}>{singleCollError}</p>
              )}
            </div>
          )}

          <div className="rail-section">
            <div className="rail-section-heading">Actions</div>
            {detail && (detail.summary.entity_kind === 'tweet' || detail.summary.entity_kind === 'tweet_thread' || detail.summary.entity_kind === 'tweet_trace') && (
              <>
                <button
                  className="rail-rearchive-btn"
                  onClick={handleRearchive}
                  disabled={rearchiveState === 'running'}
                >
                  {rearchiveState === 'running' ? 'Re-archiving\u2026' : 'Re-archive'}
                </button>
                {rearchiveState === 'done' && (
                  <p className="form-msg form-msg--ok" style={{ marginTop: '6px' }}>Re-archived successfully.</p>
                )}
                {rearchiveState === 'error' && (
                  <p className="form-msg form-msg--err" style={{ marginTop: '6px' }}>{rearchiveError}</p>
                )}
                {(detail.summary.entity_kind === 'tweet_thread' || detail.summary.entity_kind === 'tweet_trace') && (
                  <>
                    <button
                      className="rail-rearchive-btn"
                      style={{ marginTop: '8px' }}
                      onClick={handleGenerateThreadTitle}
                      disabled={titleGenState === 'running'}
                      title={`Names this thread with a small model via ${PROVIDER_LABEL[summaryProvider] || summaryProvider} (the Summary provider)`}
                    >
                      {titleGenState === 'running' ? 'Generating title\u2026' : 'Generate title'}
                    </button>
                    {titleGenState === 'done' && (
                      <p className="form-msg form-msg--ok" style={{ marginTop: '6px' }}>Title updated.</p>
                    )}
                    {titleGenState === 'error' && (
                      <p className="form-msg form-msg--err" style={{ marginTop: '6px' }}>{titleGenError}</p>
                    )}
                  </>
                )}
              </>
            )}
            <button
              className="rail-rearchive-btn"
              style={{ marginTop: detail && (detail.summary.entity_kind === 'tweet' || detail.summary.entity_kind === 'tweet_thread' || detail.summary.entity_kind === 'tweet_trace') ? '8px' : undefined }}
              data-shortcut="export"
              onClick={() => setExportOpen(true)}
            >
              {'Export\u2026'}
            </button>
          </div>

          <div className="rail-delete-zone">
            <button className="rail-delete-btn" data-shortcut="delete" onClick={handleDeleteEntry}>
              Delete entry
            </button>
          </div>
        </>
      )}
      {exportOpen && !isPublicSession && (
        <Suspense fallback={null}>
          <ExportDialog
            open
            archiveId={archiveId}
            entryUids={(() => {
              if (!isBulk) return detail ? [detail.summary.entry_uid] : []
              const rows = Array.from(document.querySelectorAll('#entries-body [data-entry-uid]')).map(el => el.dataset.entryUid)
              return orderedSelection(rows, selectedUids)
            })()}
            onClose={() => setExportOpen(false)}
          />
        </Suspense>
      )}
    </aside>
  )
}
