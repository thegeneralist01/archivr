import { describe, expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import TranscriptView from './TranscriptView.jsx'

describe('TranscriptView', () => {
  const engines = [
    { kind: 'whisper', label: 'Whisper', english_only: false, languages: null },
    { kind: 'phonon2', label: 'Phonon-2', english_only: true, languages: ['en'] },
  ]

  test('renders Transcribe controls for a transcribable video with no tracks', () => {
    const html = renderToStaticMarkup(
      <TranscriptView
        archiveId="personal"
        entryUid="ent_1"
        tracks={[]}
        transcribable
        engines={engines}
        selectedEngine="whisper"
      />,
    )
    expect(html).toContain('No transcript yet')
    expect(html).toContain('Whisper')
    expect(html).toContain('Phonon-2 (English only)')
    expect(html).toContain('>Transcribe</button>')
  })

  test('shows running spinner and hides transcribe form while in progress', () => {
    const html = renderToStaticMarkup(
      <TranscriptView
        archiveId="personal"
        entryUid="ent_1"
        tracks={[]}
        transcribable
        engines={engines}
        attempt={{ status: 'running', engine_kind: 'whisper' }}
      />,
    )
    expect(html).toContain('Transcribing with Whisper')
    expect(html).not.toContain('>Transcribe</button>')
  })

  test('renders track metadata and hides controls for public sessions', () => {
    const tracks = [
      {
        artifact_index: 1,
        relpath: 'raw/sub.vtt',
        language: 'en',
        kind: 'transcribed',
        format: 'vtt',
        engine: 'whisper',
        model: 'ggml-base.en.bin',
      },
    ]
    const html = renderToStaticMarkup(
      <TranscriptView
        archiveId="personal"
        entryUid="ent_1"
        tracks={tracks}
        transcribable={false}
        engines={engines}
        isPublicSession
      />,
    )
    expect(html).toContain('EN · Transcribed · Whisper')
    expect(html).toContain('Whisper · ggml-base.en.bin · VTT')
    expect(html).toContain('href="/api/archives/personal/entries/ent_1/artifacts/1"')
    expect(html).not.toContain('>Transcribe')
  })

  test('surfaces server error message on failed attempt', () => {
    const html = renderToStaticMarkup(
      <TranscriptView
        archiveId="personal"
        entryUid="ent_1"
        tracks={[]}
        transcribable
        engines={engines}
        attempt={{
          status: 'failed',
          engine_kind: 'whisper',
          error_text: 'Local transcription with Whisper failed: audio extraction error.',
        }}
      />,
    )
    expect(html).toContain('Local transcription with Whisper failed: audio extraction error.')
  })
})
