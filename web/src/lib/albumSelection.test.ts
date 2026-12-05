import { describe, expect, it } from 'vitest'
import {
  type AlbumSel,
  clickAlbum,
  clickNode,
  EMPTY_ALBUM_SEL,
  gridFilter,
  gridKeyAction,
  liveAlbumSel,
  nodeState,
  pruneAlbumSel,
  scopeForAlbums,
  scopeForAll,
  scopeForPlaylist,
  selectAllAlbums,
  tableFilter,
} from './albumSelection'

const sel = (ids: number[], anchor: number | null = null): AlbumSel => ({ ids: new Set(ids), anchor })
const ids = (s: AlbumSel) => [...s.ids].sort((a, b) => a - b)
const plain = { shift: false, ctrl: false }
const ctrl = { shift: false, ctrl: true }
const shift = { shift: true, ctrl: false }

describe('clickAlbum', () => {
  it('素のクリックはそれだけを選ぶ', () => {
    const r = clickAlbum(sel([1, 2], 1), 3, plain, [1, 2, 3])
    expect(ids(r)).toEqual([3])
    expect(r.anchor).toBe(3)
  })
  it('ctrl は足す・外す', () => {
    const a = clickAlbum(sel([1], 1), 2, ctrl, [1, 2])
    expect(ids(a)).toEqual([1, 2])
    expect(a.anchor).toBe(2)
    const b = clickAlbum(sel([1, 2], 1), 2, ctrl, [1, 2])
    expect(ids(b)).toEqual([1])
    expect(b.anchor).toBe(2)
  })
  it('shift は anchor から範囲で足す', () => {
    const r = clickAlbum(sel([1], 1), 3, shift, [1, 2, 3, 4])
    expect(ids(r)).toEqual([1, 2, 3])
    expect(r.anchor).toBe(1)
  })
  it('anchor が表示中に無ければ素のクリック', () => {
    const r = clickAlbum(sel([1], 1), 3, shift, [2, 3])
    expect(ids(r)).toEqual([3])
    expect(r.anchor).toBe(3)
  })
  it('anchor が無ければ素のクリック', () => {
    const r = clickAlbum(sel([1], null), 3, shift, [1, 2, 3])
    expect(ids(r)).toEqual([3])
    expect(r.anchor).toBe(3)
  })
})

describe('selectAllAlbums', () => {
  it('表示中をすべて選ぶ', () => {
    const r = selectAllAlbums([5, 6])
    expect(ids(r)).toEqual([5, 6])
    expect(r.anchor).toBeNull()
  })
})

describe('clickNode', () => {
  it('ctrl なしは置き換え', () => {
    const r = clickNode(sel([9], 9), [1, 2], false)
    expect(ids(r)).toEqual([1, 2])
    expect(r.anchor).toBeNull()
  })
  it('ctrl で未選択を含むなら足す', () => {
    expect(ids(clickNode(sel([1, 9]), [1, 2], true))).toEqual([1, 2, 9])
  })
  it('ctrl で全部選択済みなら外す', () => {
    expect(ids(clickNode(sel([1, 2, 9]), [1, 2], true))).toEqual([9])
  })
})

describe('nodeState', () => {
  it('配下の選び具合', () => {
    const s = sel([1])
    expect(nodeState(s, [1, 2])).toBe('some')
    expect(nodeState(s, [1])).toBe('all')
    expect(nodeState(s, [3])).toBe('none')
    expect(nodeState(s, [])).toBe('none')
  })
})

describe('pruneAlbumSel', () => {
  it('消えた album を落とし、anchor も消えたら null', () => {
    const r = pruneAlbumSel(sel([1, 2], 2), new Set([1]))
    expect(ids(r)).toEqual([1])
    expect(r.anchor).toBeNull()
  })
  it('変化が無ければ同じ参照', () => {
    const s = sel([1, 2], 2)
    expect(pruneAlbumSel(s, new Set([1, 2, 3]))).toBe(s)
  })
})

describe('tableFilter', () => {
  it('選択が空なら album_ids を付けない', () => {
    expect(tableFilter({ flags: ['no_rg'] }, EMPTY_ALBUM_SEL, '')).toEqual({ flags: ['no_rg'] })
  })
  it('選択ありは昇順の album_ids と検索語', () => {
    expect(tableFilter({}, sel([3, 1]), 'ab')).toEqual({ album_ids: [1, 3], q: 'ab' })
  })
})

describe('gridFilter', () => {
  it('プレイリストは含めない', () => {
    expect(gridFilter({ playlist_id: 4, flags: ['no_rg'], device_pending: 2 }, 'x')).toEqual({
      flags: ['no_rg'],
      device_pending: 2,
      q: 'x',
    })
  })
  it('空なら空', () => {
    expect(gridFilter({}, '')).toEqual({})
  })
})

describe('scope の遷移', () => {
  it('アルバムを選ぶとプレイリストが外れる', () => {
    expect(scopeForAlbums({ playlist_id: 4, flags: ['no_rg'] }, sel([1]))).toEqual({ flags: ['no_rg'] })
  })
  it('選択が空なら scope はそのまま', () => {
    const s = { playlist_id: 4 }
    expect(scopeForAlbums(s, EMPTY_ALBUM_SEL)).toBe(s)
  })
  it('プレイリストを開くとフラグは残る', () => {
    expect(scopeForPlaylist({ flags: ['no_rg'] }, 7)).toEqual({ flags: ['no_rg'], playlist_id: 7 })
  })
  it('All Music はプレイリストだけ外す', () => {
    expect(scopeForAll({ playlist_id: 4, device_pending: 2 })).toEqual({ device_pending: 2 })
  })
})

describe('liveAlbumSel', () => {
  it('一覧の初回取得前（null）は落とさない', () => {
    const s = sel([1])
    expect(liveAlbumSel(s, null)).toBe(s)
  })
  it('取得済みで 0 件なら全部落とす', () => {
    expect(ids(liveAlbumSel(sel([1], 1), []))).toEqual([])
  })
  it('一覧にある id だけ残す', () => {
    expect(ids(liveAlbumSel(sel([1, 2]), [{ id: 2 }]))).toEqual([2])
  })
})

describe('gridKeyAction', () => {
  const k = (key: string, over: Partial<{ ctrl: boolean; fromGrid: boolean; hasSelection: boolean }> = {}) =>
    gridKeyAction({ key, ctrl: false, fromGrid: true, hasSelection: true, ...over })
  it('グリッド自身の Enter は選択があれば開く', () => {
    expect(k('Enter')).toBe('open')
    expect(k('Enter', { hasSelection: false })).toBeNull()
  })
  it('ボタン（カード・見出し）からの Enter はボタン自身に任せる', () => {
    expect(k('Enter', { fromGrid: false })).toBeNull()
  })
  it('Esc はどこからでも解除', () => {
    expect(k('Escape', { fromGrid: false })).toBe('clear')
  })
  it('Ctrl/⌘+A は全選択', () => {
    expect(k('a', { ctrl: true, fromGrid: false })).toBe('selectAll')
    expect(k('A', { ctrl: true })).toBe('selectAll')
    expect(k('a')).toBeNull()
  })
})
