// 真ん中の列: 左で選んだ盤。上から 照合の結論 → トラックごとの照合 → 候補（MusicBrainz）と品番・JAN →
// 下書きのフォーム。ほかの盤を取り込み中なら、その進み具合を上に小さく出す。
//
// 下書きの正はエージェントの draft.json。フォームは開いたときの下書きから作り、欄の入力を確定して
// （Enter・欄を離れる）1 秒で PUT する（保存ボタンは置かない。タブを閉じるときは待たずに送る）。ほかから保存された（rev が進んだ）下書きは、手元に保存していない
// 変更が無いときだけ取り込む。
//
// 照会は useCdLookup('/api/local/cd/lookup')（サーバの CD 画面と同じ reducer）。reducer の draft は使わず、
// 候補を選んだときにだけ下書きの base と metadata を候補で置き換える（直した欄があれば確かめる）。
// 盤を初めて開いたとき、下書きが空なら一度だけ自動で照会する
//
// 送信（SendPanel）: 送った盤は候補（MusicBrainz）を隠す（選び直せない。文字の修正だけ）。サーバで承認済み・
// 配置済みの盤は下書きを読み取りだけにし、自動保存の列に積まない。保存が 409 server_owned / sent で断られたら
// 競合の控え（conflictStore）には入れず、盤を取り直して理由を出し、フォームを取り直した下書きに戻す

import { useCallback, useEffect, useRef, useState, useSyncExternalStore, type MutableRefObject } from 'react'
import { ApiError } from '../api/client'
import { CdCandidates } from '../components/CdCandidates'
import { useCdLookup, type CdLookupState } from '../hooks/useCdLookup'
import {
  applyTyped,
  draftFromCandidate,
  emptyDraft,
  lookupHeadline,
  typedProblems,
  validateDraft,
  withTyped,
  type CopyScope,
  type DiscDraft,
  type DiscMetadata,
  type TypedIds,
} from '../lib/cd'
import type { RipProgress } from '../lib/cdRip'
import { formatDuration } from '../lib/format'
import {
  cancelRip,
  putDraft,
  recheck,
  type DiscDetail as Detail,
  type DiscSummary,
  type MethodTrack,
  type OffsetSource,
  type RecheckOutcome,
  type SendView,
} from './api'
import { DraftForm } from './DraftForm'
import { SendPanel, type SendActions } from './SendPanel'
import { libraryCheckNote } from './lib/trash'
import { ConflictStore, conflictRefetch, conflictReloaded, type Kept } from './lib/conflictStore'
import {
  EDGE_NOTE,
  RIP_STATE_LABELS,
  discError,
  failedLookupKinds,
  lookupFailureNote,
  ripProgressText,
  verdictHeadline,
} from './lib/discs'
import {
  changedFields,
  copyNotation,
  discDraftFromMetadata,
  fieldLabel,
  isEmptyMetadata,
  metadataFromDiscDraft,
  type CopyTarget,
} from './lib/draft'
import { newerRev, SaveQueues } from './lib/saveQueue'
import { discBadgeLabel, draftFormKey, publishedOnce, serverOwned } from './lib/send'

const OFFSET_SOURCE_LABELS: Record<OffsetSource, string> = {
  manual: '手動で指定',
  learned: 'この Mac で学習',
  table: 'AccurateRip の表',
  detected: '盤から検出',
  unknown: '不明',
}

const REPLACE_CONFIRM = '直した内容を候補で置き換えますか'

/** 弾かれた保存の内容。`rev` は弾かれたときの元の rev（読み込み直しが済んだかの目安） */
type DraftSnapshot = { form: DiscDraft; base: DiscMetadata; typed: TypedIds; rev: number }

/**
 * 下書きの保存の順番待ち（盤ごと・モジュールに 1 つ）。画面を開き直しても前の保存の後に並ぶので、
 * 閉じたときの保存が開き直した後の新しい保存を上書きしない。タブを閉じるときの保存も同じ列で版と順序を決める
 * （lib/saveQueue）。job は reject しないこと
 */
const saveQueues = new SaveQueues()

function enqueueSave(id: string, job: () => Promise<void>, onDropped?: () => void): void {
  saveQueues.enqueue(id, job, onDropped)
}

/**
 * 保存が draft_conflict で弾かれた盤の、その画面の内容（盤ごとに積む。上書きしない）。画面を閉じた後・
 * 開き直した後に弾かれた分も、いまその盤を開いている画面へ知らせる（購読）
 */
const conflicts = new ConflictStore<DraftSnapshot>()

function isDraftConflict(e: unknown): boolean {
  return e instanceof ApiError && e.code === 'draft_conflict'
}

/** 送信の状態による断り（サーバで承認済み・送った盤の候補の変更）。競合ではないので控えに入れない */
function isSendRefusal(e: unknown): e is ApiError {
  return e instanceof ApiError && (e.code === 'server_owned' || e.code === 'sent')
}

/** 控えの値（`changedFields` のキーで引く）。空は「（空）」 */
function snapshotValue(m: DiscMetadata, key: string): string {
  const t = /^tracks\.(\d+)\.(title|artist)$/.exec(key)
  const v = t ? m.tracks[Number(t[1])]?.[t[2] as 'title' | 'artist'] : (m as unknown as Record<string, unknown>)[key]
  const text = v == null ? '' : String(v)
  return text === '' ? '（空）' : text
}

/** 自動の照会を済ませた盤（この画面を開いている間。開き直しで何度も引かない） */
const autoLooked = new Set<string>()

function methodText(m: MethodTrack | null): string {
  if (m == null) return '—'
  return m.matched ? `一致（${m.confidence}）` : '不一致'
}

function recheckMessage(r: RecheckOutcome): string {
  if (r.outcome === 'repaired') return `照合した音声で FLAC を作り直しました: ${verdictHeadline(r.verdict.verdict).text}`
  if (r.outcome === 'updated') return `照合し直しました: ${verdictHeadline(r.verdict).text}`
  return '照合し直しました（結果は変わりません）'
}

type SaveState = { kind: 'idle' } | { kind: 'saving' } | { kind: 'saved' } | { kind: 'error'; text: string }

export interface DiscPaneProps {
  detail: Detail
  /** いま取り込み中の盤（この盤以外なら上に小さく進み具合を出す） */
  ripping: DiscSummary | null
  progress: Record<string, RipProgress>
  categories: string[]
  /** CD 取り込みの機能（取り込み直す・照合し直す等）を使えない理由 */
  cdUnavailable: string | null
  onSearch: (text: string, target: CopyTarget | null) => void
  /** 右のライブラリの「表記を写す」をこの盤の下書きへ届ける口 */
  copyRef: MutableRefObject<((t: CopyTarget, value: string) => void) | null>
  onSelect: (id: string) => void
  onRerip: (id: string) => Promise<void>
  /** 開いている盤を取り直す（取得中ならまとめる）。取得が終わると解決し、成功なら true */
  onReload: () => Promise<boolean>
  /** 送信の待ち行列の進み具合 */
  sendView: SendView | null
  sendActions: SendActions
  /** 削除待ちが保持される日数 */
  retentionDays: number
  /** 盤が削除待ちへ移った（一覧と削除待ちを取り直す） */
  onTrashed: () => void
}

export function DiscPane({
  detail,
  ripping,
  progress,
  categories,
  cdUnavailable,
  onSearch,
  copyRef,
  onSelect,
  onRerip,
  onReload,
  sendView,
  sendActions,
  retentionDays,
  onTrashed,
}: DiscPaneProps) {
  const id = detail.summary.id
  const s = detail.summary
  /** サーバで承認済み・配置済み: 下書きは読み取りだけ */
  const readOnly = serverOwned(s.send)
  /** 一度でも公開された盤（候補を選び直せない。公開の前に止まった盤は選び直せる） */
  const sentOnce = publishedOnce(s.send)
  const [form, setForm] = useState<DiscDraft>(() => discDraftFromMetadata(detail.draft.metadata, detail.tracks))
  const [base, setBase] = useState<DiscMetadata>(detail.draft.base)
  const [typed, setTypedState] = useState<TypedIds>(detail.draft.typed)
  const [knownRev, setKnownRev] = useState(detail.draft.rev)
  /** 保存の元にした rev（base_rev）。保存の順番待ちの中で読むので ref。保存が通るたび・下書きを取り込むたびに進む */
  const baseRev = useRef(detail.draft.rev)
  /** 利用者の変更の通し番号と、保存し終えた番号（違えば保存していない変更がある） */
  const [edit, setEdit] = useState(0)
  const [saved, setSaved] = useState(0)
  const [inFlight, setInFlight] = useState(0)
  const [save, setSave] = useState<SaveState>({ kind: 'idle' })
  /** 保存が draft_conflict で弾かれた内容（この盤の分。当て直すか捨てるかを利用者が選ぶ） */
  const kept = useSyncExternalStore(
    useCallback((fn: () => void) => conflicts.subscribe(detail.summary.id, fn), [detail.summary.id]),
    () => conflicts.get(detail.summary.id),
  )
  const [busy, setBusy] = useState<'recheck' | 'cancel' | 'rerip' | null>(null)
  const [notice, setNotice] = useState<{ kind: 'info' | 'error'; text: string } | null>(null)
  /** 保存が送信の状態で断られた理由（server_owned / sent） */
  const [refusal, setRefusal] = useState<string | null>(null)
  /** 断られた後、取り直した下書きでフォームを置き換える */
  const resetPending = useRef(false)
  const cd = useCdLookup('/api/local/cd/lookup')

  // ほかから保存された下書き（rev が進んだ）は、保存していない変更が無いときだけ取り込む。
  // 自分の保存より前に取りに行った詳細（rev が古い）は取り込まない
  if (detail.draft.rev > knownRev && edit === saved && inFlight === 0) {
    setKnownRev(detail.draft.rev)
    setForm(discDraftFromMetadata(detail.draft.metadata, detail.tracks))
    setBase(detail.draft.base)
    setTypedState(detail.draft.typed)
  }

  // 取り込んだ下書きの rev を保存の元にする（自分の保存はその場で進める）
  useEffect(() => {
    baseRev.current = knownRev
  }, [knownRev])

  // reducer の品番・JAN（候補の食い違いの注意と「さらに広げて探す」が使う）をいつも手元に揃える
  const setCdTyped = cd.setTyped
  useEffect(() => setCdTyped(typed), [setCdTyped, typed])

  const change = useCallback((next: DiscDraft | ((d: DiscDraft) => DiscDraft)) => {
    setForm(next)
    setEdit((n) => n + 1)
  }, [])

  // ---------------------------------------------------------------- 自動保存（確定して 1 秒）
  const latest = useRef({ form, base, typed, edit })
  useEffect(() => {
    latest.current = { form, base, typed, edit }
  })
  const problems = validateDraft(form)

  /** 保存が弾かれた（ほかの画面が先に保存した）。この画面の内容を控えて、下書きを読み込み直す */
  const onReloadRef = useRef(onReload)
  useEffect(() => {
    onReloadRef.current = onReload
  })
  const onConflict = useCallback(() => {
    const cur = latest.current
    const mine: DraftSnapshot = { form: cur.form, base: cur.base, typed: cur.typed, rev: baseRev.current }
    // 保存していない変更は控えに移したので、読み込み直した下書きを取り込めるようにする
    // （この画面がもう閉じていれば何もしない。控えは開いている画面が受け取る）
    setSaved(cur.edit)
    setSave({ kind: 'idle' })
    conflicts.add(id, mine)
  }, [id])

  // 控えがあり、まだその控えより新しい下書きを読めていなければ取り直す（開く前に積まれた控えも、この画面・
  // 閉じた画面の保存が弾かれた分も）。取得中は待ち（取得側が 1 本にまとめるので、遅い応答も捨てられない）、
  // 終わってまだ古ければ少しおいて取り直す（成功なら 0.5 秒、失敗なら 2 秒）。読めたら「当て直す / 捨てる」が出る
  /** 取り直しが進行中か（取得中・終わった後の間隔の間）。ref にして、終わったら refetchTick で判断をやり直す */
  const refetching = useRef(false)
  const [refetchTick, setRefetchTick] = useState(0)
  useEffect(() => {
    const decision = conflictRefetch(
      kept.map((k) => k.value.rev),
      detail.draft.rev,
      refetching.current,
    )
    if (decision !== 'fetch') return
    refetching.current = true
    void Promise.resolve(onReloadRef.current()).then((ok) => {
      setTimeout(
        () => {
          refetching.current = false
          setRefetchTick((n) => n + 1)
        },
        ok === false ? 2000 : 500,
      )
    })
  }, [detail, kept, refetchTick])

  /** 保存が送信の状態で断られた。保存していない変更は捨て、盤を取り直してその下書きに戻す */
  const onRefused = useCallback((e: ApiError) => {
    // 並んだまま送っていない保存も捨てる。effect を待つと、この job の完了で次の保存が先に走るので、ここで世代を進める
    saveQueues.bumpEpoch(id)
    setSaved(latest.current.edit)
    setSave({ kind: 'idle' })
    setRefusal(e.message)
    resetPending.current = true
    void onReloadRef.current()
  }, [id])

  const flush = useCallback(() => {
    const snap = latest.current
    setInFlight((n) => n + 1)
    setSave({ kind: 'saving' })
    enqueueSave(
      id,
      async () => {
        try {
          const d = await putDraft(id, {
            metadata: metadataFromDiscDraft(snap.form),
            base: snap.base,
            typed: snap.typed,
            base_rev: baseRev.current,
          })
          baseRev.current = newerRev(baseRev.current, d.rev)
          setKnownRev((cur) => newerRev(cur, d.rev))
          setSaved((cur) => Math.max(cur, snap.edit))
          setRefusal(null)
          setSave(latest.current.edit === snap.edit ? { kind: 'saved' } : { kind: 'saving' })
        } catch (e) {
          if (isDraftConflict(e)) onConflict()
          else if (isSendRefusal(e)) onRefused(e)
          else setSave({ kind: 'error', text: `保存できませんでした: ${discError(e)}（5 秒後にもう一度保存します）` })
        } finally {
          setInFlight((n) => n - 1)
        }
      },
      // タブを閉じるときの保存に置き換えられた（送らない）
      () => setInFlight((n) => n - 1),
    )
  }, [id, onConflict, onRefused])

  const dirty = edit !== saved
  const valid = problems.length === 0
  // 読み取りだけの間は保存しない（自動保存の列に積まない）
  useEffect(() => {
    if (!dirty || !valid || readOnly) return
    const t = setTimeout(flush, 1000)
    return () => clearTimeout(t)
  }, [dirty, valid, readOnly, edit, flush])
  // 保存に失敗したら 5 秒後にもう一度
  const failed = save.kind === 'error'
  useEffect(() => {
    if (!failed || !dirty || !valid || readOnly) return
    const t = setTimeout(flush, 5000)
    return () => clearTimeout(t)
  }, [failed, dirty, valid, readOnly, flush])

  // 保存が断られた後・読み取りだけになったのに保存していない変更が残っているときは、今の下書きでフォームを
  // 置き換える（保存済みの番号を今の変更の番号に揃えるので、次の実行では何もしない）
  useEffect(() => {
    if (!resetPending.current && !(readOnly && edit !== saved)) return
    resetPending.current = false
    // 捨てた変更の、並んだまま送っていない保存も送らない（世代を進める）
    saveQueues.bumpEpoch(id)
    baseRev.current = detail.draft.rev
    setKnownRev(detail.draft.rev)
    setForm(discDraftFromMetadata(detail.draft.metadata, detail.tracks))
    setBase(detail.draft.base)
    setTypedState(detail.draft.typed)
    setSaved(edit)
  }, [id, detail, readOnly, edit, saved])

  // 読み取りだけになったら、並んだまま送っていない保存を送らない（世代を進める）。サーバで差し戻されて
  // 読み取りだけが外れた後に、その保存が古い base_rev で通ってしまわないように
  useEffect(() => {
    if (readOnly) saveQueues.bumpEpoch(id)
  }, [id, readOnly])

  // 別の盤へ移る・画面を閉じるときに、保存していない変更を送っておく（盤ごとの順番待ちに載せるので、
  // 開き直した画面の保存と順序が入れ替わらない。弾かれたら控えを残し、次に開いたときに出す）
  const pending = useRef({ dirty: dirty && !readOnly, valid })
  useEffect(() => {
    pending.current = { dirty: dirty && !readOnly, valid }
  })
  useEffect(
    () => () => {
      const p = pending.current
      const snap = latest.current
      if (!(p.dirty && p.valid)) return
      enqueueSave(id, async () => {
        try {
          await putDraft(id, {
            metadata: metadataFromDiscDraft(snap.form),
            base: snap.base,
            typed: snap.typed,
            base_rev: baseRev.current,
          })
        } catch (e) {
          if (isDraftConflict(e))
            conflicts.add(id, { form: snap.form, base: snap.base, typed: snap.typed, rev: baseRev.current })
          // ほかの失敗は画面から外れた後なので出す場所が無い（次に開いたとき保存前の下書きに戻る）
        }
      })
    },
    [id],
  )

  // タブを閉じる・再読み込みする（画面が外れる前にページごと消える）ときも、保存していない変更を送る。
  // 1 秒の待ちを待たずに keepalive で送る（ページが消えても要求は最後まで届く）。届くかは保証されない。
  // 版と順序は通常の保存と同じ列で決める: 送信中の保存（base N）があれば base N+1 で送り、まだ送っていない
  // 保存はこれに置き換える（lib/saveQueue）。送信中の保存が失敗すれば 409 で弾かれうるが、受け入れる。
  // pagehide と beforeunload の両方が来ても同じ変更は 1 回だけ送る。ページが戻ってきた（bfcache）ときは
  // 保存の結果を取り込む。弾かれたら捨てる（次に開いたとき保存前の下書きに戻る）
  const leaveSent = useRef(-1)
  useEffect(() => {
    const onLeave = () => {
      const p = pending.current
      const snap = latest.current
      if (!(p.dirty && p.valid) || leaveSent.current === snap.edit) return
      leaveSent.current = snap.edit
      saveQueues.sendNow(id, baseRev.current, async (base_rev) => {
        try {
          const d = await putDraft(
            id,
            {
              metadata: metadataFromDiscDraft(snap.form),
              base: snap.base,
              typed: snap.typed,
              base_rev,
            },
            { keepalive: true },
          )
          baseRev.current = newerRev(baseRev.current, d.rev)
          setKnownRev((cur) => newerRev(cur, d.rev))
          setSaved((cur) => Math.max(cur, snap.edit))
          if (latest.current.edit === snap.edit) setSave({ kind: 'saved' })
        } catch {
          // ページが消えた後なので出す場所が無い
        }
      })
    }
    window.addEventListener('pagehide', onLeave)
    window.addEventListener('beforeunload', onLeave)
    return () => {
      window.removeEventListener('pagehide', onLeave)
      window.removeEventListener('beforeunload', onLeave)
    }
  }, [id])

  const reapplyMine = (k: Kept<DraftSnapshot>) => {
    conflicts.remove(id, k.key)
    setBase(k.value.base)
    setTypedState(k.value.typed)
    change(k.value.form)
  }
  const discardMine = (k: Kept<DraftSnapshot>) => {
    conflicts.remove(id, k.key)
  }

  // ---------------------------------------------------------------- 「表記を写す」
  useEffect(() => {
    if (readOnly) return
    copyRef.current = (t, value) => change((d) => copyNotation(d, t, value))
    return () => {
      copyRef.current = null
    }
  }, [copyRef, change, readOnly])

  // ---------------------------------------------------------------- 照会と候補
  const lookupExtra = useCallback(
    (refresh: boolean) => withTyped({ isrcs: detail.ids.isrcs, mcn: detail.ids.mcn, refresh }, latest.current.typed),
    [detail.ids],
  )
  const lookupToc = cd.lookupToc
  const toc = detail.toc
  // 初めて開いた盤で下書きが空なら一度だけ照会する
  useEffect(() => {
    if (cdUnavailable != null || autoLooked.has(id) || sentOnce) return
    autoLooked.add(id)
    if (isEmptyMetadata(detail.draft.metadata)) void lookupToc(toc, lookupExtra(false))
    // 開いたときに 1 回だけ
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [id])

  /** 候補（か空）で base と metadata を置き換える。category は候補に無いので今の値を残す */
  const replaceWith = useCallback(
    (d: DiscDraft) => {
      const next = { ...d, category: latest.current.form.category }
      setBase(metadataFromDiscDraft(next))
      change(next)
    },
    [change],
  )
  const hasEdits = () => changedFields(latest.current.base, metadataFromDiscDraft(latest.current.form)).size > 0

  // 照会の結果が来たら: 下書きが空で候補が 1 つに決まっていればそれを写す。下書きがあるなら、
  // 同じリリースの候補に印を付ける（無ければ「どれも違う」の状態にして、ほかの候補を選んだように見せない）
  const lastResult = useRef(cd.result)
  const { result, selected, draft: cdDraft, select: cdSelect, startManual: cdStartManual } = cd
  useEffect(() => {
    if (result == null || result === lastResult.current) return
    lastResult.current = result
    const f = latest.current.form
    if (isEmptyMetadata(metadataFromDiscDraft(f))) {
      if (selected != null && cdDraft != null) replaceWith(cdDraft)
      return
    }
    const match = result.candidates.findIndex((c) => c.release_id === f.release_id && c.medium_position === f.disc_no)
    if (match >= 0) cdSelect(match)
    else if (selected != null) cdStartManual()
  }, [result, selected, cdDraft, cdSelect, cdStartManual, replaceWith])

  const candidateDraft = (index: number, scope: CopyScope): DiscDraft | null => {
    const c = result?.candidates[index]
    if (result == null || c == null) return null
    return applyTyped(draftFromCandidate(c, result.tracks, scope), c, typed, scope)
  }
  const wrapped: CdLookupState = {
    ...cd,
    // 「どれも違う」の押せる / 押せないは手元の下書きで決める
    draft: form,
    typed,
    select: (index) => {
      const d = candidateDraft(index, cd.copyScope)
      if (d == null) return
      if (hasEdits() && !window.confirm(REPLACE_CONFIRM)) return
      cdSelect(index)
      replaceWith(d)
    },
    setCopyScope: (scope) => {
      if (scope === cd.copyScope) return
      const d = selected != null ? candidateDraft(selected, scope) : null
      if (d != null && hasEdits() && !window.confirm(REPLACE_CONFIRM)) return
      cd.setCopyScope(scope)
      if (d != null) replaceWith(d)
    },
    startManual: () => {
      if (hasEdits() && !window.confirm(REPLACE_CONFIRM)) return
      cdStartManual()
      replaceWith(applyTyped(emptyDraft(detail.tracks), null, typed, cd.copyScope))
    },
  }

  /** 品番・JAN の欄（D-94）: 候補の値に入力を重ね直す（サーバの CD 画面と同じ扱い） */
  const changeTyped = (t: TypedIds) => {
    setTypedState(t)
    const chosen = cd.chosen
    const raw = chosen != null && result != null ? draftFromCandidate(chosen, result.tracks, cd.copyScope) : null
    change((f) =>
      applyTyped(
        { ...f, catalog_number: raw?.catalog_number ?? '', barcode: raw?.barcode ?? '', label: raw != null ? raw.label : f.label },
        chosen,
        t,
        cd.copyScope,
      ),
    )
  }
  const typedErrors = typedProblems(typed)

  // ---------------------------------------------------------------- 操作
  const run = async (kind: 'recheck' | 'cancel' | 'rerip', f: () => Promise<string | null>) => {
    setBusy(kind)
    setNotice(null)
    try {
      const text = await f()
      if (text != null) setNotice({ kind: 'info', text })
    } catch (e) {
      setNotice({ kind: 'error', text: discError(e) })
    } finally {
      setBusy(null)
      void onReload()
    }
  }
  const doRecheck = () => void run('recheck', async () => recheckMessage(await recheck(id)))
  const doCancel = () => {
    if (!window.confirm('取り込みを取り消しますか（作業中のファイルは消え、盤は「取り消し」になります）')) return
    void run('cancel', async () => {
      await cancelRip(id)
      return null
    })
  }
  const doRerip = () => {
    if (s.state === 'done' && !window.confirm('この盤を新しい盤として取り込み直しますか（いまの取り込みは残ります）')) return
    void run('rerip', async () => {
      await onRerip(id)
      return null
    })
  }

  const ripNow = s.state === 'reading' || s.state === 'encoding'
  const failedKinds = failedLookupKinds(detail.verdict, detail.report)
  const failureNote = lookupFailureNote(failedKinds)
  const other = ripping != null && ripping.id !== id ? ripping : null
  const myProgress = progress[id] ?? detail.progress
  const lengths = new Map(detail.tracks.map((t) => [t.number, t.length_ms]))
  const isrcCount = detail.ids.isrcs.filter((v) => v != null).length

  return (
    <div className="disc-pane">
      {other != null && (
        <button type="button" className="other-rip" onClick={() => onSelect(other.id)}>
          ● 取り込み中: {other.album || '（アルバム名なし）'} —{' '}
          {progress[other.id] != null ? ripProgressText(progress[other.id]!, other.track_count) : '開始を待っています'}
        </button>
      )}

      <div className="pane-head">
        <h2>
          {form.album.trim() || '（アルバム名なし）'}
          <span className="sub">{form.album_artist.trim()}</span>
        </h2>
        <span className={`state state-${s.state}`}>{discBadgeLabel(s)}</span>
        <span className="spacer" />
        {cdUnavailable == null && ripNow && (
          <button type="button" onClick={doCancel} disabled={busy != null}>
            {busy === 'cancel' ? '取り消しています…' : '取り消す'}
          </button>
        )}
        {cdUnavailable == null && !ripNow && (
          <button type="button" onClick={doRerip} disabled={busy != null} title="ドライブに入っている盤を新しい盤として取り込みます">
            {busy === 'rerip' ? '始めています…' : '取り込み直す'}
          </button>
        )}
        {cdUnavailable == null && s.state === 'done' && (
          <button type="button" onClick={doRecheck} disabled={busy != null} title="盤なしで、保存した取り込みを AccurateRip / CTDB と照合し直します">
            {busy === 'recheck' ? '照合し直しています…' : '照合し直す'}
          </button>
        )}
      </div>
      {notice && <p className={notice.kind === 'error' ? 'message error' : 'message'}>{notice.text}</p>}

      {/* 照合の結論 */}
      <section className="verdict-box">
        {ripNow && (
          <p className="ripping" aria-live="polite">
            ● {myProgress != null ? ripProgressText(myProgress, s.track_count) : '開始を待っています'}
          </p>
        )}
        {(s.state === 'failed' || s.state === 'interrupted' || s.state === 'cancelled') && (
          <p className="message error">
            {RIP_STATE_LABELS[s.state]}
            {s.error ? `: ${s.error}` : ''}。盤を入れたまま「取り込み直す」を押すと、新しい盤として取り込み直します
          </p>
        )}
        {s.state === 'done' &&
          (detail.verdict != null ? (
            <>
              <p className={`headline tone-${verdictHeadline(detail.verdict.verdict).tone}`}>
                {verdictHeadline(detail.verdict.verdict).text}
              </p>
              {failureNote != null && <p className="message warn">{failureNote}</p>}
              <p className="note">{EDGE_NOTE}</p>
            </>
          ) : (
            <p className="message warn">照合の結果がありません。「照合し直す」で照合できます</p>
          ))}
        {detail.verdict != null && detail.verdict.tracks.length > 0 && (
          <table className="checks">
            <thead>
              <tr>
                <th className="no">#</th>
                <th className="dur">長さ</th>
                <th>CTDB</th>
                <th>AccurateRip</th>
                <th>結果</th>
              </tr>
            </thead>
            <tbody>
              {detail.verdict.tracks.map((t) => (
                <tr key={t.number} className={t.ok ? '' : 'ng'}>
                  <td className="no">{t.number}</td>
                  <td className="dur">{formatDuration(lengths.get(t.number) ?? null)}</td>
                  <td>{methodText(t.ctdb)}</td>
                  <td>{methodText(t.accuraterip)}</td>
                  <td>{t.ok ? '✓' : '✗'}</td>
                </tr>
              ))}
            </tbody>
          </table>
        )}
        {detail.report != null && (
          <p className="note">
            読み取りオフセット {detail.report.read_offset}（{OFFSET_SOURCE_LABELS[detail.report.offset_source]}）・吸い出し{' '}
            {detail.report.attempts} 回
            {detail.report.repaired_words != null ? `・CTDB で ${detail.report.repaired_words} 語を修復` : ''}
            {detail.report.drive != null ? `・${detail.report.drive}` : ''}
          </p>
        )}
      </section>

      <SendPanel
        summary={s}
        view={sendView}
        actions={sendActions}
        draftUnsaved={dirty || inFlight > 0}
        onReload={() => void onReload()}
        retentionDays={retentionDays}
        onTrashed={onTrashed}
      />
      {libraryCheckNote(s.send) != null && <p className="note warn">{libraryCheckNote(s.send)}</p>}

      {/* 候補（MusicBrainz）と品番・JAN。送った盤は選び直せないので隠す */}
      {sentOnce ? (
        <p className="note">サーバへ送った盤は MusicBrainz の候補を選び直せません（下書きの文字の修正だけできます）</p>
      ) : (
        <section className="candidates">
          <div className="sect-head">
            <h3>候補（MusicBrainz）</h3>
            <span className="note">
              {result != null ? lookupHeadline(result) : cd.busy ? 'MusicBrainz に照会しています…' : '未照会'}
            </span>
            <span className="spacer" />
            <button type="button" disabled={cd.busy} onClick={() => void lookupToc(toc, lookupExtra(true))}>
              {cd.busy ? '照会しています…' : result == null ? 'MusicBrainz に照会' : '照会し直す'}
            </button>
          </div>
          <form
            className="typed"
            onSubmit={(e) => {
              e.preventDefault()
              void lookupToc(toc, lookupExtra(true))
            }}
          >
            <label>
              品番{' '}
              <input
                type="text"
                size={14}
                placeholder="UPCJ-9001"
                value={typed.catno}
                onChange={(e) => changeTyped({ ...typed, catno: e.target.value })}
              />
            </label>
            <label>
              JAN/UPC{' '}
              <input
                type="text"
                inputMode="numeric"
                size={14}
                placeholder="4988031278079"
                value={typed.barcode}
                onChange={(e) => changeTyped({ ...typed, barcode: e.target.value })}
              />
            </label>
            <button
              type="submit"
              disabled={cd.busy || typedErrors.length > 0 || (typed.catno.trim() === '' && typed.barcode.trim() === '')}
            >
              品番で照会
            </button>
            {typedErrors.length > 0 && <span className="message error">{typedErrors.join('、')}</span>}
          </form>
          <p className="note">
            盤の帯・背の品番と JAN は版を探すのに使い、候補が別の版でも入れた値が残ります。盤から読んだ ISRC{' '}
            {isrcCount} 曲分{detail.ids.mcn != null ? `・MCN ${detail.ids.mcn}` : '・MCN なし'}も照会に使います
          </p>
          {cd.error != null && <p className="message error">{cd.error}</p>}
          <div className="cd-wrap">
            <CdCandidates cd={wrapped} coverBase="/api/local/cd/cover" />
          </div>
        </section>
      )}

      {/* 下書き */}
      <section className="draft">
        <div className="sect-head">
          <h3>下書き</h3>
          <span className="note" aria-live="polite">
            {save.kind === 'saving' ? '保存しています…' : save.kind === 'saved' && !dirty ? '保存しました' : ''}
          </span>
        </div>
        {kept.map((k) => (
          <ConflictNote
            key={k.key}
            mine={metadataFromDiscDraft(k.value.form)}
            current={metadataFromDiscDraft(form)}
            reloaded={conflictReloaded(k.value.rev, detail.draft.rev)}
            onReapply={() => reapplyMine(k)}
            onDiscard={() => discardMine(k)}
          />
        ))}
        {refusal != null && (
          <p className="message error" role="alert">
            {refusal}
          </p>
        )}
        {readOnly && refusal == null && (
          <p className="note">サーバで承認済みのため、下書きは読み取りだけです</p>
        )}
        {save.kind === 'error' && (
          <p className="message error" role="alert">
            {save.text}
          </p>
        )}
        <DraftForm
          key={draftFormKey(id, readOnly)}
          draft={form}
          base={base}
          categories={categories}
          onChange={change}
          onSearch={onSearch}
          readOnly={readOnly}
        />
      </section>
    </div>
  )
}


/** 保存が弾かれたときの知らせ。この画面の内容のうち、読み込み直した下書きと違う欄を見せる */
function ConflictNote({
  mine,
  current,
  reloaded,
  onReapply,
  onDiscard,
}: {
  mine: DiscMetadata
  current: DiscMetadata
  /** 読み込み直した下書きをフォームに取り込み終えた */
  reloaded: boolean
  onReapply: () => void
  onDiscard: () => void
}) {
  const keys = [...changedFields(current, mine)]
  if (!reloaded) {
    return (
      <div className="conflict" role="alert">
        <p>ほかの画面で下書きが保存されました。読み込み直しています…</p>
      </div>
    )
  }
  return (
    <div className="conflict" role="alert">
      <p>ほかの画面で下書きが保存されました。読み込み直しました</p>
      {keys.length > 0 ? (
        <>
          <p className="note">保存できなかったこの画面の変更（当て直すと次の欄がこの値になります）:</p>
          <ul>
            {keys.map((k) => (
              <li key={k}>
                {fieldLabel(k)}: {snapshotValue(mine, k)}
              </li>
            ))}
          </ul>
        </>
      ) : (
        <p className="note">この画面の内容は読み込み直した下書きと同じです</p>
      )}
      <div className="row">
        {keys.length > 0 && (
          <button type="button" onClick={onReapply}>
            この画面の変更を当て直す
          </button>
        )}
        <button type="button" onClick={onDiscard}>
          {keys.length > 0 ? '捨てる' : '閉じる'}
        </button>
      </div>
    </div>
  )
}
