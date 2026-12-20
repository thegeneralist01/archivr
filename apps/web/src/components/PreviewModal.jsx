import { useEffect, useState } from 'react'
import PreviewPanel from './PreviewPanel'
import { useHighlightTerms } from './Highlight'
import { termsQuery } from '../highlight'

export default function PreviewModal({
  archiveId,
  entry,
  detail,
  onClose,
  onDetailRefresh,
  initialSeek = null,
  isPublicSession = false,
}) {
  const q = termsQuery(useHighlightTerms())
  const [matchNavSlot, setMatchNavSlot] = useState(null)
  const entityKind = detail?.summary?.entity_kind
  // A focused post uses Escape to return to the conversation first.
  useEffect(() => {
    const handler = (e) => {
      if (e.key !== 'Escape') return
      if ((entityKind === 'tweet_thread' || entityKind === 'tweet_trace') && /^#tweet-\d+$/.test(window.location.hash)
        && !document.querySelector('.tw-media-lightbox')) {
        e.preventDefault()
        window.history.replaceState(window.history.state, '', window.location.pathname + window.location.search)
        window.dispatchEvent(new Event('hashchange'))
        return
      }
      onClose()
    }
    window.addEventListener('keydown', handler)
    return () => window.removeEventListener('keydown', handler)
  }, [entityKind, onClose])

  return (
    <div className="preview-modal-backdrop" onClick={onClose}>
      <div
        className={`preview-modal${
          entityKind === 'tweet' || entityKind === 'tweet_thread' || entityKind === 'tweet_trace' ? '' : ' preview-modal--full'
        }${entityKind === 'tweet_thread' || entityKind === 'tweet_trace' ? ' preview-modal--thread' : ''}`}
        role="dialog"
        aria-modal="true"
        aria-label={entry?.title || 'Preview'}
        data-kbd-scope="preview"
        onClick={e => e.stopPropagation()}
      >
        <div className="preview-modal-header">
          <span className="preview-modal-title">{entry?.title || entry?.entry_uid || 'Preview'}</span>
          <span className="preview-modal-matches" ref={setMatchNavSlot} />
          <a
            className="preview-modal-newtab"
            href={`/preview/${archiveId}/${entry?.entry_uid}${q ? `?q=${encodeURIComponent(q)}` : ''}`}
            target="_blank"
            rel="noopener noreferrer"
            title="Open in new tab"
          >↗</a>
          <button className="preview-modal-close" onClick={onClose} aria-label="Close preview">×</button>
        </div>
        <div className="preview-modal-body">
          <PreviewPanel
            archiveId={archiveId}
            entry={entry}
            detail={detail}
            onDetailRefresh={onDetailRefresh}
            initialSeek={initialSeek}
            isPublicSession={isPublicSession}
            matchNavSlot={matchNavSlot}
          />
        </div>
      </div>
    </div>
  )
}
