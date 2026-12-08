import { describe, expect, it } from 'vitest'
import type { DiscMetadata, TocTrackInfo } from '../../lib/cd'
import { applyTracklist, type InboxDraft } from '../../lib/inbox'
import type { CatalogAlbum } from '../api'
import {
  applyTracklistToDisc,
  categoriesFromCatalog,
  changedFields,
  copyNotation,
  discDraftFromMetadata,
  fieldLabel,
  isEmptyMetadata,
  metadataFromDiscDraft,
} from './draft'

describe('isEmptyMetadata', () => {
  const empty = (): DiscMetadata => ({
    source: 'manual',
    release_id: null,
    release_group_id: null,
    album: '',
    album_artist: '',
    date: null,
    label: null,
    catalog_number: null,
    barcode: null,
    disc_no: 1,
    disc_count: 1,
    category: null,
    tracks: [{ number: 1, title: '', artist: '', mb: null }],
  })
  it('名前・品番・候補が無ければ空', () => {
    expect(isEmptyMetadata(empty())).toBe(true)
    // category だけ選んでも自動照会はしてよい（名前の手がかりではない）
    expect(isEmptyMetadata({ ...empty(), category: 'Jazz' })).toBe(true)
  })
  it('どれか 1 つでも入っていれば空ではない', () => {
    expect(isEmptyMetadata({ ...empty(), release_id: 'r' })).toBe(false)
    expect(isEmptyMetadata({ ...empty(), catalog_number: 'ABC-1' })).toBe(false)
    expect(isEmptyMetadata({ ...empty(), tracks: [{ number: 1, title: 't', artist: '', mb: null }] })).toBe(false)
  })
})

const toc: TocTrackInfo[] = [
  { number: 1, length_ms: 1000 },
  { number: 2, length_ms: 2000 },
  { number: 3, length_ms: 3000 },
]

function meta(): DiscMetadata {
  return {
    source: 'musicbrainz',
    release_id: 'r',
    release_group_id: null,
    album: 'Album',
    album_artist: 'Artist',
    date: '2020',
    label: null,
    catalog_number: null,
    barcode: null,
    disc_no: 1,
    disc_count: 1,
    category: null,
    tracks: [
      { number: 1, title: 'a', artist: 'x', mb: null },
      { number: 2, title: 'b', artist: 'y', mb: null },
      { number: 3, title: 'c', artist: 'z', mb: null },
    ],
  }
}

describe('discDraftFromMetadata / metadataFromDiscDraft', () => {
  it('往復で値が変わらない', () => {
    const m = meta()
    expect(metadataFromDiscDraft(discDraftFromMetadata(m, toc))).toEqual(m)
  })
  it('空の曲名は Track NN にせず、空のアーティストはアルバムアーティストで埋めない', () => {
    const d = discDraftFromMetadata(meta(), toc)
    d.tracks[0]!.title = '  '
    d.tracks[0]!.artist = ''
    const out = metadataFromDiscDraft(d)
    expect(out.tracks[0]!.title).toBe('')
    expect(out.tracks[0]!.artist).toBe('')
  })
  it('前後の空白を落とし、任意の欄の空は null', () => {
    const d = discDraftFromMetadata(meta(), toc)
    d.album = ' Foo '
    d.date = ' '
    d.label = ''
    d.category = ''
    const out = metadataFromDiscDraft(d)
    expect(out.album).toBe('Foo')
    expect(out.date).toBeNull()
    expect(out.label).toBeNull()
    expect(out.category).toBeNull()
  })
  it('保存に無いトラックは空行にする', () => {
    const m = meta()
    m.tracks = m.tracks.slice(0, 1)
    const d = discDraftFromMetadata(m, toc)
    expect(d.tracks).toHaveLength(3)
    expect(d.tracks[2]).toMatchObject({ number: 3, title: '', artist: '', length_ms: 3000 })
  })
})

describe('changedFields', () => {
  it('同じなら空', () => {
    expect(changedFields(meta(), meta()).size).toBe(0)
  })
  it('曲名 1 つの変更はその行だけ', () => {
    const d = meta()
    d.tracks[1]!.title = 'B!'
    expect([...changedFields(meta(), d)]).toEqual(['tracks.1.title'])
  })
  it('アルバムの欄と null / 空の同一視', () => {
    const d = meta()
    d.album = 'X'
    d.label = 'L'
    d.disc_no = 2
    d.category = ''
    expect([...changedFields(meta(), d)].sort()).toEqual(['album', 'disc_no', 'label'])
  })
  it('枚数の変更も直した欄', () => {
    const d = meta()
    d.disc_count = 2
    expect([...changedFields(meta(), d)]).toEqual(['disc_count'])
  })
})

describe('fieldLabel', () => {
  it('アルバムの欄と曲の欄', () => {
    expect(fieldLabel('album_artist')).toBe('アルバムアーティスト')
    expect(fieldLabel('disc_count')).toBe('枚数')
    expect(fieldLabel('tracks.2.title')).toBe('3 行目のタイトル')
    expect(fieldLabel('tracks.0.artist')).toBe('1 行目のアーティスト')
  })
})

describe('applyTracklistToDisc', () => {
  const parsed = [
    { no: 1, title: 'T1', artist: 'A1', length_ms: null },
    { no: 2, title: 'T2', artist: null, length_ms: null },
  ]
  it('行数違いは Inbox と同じ警告', () => {
    const inbox: InboxDraft = {
      category: null,
      albumartist: 'x',
      album: 'y',
      date: null,
      album_gain: false,
      tracks: [1, 2, 3].map((n) => ({ rel_path: `${n}.flac`, disc_no: 1, track_no: n, title: '', artist: '' })),
    }
    const want = applyTracklist(inbox, 1, parsed).warnings
    const got = applyTracklistToDisc(discDraftFromMetadata(meta(), toc), parsed).warnings
    expect(got).toEqual(want)
    expect(got[0]).toBe('貼り付けの行数 2 がディスク 1 の 3 曲と違う')
  })
  it('写す。アーティストの無い行は既存を保つ', () => {
    const r = applyTracklistToDisc(discDraftFromMetadata(meta(), toc), parsed)
    expect(r.draft.tracks.map((t) => [t.title, t.artist])).toEqual([
      ['T1', 'A1'],
      ['T2', 'y'],
      ['c', 'z'],
    ])
    expect(r.warnings).toEqual(['貼り付けの行数 2 がディスク 1 の 3 曲と違う', '未設定の行: 3'])
  })
})

describe('copyNotation', () => {
  it('index 指定の artist は 3 曲目だけ', () => {
    const d = discDraftFromMetadata(meta(), toc)
    const out = copyNotation(d, { field: 'artist', index: 2 }, 'Q')
    expect(out.tracks.map((t) => t.artist)).toEqual(['x', 'y', 'Q'])
    expect(out.tracks.map((t) => t.title)).toEqual(['a', 'b', 'c'])
  })
  it('アルバム欄', () => {
    const d = discDraftFromMetadata(meta(), toc)
    expect(copyNotation(d, { field: 'album' }, 'N').album).toBe('N')
    expect(copyNotation(d, { field: 'album_artist' }, 'M').album_artist).toBe('M')
    expect(d.album).toBe('Album')
  })
})

describe('categoriesFromCatalog', () => {
  it('重複なし・昇順・空は除く', () => {
    const a = (category: string) => ({ category }) as CatalogAlbum
    expect(categoriesFromCatalog([a('Rock'), a('Jazz'), a('Rock'), a(''), a('Anime')])).toEqual([
      'Anime',
      'Jazz',
      'Rock',
    ])
  })
})
