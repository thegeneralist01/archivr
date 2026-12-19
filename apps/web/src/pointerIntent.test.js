import { describe, expect, test } from 'bun:test'
import { LOOKAHEAD_MS, MAX_REACH_PX, clampToRect, predictPoint } from './pointerIntent'

describe('predictPoint', () => {
  test('extrapolates along the current velocity', () => {
    // 1 px/ms straight down.
    const p = predictPoint([{ x: 100, y: 0, t: 0 }, { x: 100, y: 20, t: 20 }, { x: 100, y: 40, t: 40 }])
    expect(p.x).toBeCloseTo(100)
    expect(p.y).toBeCloseTo(40 + LOOKAHEAD_MS)
  })

  test('measures velocity over the trailing window only', () => {
    // Fast leftwards long ago, now slowly upwards at 0.5 px/ms.
    const p = predictPoint([
      { x: 500, y: 100, t: 0 },
      { x: 100, y: 100, t: 10 },
      { x: 100, y: 100, t: 200 },
      { x: 100, y: 80, t: 240 },
    ])
    expect(p.x).toBeCloseTo(100)
    expect(p.y).toBeCloseTo(80 - 0.5 * LOOKAHEAD_MS)
  })

  test('treats a resting or barely moving pointer as having no heading', () => {
    expect(predictPoint([])).toBeNull()
    expect(predictPoint([{ x: 1, y: 1, t: 5 }])).toBeNull()
    expect(predictPoint([{ x: 0, y: 0, t: 0 }, { x: 0, y: 2, t: 50 }])).toBeNull()
  })

  test('caps how far a flick reaches', () => {
    const p = predictPoint([{ x: 0, y: 0, t: 0 }, { x: 0, y: 400, t: 40 }])
    expect(p.y).toBeCloseTo(400 + MAX_REACH_PX)
  })
})

describe('clampToRect', () => {
  test('pulls a point past the list edge onto the edge row', () => {
    const rect = { left: 0, right: 200, top: 50, bottom: 450 }
    expect(clampToRect({ x: 100, y: 900 }, rect)).toEqual({ x: 100, y: 449 })
    expect(clampToRect({ x: -40, y: 10 }, rect)).toEqual({ x: 1, y: 51 })
    expect(clampToRect({ x: 30, y: 60 }, rect)).toEqual({ x: 30, y: 60 })
  })
})
