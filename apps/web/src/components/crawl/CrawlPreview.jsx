import { useEffect, useState } from 'react'
import IframePreview from '../IframePreview.jsx'

// The saved copy of a crawled page, through the same artifact route and
// sandbox as the library preview: HTML runs scripts without same-origin
// access, PDFs render without scripts. Other files open in a new tab.
export default function CrawlPreview({ api, archiveId, entryUid, title, originalUrl }) {
  const [state, setState] = useState({ phase: 'loading' })
  useEffect(() => {
    let cancelled = false
    setState({ phase: 'loading' })
    api.fetchEntryDetail(archiveId, entryUid)
      .then(detail => {
        if (cancelled) return
        const artifacts = detail?.artifacts || []
        const index = artifacts.findIndex(a => a.artifact_role === 'primary_media')
        if (index === -1) { setState({ phase: 'missing' }); return }
        const ext = String(artifacts[index].relpath || '').split('.').pop().toLowerCase()
        setState({ phase: 'ready', index, kind: ext === 'pdf' ? 'pdf' : ext === 'html' || ext === 'htm' ? 'page' : 'file' })
      })
      .catch(() => { if (!cancelled) setState({ phase: 'error' }) })
    return () => { cancelled = true }
  }, [api, archiveId, entryUid])

  if (state.phase === 'ready') {
    const src = `/api/archives/${encodeURIComponent(archiveId)}/entries/${encodeURIComponent(entryUid)}/artifacts/${state.index}`
    if (state.kind !== 'file') return <IframePreview src={src} type={state.kind} title={title} originalUrl={originalUrl} />
    return <div className="pv-empty"><p className="pv-empty-t">Saved file</p><p className="pv-empty-d">This file type has no inline preview.</p><a className="btn" href={src} target="_blank" rel="noopener noreferrer">Open saved file</a></div>
  }
  return <div className="pv-empty" role="status">
    <p className="pv-empty-t">{state.phase === 'loading' ? 'Loading saved copy…' : state.phase === 'error' ? 'Could not load the saved copy' : 'No saved copy yet'}</p>
    {state.phase !== 'loading' && <p className="pv-empty-d">{state.phase === 'error' ? 'Check your connection and select the page again.' : 'The page is saved, but its preview is not ready yet.'}</p>}
  </div>
}
