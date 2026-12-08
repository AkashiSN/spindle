// ライブラリ（サーバの目録の写し）の検索。全件を手元に持っているので画面の中で絞る。
// 空白（全角も）で区切った語がすべて当たるアルバムを返す。比べ方は NFKC + 小文字。
// 品番・JAN は表記の揺れ（ハイフン・空白の有無）が多いので、両側から英数字以外を除いてから比べる

import type { CatalogAlbum } from '../api'

function norm(s: string): string {
  return s.normalize('NFKC').toLowerCase()
}

function alnum(s: string): string {
  return norm(s).replace(/[^a-z0-9]/g, '')
}

interface Indexed {
  text: string[]
  codes: string[]
}

// 索引は目録（アルバムのオブジェクト）ごとに 1 回だけ作る。検索語を打つたびに全曲を正規化し直さない
const indexCache = new WeakMap<CatalogAlbum, Indexed>()

function index(a: CatalogAlbum): Indexed {
  let ix = indexCache.get(a)
  if (!ix) {
    ix = buildIndex(a)
    indexCache.set(a, ix)
  }
  return ix
}

function buildIndex(a: CatalogAlbum): Indexed {
  const text = [a.albumartist, a.album]
  for (const t of a.tracks) text.push(t.title, t.artist)
  return {
    text: text.map(norm),
    codes: [...a.catalog_numbers, ...a.barcodes].map(alnum).filter((c) => c !== ''),
  }
}

/** 品番・JAN と比べてよい語: 英数字と区切りの記号だけ（norm 済みの語に使う） */
const CODE_LIKE = /^[a-z0-9\-_./#:]+$/

function hits(ix: Indexed, term: string): boolean {
  if (ix.text.some((t) => t.includes(term))) return true
  // 品番・JAN と比べるのは英数字と区切りだけの語。「ベスト2」を「2」にして品番に当てない。
  // 記号だけの語（「-」など）も比べない（空文字はどれにでも当たってしまう）
  if (!CODE_LIKE.test(term)) return false
  const code = alnum(term)
  return code !== '' && ix.codes.some((c) => c.includes(code))
}

export function filterCatalog(albums: CatalogAlbum[], query: string): CatalogAlbum[] {
  const terms = norm(query)
    .split(/\s+/)
    .filter((t) => t !== '')
  if (terms.length === 0) return albums
  return albums.filter((a) => {
    const ix = index(a)
    return terms.every((t) => hits(ix, t))
  })
}
