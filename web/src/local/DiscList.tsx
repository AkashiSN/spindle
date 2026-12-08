// 左の列「取り込んだ盤」。先頭に取り込み中（● と進み具合）、次に「未送信」（チェックを付けて
// 「選んだものを送信」で送る。送信は計画 5 で入れるので、いまはボタンを押せない）、次に
// 「うまく取り込めなかった盤」（理由と「取り込み直す」）、末尾に読めない盤のディレクトリ。
// 「送信済み」（サーバの Inbox で承認待ち・破棄）の区分は送信と一緒に足す

import { useState, type ReactNode } from 'react'
import type { RipProgress } from '../lib/cdRip'
import { formatBytes } from '../lib/settings'
import type { DiscList as List, DiscSummary } from './api'
import { RIP_STATE_LABELS, discSections, ripProgressText, verdictHeadline, verdictMark } from './lib/discs'

interface Props {
  list: List | null
  error: string | null
  progress: Record<string, RipProgress>
  selectedId: string | null
  onSelect: (id: string) => void
  /** 取り込み直す（CD 取り込みが使えなければ null） */
  onRerip: ((id: string) => void) | null
  reripping: string | null
}

function Row({
  d,
  selected,
  onSelect,
  children,
}: {
  d: DiscSummary
  selected: boolean
  onSelect: (id: string) => void
  children?: ReactNode
}) {
  const mark = verdictMark(d.verdict)
  const tone = d.verdict != null ? verdictHeadline(d.verdict).tone : null
  return (
    <div
      className={selected ? 'disc selected' : 'disc'}
      role="button"
      tabIndex={0}
      aria-current={selected ? 'true' : undefined}
      onClick={() => onSelect(d.id)}
      onKeyDown={(e) => {
        if (e.key === 'Enter' || e.key === ' ') {
          e.preventDefault()
          onSelect(d.id)
        }
      }}
    >
      {children}
      <div className="body">
        <div className="name">{d.album || '（アルバム名なし）'}</div>
        <div className="meta">
          {d.album_artist && <span className="artist">{d.album_artist}</span>}
          {mark !== '' && <span className={`mark tone-${tone}`}>{mark}</span>}
          {d.bytes > 0 && <span>{formatBytes(d.bytes)}</span>}
        </div>
      </div>
    </div>
  )
}

export function DiscList({ list, error, progress, selectedId, onSelect, onRerip, reripping }: Props) {
  const [checked, setChecked] = useState<ReadonlySet<string>>(new Set())
  if (list == null) {
    return error != null ? <div className="message error pad">{error}</div> : <div className="empty">読み込んでいます…</div>
  }
  const sec = discSections(list.discs)
  const toggle = (id: string) =>
    setChecked((cur) => {
      const next = new Set(cur)
      if (next.has(id)) next.delete(id)
      else next.add(id)
      return next
    })
  const picked = sec.unsent.filter((d) => checked.has(d.id)).length
  return (
    <>
      {error != null && <div className="message error pad">{error}</div>}
      {list.discs.length === 0 && list.broken.length === 0 && (
        <div className="empty">まだ取り込んだ盤はありません。盤を入れると読み取りを始めます</div>
      )}
      {sec.ripping.map((d) => (
        <Row key={d.id} d={d} selected={selectedId === d.id} onSelect={onSelect}>
          <span className="dot" aria-hidden="true">
            ●
          </span>
          <div className="progress">
            {progress[d.id] != null ? ripProgressText(progress[d.id]!, d.track_count) : RIP_STATE_LABELS[d.state]}
          </div>
        </Row>
      ))}
      {sec.unsent.length > 0 && (
        <>
          <div className="sect">未送信</div>
          {sec.unsent.map((d) => (
            <Row key={d.id} d={d} selected={selectedId === d.id} onSelect={onSelect}>
              <input
                type="checkbox"
                aria-label={`${d.album || 'アルバム名なし'} を送信に選ぶ`}
                checked={checked.has(d.id)}
                onClick={(e) => e.stopPropagation()}
                onChange={() => toggle(d.id)}
              />
            </Row>
          ))}
          <div className="send">
            <button type="button" disabled title="サーバへの送信は次の段で使えるようになります">
              選んだものを送信{picked > 0 ? `（${picked} 枚）` : ''}
            </button>
          </div>
        </>
      )}
      {sec.failed.length > 0 && (
        <>
          <div className="sect">うまく取り込めなかった盤</div>
          {sec.failed.map((d) => (
            <Row key={d.id} d={d} selected={selectedId === d.id} onSelect={onSelect}>
              <div className="failed">
                {RIP_STATE_LABELS[d.state]}
                {d.error ? `: ${d.error}` : ''}
                {onRerip != null && (
                  <button
                    type="button"
                    className="small"
                    disabled={reripping != null}
                    onClick={(e) => {
                      e.stopPropagation()
                      onRerip(d.id)
                    }}
                  >
                    {reripping === d.id ? '始めています…' : '取り込み直す'}
                  </button>
                )}
              </div>
            </Row>
          ))}
        </>
      )}
      {list.broken.length > 0 && (
        <>
          <div className="sect">読めない盤</div>
          {list.broken.map((b) => (
            <div key={b.dir} className="broken" title={b.reason}>
              <div className="name">{b.dir}</div>
              <div className="meta">{b.reason}</div>
            </div>
          ))}
        </>
      )}
    </>
  )
}
