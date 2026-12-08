import { describe, expect, it } from 'vitest'
import { ConflictStore, conflictRefetch, conflictReloaded } from './conflictStore'
import { Clock, Freshness } from './freshness'

describe('Freshness', () => {
  it('取得の開始より後に出来事が来たら、その応答は当てない', () => {
    const clock = new Clock()
    const progress = new Freshness(clock)
    const start = clock.next() // getDisc を始めた
    progress.bump('d1') // 新しい progress の出来事
    expect(progress.accept('d1', start)).toBe(false)
  })
  it('出来事の後に始めた取得は当てる。重なった取得は新しい方だけ', () => {
    const clock = new Clock()
    const progress = new Freshness(clock)
    progress.bump('d1')
    const older = clock.next()
    const newer = clock.next()
    expect(progress.accept('d1', newer)).toBe(true)
    expect(progress.accept('d1', older)).toBe(false)
  })
  it('進捗と一覧の行は別々: progress の出来事は一覧の行の応答を妨げない', () => {
    const clock = new Clock()
    const rows = new Freshness(clock)
    const progress = new Freshness(clock)
    const start = clock.next()
    progress.bump('d1')
    expect(rows.accept('d1', start)).toBe(true)
    expect(progress.accept('d1', start)).toBe(false)
  })
  it('鍵ごとに独立', () => {
    const clock = new Clock()
    const f = new Freshness(clock)
    const start = clock.next()
    f.bump('d2')
    expect(f.accept('d1', start)).toBe(true)
    expect(f.newerThan('d2', start)).toBe(true)
  })
})

describe('ConflictStore', () => {
  it('後から購読した画面にも控えが届き、購読中なら知らされる', () => {
    const store = new ConflictStore<string>()
    store.add('A', '閉じた画面の編集')
    // 開き直した画面が購読を始める前に積まれた分も読める
    expect(store.get('A').map((k) => k.value)).toEqual(['閉じた画面の編集'])
    let calls = 0
    const off = store.subscribe('A', () => calls++)
    store.add('A', '後から弾かれた編集')
    expect(calls).toBe(1)
    off()
    store.add('A', '解除後')
    expect(calls).toBe(1)
  })
  it('2 つの控えを上書きせずに残し、1 つずつ外せる', () => {
    const store = new ConflictStore<string>()
    const k1 = store.add('A', '旧画面')
    const k2 = store.add('A', '新画面')
    expect(store.get('A').map((k) => k.value)).toEqual(['旧画面', '新画面'])
    store.remove('A', k1)
    expect(store.get('A').map((k) => k.key)).toEqual([k2])
    store.remove('A', k2)
    expect(store.get('A')).toHaveLength(0)
  })
  it('変わらない間は同じ配列を返し、ほかの盤の変化は知らせない', () => {
    const store = new ConflictStore<string>()
    store.add('A', 'x')
    const snap = store.get('A')
    expect(store.get('A')).toBe(snap)
    expect(store.get('B')).toBe(store.get('B'))
    let calls = 0
    store.subscribe('A', () => calls++)
    store.add('B', 'y')
    expect(calls).toBe(0)
    expect(store.get('A')).toBe(snap)
  })
})

describe('conflictRefetch / conflictReloaded', () => {
  it('開く前に積まれた控え（読み込んだ rev が控え以下）は取り直す', () => {
    expect(conflictRefetch([5], 5, false)).toBe('fetch')
    expect(conflictRefetch([5], 3, false)).toBe('fetch')
    expect(conflictReloaded(5, 5)).toBe(false)
  })
  it('控えより新しい下書きを読み込んだら取り直さず、当て直す / 捨てるを出す', () => {
    expect(conflictRefetch([5], 6, false)).toBe('none')
    expect(conflictReloaded(5, 6)).toBe(true)
  })
  it('待っていて取得中でなければ取りに行き、取得中なら待つ', () => {
    expect(conflictRefetch([5], 5, true)).toBe('wait')
    expect(conflictRefetch([5], 5, false)).toBe('fetch')
  })
  it('控えが複数なら、どれか 1 つでも読み込めていなければ取り直す。控えが無ければ何もしない', () => {
    expect(conflictRefetch([3, 7], 6, false)).toBe('fetch')
    expect(conflictRefetch([], 1, false)).toBe('none')
  })
})
