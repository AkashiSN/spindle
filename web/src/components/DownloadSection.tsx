// 操作タブ「書き出し > ダウンロード」の ③（形式・詳細設定のビットレート・preview の内訳と注意）と、④ の下の
// 「最近のダウンロード」。状態は hooks/useDownloads、文言は lib/download

import type { Downloads } from '../hooks/useDownloads'
import {
  BITRATES,
  embedsCover,
  FORMAT_LABEL,
  FORMATS,
  hasBitrate,
  itemLabel,
  itemRemovable,
  itemStatus,
  previewBlocked,
  previewSummary,
  previewWarning,
} from '../lib/download'
import { formatCount } from '../lib/format'

export function DownloadCheck({ d, hasSelection }: { d: Downloads; hasSelection: boolean }) {
  const p = d.preview
  const warning = p != null ? previewWarning(p) : null
  const limit = p != null ? previewBlocked(p) : null
  return (
    <div className="download-check">
      <div className="download-formats" role="radiogroup" aria-label="形式">
        <span className="small">形式</span>
        {FORMATS.map((f) => (
          <label key={f} className="small">
            <input
              type="radio"
              name="download-format"
              checked={d.format === f}
              disabled={d.starting}
              onChange={() => d.setFormat(f)}
            />{' '}
            {FORMAT_LABEL[f]}
          </label>
        ))}
      </div>
      <label
        className="small"
        title="変換する曲に、長辺 768px に縮めたカバー画像を 1 枚埋めます。原本のまま入れる曲は原本のままです"
      >
        <input
          type="checkbox"
          checked={d.cover && embedsCover(d.format)}
          disabled={d.starting || !embedsCover(d.format)}
          onChange={(e) => d.setCover(e.target.checked)}
        />{' '}
        カバー画像を入れる{!embedsCover(d.format) && '（WAV には入れません）'}
      </label>
      {hasBitrate(d.format) && (
        <details className="small">
          <summary>詳細設定</summary>
          <label>
            ビットレート{' '}
            <select
              value={d.bitrate ?? BITRATES[d.format].def}
              disabled={d.starting}
              onChange={(e) => d.setBitrate(Number(e.target.value))}
              aria-label="ビットレート"
            >
              {BITRATES[d.format].options.map((k) => (
                <option key={k} value={k}>
                  {k}k
                </option>
              ))}
            </select>
          </label>
        </details>
      )}
      {!hasSelection ? null : d.stale ? (
        <div className="panel-banner warn small">
          プレビューが古くなりました{' '}
          <button type="button" onClick={d.repreview}>
            プレビューし直す
          </button>
        </div>
      ) : d.previewing ? (
        <span className="muted small">プレビュー中…</span>
      ) : d.previewError != null ? (
        <div className="small">
          <span className="error">{d.previewError}</span>{' '}
          <button type="button" onClick={d.repreview}>
            プレビューし直す
          </button>
        </div>
      ) : p != null ? (
        <div className="download-preview small">
          <div className="preview-counts">{previewSummary(p)}</div>
          {warning && <div className="panel-banner warn">⚠ {warning}</div>}
          {p.missing > 0 && <div className="muted">見つからない {formatCount(p.missing)} 曲は除外します</div>}
          {limit && <div className="error">{limit}</div>}
        </div>
      ) : null}
    </div>
  )
}

export function DownloadList({ d }: { d: Downloads }) {
  if (d.items == null || d.items.length === 0) return null
  return (
    <div className="download-list small">
      <h4>最近のダウンロード</h4>
      <ul>
        {d.items.map((i) => (
          <li key={i.job_id} className={i.state === 'failed' ? 'error' : undefined}>
            <span className="download-label">{itemLabel({ ...i, format: i.format ?? '?' }, d.listedAt)}</span>
            <span className="download-status">{itemStatus(i, d.listedAt)}</span>
            {(i.state === 'queued' || i.state === 'running') && (
              <button type="button" className="ghost" onClick={() => void d.cancel(i.job_id)}>
                取り消し
              </button>
            )}
            {i.state === 'done' && i.available && (
              <button type="button" onClick={() => d.fetchFile(i.job_id)}>
                ダウンロード
              </button>
            )}
            {itemRemovable(i.state) && (
              <button type="button" className="ghost" onClick={() => void d.remove(i.job_id)}>
                削除
              </button>
            )}
          </li>
        ))}
      </ul>
    </div>
  )
}
