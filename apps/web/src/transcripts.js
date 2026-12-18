// WebVTT / SRT cue parser and formatting helpers for the Transcript UI.

const TAG_RE = /<[^>]*>/g
const ASS_OVERRIDE_RE = /\{\\[^}]*\}/g
const TIMING_LINE_RE =
  /^\s*(?:(\d{1,3}):)?(\d{1,2}):(\d{2})[.,](\d{1,3})\s*-->\s*(?:(\d{1,3}):)?(\d{1,2}):(\d{2})[.,](\d{1,3})/

function parseTimestamp(hours, minutes, seconds, millis) {
  const h = hours ? parseInt(hours, 10) : 0
  const m = parseInt(minutes, 10)
  const s = parseInt(seconds, 10)
  const ms = parseInt(millis.padEnd(3, '0').slice(0, 3), 10)
  return h * 3600 + m * 60 + s + ms / 1000
}

export function formatCueTime(seconds) {
  if (!Number.isFinite(seconds) || seconds < 0) return '0:00'
  const total = Math.floor(seconds)
  const h = Math.floor(total / 3600)
  const m = Math.floor((total % 3600) / 60)
  const s = total % 60
  if (h > 0) {
    return `${h}:${String(m).padStart(2, '0')}:${String(s).padStart(2, '0')}`
  }
  return `${m}:${String(s).padStart(2, '0')}`
}

function cleanCueLine(line) {
  return line
    .replace(TAG_RE, '')
    .replace(ASS_OVERRIDE_RE, '')
    .split(/\s+/)
    .filter(Boolean)
    .join(' ')
    .trim()
}

function decodeBasicEntities(text) {
  return text
    .replace(/&amp;/g, '&')
    .replace(/&lt;/g, '<')
    .replace(/&gt;/g, '>')
    .replace(/&nbsp;/g, ' ')
    .replace(/&#39;/g, "'")
    .replace(/&quot;/g, '"')
}

export function parseSubtitles(raw) {
  if (!raw || typeof raw !== 'string') return []
  const normalized = raw.replace(/^\uFEFF/, '').replace(/\r\n?/g, '\n')
  const blocks = normalized.split('\n\n')
  const cues = []
  const recentLines = []

  for (const rawBlock of blocks) {
    const lines = rawBlock.split('\n')
    const timingIdx = lines.findIndex(line => TIMING_LINE_RE.test(line))
    if (timingIdx === -1) continue

    const m = lines[timingIdx].match(TIMING_LINE_RE)
    if (!m) continue
    const startSecs = parseTimestamp(m[1], m[2], m[3], m[4])
    const endSecs = parseTimestamp(m[5], m[6], m[7], m[8])

    const blockLines = []
    for (const rawLine of lines.slice(timingIdx + 1)) {
      const cleaned = decodeBasicEntities(cleanCueLine(rawLine))
      if (!cleaned) continue
      // Collapse rolling auto-caption lines that repeat or extend the previous line.
      if (recentLines.slice(-2).includes(cleaned)) continue
      if (recentLines.length > 0 && cleaned.startsWith(recentLines[recentLines.length - 1])) {
        recentLines[recentLines.length - 1] = cleaned
        if (cues.length > 0 && cues[cues.length - 1].startSecs === startSecs) {
          cues[cues.length - 1].lines[cues[cues.length - 1].lines.length - 1] = cleaned
          continue
        }
      } else {
        recentLines.push(cleaned)
      }
      blockLines.push(cleaned)
    }

    if (blockLines.length === 0) continue
    const text = blockLines.join(' ')
    // Merge back-to-back rolling updates whose text literally extends the previous cue
    // within a short overlap window.
    const prev = cues[cues.length - 1]
    if (prev && text === prev.text) continue
    cues.push({
      id: `${cues.length}-${startSecs}`,
      startSecs,
      endSecs: Math.max(endSecs, startSecs),
      startLabel: formatCueTime(startSecs),
      text,
      lines: blockLines,
    })
  }

  return cues.map(({ id, startSecs, endSecs, startLabel, text }) => ({
    id,
    startSecs,
    endSecs,
    startLabel,
    text,
  }))
}

export function transcriptPlainText(cues) {
  return cues.map(c => c.text).join('\n')
}

const KIND_LABEL = {
  transcribed: 'Transcribed',
  manual: 'Manual',
  auto: 'Auto',
  unknown: 'Captions',
}

const ENGINE_LABEL = {
  whisper: 'Whisper',
  parakeet: 'NVIDIA Parakeet',
  phonon2: 'Phonon-2',
}

export function engineDisplayLabel(kind) {
  return ENGINE_LABEL[kind] || kind
}

export function trackDisplayLabel(track) {
  const lang = track.language ? track.language.toUpperCase() : 'UND'
  const kind = KIND_LABEL[track.kind] || track.kind || 'Captions'
  const engine = track.engine ? ` · ${engineDisplayLabel(track.engine)}` : ''
  return `${lang} · ${kind}${engine}`
}

export function trackMetaDetail(track) {
  const parts = []
  if (track.engine) parts.push(engineDisplayLabel(track.engine))
  if (track.model) parts.push(track.model)
  if (track.format) parts.push(track.format.toUpperCase())
  return parts.join(' · ')
}
