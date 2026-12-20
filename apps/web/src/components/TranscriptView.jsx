import { useEffect, useMemo, useRef, useState } from 'react'
import { fetchArtifactText } from '../api'
import {
  engineDisplayLabel,
  parseSubtitles,
  trackDisplayLabel,
  trackMetaDetail,
  transcriptPlainText,
} from '../transcripts'
import { MatchNav, useRangeHighlight } from './Highlight'

const LANGUAGE_OPTIONS = [
  { value: '', label: 'Auto-detect language' },
  { value: 'en', label: 'English (en)' },
  { value: 'de', label: 'German (de)' },
  { value: 'es', label: 'Spanish (es)' },
  { value: 'fr', label: 'French (fr)' },
  { value: 'it', label: 'Italian (it)' },
  { value: 'pt', label: 'Portuguese (pt)' },
  { value: 'ja', label: 'Japanese (ja)' },
  { value: 'ko', label: 'Korean (ko)' },
  { value: 'zh', label: 'Chinese (zh)' },
]

export default function TranscriptView({
  archiveId,
  entryUid,
  tracks = [],
  transcribable = false,
  attempt = null,
  engines = [],
  selectedEngine = '',
  onEngineChange,
  busy = false,
  errorText = '',
  onTranscribe,
  isPublicSession = false,
  currentTime = null,
  onSeek,
  compact = false,
}) {
  const [selectedIdx, setSelectedIdx] = useState(0)
  const [rawText, setRawText] = useState('')
  const [loadingTrack, setLoadingTrack] = useState(false)
  const [trackError, setTrackError] = useState('')
  const [filter, setFilter] = useState('')
  const [copied, setCopied] = useState(false)
  const [language, setLanguage] = useState('')
  const copyTimerRef = useRef(null)
  const rootRef = useRef(null)
  const filterTerms = useMemo(() => [filter.trim()], [filter])
  // Search terms plus the local filter, painted over the cues. In the rail the
  // cue list scrolls on its own; the rail itself must not jump to the transcript.
  const matches = useRangeHighlight(rootRef, { extraTerms: filterTerms, contained: compact })

  const activeTrack = tracks[selectedIdx] ?? tracks[0] ?? null
  const activeArtifactIdx = activeTrack?.artifact_index

  // Reset selected track and filter when entry changes or track list shrinks.
  useEffect(() => {
    setSelectedIdx(0)
    setFilter('')
    setCopied(false)
  }, [archiveId, entryUid])

  useEffect(() => {
    if (selectedIdx >= tracks.length && tracks.length > 0) {
      setSelectedIdx(0)
    }
  }, [selectedIdx, tracks.length])

  // Fetch the active subtitle artifact text whenever the track changes.
  useEffect(() => {
    if (!archiveId || !entryUid || activeArtifactIdx == null) {
      setRawText('')
      setTrackError('')
      setLoadingTrack(false)
      return
    }
    const controller = new AbortController()
    setLoadingTrack(true)
    setTrackError('')
    const url = `/api/archives/${archiveId}/entries/${entryUid}/artifacts/${activeArtifactIdx}`
    fetchArtifactText(url, { signal: controller.signal })
      .then(text => {
        if (!controller.signal.aborted) {
          setRawText(text)
          setLoadingTrack(false)
        }
      })
      .catch(err => {
        if (!controller.signal.aborted) {
          setRawText('')
          setTrackError(err?.message || 'Failed to load transcript')
          setLoadingTrack(false)
        }
      })
    return () => controller.abort()
  }, [archiveId, entryUid, activeArtifactIdx])

  useEffect(() => () => clearTimeout(copyTimerRef.current), [])

  const cues = useMemo(() => parseSubtitles(rawText), [rawText])
  const filteredCues = useMemo(() => {
    const q = filter.trim().toLowerCase()
    if (!q) return cues
    return cues.filter(c => c.text.toLowerCase().includes(q))
  }, [cues, filter])

  const effectiveEngine = selectedEngine && engines.some(e => e.kind === selectedEngine)
    ? selectedEngine
    : (engines[0]?.kind ?? '')
  const activeEngineInfo = engines.find(e => e.kind === effectiveEngine) ?? null
  const isEnglishOnly = !!activeEngineInfo?.english_only
  const running = attempt?.status === 'pending' || attempt?.status === 'running'

  const artifactUrl = activeArtifactIdx != null
    ? `/api/archives/${archiveId}/entries/${entryUid}/artifacts/${activeArtifactIdx}`
    : null

  async function handleCopy() {
    const text = transcriptPlainText(cues)
    if (!text) return
    try {
      await navigator.clipboard.writeText(text)
      setCopied(true)
      clearTimeout(copyTimerRef.current)
      copyTimerRef.current = setTimeout(() => setCopied(false), 1600)
    } catch { /* clipboard unavailable */ }
  }

  function handleStartTranscribe() {
    if (!effectiveEngine || running || busy) return
    onTranscribe?.({
      engine: effectiveEngine,
      language: isEnglishOnly ? 'en' : language,
    })
  }

  const runningEngineLabel = attempt?.engine_kind
    ? engineDisplayLabel(attempt.engine_kind)
    : (activeEngineInfo?.label || 'local engine')

  return (
    <div
      ref={rootRef}
      className={`transcript-view${compact ? ' transcript-view--compact' : ''}`}
      data-highlight-skip=""
    >
      {tracks.length > 0 && activeTrack && (
        <div className="transcript-header" data-highlight-skip="">
          <div className="transcript-track-bar">
            {tracks.length > 1 ? (
              <select
                className="rail-summary-select transcript-track-select"
                value={selectedIdx}
                onChange={e => setSelectedIdx(Number(e.target.value))}
                aria-label="Subtitle track"
              >
                {tracks.map((t, i) => (
                  <option key={t.artifact_index} value={i}>
                    {trackDisplayLabel(t)}
                  </option>
                ))}
              </select>
            ) : (
              <span className="transcript-track-pill">
                {trackDisplayLabel(activeTrack)}
              </span>
            )}
            <div className="transcript-actions">
              <MatchNav count={matches.count} index={matches.index} onStep={matches.step} />
              <button
                type="button"
                className="transcript-action-btn"
                onClick={handleCopy}
                disabled={cues.length === 0}
                title="Copy plain transcript"
              >
                {copied ? 'Copied ✓' : 'Copy'}
              </button>
              {artifactUrl && (
                <a
                  className="transcript-action-btn"
                  href={artifactUrl}
                  download={`transcript.${activeTrack.format || 'vtt'}`}
                  title={`Download ${activeTrack.format?.toUpperCase() || 'VTT'}`}
                >
                  {(activeTrack.format || 'vtt').toUpperCase()}
                </a>
              )}
            </div>
          </div>
          {trackMetaDetail(activeTrack) && (
            <p className="transcript-meta-line">{trackMetaDetail(activeTrack)}</p>
          )}
        </div>
      )}

      {tracks.length > 0 && cues.length > 8 && (
        <div className="transcript-filter-wrap" data-highlight-skip="">
          <input
            type="search"
            className="transcript-filter"
            value={filter}
            onChange={e => setFilter(e.target.value)}
            placeholder="Filter transcript…"
            aria-label="Filter transcript"
          />
          {filter.trim() && (
            <span className="transcript-filter-count">
              {`${filteredCues.length} / ${cues.length}`}
            </span>
          )}
        </div>
      )}

      {loadingTrack && (
        <p className="transcript-empty">Loading transcript…</p>
      )}
      {trackError && (
        <p className="form-msg form-msg--err transcript-error">{trackError}</p>
      )}
      {!loadingTrack && !trackError && tracks.length > 0 && (
        filteredCues.length > 0 ? (
          <div className="transcript-cues" role="list" aria-label="Transcript cues">
            {filteredCues.map(cue => {
              const isActive = currentTime != null &&
                currentTime >= cue.startSecs &&
                currentTime < Math.max(cue.endSecs, cue.startSecs + 0.5)
              return (
                <div
                  key={cue.id}
                  role="listitem"
                  className={`transcript-cue${isActive ? ' transcript-cue--active' : ''}`}
                >
                  <button
                    type="button"
                    className="transcript-cue__time"
                    onClick={() => onSeek?.(cue.startSecs)}
                    title={`Jump to ${cue.startLabel}`}
                  >
                    {cue.startLabel}
                  </button>
                  <span className="transcript-cue__text">{cue.text}</span>
                </div>
              )
            })}
          </div>
        ) : (
          <p className="transcript-empty">
            {filter.trim() ? 'No matching lines.' : 'This subtitle track contains no text.'}
          </p>
        )
      )}

      {!loadingTrack && tracks.length === 0 && !running && (
        <p className="transcript-empty">
          {transcribable
            ? 'No transcript yet. Transcribe the audio locally to read, copy, and summarize it.'
            : 'No transcript available.'}
        </p>
      )}

      {!isPublicSession && running && (
        <p className="rail-summary-status transcript-status" role="status">
          <span className="rail-summary-spinner" aria-hidden="true" />
          {attempt?.status === 'pending'
            ? `Queued for ${runningEngineLabel}…`
            : `Transcribing with ${runningEngineLabel}…`}
        </p>
      )}

      {!isPublicSession && attempt?.status === 'failed' && attempt.error_text && (
        <p className="form-msg form-msg--err transcript-error">{attempt.error_text}</p>
      )}
      {!isPublicSession && errorText && (
        <p className="form-msg form-msg--err transcript-error">{errorText}</p>
      )}

      {!isPublicSession && transcribable && !running && (
        engines.length > 0 ? (
          <div className="transcript-controls">
            <div className="transcript-controls__row">
              <select
                className="rail-summary-select"
                value={effectiveEngine}
                onChange={e => onEngineChange?.(e.target.value)}
                aria-label="Transcription engine"
              >
                {engines.map(eng => (
                  <option key={eng.kind} value={eng.kind}>
                    {eng.label}{eng.english_only ? ' (English only)' : ''}
                  </option>
                ))}
              </select>
              <select
                className="rail-summary-select"
                value={isEnglishOnly ? 'en' : language}
                disabled={isEnglishOnly}
                onChange={e => setLanguage(e.target.value)}
                aria-label="Spoken language"
              >
                {LANGUAGE_OPTIONS.map(opt => (
                  <option key={opt.value} value={opt.value}>{opt.label}</option>
                ))}
              </select>
            </div>
            <button
              type="button"
              className="rail-rearchive-btn"
              onClick={handleStartTranscribe}
              disabled={busy || !effectiveEngine}
            >
              {busy ? '…' : tracks.length > 0 ? 'Transcribe again' : 'Transcribe'}
            </button>
          </div>
        ) : tracks.length === 0 ? (
          <p className="rail-summary-transcribe-note">
            Local transcription is disabled on this server (set <code>ARCHIVR_TRANSCRIBE_ENGINES</code>).
          </p>
        ) : null
      )}
    </div>
  )
}
