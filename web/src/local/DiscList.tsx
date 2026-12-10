// 左の列「取り込んだ盤」。先頭に取り込み中（● と進み具合）、次に「未送信」（チェックを付けて
// 「選んだものを送信」で送る。見出しの「すべて選ぶ」で選べる盤を全部選ぶ。送信を待つ・送っている・止めた・
// 失敗した盤もここに残して状態を出す）、次に「送信済み」（サーバでの状態）、次に
// 「うまく取り込めなかった盤」（理由と「取り込み直す」）、末尾に読めない盤のディレクトリ

import { useEffect, useState, type ReactNode } from 'react'
import type { RipProgress } from '../lib/cdRip'
import { formatBytes } from '../lib/settings'
import type { DiscList as List, DiscSummary, SendView, TrashList } from './api'
import { RIP_STATE_LABELS, discSections, ripProgressText, verdictHeadline, verdictMark } from './lib/discs'
import {
  discSendLine,
  planSend,
  selectAllState,
  selectableForSend,
  sendErrorMessage,
  sendStateLabel,
} from './lib/send'
import { trashLine, trashReasonLabel } from './lib/trash'

export type SendPlan = ReturnType<typeof planSend>

interface Props {
  list: List | null
  error: string | null
  progress: Record<string, RipProgress>
  selectedId: string | null
  onSelect: (id: string) => void
  /** 取り込み直す（CD 取り込みが使えなければ null） */
  onRerip: ((id: string) => void) | null
  reripping: string | null
  /** 送信の待ち行列の進み具合 */
  sendView: SendView | null
  /** 選んだ盤を送る（送り方ごとに分けたもの） */
  onSend: (plan: SendPlan) => Promise<void>
  /** Mac から消す予定の盤（まだ取れていなければ null） */
  trash: TrashList | null
  /** 削除待ちの盤を戻す（409 は本文の文で失敗する） */
  onRestore: (key: string) => Promise<void>
}

function Row({
  d,
  selected,
  onSelect,
  sendLine,
  sendWarn = false,
  children,
}: {
  d: DiscSummary
  selected: boolean
  onSelect: (id: string) => void
  /** 送信の状態の一行 */
  sendLine?: string | null
  sendWarn?: boolean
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
        {sendLine != null && sendLine !== '' && (
          <div className={sendWarn ? 'send-line warn' : 'send-line'}>{sendLine}</div>
        )}
      </div>
    </div>
  )
}

export function DiscList({ list, error, progress, selectedId, onSelect, onRerip, reripping, sendView, onSend, trash, onRestore }: Props) {
  const [checked, setChecked] = useState<ReadonlySet<string>>(new Set())
  const [sending, setSending] = useState(false)
  const [sendError, setSendError] = useState<string | null>(null)
  const [restoring, setRestoring] = useState<string | null>(null)
  const [restoreError, setRestoreError] = useState<string | null>(null)
  // 「残り N 日」は 1 分ごとに数え直す
  const [nowSec, setNowSec] = useState(() => Math.floor(Date.now() / 1000))
  useEffect(() => {
    const t = setInterval(() => setNowSec(Math.floor(Date.now() / 1000)), 60_000)
    return () => clearInterval(t)
  }, [])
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
  const selectable = sec.unsent.filter(selectableForSend)
  const picked = selectable.filter((d) => checked.has(d.id)).length
  const all = selectAllState(sec.unsent, checked)
  const toggleAll = () =>
    setChecked((cur) => {
      const next = new Set(cur)
      for (const d of selectable) {
        if (all === 'all') next.delete(d.id)
        else next.add(d.id)
      }
      return next
    })
  const sendPicked = () => {
    const plan = planSend(sec.unsent, checked)
    setSending(true)
    setSendError(null)
    onSend(plan)
      .then(() => setChecked(new Set()))
      .catch((e: unknown) => setSendError(sendErrorMessage(e)))
      .finally(() => setSending(false))
  }
  const restore = (key: string) => {
    setRestoring(key)
    setRestoreError(null)
    onRestore(key)
      .catch((e: unknown) => setRestoreError(sendErrorMessage(e)))
      .finally(() => setRestoring(null))
  }
  const trashCount = trash == null ? 0 : trash.items.length + trash.broken.length
  const restoreButton = (key: string) => (
    <button type="button" className="small" disabled={restoring != null} onClick={() => restore(key)}>
      {restoring === key ? '戻しています…' : '戻す'}
    </button>
  )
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
          <div className="sect">
            <label className="select-all">
              <input
                type="checkbox"
                aria-label="未送信の盤をすべて選ぶ"
                disabled={selectable.length === 0}
                checked={all === 'all'}
                ref={(el) => {
                  if (el) el.indeterminate = all === 'some'
                }}
                onChange={toggleAll}
              />
              未送信
            </label>
            <span className="sect-hint">すべて選ぶ</span>
          </div>
          {sec.unsent.map((d) => {
            const line = discSendLine(d, sendView)
            const warn = d.send?.phase === 'failed' || (d.send?.phase === 'paused' && d.send.failure != null)
            return (
              <Row key={d.id} d={d} selected={selectedId === d.id} onSelect={onSelect} sendLine={line} sendWarn={warn}>
                {selectableForSend(d) ? (
                  <input
                    type="checkbox"
                    aria-label={`${d.album || 'アルバム名なし'} を送信に選ぶ`}
                    checked={checked.has(d.id)}
                    onClick={(e) => e.stopPropagation()}
                    onChange={() => toggle(d.id)}
                  />
                ) : (
                  <span className="check-gap" aria-hidden="true" />
                )}
              </Row>
            )
          })}
          <div className="send">
            <button type="button" disabled={picked === 0 || sending} onClick={sendPicked}>
              {sending ? '送信を始めています…' : `選んだものを送信${picked > 0 ? `（${picked} 枚）` : ''}`}
            </button>
            {sendError != null && <div className="message error">{sendError}</div>}
          </div>
        </>
      )}
      {sec.sent.length > 0 && (
        <>
          <div className="sect">送信済み</div>
          {sec.sent.map((d) => (
            <Row
              key={d.id}
              d={d}
              selected={selectedId === d.id}
              onSelect={onSelect}
              sendLine={(d.send != null ? sendStateLabel(d.send) : null) ?? '送信済み'}
            />
          ))}
        </>
      )}
      {trash != null && trashCount > 0 && (
        <>
          <div className="sect">Mac から消す予定</div>
          {trash.items.map((t) => (
            <div key={t.key} className="disc trash-item">
              <div className="body">
                <div className="name">{t.album || '（アルバム名なし）'}</div>
                <div className="meta">
                  {t.album_artist && <span className="artist">{t.album_artist}</span>}
                  {t.bytes > 0 && <span>{formatBytes(t.bytes)}</span>}
                </div>
                <div className="send-line">{trashLine(t.purge_at, nowSec, trash.retention_days)}</div>
                <div className="send-line">{trashReasonLabel(t.reason)}</div>
              </div>
              {restoreButton(t.key)}
            </div>
          ))}
          {trash.broken.map((b) => (
            <div key={b.dir} className="disc trash-item" title={b.dir}>
              <div className="body">
                <div className="name">読めない削除待ち</div>
                <div className="send-line warn">{b.reason}</div>
                {b.purge_at != null && <div className="send-line">{trashLine(b.purge_at, nowSec, trash.retention_days)}</div>}
              </div>
              {restoreButton(b.dir)}
            </div>
          ))}
          {restoreError != null && <div className="message error pad">{restoreError}</div>}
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
