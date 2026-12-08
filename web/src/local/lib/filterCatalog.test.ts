import { describe, expect, test } from 'vitest'
import type { CatalogAlbum, CatalogTrack } from '../api'
import { filterCatalog } from './filterCatalog'

let nextId = 1
function album(over: Partial<CatalogAlbum> = {}): CatalogAlbum {
  return {
    id: nextId++,
    category: 'J-Pop',
    albumartist: '',
    album: '',
    date: null,
    catalog_numbers: [],
    barcodes: [],
    artwork: null,
    tracks: [],
    ...over,
  }
}

function track(over: Partial<CatalogTrack> = {}): CatalogTrack {
  return { disc_no: 1, track_no: 1, title: '', artist: '', duration_ms: null, ...over }
}

describe('filterCatalog', () => {
  test('全角・大文字の品番でも当たる', () => {
    expect(filterCatalog([album({ catalog_numbers: ['VICL-12345'] })], 'ｖｉｃｌ１２３４５')).toHaveLength(1)
  })

  test('品番は記号の有無を問わない（両側から英数字以外を除く）', () => {
    const a = album({ catalog_numbers: ['VICL12345'] })
    expect(filterCatalog([a], 'vicl-12345')).toEqual([a])
  })

  test('英数字以外の文字を含む語は品番・JAN と比べない（「ベスト2」が VICL-2 に当たらない）', () => {
    const a = album({ album: 'Walpurgis', catalog_numbers: ['VICL-2'], barcodes: ['4988002'] })
    expect(filterCatalog([a], 'ベスト2')).toEqual([])
    expect(filterCatalog([a], 'vicl_2')).toEqual([a])
  })

  test('JAN でも当たる', () => {
    const a = album({ barcodes: ['4988002000000'] })
    expect(filterCatalog([a, album()], '4988002000000')).toEqual([a])
  })

  test('複数語はすべて当たるものだけ', () => {
    const a = album({ albumartist: 'Aimer', album: 'Walpurgis' })
    const b = album({ albumartist: 'Aimer', album: 'Dawn' })
    expect(filterCatalog([a, b], 'aimer dawn')).toEqual([b])
  })

  test('曲名でも当たる', () => {
    const a = album({ albumartist: 'Aimer', tracks: [track({ title: 'Ref:rain' })] })
    expect(filterCatalog([a, album({ album: 'x' })], 'ref:rain')).toEqual([a])
  })

  test('曲のアーティストでも当たる', () => {
    const a = album({ albumartist: 'V.A.', tracks: [track({ artist: 'LiSA' })] })
    expect(filterCatalog([a, album()], 'lisa')).toEqual([a])
  })

  test('全角空白で区切っても複数語として扱う', () => {
    const a = album({ albumartist: 'Aimer', album: 'Dawn' })
    expect(filterCatalog([a], 'aimer　dawn')).toEqual([a])
  })

  test('空の検索は全件', () => {
    const list = [album(), album()]
    expect(filterCatalog(list, '')).toHaveLength(2)
    expect(filterCatalog(list, '   ')).toHaveLength(2)
  })
})
