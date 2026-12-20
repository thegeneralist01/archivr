import { useEffect, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import VideoPreview from './VideoPreview';
import IframePreview from './IframePreview';
import ImagePreview from './ImagePreview';
import TweetPreview from './TweetPreview';
import TextPreview from './TextPreview';
import SitePreview from './SitePreview';
import TranscriptView from './TranscriptView';
import StorageOfflineNotice, { useMediaStorageError } from './StorageOfflineNotice';
import { MatchNav, useRangeHighlight } from './Highlight';
import { trackDisplayLabel } from '../transcripts';
import { useEntryTranscription } from '../useEntryTranscription';

const VIDEO_EXTS = new Set(['mp4', 'webm', 'mov', 'mkv', 'avi', 'm4v', 'ogv']);
const AUDIO_EXTS = new Set(['mp3', 'ogg', 'm4a', 'opus', 'wav', 'flac', 'aac']);
const IMAGE_EXTS = new Set(['jpg', 'jpeg', 'png', 'gif', 'webp', 'avif', 'svg', 'bmp']);
const TEXT_EXTS  = new Set(['md', 'markdown', 'txt']);
const CONTENT_TYPES = {
  mp4: 'video/mp4', webm: 'video/webm', mov: 'video/quicktime',
  mkv: 'video/x-matroska', avi: 'video/x-msvideo', m4v: 'video/mp4', ogv: 'video/ogg',
};

// The inline player swaps itself for a notice when the file is on an
// unreachable storage backend.
function InlineAudio({ audioRef, src, onTimeUpdate }) {
  const storage = useMediaStorageError(src);
  if (storage.error) return <StorageOfflineNotice error={storage.error} onRetry={storage.retry} />;
  return (
    <audio
      key={storage.attempt}
      ref={audioRef}
      src={src}
      controls
      onTimeUpdate={onTimeUpdate}
      onError={storage.check}
      style={{ marginTop: '8px', width: '100%', maxWidth: '400px' }}
    />
  );
}

// Search matches in the rendered preview (tweets, text) are painted here; the
// MatchNav goes into the caller's header (`matchNavSlot`). Archived pages and
// transcripts mark themselves data-highlight-skip and handle their own matches.
export default function PreviewPanel({ matchNavSlot = null, ...props }) {
  const scopeRef = useRef(null);
  const matches = useRangeHighlight(scopeRef);
  return (
    <div ref={scopeRef} className="preview-highlight-scope">
      <PreviewContent {...props} />
      {matchNavSlot && createPortal(
        <MatchNav count={matches.count} index={matches.index} onStep={matches.step} />,
        matchNavSlot,
      )}
    </div>
  );
}

function PreviewContent({
  archiveId,
  entry,
  detail,
  fullPage,
  onXArticle,
  onDetailRefresh,
  initialSeek = null,
  isPublicSession = false,
}) {
  const [currentTime, setCurrentTime] = useState(null);
  const [seekTarget, setSeekTarget] = useState(initialSeek);
  const [transcriptOpen, setTranscriptOpen] = useState(null);
  const audioRef = useRef(null);

  const activeEntryUid = entry?.entry_uid ?? null;
  const transcription = useEntryTranscription({
    archiveId,
    entryUid: activeEntryUid,
    detail,
    isPublicSession,
    onDetailRefresh,
  });

  useEffect(() => {
    setCurrentTime(null);
    setTranscriptOpen(null);
  }, [archiveId, activeEntryUid]);

  useEffect(() => {
    if (initialSeek && Number.isFinite(initialSeek.time)) {
      setSeekTarget(initialSeek);
    }
  }, [initialSeek]);

  useEffect(() => {
    const el = audioRef.current;
    if (!el || !seekTarget || !Number.isFinite(seekTarget.time)) return;
    const applySeek = () => {
      el.currentTime = seekTarget.time;
      el.play?.().catch?.(() => {});
    };
    if (el.readyState >= 1) {
      applySeek();
      return;
    }
    el.addEventListener('loadedmetadata', applySeek, { once: true });
    return () => el.removeEventListener('loadedmetadata', applySeek);
  }, [seekTarget]);

  if (!entry) {
    return (
      <div className="preview-panel preview-panel--empty">
        <span style={{ color: 'var(--muted)', fontFamily: 'var(--sans)', fontSize: '0.9rem' }}>
          Select an entry to preview
        </span>
      </div>
    );
  }

  if (!detail) {
    return (
      <div className="preview-panel preview-panel--loading">
        <span style={{ color: 'var(--muted)', fontFamily: 'var(--sans)', fontSize: '0.9rem' }}>
          Loading…
        </span>
      </div>
    );
  }

  const { summary, artifacts } = detail;
  const entryUid = summary.entry_uid;
  const entityKind = summary.entity_kind;

  // 1. Tweet / tweet thread / tweet trace
  if (entityKind === 'tweet' || entityKind === 'tweet_thread' || entityKind === 'tweet_trace') {
    let traceInfo = null;
    if (entityKind === 'tweet_trace' && detail.source_metadata_json) {
      try {
        const parsed = typeof detail.source_metadata_json === 'string'
          ? JSON.parse(detail.source_metadata_json)
          : detail.source_metadata_json;
        if (parsed?.trace && typeof parsed.trace === 'object') {
          traceInfo = parsed.trace;
        }
      } catch {}
    }
    const tweetPreview = (
      <TweetPreview
        archiveId={archiveId}
        entryUid={entryUid}
        artifacts={artifacts}
        entityKind={entityKind}
        originalUrl={summary.original_url}
        traceInfo={traceInfo}
        fullPage={fullPage}
        onXArticle={onXArticle}
      />
    );
    // In fullPage mode the parent (PreviewPage) is the scroll container;
    // skip preview-tweet-wrap to avoid nested overflow/scroll.
    if (fullPage) return tweetPreview;
    return <div className="preview-tweet-wrap">{tweetPreview}</div>;
  }

  if (entityKind === 'site') {
    return <div className="preview-panel" style={{ flex: 1, minHeight: 0 }}><SitePreview key={`${archiveId}:${entryUid}`} archiveId={archiveId} entryUid={entryUid} /></div>;
  }

  // 2. Find primary_media artifact
  const primaryMediaIndex = artifacts.findIndex(a => a.artifact_role === 'primary_media');
  if (primaryMediaIndex === -1) {
    return (
      <div className="preview-panel preview-panel--no-preview">
        <span style={{ color: 'var(--muted)', fontFamily: 'var(--sans)', fontSize: '0.9rem' }}>
          No preview available
        </span>
        {artifacts.length > 0 && (
          <ul
            style={{
              marginTop: '12px',
              paddingLeft: '20px',
              fontSize: '0.8rem',
              color: 'var(--muted-2)',
              fontFamily: 'var(--sans)',
            }}
          >
            {artifacts.map((a, i) => (
              <li key={i}>{a.artifact_role}: {a.relpath}</li>
            ))}
          </ul>
        )}
      </div>
    );
  }

  const primaryArtifact = artifacts[primaryMediaIndex];
  const primaryMediaUrl = `/api/archives/${archiveId}/entries/${entryUid}/artifacts/${primaryMediaIndex}`;
  const ext = primaryArtifact.relpath.split('.').pop().toLowerCase();

  const showTranscriptDrawer =
    transcription.tracks.length > 0 ||
    (!isPublicSession && (transcription.transcribable || transcription.attempt || transcription.latestTranscription));
  const defaultOpen =
    transcription.tracks.length > 0 ||
    transcription.attempt?.status === 'pending' ||
    transcription.attempt?.status === 'running' ||
    transcription.attempt?.status === 'failed';
  const drawerOpen = showTranscriptDrawer && (transcriptOpen ?? defaultOpen);

  const vttTracks = transcription.tracks
    .filter(t => t.format === 'vtt')
    .map(t => ({
      src: `/api/archives/${archiveId}/entries/${entryUid}/artifacts/${t.artifact_index}`,
      language: t.language,
      label: trackDisplayLabel(t),
    }));

  const handleSeek = (seconds) => {
    setSeekTarget({ time: seconds, seq: Date.now() });
  };

  // 3. Video
  if (VIDEO_EXTS.has(ext)) {
    return (
      <div className={`preview-panel${showTranscriptDrawer ? ' preview-panel--media' : ''}`}>
        <div className="preview-media-shell">
          <div className="preview-media-stage">
            <VideoPreview
              src={primaryMediaUrl}
              contentType={CONTENT_TYPES[ext] || 'video/mp4'}
              tracks={vttTracks}
              seekTarget={seekTarget}
              onTimeUpdate={setCurrentTime}
            />
            {showTranscriptDrawer && (
              <div className="preview-media-bar">
                <span className="preview-media-bar__meta">
                  {transcription.tracks.length > 0
                    ? `${transcription.tracks.length} transcript track${transcription.tracks.length === 1 ? '' : 's'}`
                    : 'No transcript yet'}
                </span>
                <button
                  type="button"
                  className="preview-transcript-toggle"
                  onClick={() => setTranscriptOpen(!drawerOpen)}
                >
                  {drawerOpen ? 'Hide transcript' : 'Transcript'}
                </button>
              </div>
            )}
          </div>
          {drawerOpen && (
            <aside className="preview-transcript-pane" aria-label="Transcript">
              <div className="preview-transcript-pane__title">Transcript</div>
              <TranscriptView
                archiveId={archiveId}
                entryUid={entryUid}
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
                currentTime={currentTime}
                onSeek={handleSeek}
              />
            </aside>
          )}
        </div>
      </div>
    );
  }

  // 4. Audio — inline player (AudioBar handles persistent playback via rail Play button)
  if (AUDIO_EXTS.has(ext)) {
    return (
      <div className={`preview-panel${showTranscriptDrawer ? ' preview-panel--media' : ''}`}>
        <div className="preview-media-shell">
          <div className="preview-panel--audio preview-media-stage" style={{ display: 'flex', flexDirection: 'column', alignItems: 'center', justifyContent: 'center', gap: '12px', padding: '24px', fontFamily: 'var(--sans)' }}>
            <span style={{ fontSize: '2rem' }}>🎵</span>
            <span style={{ color: 'var(--ink)', fontSize: '0.95rem', fontWeight: 600 }}>
              {summary.title || entryUid}
            </span>
            <InlineAudio
              audioRef={audioRef}
              src={primaryMediaUrl}
              onTimeUpdate={e => setCurrentTime(e.currentTarget.currentTime)}
            />
            {showTranscriptDrawer && (
              <button
                type="button"
                className="preview-transcript-toggle"
                onClick={() => setTranscriptOpen(!drawerOpen)}
              >
                {drawerOpen ? 'Hide transcript' : 'Transcript'}
              </button>
            )}
          </div>
          {drawerOpen && (
            <aside className="preview-transcript-pane" aria-label="Transcript">
              <div className="preview-transcript-pane__title">Transcript</div>
              <TranscriptView
                archiveId={archiveId}
                entryUid={entryUid}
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
                currentTime={currentTime}
                onSeek={handleSeek}
              />
            </aside>
          )}
        </div>
      </div>
    );
  }

  // 5. PDF
  if (ext === 'pdf') {
    return (
      <div className="preview-panel" style={{ flex: 1, minHeight: 0 }}>
        <IframePreview src={primaryMediaUrl} type="pdf"
          title={summary.title} originalUrl={summary.original_url} />
      </div>
    );
  }

  // 6. HTML page
  if (ext === 'html' || ext === 'htm') {
    return (
      <div className="preview-panel" style={{ flex: 1, minHeight: 0 }}>
        <IframePreview src={primaryMediaUrl} type="page"
          title={summary.title} originalUrl={summary.original_url} />
      </div>
    );
  }

  // 6b. Plain text / Markdown
  if (TEXT_EXTS.has(ext)) {
    return (
      <div className="preview-panel" style={{ flex: 1, minHeight: 0, overflow: 'auto' }}>
        <TextPreview
          src={primaryMediaUrl}
          mime={primaryArtifact.mime_type}
          title={summary.title}
        />
      </div>
    );
  }

    // 7. Image
  if (IMAGE_EXTS.has(ext)) {
    return (
      <div className="preview-panel" style={{ height: '100%' }}>
        <ImagePreview src={primaryMediaUrl} alt={summary.title || 'Image'} />
      </div>
    );
  }

  // 8. Fallback
  return (
    <div className="preview-panel preview-panel--no-preview">
      <span style={{ color: 'var(--muted)', fontFamily: 'var(--sans)', fontSize: '0.9rem' }}>
        No preview available
      </span>
      <ul
        style={{
          marginTop: '12px',
          paddingLeft: '20px',
          fontSize: '0.8rem',
          color: 'var(--muted-2)',
          fontFamily: 'var(--sans)',
        }}
      >
        {artifacts.map((a, i) => (
          <li key={i}>{a.artifact_role}: {a.relpath}</li>
        ))}
      </ul>
    </div>
  );
}
