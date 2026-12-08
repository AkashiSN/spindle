// Mac の下書き（draft.json の metadata）と画面のフォーム（DiscDraft）の変換。React に依存しない。
// `finalizeDraft` は使わない: 仮の曲名（Track NN）やアルバムアーティストでの補いは保存せず、
// 描くときにエージェントが行う。ここでは空のものを空のまま保つ

import type { DiscDraft, DiscMetadata, DiscTrackDraft, TocTrackInfo } from '../../lib/cd'
import { matchTracklistRows } from '../../lib/inbox'
import type { ParsedTrack } from '../../lib/tracklist'
import type { CatalogAlbum } from '../api'

/** 保存した metadata を画面のフォームにする。行は盤の TOC と 1:1（長さは TOC から） */
export function discDraftFromMetadata(m: DiscMetadata, toc: TocTrackInfo[]): DiscDraft {
  const byNumber = new Map(m.tracks.map((t) => [t.number, t]))
  const tracks: DiscTrackDraft[] = toc.map((t) => {
    const saved = byNumber.get(t.number)
    return {
      number: t.number,
      length_ms: t.length_ms,
      title: saved?.title ?? '',
      artist: saved?.artist ?? '',
      mb: saved?.mb ?? null,
    }
  })
  return {
    source: m.source,
    release_id: m.release_id,
    release_group_id: m.release_group_id,
    album: m.album,
    album_artist: m.album_artist,
    date: m.date ?? '',
    label: m.label ?? '',
    catalog_number: m.catalog_number ?? '',
    barcode: m.barcode ?? '',
    disc_no: m.disc_no,
    disc_count: m.disc_count,
    category: m.category,
    tracks,
  }
}

function orNull(s: string | null): string | null {
  const t = (s ?? '').trim()
  return t === '' ? null : t
}

/** フォームを保存用の metadata に。前後の空白を落とし、任意の欄の空は null。曲名・アーティストの空は '' のまま */
export function metadataFromDiscDraft(d: DiscDraft): DiscMetadata {
  return {
    source: d.source,
    release_id: d.release_id,
    release_group_id: d.release_group_id,
    album: d.album.trim(),
    album_artist: d.album_artist.trim(),
    date: orNull(d.date),
    label: orNull(d.label),
    catalog_number: orNull(d.catalog_number),
    barcode: orNull(d.barcode),
    disc_no: d.disc_no,
    disc_count: d.disc_count,
    category: orNull(d.category),
    tracks: d.tracks.map((t) => ({
      number: t.number,
      title: t.title.trim(),
      artist: t.artist.trim(),
      mb: t.mb,
    })),
  }
}

/** 「直した欄」のキー: `album`・`disc_no`・`disc_count` など ＋ `tracks.<i>.title` / `tracks.<i>.artist`（i は 0 始まりの行） */
export function changedFields(base: DiscMetadata, d: DiscMetadata): Set<string> {
  const out = new Set<string>()
  const text = (v: string | null | undefined) => v ?? ''
  const pairs: Array<[string, string | number, string | number]> = [
    ['album', text(base.album), text(d.album)],
    ['album_artist', text(base.album_artist), text(d.album_artist)],
    ['date', text(base.date), text(d.date)],
    ['label', text(base.label), text(d.label)],
    ['catalog_number', text(base.catalog_number), text(d.catalog_number)],
    ['barcode', text(base.barcode), text(d.barcode)],
    ['disc_no', base.disc_no, d.disc_no],
    ['disc_count', base.disc_count, d.disc_count],
    ['category', text(base.category), text(d.category)],
  ]
  for (const [k, a, b] of pairs) if (a !== b) out.add(k)
  d.tracks.forEach((t, i) => {
    const b = base.tracks[i]
    if (text(b?.title) !== text(t.title)) out.add(`tracks.${i}.title`)
    if (text(b?.artist) !== text(t.artist)) out.add(`tracks.${i}.artist`)
  })
  return out
}

/** 貼り付けたトラックリストを下書きへ写す（突き合わせと警告の文は Inbox と共有の `matchTracklistRows`） */
export function applyTracklistToDisc(
  d: DiscDraft,
  parsed: ParsedTrack[],
): { draft: DiscDraft; warnings: string[] } {
  const rows = new Map<number, number[]>()
  d.tracks.forEach((t, i) => rows.set(t.number, [...(rows.get(t.number) ?? []), i]))
  const { assign, warnings } = matchTracklistRows(rows, parsed, `ディスク ${d.disc_no}`)
  const tracks = d.tracks.map((t) => ({ ...t }))
  for (const [at, p] of assign) {
    const t = tracks[at]!
    t.title = p.title
    if (p.artist != null) t.artist = p.artist
  }
  return { draft: { ...d, tracks }, warnings }
}

export type CopyTarget = { field: 'album_artist' | 'album' } | { field: 'title' | 'artist'; index: number }

/** 目録などの表記を 1 つの欄に写す（ほかの欄・行は変えない） */
export function copyNotation(d: DiscDraft, t: CopyTarget, value: string): DiscDraft {
  if (!('index' in t)) return { ...d, [t.field]: value }
  const { field, index } = t
  return { ...d, tracks: d.tracks.map((row, i) => (i === index ? { ...row, [field]: value } : row)) }
}

/** ライブラリの写しにある category（重複なし・昇順）。Mac はサーバの統制語彙を持たない */
export function categoriesFromCatalog(albums: CatalogAlbum[]): string[] {
  const set = new Set<string>()
  for (const a of albums) if (a.category !== '') set.add(a.category)
  return [...set].sort((a, b) => (a < b ? -1 : a > b ? 1 : 0))
}

/** 下書きにまだ何も入っていない（候補を選んでおらず、名前も品番も無い）。初めて開いたときの自動照会の条件 */
export function isEmptyMetadata(m: DiscMetadata): boolean {
  const blank = (v: string | null) => (v ?? '').trim() === ''
  return (
    m.release_id == null &&
    blank(m.album) &&
    blank(m.album_artist) &&
    blank(m.date) &&
    blank(m.label) &&
    blank(m.catalog_number) &&
    blank(m.barcode) &&
    m.tracks.every((t) => blank(t.title) && blank(t.artist))
  )
}

const FIELD_LABELS: Record<string, string> = {
  album: 'アルバム',
  album_artist: 'アルバムアーティスト',
  date: '日付',
  label: 'レーベル',
  catalog_number: '品番',
  barcode: 'JAN/UPC',
  disc_no: 'ディスク番号',
  disc_count: '枚数',
  category: 'category',
}

/** `changedFields` のキーを画面の欄の名前に（`tracks.2.title` → 「3 行目のタイトル」） */
export function fieldLabel(key: string): string {
  const m = /^tracks\.(\d+)\.(title|artist)$/.exec(key)
  if (m) return `${Number(m[1]) + 1} 行目の${m[2] === 'title' ? 'タイトル' : 'アーティスト'}`
  return FIELD_LABELS[key] ?? key
}
