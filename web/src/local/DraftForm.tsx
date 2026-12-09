// 真ん中の下書きのフォーム（Mac の取り込み画面）。アルバムの欄と曲の表。
// 操作は Inbox の承認画面（InboxAlbumProps）と同じ: 行をクリックで選び、ダブルクリック / Enter / F2 で
// 入力欄になり、Enter で確定、Esc で取り消す（editSession で確定 / 取り消しは 1 回だけ）。↑↓ で行を移る。
// 直した欄（候補を写した直後の値 base と違う欄）は色を変える。各欄の 🔍 は右のライブラリをその値で
// 検索した状態で開く（結果の「表記を写す」でこの欄へ写る）

import { useRef, useState, type KeyboardEvent, type ReactNode } from 'react'
import { validateDraft, type DiscDraft, type DiscMetadata } from '../lib/cd'
import { editSession } from '../lib/editSession'
import { formatDuration } from '../lib/format'
import { parseTracklist } from '../lib/tracklist'
import { applyTracklistToDisc, changedFields, metadataFromDiscDraft, type CopyTarget } from './lib/draft'

type AlbumKey = 'album_artist' | 'album' | 'date' | 'label' | 'catalog_number' | 'barcode' | 'disc' | 'category'

type AlbumRow = {
  key: AlbumKey
  label: string
  placeholder?: string
  /** 🔍 で検索するときの「表記を写す」の写し先（写せない欄は null） */
  copy?: CopyTarget | null
}

const ALBUM_ROWS: AlbumRow[] = [
  { key: 'album_artist', label: 'アルバムアーティスト', copy: { field: 'album_artist' } },
  { key: 'album', label: 'アルバム', copy: { field: 'album' } },
  { key: 'date', label: '日付', placeholder: 'YYYY / YYYY-MM / YYYY-MM-DD' },
  { key: 'label', label: 'レーベル' },
  { key: 'catalog_number', label: '品番', placeholder: 'UPCJ-9001', copy: null },
  { key: 'barcode', label: 'JAN/UPC', placeholder: '4988031278079' },
  { key: 'disc', label: 'ディスク番号 / 枚数', placeholder: '1 / 2' },
  { key: 'category', label: 'category（配置先）' },
]

function albumText(d: DiscDraft, key: AlbumKey): string {
  switch (key) {
    case 'disc':
      return `${d.disc_no} / ${d.disc_count}`
    case 'category':
      return d.category ?? ''
    default:
      return d[key]
  }
}

/** 「1 / 2」「1/2」「1」を読む（読めなければ null） */
function parseDisc(text: string, count: number): { disc_no: number; disc_count: number } | null {
  const m = /^\s*(\d+)\s*(?:\/\s*(\d+)\s*)?$/.exec(text)
  if (!m) return null
  const no = Number(m[1])
  const total = m[2] != null ? Number(m[2]) : count
  if (no < 1 || total < 1) return null
  return { disc_no: no, disc_count: total }
}

/** changedFields のキー（disc は disc_no） */
function changedKey(key: AlbumKey): string {
  return key === 'disc' ? 'disc_no' : key
}

type TrackCol = 'title' | 'artist'
type Editing = { kind: 'album'; key: AlbumKey; text: string } | { kind: 'track'; row: number; col: TrackCol; text: string }

export interface DraftFormProps {
  draft: DiscDraft
  /** 候補を写した直後の値（直した欄の比較元） */
  base: DiscMetadata
  /** category の選択肢（ライブラリの写しにあるもの） */
  categories: string[]
  onChange: (d: DiscDraft) => void
  /** 🔍: 右のライブラリをこの値で検索した状態で開く */
  onSearch: (text: string, target: CopyTarget | null) => void
  /** 読み取りだけ（サーバで承認済み・配置済み）。欄を編集できず、貼り付けも出さない */
  readOnly?: boolean
}

function SearchButton({ text, onClick }: { text: string; onClick: () => void }) {
  return (
    <button
      type="button"
      className="find"
      disabled={text.trim() === ''}
      title={text.trim() === '' ? '空の欄は検索できません' : `ライブラリで「${text.trim()}」を検索`}
      aria-label="ライブラリで検索"
      onClick={(e) => {
        e.stopPropagation()
        onClick()
      }}
    >
      🔍
    </button>
  )
}

export function DraftForm({ draft, base, categories, onChange, onSearch, readOnly = false }: DraftFormProps) {
  const [albumSel, setAlbumSel] = useState<AlbumKey | null>(null)
  const [trackSel, setTrackSel] = useState<{ row: number; col: TrackCol } | null>(null)
  const [editingState, setEditing] = useState<Editing | null>(null)
  // 読み取りだけの間は編集中の欄を持たない（編集の途中で読み取りだけになったら、欄は文字に戻り、確定・
  // 取り消しの経路はどれも何もしない）。描画中に state は変えず、ここで導く
  // （読み取りだけの切り替えでは親が key を変えてこのフォームを作り直すので、外れたときに前の編集は戻らない）
  const editing = readOnly ? null : editingState
  const session = useRef(editSession())
  const albumRef = useRef<HTMLTableElement>(null)
  const tracksRef = useRef<HTMLTableElement>(null)
  const changed = changedFields(base, metadataFromDiscDraft(draft))
  const problems = validateDraft(draft)

  const startAlbum = (key: AlbumKey) => {
    setAlbumSel(key)
    if (readOnly) return
    session.current.start()
    setEditing({ kind: 'album', key, text: albumText(draft, key) })
  }
  const startTrack = (row: number, col: TrackCol) => {
    setTrackSel({ row, col })
    if (readOnly) return
    session.current.start()
    setEditing({ kind: 'track', row, col, text: draft.tracks[row]?.[col] ?? '' })
  }
  const refocus = (e: Editing) => (e.kind === 'album' ? albumRef : tracksRef).current?.focus()

  const commit = () => {
    if (editing == null) return
    const v = editing.text
    if (editing.kind === 'album') {
      if (editing.key === 'disc') {
        const p = parseDisc(v, draft.disc_count)
        if (p != null) onChange({ ...draft, ...p })
      } else if (editing.key === 'category') {
        onChange({ ...draft, category: v.trim() === '' ? null : v })
      } else {
        onChange({ ...draft, [editing.key]: v })
      }
    } else {
      const { row, col } = editing
      onChange({ ...draft, tracks: draft.tracks.map((t, i) => (i === row ? { ...t, [col]: v } : t)) })
    }
    setEditing(null)
    refocus(editing)
  }
  const cancel = () => {
    if (editing == null) return
    setEditing(null)
    refocus(editing)
  }
  const inputKeys = (e: KeyboardEvent) => {
    const a = session.current.key(e.key)
    if (a != null) e.preventDefault()
    if (a === 'commit') commit()
    else if (a === 'cancel') cancel()
  }
  const inputBlur = () => {
    if (session.current.blur() === 'commit') commit()
  }
  const textInput = (label: string, text: string, setText: (t: string) => void, placeholder?: string) => (
    <input
      type="text"
      aria-label={label}
      autoFocus
      value={text}
      placeholder={placeholder}
      onChange={(e) => setText(e.target.value)}
      onKeyDown={inputKeys}
      onBlur={inputBlur}
    />
  )

  const albumKeys = (e: KeyboardEvent) => {
    if (editing != null) return
    const i = albumSel == null ? -1 : ALBUM_ROWS.findIndex((r) => r.key === albumSel)
    if (e.key === 'ArrowDown') {
      e.preventDefault()
      setAlbumSel(ALBUM_ROWS[Math.min(ALBUM_ROWS.length - 1, i + 1)]!.key)
    } else if (e.key === 'ArrowUp') {
      e.preventDefault()
      setAlbumSel(ALBUM_ROWS[Math.max(0, i - 1)]!.key)
    } else if ((e.key === 'Enter' || e.key === 'F2') && albumSel != null) {
      e.preventDefault()
      startAlbum(albumSel)
    } else if (e.key === 'Escape') {
      setAlbumSel(null)
    }
  }
  const trackKeys = (e: KeyboardEvent) => {
    if (editing != null) return
    const n = draft.tracks.length
    const cur = trackSel ?? { row: -1, col: 'title' as TrackCol }
    if (e.key === 'ArrowDown') {
      e.preventDefault()
      setTrackSel({ row: Math.min(n - 1, cur.row + 1), col: cur.col })
    } else if (e.key === 'ArrowUp') {
      e.preventDefault()
      setTrackSel({ row: Math.max(0, cur.row - 1), col: cur.col })
    } else if (e.key === 'ArrowLeft' || e.key === 'ArrowRight') {
      if (trackSel == null) return
      e.preventDefault()
      setTrackSel({ row: trackSel.row, col: e.key === 'ArrowLeft' ? 'title' : 'artist' })
    } else if ((e.key === 'Enter' || e.key === 'F2') && trackSel != null) {
      e.preventDefault()
      startTrack(trackSel.row, trackSel.col)
    } else if (e.key === 'Escape') {
      setTrackSel(null)
    }
  }

  const albumValue = (r: AlbumRow): ReactNode => {
    const v = albumText(draft, r.key)
    if (r.key === 'category') return v === '' ? <span className="muted">（未分類 → _Unsorted）</span> : v
    return v === '' ? <span className="muted">（空）</span> : v
  }

  return (
    <div className="draft-form">
      {problems.length > 0 && (
        <p className="message error" role="alert">
          {problems.join('、')}（直すまで保存しません）
        </p>
      )}
      <table
        className="kv"
        ref={albumRef}
        tabIndex={0}
        onKeyDown={albumKeys}
        aria-label={readOnly ? 'アルバムの欄（読み取りだけ）' : 'アルバムの欄（ダブルクリックで編集）'}
      >
        <tbody>
          {ALBUM_ROWS.map((r) => {
            const isChanged = changed.has(changedKey(r.key))
            if (editing?.kind === 'album' && editing.key === r.key) {
              return (
                <tr key={r.key} className="selected editing">
                  <th>{r.label}</th>
                  <td colSpan={2}>
                    {r.key === 'category' ? (
                      <select
                        aria-label={r.label}
                        autoFocus
                        value={editing.text}
                        onChange={(e) => {
                          onChange({ ...draft, category: e.target.value === '' ? null : e.target.value })
                          setEditing(null)
                          albumRef.current?.focus()
                        }}
                        onKeyDown={(e) => {
                          if (e.key === 'Escape') cancel()
                        }}
                        onBlur={() => setEditing(null)}
                      >
                        <option value="">（未分類 → _Unsorted）</option>
                        {editing.text !== '' && !categories.includes(editing.text) && (
                          <option value={editing.text}>{editing.text}</option>
                        )}
                        {categories.map((c) => (
                          <option key={c} value={c}>
                            {c}
                          </option>
                        ))}
                      </select>
                    ) : (
                      textInput(r.label, editing.text, (t) => setEditing({ ...editing, text: t }), r.placeholder)
                    )}
                  </td>
                </tr>
              )
            }
            const baseText =
              r.key === 'disc' ? String(base.disc_no) : r.key === 'category' ? (base.category ?? '') : (base[r.key] ?? '')
            return (
              <tr
                key={r.key}
                className={[albumSel === r.key ? 'selected' : '', isChanged ? 'edited' : ''].join(' ')}
                title={isChanged ? `候補の値: ${baseText === '' ? '（空）' : baseText}` : undefined}
                onClick={(e) => {
                  if (e.detail >= 2) startAlbum(r.key)
                  else setAlbumSel(r.key)
                }}
              >
                <th>{r.label}</th>
                <td>{albumValue(r)}</td>
                <td className="tools">
                  {r.copy !== undefined && (
                    <SearchButton text={albumText(draft, r.key)} onClick={() => onSearch(albumText(draft, r.key), r.copy ?? null)} />
                  )}
                </td>
              </tr>
            )
          })}
        </tbody>
      </table>

      <table
        className="tracks"
        ref={tracksRef}
        tabIndex={0}
        onKeyDown={trackKeys}
        aria-label={readOnly ? '曲（読み取りだけ）' : '曲（ダブルクリックで編集）'}
      >
        <thead>
          <tr>
            <th className="no">#</th>
            <th className="dur">長さ</th>
            <th>タイトル</th>
            <th>アーティスト</th>
          </tr>
        </thead>
        <tbody>
          {draft.tracks.map((t, i) => (
            <tr key={t.number} className={trackSel?.row === i ? 'selected' : ''}>
              <td className="no">{t.number}</td>
              <td className="dur">{formatDuration(t.length_ms)}</td>
              {(['title', 'artist'] as const).map((col) => {
                const isChanged = changed.has(`tracks.${i}.${col}`)
                const isSel = trackSel?.row === i && trackSel.col === col
                if (editing?.kind === 'track' && editing.row === i && editing.col === col) {
                  return (
                    <td key={col} className="editing">
                      {textInput(
                        col === 'title' ? `${t.number} 曲目のタイトル` : `${t.number} 曲目のアーティスト`,
                        editing.text,
                        (text) => setEditing({ ...editing, text }),
                        col === 'artist' ? draft.album_artist : undefined,
                      )}
                    </td>
                  )
                }
                const value = t[col]
                const baseValue = base.tracks[i]?.[col] ?? ''
                // 空のアーティストはアルバムアーティスト（薄字で見せる）
                const shown =
                  value !== '' ? (
                    value
                  ) : col === 'artist' && draft.album_artist !== '' ? (
                    <span className="muted">{draft.album_artist}</span>
                  ) : (
                    <span className="muted">（空）</span>
                  )
                const searchText = value !== '' ? value : col === 'artist' ? draft.album_artist : ''
                return (
                  <td
                    key={col}
                    className={['cell', isSel ? 'cur' : '', isChanged ? 'edited' : ''].join(' ')}
                    title={isChanged ? `候補の値: ${baseValue === '' ? '（空）' : baseValue}` : undefined}
                    onClick={(e) => {
                      if (e.detail >= 2) startTrack(i, col)
                      else setTrackSel({ row: i, col })
                    }}
                  >
                    <span className="v">{shown}</span>
                    <SearchButton text={searchText} onClick={() => onSearch(searchText, { field: col, index: i })} />
                  </td>
                )
              })}
            </tr>
          ))}
        </tbody>
      </table>

      {!readOnly && <TracklistPaste draft={draft} onApply={onChange} />}
    </div>
  )
}

/** トラックリストの貼り付け（通販ページ等のテキスト → 曲名・アーティスト。Inbox と同じ解析） */
function TracklistPaste({ draft, onApply }: { draft: DiscDraft; onApply: (d: DiscDraft) => void }) {
  const [text, setText] = useState('')
  const [artistFirst, setArtistFirst] = useState(false)
  const [warnings, setWarnings] = useState<string[]>([])
  const apply = () => {
    const parsed = parseTracklist(text, { artistFirst })
    const r = applyTracklistToDisc(draft, parsed.tracks)
    onApply(r.draft)
    setWarnings([...parsed.warnings, ...r.warnings])
  }
  return (
    <details className="paste">
      <summary>トラックリストを貼り付け</summary>
      <p className="muted">
        通販ページ等のテキストを 1 行 1 曲で貼ります。行頭の番号（<code>1.</code> <code>01</code> <code>M-1</code>）と
        行末の時間は外し、<code>タイトル / アーティスト</code>（<code>／</code> <code>|</code> <code>-</code> も）で
        分けます。番号が無ければ上から 1, 2, … の曲に写します
      </p>
      <textarea
        aria-label="トラックリスト"
        rows={6}
        value={text}
        placeholder={'1. タイトル / アーティスト 4:32\n2. …'}
        onChange={(e) => setText(e.target.value)}
      />
      <div className="row">
        <button type="button" disabled={text.trim() === ''} onClick={apply}>
          曲に写す
        </button>
        <label>
          <input type="checkbox" checked={artistFirst} onChange={(e) => setArtistFirst(e.target.checked)} /> 区切りの左がアーティスト
        </label>
      </div>
      {warnings.length > 0 && (
        <ul className="warnings">
          {warnings.map((w, i) => (
            <li key={i}>{w}</li>
          ))}
        </ul>
      )}
    </details>
  )
}
