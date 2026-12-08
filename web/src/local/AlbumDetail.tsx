// ライブラリのアルバムを押したときに出す曲目。再生はしない。
// 下書きの欄の 🔍 から開いたときは「表記を写す」を出す（アルバム系の欄ならアルバムの値、曲の欄なら各曲の値）

import { formatDuration, formatTrackNo } from '../lib/format'
import type { CatalogAlbum } from './api'
import type { CopyTarget } from './lib/draft'

function CopyButton({ value, onCopy }: { value: string; onCopy: (value: string) => void }) {
  return (
    <button
      type="button"
      className="copy"
      disabled={value === ''}
      title={value === '' ? '空の値は写せません' : `「${value}」を下書きへ写す`}
      onClick={() => onCopy(value)}
    >
      表記を写す
    </button>
  )
}

export function AlbumDetail({
  album,
  copyTarget = null,
  onCopy,
}: {
  album: CatalogAlbum
  copyTarget?: CopyTarget | null
  onCopy?: (value: string) => void
}) {
  const codes = [
    album.catalog_numbers.length > 0 ? `品番 ${album.catalog_numbers.join(' / ')}` : null,
    album.barcodes.length > 0 ? `JAN ${album.barcodes.join(' / ')}` : null,
    album.category ? `分類 ${album.category}` : null,
  ].filter((v): v is string => v != null)
  const albumField = copyTarget != null && !('index' in copyTarget) ? copyTarget.field : null
  const trackField = copyTarget != null && 'index' in copyTarget ? copyTarget.field : null
  return (
    <div className="detail">
      {codes.length > 0 && <div className="codes">{codes.join('　')}</div>}
      {albumField != null && onCopy != null && (
        <div className="copy-row">
          <span>{albumField === 'album' ? album.album : album.albumartist}</span>
          <CopyButton value={albumField === 'album' ? album.album : album.albumartist} onCopy={onCopy} />
        </div>
      )}
      {album.tracks.length === 0 ? (
        <div className="empty">曲目がありません</div>
      ) : (
        <table>
          <tbody>
            {album.tracks.map((t, i) => (
              <tr key={i}>
                <td className="no">{formatTrackNo(t.disc_no, t.track_no)}</td>
                <td>
                  <div>{t.title}</div>
                  {t.artist && t.artist !== album.albumartist && <div className="artist">{t.artist}</div>}
                </td>
                <td className="dur">{formatDuration(t.duration_ms)}</td>
                {trackField != null && onCopy != null && (
                  <td className="act">
                    {/* 曲のアーティストが空ならアルバムアーティスト（ライブラリの表示と同じ） */}
                    <CopyButton value={trackField === 'title' ? t.title : t.artist || album.albumartist} onCopy={onCopy} />
                  </td>
                )}
              </tr>
            ))}
          </tbody>
        </table>
      )}
    </div>
  )
}
