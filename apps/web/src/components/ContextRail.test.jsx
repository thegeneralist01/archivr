import { describe, expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import ContextRail from './ContextRail.jsx'

function makeVideoDetail(overrides = {}) {
  return {
    summary: {
      entry_uid: 'ent_vid',
      title: 'Clip',
      archived_at: '2026-12-18T12:00:00Z',
      source_kind: 'file',
      entity_kind: 'video',
      visibility: 0,
      original_url: null,
    },
    note: null,
    structured_root_relpath: 'entries/ent_vid',
    source_metadata_json: '{}',
    display_metadata_json: null,
    artifacts: [
      {
        artifact_role: 'primary_media',
        storage_area: 'raw',
        relpath: 'raw/clip.mp4',
        byte_size: 1024,
      },
    ],
    subtitle_tracks: [],
    latest_transcription: null,
    transcription_attempt: null,
    transcribable: true,
    latest_summary: null,
    summary_attempt: null,
    ...overrides,
  }
}

describe('ContextRail transcript integration', () => {
  test('renders Transcript section for transcribable non-YouTube video entry', () => {
    const detail = makeVideoDetail()
    const html = renderToStaticMarkup(
      <ContextRail
        archiveId="personal"
        selectedEntry={detail.summary}
        selectedUids={new Set(['ent_vid'])}
        selectedEntries={[detail.summary]}
        detail={detail}
        tagNodes={[]}
        onOpenPreview={() => {}}
        isPublicSession={false}
      />,
    )
    expect(html).toContain('Transcript')
    expect(html).toContain('No transcript yet')
    expect(html).toContain('Preview')
    const summaryIdx = html.indexOf('rail-summary')
    const transcriptIdx = html.indexOf('rail-transcript')
    expect(summaryIdx).toBeGreaterThan(-1)
    expect(transcriptIdx).toBeGreaterThan(summaryIdx)
  })

  test('renders read-only Transcript tracks for public session without controls', () => {
    const detail = makeVideoDetail({
      transcribable: false,
      subtitle_tracks: [
        {
          artifact_index: 1,
          relpath: 'raw/sub.vtt',
          language: 'en',
          kind: 'transcribed',
          format: 'vtt',
          engine: 'whisper',
          model: 'ggml-base.en.bin',
        },
      ],
    })
    const html = renderToStaticMarkup(
      <ContextRail
        archiveId="personal"
        selectedEntry={detail.summary}
        selectedUids={new Set(['ent_vid'])}
        selectedEntries={[detail.summary]}
        detail={detail}
        tagNodes={[]}
        isPublicSession
      />,
    )
    expect(html).toContain('Transcript')
    expect(html).toContain('EN · Transcribed · Whisper')
    expect(html).not.toContain('>Transcribe')
  })

  test('hides Transcript section for non-transcribable entry without tracks', () => {
    const detail = makeVideoDetail({
      summary: {
        entry_uid: 'ent_txt',
        title: 'Note',
        archived_at: '2026-12-18T12:00:00Z',
        source_kind: 'paste',
        entity_kind: 'note',
        visibility: 0,
        original_url: null,
      },
      artifacts: [
        {
          artifact_role: 'primary_media',
          storage_area: 'raw',
          relpath: 'raw/note.txt',
          byte_size: 42,
        },
      ],
      transcribable: false,
    })
    const html = renderToStaticMarkup(
      <ContextRail
        archiveId="personal"
        selectedEntry={detail.summary}
        selectedUids={new Set(['ent_txt'])}
        selectedEntries={[detail.summary]}
        detail={detail}
        tagNodes={[]}
        isPublicSession={false}
      />,
    )
    expect(html).not.toContain('rail-transcript')
  })
})
