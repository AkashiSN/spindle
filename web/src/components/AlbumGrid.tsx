// アルバムのサムネイルグリッド（SPEC §12.6、P1-3）。クリックで選び（Ctrl/⌘ で足す・外す、Shift で範囲）、
// ダブルクリック・Enter・「ライブラリで開く」で選択を持ってライブラリへ移る。選択はツリーと共有する（D-117）。
// 画像は /api/artwork/:hash?size=256（ハッシュアドレス。サムネイル未生成のうちは原画像が返る）。
// ツリーの選択とプレイリストでは絞らず、フラグ・端末に未反映・検索語だけが効く（P4-6、D-117）

import type { KeyboardEvent, MouseEvent } from 'react'
import type { AlbumRow } from '../api/types'
import { gridKeyAction } from '../lib/albumSelection'
import type { ClickModifiers } from '../lib/selection'
import { albumCountLabel, albumTitle, artworkUrl, gridAlbums } from '../lib/artwork'
import { formatCount } from '../lib/format'

export function AlbumGrid({
  albums,
  total,
  filtered,
  pending,
  error,
  selected,
  onClick,
  onSelectAll,
  onClear,
  onOpen,
}: {
  albums: AlbumRow[]
  /** 全件の数（絞り込み中の「全 M 件中」） */
  total: number
  /** 表と同じ絞り込みが掛かっているか */
  filtered: boolean
  /** 絞り込みの応答待ち */
  pending: boolean
  error: string | null
  /** 選択中の album id（ツリーと共有） */
  selected: ReadonlySet<number>
  onClick: (id: number, mods: ClickModifiers, order: number[]) => void
  onSelectAll: (order: number[]) => void
  onClear: () => void
  /** 選択を持ってライブラリ画面へ */
  onOpen: () => void
}) {
  const rows = gridAlbums(albums)
  const order = rows.map((a) => a.id)
  const onKeyDown = (e: KeyboardEvent) => {
    const action = gridKeyAction({
      key: e.key,
      ctrl: e.ctrlKey || e.metaKey,
      fromGrid: e.target === e.currentTarget,
      hasSelection: selected.size > 0,
    })
    if (action == null) return
    e.preventDefault()
    if (action === 'open') onOpen()
    else if (action === 'clear') onClear()
    else onSelectAll(order)
  }
  const onCardClick = (e: MouseEvent, id: number) => {
    // 空き領域のクリック（解除）と区別する
    e.stopPropagation()
    onClick(id, { shift: e.shiftKey, ctrl: e.ctrlKey || e.metaKey }, order)
  }
  return (
    // 空き領域のクリックとキー操作（Enter / Esc / Ctrl+A）はグリッド全体で受ける
    <section className="album-grid-view" tabIndex={0} onKeyDown={onKeyDown} onClick={onClear}>
      <header className="album-grid-head" onClick={(e) => e.stopPropagation()}>
        <h1>アルバム</h1>
        <span className="muted">{pending ? '…' : albumCountLabel(rows.length, total, filtered)}</span>
        {filtered && <span className="muted small">（フィルタ・検索で絞り込み中）</span>}
        {selected.size > 0 && (
          <span className="album-grid-selection">
            <span>{formatCount(selected.size)} 枚選択中</span>
            <button type="button" onClick={onOpen}>
              ライブラリで開く
            </button>
            <button type="button" onClick={onClear}>
              選択解除 ✕
            </button>
          </span>
        )}
        {error ? <span className="error">{error}</span> : null}
      </header>
      {rows.length === 0 ? (
        <p className="muted album-grid-empty">
          {filtered ? '絞り込みに一致するアルバムがありません' : 'アルバムがありません。スキャンを実行してください'}
        </p>
      ) : (
        <ul className="album-grid">
          {rows.map((a) => (
            <li key={a.id}>
              <button
                type="button"
                className={`album-card${selected.has(a.id) ? ' selected' : ''}`}
                aria-pressed={selected.has(a.id)}
                title={`${a.albumartist ?? ''} / ${albumTitle(a)}`}
                onClick={(e) => onCardClick(e, a.id)}
                onDoubleClick={onOpen}
              >
                {a.artwork_hash ? (
                  <img
                    className="album-art"
                    src={artworkUrl(a.artwork_hash, 256)}
                    alt=""
                    loading="lazy"
                    decoding="async"
                  />
                ) : (
                  <span className="album-art album-art-none" aria-hidden="true">
                    ♪
                  </span>
                )}
                <span className="album-title">{albumTitle(a)}</span>
                <span className="album-artist muted">{a.albumartist ?? '（アルバムアーティストなし）'}</span>
                <span className="album-meta muted">
                  {a.date ? `${a.date} · ` : ''}
                  {formatCount(a.track_count)} 曲
                </span>
              </button>
            </li>
          ))}
        </ul>
      )}
    </section>
  )
}
