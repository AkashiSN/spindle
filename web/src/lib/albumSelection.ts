// アルバムの選択（ツリーとアルバムグリッドで共有する album id の集合）と、表・グリッドの filter の組み立て。
// ライブラリ画面は選択で表を絞り、アルバム画面は選択でグリッドを絞らない（D-117）

import type { Filter, Flag } from './filter'
import { type ClickModifiers, rangeIds, type VisibleOrder } from './selection'

/** サイドバーの scope（ツリー以外）。ツリーの選択は AlbumSel で持つ */
export type SidebarScope = { playlist_id?: number; flags?: Flag[]; device_pending?: number }

export type AlbumSel = { ids: ReadonlySet<number>; anchor: number | null }

export const EMPTY_ALBUM_SEL: AlbumSel = { ids: new Set(), anchor: null }

export type NodeState = 'all' | 'some' | 'none'

/** グリッドのクリック。意味は表の clickRow と同じ（素 = 置き換え、ctrl = 足す・外す、shift = anchor から範囲で足す） */
export function clickAlbum(sel: AlbumSel, id: number, mods: ClickModifiers, order: VisibleOrder): AlbumSel {
  if (mods.shift && sel.anchor != null) {
    const range = rangeIds(order, sel.anchor, id)
    if (range) {
      const ids = new Set(sel.ids)
      for (const r of range) ids.add(r)
      return { ids, anchor: sel.anchor }
    }
    // anchor が表示中に無い（フラグ・検索で隠れた）ときは素のクリック扱い
  }
  if (mods.ctrl) {
    const ids = new Set(sel.ids)
    if (ids.has(id)) ids.delete(id)
    else ids.add(id)
    return { ids, anchor: id }
  }
  return { ids: new Set([id]), anchor: id }
}

export function selectAllAlbums(order: VisibleOrder): AlbumSel {
  return { ids: new Set(order), anchor: null }
}

/** ツリーのノードのクリック。ctrl なしは置き換え、ctrl は全部選択済みなら外し、そうでなければ足す */
export function clickNode(sel: AlbumSel, nodeIds: readonly number[], ctrl: boolean): AlbumSel {
  if (!ctrl) return { ids: new Set(nodeIds), anchor: null }
  const ids = new Set(sel.ids)
  if (nodeState(sel, nodeIds) === 'all') for (const id of nodeIds) ids.delete(id)
  else for (const id of nodeIds) ids.add(id)
  return { ids, anchor: sel.anchor != null && ids.has(sel.anchor) ? sel.anchor : null }
}

export function nodeState(sel: AlbumSel, nodeIds: readonly number[]): NodeState {
  let hit = 0
  for (const id of nodeIds) if (sel.ids.has(id)) hit += 1
  if (hit === 0) return 'none'
  return hit === nodeIds.length ? 'all' : 'some'
}

/** ライブラリから消えた album を落とす。変化が無ければ同じ参照を返す */
export function pruneAlbumSel(sel: AlbumSel, existing: ReadonlySet<number>): AlbumSel {
  let gone = false
  for (const id of sel.ids) {
    if (!existing.has(id)) {
      gone = true
      break
    }
  }
  if (!gone) return sel
  const ids = new Set([...sel.ids].filter((id) => existing.has(id)))
  return { ids, anchor: sel.anchor != null && ids.has(sel.anchor) ? sel.anchor : null }
}

/**
 * 表示に使う選択。ライブラリの一覧（`albums`）にもう無い id を落とす。一覧の初回取得前（null）は落とさない
 * （取得済みで 0 件なら全部落とす。初回前と区別するため null を使う）
 */
export function liveAlbumSel(sel: AlbumSel, albums: readonly { id: number }[] | null): AlbumSel {
  if (albums == null) return sel
  return pruneAlbumSel(sel, new Set(albums.map((a) => a.id)))
}

export type GridKeyAction = 'open' | 'clear' | 'selectAll'

/**
 * アルバムグリッドのキー操作。Enter はグリッド自身にフォーカスがあるときだけ開く（カードや見出しのボタンからの
 * Enter はボタン自身のクリックに任せる。拾うと「選択解除」の Enter で移動してしまう）
 */
export function gridKeyAction(k: { key: string; ctrl: boolean; fromGrid: boolean; hasSelection: boolean }): GridKeyAction | null {
  if (k.key === 'Enter') return k.fromGrid && k.hasSelection ? 'open' : null
  if (k.key === 'Escape') return 'clear'
  if (k.ctrl && k.key.toLowerCase() === 'a') return 'selectAll'
  return null
}

function withQuery(f: Filter, q: string): Filter {
  return q.trim() === '' ? f : { ...f, q }
}

/** ライブラリ画面の表の filter。選択が空なら album_ids を付けない（= 全曲） */
export function tableFilter(scope: SidebarScope, sel: AlbumSel, q: string): Filter {
  const f: Filter = { ...scope }
  if (sel.ids.size > 0) f.album_ids = [...sel.ids].sort((a, b) => a - b)
  return withQuery(f, q)
}

/** アルバム画面のグリッドの filter。ツリーの選択とプレイリストでは絞らない */
export function gridFilter(scope: SidebarScope, q: string): Filter {
  const f: Filter = {}
  if (scope.flags && scope.flags.length > 0) f.flags = scope.flags
  if (scope.device_pending != null) f.device_pending = scope.device_pending
  return withQuery(f, q)
}

/** 選択を変えるときの scope。選択が空でなければ playlist_id を外す（プレイリストとは排他） */
export function scopeForAlbums(scope: SidebarScope, sel: AlbumSel): SidebarScope {
  if (sel.ids.size === 0 || scope.playlist_id == null) return scope
  return withoutPlaylist(scope)
}

/** プレイリストを開く。flags・device_pending は残す */
export function scopeForPlaylist(scope: SidebarScope, playlistId: number): SidebarScope {
  return { ...scope, playlist_id: playlistId }
}

/** 「All Music」。playlist_id だけ外す */
export function scopeForAll(scope: SidebarScope): SidebarScope {
  return withoutPlaylist(scope)
}

function withoutPlaylist(scope: SidebarScope): SidebarScope {
  const { playlist_id: _drop, ...rest } = scope
  void _drop
  return rest
}
