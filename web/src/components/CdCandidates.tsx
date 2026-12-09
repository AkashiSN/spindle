// CD 画面の候補（P4-20）。左に選択中の候補のジャケット（D-82。無ければ同じ寸法の空枠でレイアウトを
// 動かさない）、右に候補のラジオ一覧。
//
// 段の見出し（「③ 候補を選ぶ」と照会の要約）は CdView が持つ。長い説明は ⓘ（Hint）に畳む。
//
// 候補は MusicBrainz へのリンク・収録構成（DVD 付き / BD 付き / デジタルの別）・ディスクとの長さ差で
// 見分ける。CD 以外の medium に当たった候補は既定で畳む。まだ引いていない段があれば（`can_widen`）
// 「さらに広げて探す」を出す（D-64 追記 4）。

import { useState } from 'react'
import { Hint } from './Hint'
import type { CdLookupState } from '../hooks/useCdLookup'
import {
  candidateDetail,
  catnoMismatch,
  COPY_SCOPE_LABELS,
  discidSubmissionUrl,
  matchedByLabel,
  offersDiscidSubmission,
  releaseUrl,
  splitByMedium,
  type CopyScope,
  type ReleaseCandidate,
} from '../lib/cd'

/** 選択中の候補のジャケット。無い盤・取れない盤は同じ寸法の空枠 */
function Cover({ releaseId, coverBase }: { releaseId: string | null; coverBase: string }) {
  const [failed, setFailed] = useState<string | null>(null)
  if (releaseId == null || failed === releaseId) {
    return <div className="cd-cover empty" aria-hidden="true" />
  }
  return (
    <img
      className="cd-cover"
      src={`${coverBase}/${releaseId}`}
      alt="候補のジャケット"
      onError={() => setFailed(releaseId)}
    />
  )
}

function CandidateItem({
  c,
  index,
  checked,
  tocTracks,
  onSelect,
}: {
  c: ReleaseCandidate
  index: number
  checked: boolean
  tocTracks: { number: number; length_ms: number }[]
  onSelect: (i: number) => void
}) {
  return (
    <li>
      <label>
        <input type="radio" name="cd-candidate" checked={checked} onChange={() => onSelect(index)} />{' '}
        <strong>{c.artist}</strong> — {c.title}
        <span className={c.exact ? 'badge' : 'badge muted'}>{matchedByLabel(c)}</span>{' '}
        <a
          href={releaseUrl(c)}
          target="_blank"
          rel="noopener noreferrer"
          className="small"
          title="MusicBrainz のリリースのページを開く"
        >
          MusicBrainz で見る
        </a>
        <div className="muted small">{candidateDetail(c, tocTracks)}</div>
      </label>
    </li>
  )
}

/** `coverBase` はジャケットの API（PC 版の既定 `/api/cd/cover`。Mac は `/api/local/cd/cover`）。画像の URL は `${coverBase}/${releaseId}` */
export function CdCandidates({ cd, coverBase = '/api/cd/cover' }: { cd: CdLookupState; coverBase?: string }) {
  const { result } = cd
  const [showOther, setShowOther] = useState(false)
  // 別の結果になったら「CD 以外」は畳み直す（既定で隠すため。描画中に直す React の作法で、
  // effect にすると 1 回余計に描画される）
  const [shownFor, setShownFor] = useState(result)
  if (shownFor !== result) {
    setShownFor(result)
    setShowOther(false)
  }
  if (result == null) return null

  const split = splitByMedium(result.candidates)
  // 候補の番号は元の一覧のもの（選択は index で持つ）
  const indexOf = (c: ReleaseCandidate) => result.candidates.indexOf(c)
  const selected = cd.selected != null ? (result.candidates[cd.selected] ?? null) : null
  const otherOpen = showOther || (selected != null && split.other.includes(selected))
  const mismatch = catnoMismatch(selected, cd.typed)

  return (
    <>
      {result.notes.map((n) => (
        <p key={n} className="error">
          {n}
        </p>
      ))}
      {mismatch != null && (
        <p className="cd-catno-mismatch small" role="status">
          {mismatch}
        </p>
      )}
      {offersDiscidSubmission(result) && (
        <p className="muted small">
          この DiscID は MusicBrainz に未登録。候補を選んだら{' '}
          <a href={discidSubmissionUrl(result.discid, result.mb_toc)} target="_blank" rel="noopener noreferrer">
            MusicBrainz に DiscID を登録
          </a>
          しておくと次からは DiscID で当たる（ブラウザで登録）
        </p>
      )}
      <div className="cd-candidates-row">
        <Cover releaseId={selected?.release_id ?? null} coverBase={coverBase} />
        <div>
          {split.cd.length > 0 && (
            <ul className="cd-candidates">
              {split.cd.map((c) => (
                <CandidateItem
                  key={`${c.release_id}:${c.medium_position}`}
                  c={c}
                  index={indexOf(c)}
                  checked={cd.selected === indexOf(c)}
                  tocTracks={result.tracks}
                  onSelect={cd.select}
                />
              ))}
            </ul>
          )}
          {split.other.length > 0 && (
            <div className="cd-other">
              <label className="small">
                <input type="checkbox" checked={otherOpen} onChange={(e) => setShowOther(e.target.checked)} />{' '}
                CD 以外の媒体の候補も表示（{split.other.length} 件）
              </label>{' '}
              <Hint>デジタル配信・DVD・Blu-ray など、このドライブでは吸い出せない媒体に当たった候補</Hint>
              {otherOpen && (
                <ul className="cd-candidates">
                  {split.other.map((c) => (
                    <CandidateItem
                      key={`${c.release_id}:${c.medium_position}`}
                      c={c}
                      index={indexOf(c)}
                      checked={cd.selected === indexOf(c)}
                      tocTracks={result.tracks}
                      onSelect={cd.select}
                    />
                  ))}
                </ul>
              )}
            </div>
          )}
          {result.can_widen && (
            <div className="op-row">
              <button type="button" disabled={cd.busy} onClick={() => void cd.widen()}>
                さらに広げて探す
              </button>
              <Hint>TOC の近さでも探す。トラック長の違う別の盤が混ざるので、どれも違うときだけ使う</Hint>
            </div>
          )}
          {result.candidates.length > 0 && (
            <fieldset className="cd-copy-scope">
              <legend className="small">
                候補から写す範囲{' '}
                <Hint>
                  既定の「全部写す」はトラック名・アーティスト・レーベル・カタログ番号・JAN/UPC まで写す。
                  「最小限」にすると盤を見分けるのに要るものだけ（アルバム名・アルバムアーティスト・日付・
                  ディスク番号 / 枚数・MusicBrainz のリリース id）になり、トラック名は空のまま取り込まれる
                  （Inbox の承認画面で入れる）
                </Hint>
              </legend>
              {(Object.keys(COPY_SCOPE_LABELS) as CopyScope[]).map((scope) => (
                <label key={scope} className="small">
                  <input
                    type="radio"
                    name="cd-copy-scope"
                    checked={cd.copyScope === scope}
                    onChange={() => cd.setCopyScope(scope)}
                  />{' '}
                  {COPY_SCOPE_LABELS[scope]}
                </label>
              ))}
            </fieldset>
          )}
          {result.candidates.length > 0 && (
            <div className="op-row">
              <button type="button" disabled={cd.draft?.source === 'manual'} onClick={cd.startManual}>
                どれも違う（候補を使わない）
              </button>
              <Hint>
                候補を選ぶと ① と ② に名前が入る。どれも違うなら名前の無いまま取り込んで、Inbox の承認画面で入れる
              </Hint>
            </div>
          )}
        </div>
      </div>
    </>
  )
}
