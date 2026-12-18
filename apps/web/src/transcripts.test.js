import { describe, expect, test } from 'bun:test'
import {
  formatCueTime,
  parseSubtitles,
  trackDisplayLabel,
  trackMetaDetail,
  transcriptPlainText,
} from './transcripts.js'

describe('parseSubtitles', () => {
  test('parses WebVTT with headers, markup, and hours', () => {
    const vtt = `WEBVTT
Kind: captions
Language: en

NOTE ignore this comment

00:00:01.200 --> 00:00:04.500
<c>Hello &amp; welcome</c> to the demo.

01:02:05.000 --> 01:02:08.500
<v Speaker>Second cue line</v>
with continuation
`
    const cues = parseSubtitles(vtt)
    expect(cues).toEqual([
      {
        id: '0-1.2',
        startSecs: 1.2,
        endSecs: 4.5,
        startLabel: '0:01',
        text: 'Hello & welcome to the demo.',
      },
      {
        id: '1-3725',
        startSecs: 3725,
        endSecs: 3728.5,
        startLabel: '1:02:05',
        text: 'Second cue line with continuation',
      },
    ])
    expect(transcriptPlainText(cues)).toBe(
      'Hello & welcome to the demo.\nSecond cue line with continuation',
    )
  })

  test('parses SRT with comma milliseconds and ASS overrides', () => {
    const srt = `1
00:00:00,500 --> 00:00:02,000
{\\an8}First line

2
00:01:05,000 --> 00:01:07,250
Second line
`
    const cues = parseSubtitles(srt)
    expect(cues).toHaveLength(2)
    expect(cues[0]).toMatchObject({ startSecs: 0.5, startLabel: '0:00', text: 'First line' })
    expect(cues[1]).toMatchObject({ startSecs: 65, startLabel: '1:05', text: 'Second line' })
  })

  test('deduplicates repeated rolling auto-captions', () => {
    const vtt = `WEBVTT

00:00:00.000 --> 00:00:01.000
Hello world

00:00:01.000 --> 00:00:02.000
Hello world

00:00:02.000 --> 00:00:03.000
Next sentence
`
    const cues = parseSubtitles(vtt)
    expect(cues.map(c => c.text)).toEqual(['Hello world', 'Next sentence'])
  })
})

describe('track labels and cue time formatting', () => {
  test('formats cue times and track labels', () => {
    expect(formatCueTime(0)).toBe('0:00')
    expect(formatCueTime(75.9)).toBe('1:15')
    expect(formatCueTime(3661)).toBe('1:01:01')
    expect(
      trackDisplayLabel({ language: 'en', kind: 'transcribed', engine: 'whisper' }),
    ).toBe('EN · Transcribed · Whisper')
    expect(
      trackMetaDetail({ engine: 'whisper', model: 'ggml-base.en.bin', format: 'vtt' }),
    ).toBe('Whisper · ggml-base.en.bin · VTT')
  })
})
