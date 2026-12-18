import { useEffect, useLayoutEffect, useRef, useState } from 'react'
import {
  fetchEntryTranscription,
  fetchTranscriptionEngines,
  requestEntryTranscription,
} from './api'

export const TRANSCRIBE_ENGINE_STORAGE_KEY = 'archivr:summary:transcribe-engine'
const TRANSCRIPTION_POLL_MS = 1500

export function useEntryTranscription({
  archiveId,
  entryUid,
  detail,
  isPublicSession = false,
  onDetailRefresh,
}) {
  const [engines, setEngines] = useState([])
  const [selectedEngine, setSelectedEngine] = useState(() => {
    try {
      return sessionStorage.getItem(TRANSCRIBE_ENGINE_STORAGE_KEY) || ''
    } catch {
      return ''
    }
  })
  const detailMatches = entryUid != null && detail?.summary?.entry_uid === entryUid
  const [attempt, setAttempt] = useState(() => (detailMatches ? detail.transcription_attempt ?? null : null))
  const [latestTranscription, setLatestTranscription] = useState(() => (detailMatches ? detail.latest_transcription ?? null : null))
  const [tracks, setTracks] = useState(() => (detailMatches && Array.isArray(detail.subtitle_tracks) ? detail.subtitle_tracks : []))
  const [busy, setBusy] = useState(false)
  const [errorText, setErrorText] = useState('')

  const pollRef = useRef(null)
  const pollAbortRef = useRef(null)
  const startAbortRef = useRef(null)
  const selectionRef = useRef(null)

  const selectionKey = archiveId && entryUid ? `${archiveId}:${entryUid}` : null
  selectionRef.current = selectionKey

  useEffect(() => {
    if (isPublicSession) {
      setEngines([])
      return
    }
    const controller = new AbortController()
    fetchTranscriptionEngines({ signal: controller.signal })
      .then(list => {
        if (controller.signal.aborted) return
        const items = Array.isArray(list) ? list : []
        setEngines(items)
        setSelectedEngine(current => {
          if (!current || items.some(t => t.kind === current)) return current
          try { sessionStorage.removeItem(TRANSCRIBE_ENGINE_STORAGE_KEY) } catch { /* private mode */ }
          return ''
        })
      })
      .catch(() => {
        if (!controller.signal.aborted) setEngines([])
      })
    return () => controller.abort()
  }, [isPublicSession])

  useLayoutEffect(() => {
    clearInterval(pollRef.current)
    pollRef.current = null
    pollAbortRef.current?.abort()
    pollAbortRef.current = null
    startAbortRef.current?.abort()
    startAbortRef.current = null
    setAttempt(detailMatches ? detail.transcription_attempt ?? null : null)
    setLatestTranscription(detailMatches ? detail.latest_transcription ?? null : null)
    setTracks(detailMatches && Array.isArray(detail.subtitle_tracks) ? detail.subtitle_tracks : [])
    setBusy(false)
    setErrorText('')
  }, [
    archiveId,
    entryUid,
    detailMatches,
    detail?.transcription_attempt,
    detail?.latest_transcription,
    detail?.subtitle_tracks,
  ])

  const attemptStatus = attempt?.status
  useEffect(() => {
    clearInterval(pollRef.current)
    pollRef.current = null
    if (attemptStatus !== 'pending' && attemptStatus !== 'running') return
    if (!archiveId || !entryUid || isPublicSession) return
    const key = `${archiveId}:${entryUid}`
    if (selectionRef.current !== key) return

    const controller = new AbortController()
    pollAbortRef.current = controller
    const poll = async () => {
      try {
        const res = await fetchEntryTranscription(archiveId, entryUid, { signal: controller.signal })
        if (controller.signal.aborted || selectionRef.current !== key) return
        setAttempt(res.attempt ?? null)
        setLatestTranscription(res.transcription ?? null)
        if (Array.isArray(res.tracks)) setTracks(res.tracks)
        const st = res.attempt?.status
        if (st !== 'pending' && st !== 'running') {
          clearInterval(intervalId)
          if (pollRef.current === intervalId) pollRef.current = null
          setBusy(false)
          if (selectionRef.current === key) onDetailRefresh?.()
        }
      } catch {
        // Transient poll error; next tick retries.
      }
    }
    const intervalId = setInterval(poll, TRANSCRIPTION_POLL_MS)
    pollRef.current = intervalId
    return () => {
      clearInterval(intervalId)
      if (pollRef.current === intervalId) pollRef.current = null
      controller.abort()
      if (pollAbortRef.current === controller) pollAbortRef.current = null
    }
  }, [attemptStatus, archiveId, entryUid, isPublicSession, onDetailRefresh])

  useEffect(() => () => {
    clearInterval(pollRef.current)
    pollAbortRef.current?.abort()
    startAbortRef.current?.abort()
  }, [])

  function handleEngineChange(value) {
    setSelectedEngine(value)
    try { sessionStorage.setItem(TRANSCRIBE_ENGINE_STORAGE_KEY, value) } catch { /* private mode */ }
  }

  async function handleTranscribe({ engine, language } = {}) {
    if (!archiveId || !entryUid || busy) return
    const chosen = engine || selectedEngine || engines[0]?.kind
    if (!chosen) return
    const key = `${archiveId}:${entryUid}`
    if (selectionRef.current !== key) return
    const controller = new AbortController()
    startAbortRef.current?.abort()
    startAbortRef.current = controller
    setBusy(true)
    setErrorText('')
    try {
      const res = await requestEntryTranscription(archiveId, entryUid, {
        engine: chosen,
        language,
        signal: controller.signal,
      })
      if (controller.signal.aborted || selectionRef.current !== key) return
      setAttempt({ ...(res ?? {}), status: res?.status || 'pending' })
    } catch (e) {
      if (controller.signal.aborted || selectionRef.current !== key) return
      setErrorText(e?.message || 'Transcription request failed')
      setBusy(false)
    } finally {
      if (startAbortRef.current === controller) startAbortRef.current = null
    }
  }

  return {
    engines,
    selectedEngine,
    setSelectedEngine: handleEngineChange,
    tracks,
    attempt,
    latestTranscription,
    transcribable: detailMatches ? !!detail?.transcribable : false,
    busy,
    errorText,
    startTranscription: handleTranscribe,
  }
}
