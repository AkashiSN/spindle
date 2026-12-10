// 左の「取り込んだ盤」と真ん中の盤の詳細、ドライブの帯の状態。SSE（useLocalEvents）で更新する。
//
// - disc: 一覧の 1 件を差し替える（無い盤なら先頭に足して一覧も取り直す）。開いている盤なら詳細も取り直す。
//   盤の状態が変わるのはこの出来事だけ（Mac には Place の進捗が無く、取り込みは disc の Done / Failed などで終わる）
// - progress: 取り込み中の盤の進み具合（相は progress の phase から）
// - draft_saved / send_changed: 状態を持たないので、その盤を取り直して一覧の 1 件と（開いていれば）詳細を差し替える
// - send: 送信の待ち行列の進み具合（SendView）をそのまま差し替える
// - trash_changed: 削除待ちと一覧を取り直す（盤が削除待ちへ移る・戻る。開いていた盤が無くなれば選択を外す）
// - resync / 繋がった: 一覧・開いている盤・ドライブ（/api/local/status）・送信の進み具合（/api/local/send）を取り直す
//
// 古い応答で新しい状態を上書きしない: 出来事と取得の始まりに通し番号（tick）を振り、盤ごと・ドライブごとに
// 「いま見えている状態がいつの時点のものか」を覚える（lib/freshness.ts）。取得の応答は、始めた時点がそれより
// 新しいときだけ当てる。一覧の行・進捗・ドライブは別々に持つ（progress の出来事は進捗だけを新しくする）

import { useCallback, useEffect, useRef, useState } from 'react'
import type { RipProgress } from '../lib/cdRip'
import { Latest } from '../lib/latest'
import { Coalescer } from './lib/coalescer'
import { Clock, Freshness } from './lib/freshness'
import {
  getDisc,
  getDiscs,
  getSend,
  getStatus,
  getTrash,
  type SendView,
  type TrashList,
  type DiscDetail,
  type DiscList,
  type DiscSummary,
  type DriveView,
} from './api'
import { useLocalEvents } from './useLocalEvents'

function isRipping(d: Pick<DiscSummary, 'state'>): boolean {
  return d.state === 'reading' || d.state === 'encoding'
}

export interface DiscsState {
  list: DiscList | null
  listError: string | null
  drive: DriveView | null
  /** 起動時の /api/local/status の drive を入れる（それより新しい出来事があれば無視する） */
  seedDrive: (d: DriveView | null, startedAt: number) => void
  /** 取得を始める時点の通し番号（seedDrive に渡す） */
  now: () => number
  /** 取り込み中の盤の最後の進み具合（盤の id → 進捗） */
  progress: Record<string, RipProgress>
  selectedId: string | null
  select: (id: string | null) => void
  /** 開いている盤の詳細（取り直しの間は前の値のまま。別の盤を開いた直後は null） */
  detail: DiscDetail | null
  detailError: string | null
  reloadList: () => void
  /**
   * 開いている盤を取り直す。取得中なら新しい取得は始めず、今の取得の後に 1 本だけ続ける（遅い応答を捨てない）。
   * 頼んだ取得（続きを含む）が終わると解決し、成功なら true
   */
  reloadDetail: () => Promise<boolean>
  /** 送信の待ち行列の進み具合（まだ取れていなければ null） */
  send: SendView | null
  /** 送信の進み具合を取り直す（送信の操作の直後など） */
  reloadSend: () => void
  /** Mac から消す予定の盤（まだ取れていなければ null） */
  trash: TrashList | null
  /** 削除待ちを取り直す（戻す・Mac からも消すの直後など。盤の一覧も取り直す） */
  reloadTrash: () => void
}

function message(e: unknown): string {
  return e instanceof Error ? e.message : String(e)
}

export function useDiscs(enabled: boolean): DiscsState {
  const [list, setListState] = useState<DiscList | null>(null)
  const [listError, setListError] = useState<string | null>(null)
  const [drive, setDriveState] = useState<DriveView | null>(null)
  const [progress, setProgress] = useState<Record<string, RipProgress>>({})
  const [selectedId, setSelectedId] = useState<string | null>(null)
  const [detail, setDetail] = useState<DiscDetail | null>(null)
  const [detailError, setDetailError] = useState<string | null>(null)
  const [send, setSend] = useState<SendView | null>(null)
  const [trash, setTrash] = useState<TrashList | null>(null)
  const trashGen = useRef(new Latest())
  const selectedRef = useRef<string | null>(null)
  const listGen = useRef(new Latest())
  /** 一度でも自動で盤を選んだか（最初の一覧で選ぶ） */
  const autoSelected = useRef(false)
  const listRef = useRef<DiscList | null>(null)
  /** 通し番号と、盤ごとの一覧の行・進捗、ドライブの「見えている状態の時点」 */
  const [{ clock, rows, progressAt, driveAt, sendAt, fetches }] = useState(() => {
    const c = new Clock()
    return {
      clock: c,
      rows: new Freshness(c),
      progressAt: new Freshness(c),
      driveAt: new Freshness(c),
      sendAt: new Freshness(c),
      /** 盤ごとの取得を 1 本にまとめる（応答は盤ごとに始めた順に届く） */
      fetches: new Coalescer<boolean>(),
    }
  })

  const next = useCallback(() => clock.next(), [clock])
  const setList = useCallback((f: (l: DiscList | null) => DiscList | null) => {
    const l = f(listRef.current)
    listRef.current = l
    setListState(l)
  }, [])

  /**
   * 盤を取り直し、一覧の 1 件と進捗と（開いていれば）詳細を差し替える。取得は盤ごとに 1 本で、取得中に頼まれたら
   * 今の取得の後に 1 本だけ続ける（新しい取得の開始で先の応答を無効にしない）。成功なら true で解決する
   */
  const fetchDisc = useCallback(
    (discId: string): Promise<boolean> =>
      fetches.run(discId, async () => {
        const start = next()
        try {
          const d = await getDisc(discId)
          // 取得を始めた後に出来事か新しい応答が当たっていれば、一覧の行・進捗はそちらを残す（別々に判定）
          if (rows.accept(discId, start))
            setList((l) =>
              l == null ? l : { ...l, discs: l.discs.map((x) => (x.id === discId ? d.summary : x)) },
            )
          if (progressAt.accept(discId, start))
            setProgress((p) => {
              if (d.progress != null) return { ...p, [discId]: d.progress }
              if (!(discId in p)) return p
              const rest = { ...p }
              delete rest[discId]
              return rest
            })
          // 盤ごとに直列なので、いま開いている盤なら最新の応答として当ててよい
          if (selectedRef.current === discId) {
            setDetail(d)
            setDetailError(null)
          }
          return true
        } catch (e) {
          if (selectedRef.current === discId) setDetailError(message(e))
          return false
        }
      }),
    [fetches, next, setList, rows, progressAt],
  )

  const select = useCallback(
    (id: string | null) => {
      if (selectedRef.current === id) return
      selectedRef.current = id
      autoSelected.current = true
      setSelectedId(id)
      setDetail(null)
      setDetailError(null)
      if (id != null) void fetchDisc(id)
    },
    [fetchDisc],
  )

  /** 何も開いていなければ取り込み中の盤を開く */
  const openRipping = useCallback(
    (id: string | null) => {
      if (id != null && selectedRef.current == null) select(id)
    },
    [select],
  )

  const reloadList = useCallback(() => {
    const gen = listGen.current.next()
    const start = next()
    getDiscs()
      .then((got) => {
        if (!listGen.current.isCurrent(gen)) return
        const cur = listRef.current
        const curById = new Map((cur?.discs ?? []).map((d) => [d.id, d]))
        const newer = (id: string) => rows.newerThan(id, start)
        // 取得を始めた後に出来事で変わった行は今の行を残す。応答に無い行も、出来事で足したものなら残す
        const discs = got.discs.map((d) => (newer(d.id) && curById.has(d.id) ? curById.get(d.id)! : d))
        const ids = new Set(discs.map((d) => d.id))
        const kept = (cur?.discs ?? []).filter((d) => !ids.has(d.id) && newer(d.id))
        for (const d of got.discs) rows.accept(d.id, start)
        const merged: DiscList = { discs: [...kept, ...discs], broken: got.broken }
        setList(() => merged)
        setListError(null)
        // 開いている盤が一覧から無くなった（削除待ちへ移った）: 選択を外す
        if (selectedRef.current != null && !ids.has(selectedRef.current) && !kept.some((d) => d.id === selectedRef.current))
          select(null)
        if (selectedRef.current == null) {
          const ripping = merged.discs.find(isRipping)
          if (ripping) select(ripping.id)
          else if (!autoSelected.current && merged.discs[0]) select(merged.discs[0].id)
        }
        autoSelected.current = true
      })
      .catch((e: unknown) => {
        if (listGen.current.isCurrent(gen)) setListError(message(e))
      })
  }, [next, setList, select, rows])

  const reloadDetail = useCallback(
    (): Promise<boolean> =>
      selectedRef.current != null ? fetchDisc(selectedRef.current) : Promise.resolve(false),
    [fetchDisc],
  )

  const applyDrive = useCallback(
    (d: DriveView | null, start: number) => {
      if (driveAt.accept('drive', start)) setDriveState(d)
    },
    [driveAt],
  )

  const reloadDrive = useCallback(() => {
    const start = next()
    getStatus()
      .then((s) => applyDrive(s.drive, start))
      .catch(() => {
        // 401 は onUnauthorized が知らせる。ほかは次の出来事で追いつく
      })
  }, [next, applyDrive])

  const applySend = useCallback(
    (v: SendView, start: number) => {
      if (sendAt.accept('send', start)) setSend(v)
    },
    [sendAt],
  )

  const reloadSend = useCallback(() => {
    const start = next()
    getSend()
      .then((v) => applySend(v, start))
      .catch(() => {
        // 401 は onUnauthorized が知らせる。ほかは次の出来事で追いつく
      })
  }, [next, applySend])

  const loadTrash = useCallback(() => {
    const gen = trashGen.current.next()
    getTrash()
      .then((t) => {
        if (trashGen.current.isCurrent(gen)) setTrash(t)
      })
      .catch(() => {
        // 401 は onUnauthorized が知らせる。ほかは次の出来事で追いつく（前の値を残す）
      })
  }, [])

  /** 盤が削除待ちへ移る・戻るので、一覧と削除待ちを一緒に取り直す */
  const reloadTrash = useCallback(() => {
    reloadList()
    loadTrash()
  }, [reloadList, loadTrash])

  // 最初の一覧・送信の進み具合・削除待ち
  useEffect(() => {
    if (!enabled) return
    reloadList()
    reloadSend()
    loadTrash()
  }, [enabled, reloadList, reloadSend, loadTrash])

  useLocalEvents(enabled, {
    onDrive: (d) => {
      applyDrive(d, next())
      // 新しい取り込みが始まった（一覧にまだ無い）
      if (d.ripping != null && !(listRef.current?.discs ?? []).some((x) => x.id === d.ripping)) reloadList()
      openRipping(d.ripping)
    },
    onDisc: (d) => {
      rows.bump(d.id)
      // 盤の状態の出来事は進捗も新しくする（終わった盤に古い応答の進捗を戻さない）
      progressAt.bump(d.id)
      const known = (listRef.current?.discs ?? []).some((x) => x.id === d.id)
      setList((l) => {
        if (l == null) return l
        return known
          ? { ...l, discs: l.discs.map((x) => (x.id === d.id ? d : x)) }
          : { ...l, discs: [d, ...l.discs] }
      })
      if (!known) reloadList()
      if (!isRipping(d))
        setProgress((p) => {
          if (!(d.id in p)) return p
          const rest = { ...p }
          delete rest[d.id]
          return rest
        })
      else openRipping(d.id)
      if (selectedRef.current === d.id) void fetchDisc(d.id)
    },
    onDraftSaved: (id) => {
      rows.bump(id)
      void fetchDisc(id)
    },
    onSend: (v) => applySend(v, next()),
    onSendChanged: (id) => {
      rows.bump(id)
      // 一覧にまだ無い盤（取り直しで足す）
      if (!(listRef.current?.discs ?? []).some((x) => x.id === id)) reloadList()
      else void fetchDisc(id)
    },
    onProgress: (disc, p) => {
      progressAt.bump(disc)
      setProgress((cur) => ({ ...cur, [disc]: p }))
    },
    onTrashChanged: reloadTrash,
    onResync: () => {
      reloadList()
      loadTrash()
      void reloadDetail()
      reloadDrive()
      reloadSend()
    },
  })

  return {
    list,
    listError,
    drive,
    seedDrive: applyDrive,
    now: next,
    progress,
    selectedId,
    select,
    detail,
    detailError,
    reloadList,
    reloadDetail,
    send,
    reloadSend,
    trash,
    reloadTrash,
  }
}
