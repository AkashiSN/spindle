// ライブラリのアルバムを押したときに出す曲目。再生はしない

import { formatDuration, formatTrackNo } from '../lib/format'
import type { CatalogAlbum } from './api'

export function AlbumDetail({ album }: { album: CatalogAlbum }) {
  const codes = [
    album.catalog_numbers.length > 0 ? `品番 ${album.catalog_numbers.join(' / ')}` : null,
    album.barcodes.length > 0 ? `JAN ${album.barcodes.join(' / ')}` : null,
    album.category ? `分類 ${album.category}` : null,
  ].filter((v): v is string => v != null)
  return (
    <div className="detail">
      {codes.length > 0 && <div className="codes">{codes.join('　')}</div>}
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
              </tr>
            ))}
          </tbody>
        </table>
      )}
    </div>
  )
}
