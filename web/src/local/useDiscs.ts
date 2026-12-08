// 左の「取り込んだ盤」と真ん中の盤の詳細、ドライブの帯の状態。SSE（useLocalEvents）で更新する。
//
// - disc: 一覧の 1 件を差し替える（無い盤なら先頭に足して一覧も取り直す）。開いている盤なら詳細も取り直す。
//   盤の状態が変わるのはこの出来事だけ（Mac には Place の進捗が無く、取り込みは disc の Done / Failed などで終わる）
// - progress: 取り込み中の盤の進み具合（相は progress の phase から）
// - draft_saved: 状態を持たないので、その盤を取り直して一覧の 1 件と（開いていれば）詳細を差し替える
// - resync / 繋がった: 一覧・開いている盤・ドライブ（/api/local/status）を取り直す
//
// 古い応答で新しい状態を上書きしない: 出来事と取得の始まりに通し番号（tick）を振り、盤ごと・ドライブごとに
// 「いま見えている状態がいつの時点のものか」を覚える（lib/freshness.ts）。取得の応答は、始めた時点がそれより
// 新しいときだけ当てる。一覧の行・進捗・ドライブは別々に持つ（progress の出来事は進捗だけを新しくする）

import { useCallback, useEffect, useRef, useState } from 'react'
import type { RipProgress } from '../lib/cdRip'
import { Latest } from '../lib/latest'
import { Clock, Freshness } from './lib/freshness'
import {
  getDisc,
  getDiscs,
  getStatus,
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
  reloadDetail: () => void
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
  const selectedRef = useRef<string | null>(null)
  const listGen = useRef(new Latest())
  const detailGen = useRef(new Latest())
  /** 一度でも自動で盤を選んだか（最初の一覧で選ぶ） */
  const autoSelected = useRef(false)
  const listRef = useRef<DiscList | null>(null)
  /** 通し番号と、盤ごとの一覧の行・進捗、ドライブの「見えている状態の時点」 */
  const [{ clock, rows, progressAt, driveAt }] = useState(() => {
    const c = new Clock()
    return { clock: c, rows: new Freshness(c), progressAt: new Freshness(c), driveAt: new Freshness(c) }
  })

  const next = useCallback(() => clock.next(), [clock])
  const setList = useCallback((f: (l: DiscList | null) => DiscList | null) => {
    const l = f(listRef.current)
    listRef.current = l
    setListState(l)
  }, [])

  /** 盤を取り直し、一覧の 1 件と進捗と（開いていれば）詳細を差し替える */
  const fetchDisc = useCallback(
    (discId: string) => {
      const start = next()
      const open = selectedRef.current === discId
      const gen = open ? detailGen.current.next() : null
      getDisc(discId)
        .then((d) => {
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
          if (gen != null && detailGen.current.isCurrent(gen) && selectedRef.current === discId) {
            setDetail(d)
            setDetailError(null)
          }
        })
        .catch((e: unknown) => {
          if (gen != null && detailGen.current.isCurrent(gen) && selectedRef.current === discId)
            setDetailError(message(e))
        })
    },
    [next, setList, rows, progressAt],
  )

  const select = useCallback(
    (id: string | null) => {
      if (selectedRef.current === id) return
      selectedRef.current = id
      autoSelected.current = true
      detailGen.current.invalidate()
      setSelectedId(id)
      setDetail(null)
      setDetailError(null)
      if (id != null) fetchDisc(id)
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

  const reloadDetail = useCallback(() => {
    if (selectedRef.current != null) fetchDisc(selectedRef.current)
  }, [fetchDisc])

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

  // 最初の一覧
  useEffect(() => {
    if (enabled) reloadList()
  }, [enabled, reloadList])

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
      if (selectedRef.current === d.id) fetchDisc(d.id)
    },
    onDraftSaved: (id) => {
      rows.bump(id)
      fetchDisc(id)
    },
    onProgress: (disc, p) => {
      progressAt.bump(disc)
      setProgress((cur) => ({ ...cur, [disc]: p }))
    },
    onResync: () => {
      reloadList()
      reloadDetail()
      reloadDrive()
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
  }
}
