// 左の「取り込んだ盤」と真ん中の盤の詳細、ドライブの帯の状態。SSE（useLocalEvents）で更新する。
//
// - disc: 一覧の 1 件を差し替える（無い盤なら一覧を取り直す）。開いている盤なら詳細も取り直す。
//   盤の状態が変わるのはこの出来事だけ（Mac には Place の進捗が無く、取り込みは disc の Done / Failed などで終わる）
// - progress: 取り込み中の盤の進み具合（相は progress の phase から）
// - draft_saved: 状態を持たないので、その盤を取り直して一覧の 1 件と（開いていれば）詳細を差し替える
// - resync / 繋ぎ直し: 一覧と開いている盤を取り直す

import { useCallback, useEffect, useRef, useState } from 'react'
import type { RipProgress } from '../lib/cdRip'
import { Latest } from '../lib/latest'
import { getDisc, getDiscs, type DiscDetail, type DiscList, type DiscSummary, type DriveView } from './api'
import { useLocalEvents } from './useLocalEvents'

function isRipping(d: Pick<DiscSummary, 'state'>): boolean {
  return d.state === 'reading' || d.state === 'encoding'
}

function upsert(list: DiscList, d: DiscSummary): DiscList {
  return { ...list, discs: list.discs.map((x) => (x.id === d.id ? d : x)) }
}

export interface DiscsState {
  list: DiscList | null
  listError: string | null
  drive: DriveView | null
  setDrive: (d: DriveView | null) => void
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
  const [list, setList] = useState<DiscList | null>(null)
  const [listError, setListError] = useState<string | null>(null)
  const [drive, setDrive] = useState<DriveView | null>(null)
  const [progress, setProgress] = useState<Record<string, RipProgress>>({})
  const [selectedId, setSelectedId] = useState<string | null>(null)
  const [detail, setDetail] = useState<DiscDetail | null>(null)
  const [detailError, setDetailError] = useState<string | null>(null)
  const selectedRef = useRef<string | null>(null)
  const listGen = useRef(new Latest())
  const detailGen = useRef(new Latest())
  /** 一度でも自動で盤を選んだか（最初の一覧で選ぶ。以後は利用者の選択を動かさない） */
  const autoSelected = useRef(false)
  const listRef = useRef<DiscList | null>(null)

  /** 盤を取り直し、一覧の 1 件と（開いていれば）詳細を差し替える */
  const fetchDisc = useCallback((discId: string) => {
    const open = selectedRef.current === discId
    const gen = open ? detailGen.current.next() : null
    getDisc(discId)
      .then((d) => {
        setList((l) => {
          const next = l == null ? l : upsert(l, d.summary)
          listRef.current = next
          return next
        })
        if (d.progress != null) setProgress((p) => ({ ...p, [discId]: d.progress! }))
        if (gen != null && detailGen.current.isCurrent(gen) && selectedRef.current === discId) {
          setDetail(d)
          setDetailError(null)
        }
      })
      .catch((e: unknown) => {
        if (gen != null && detailGen.current.isCurrent(gen) && selectedRef.current === discId) setDetailError(message(e))
      })
  }, [])

  const applyList = useCallback((l: DiscList) => {
    listRef.current = l
    setList(l)
    setListError(null)
    if (!autoSelected.current) {
      autoSelected.current = true
      if (selectedRef.current == null) {
        const first = l.discs.find(isRipping) ?? l.discs[0]
        if (first) {
          selectedRef.current = first.id
          setSelectedId(first.id)
          fetchDisc(first.id)
        }
      }
    }
  }, [fetchDisc])

  const reloadList = useCallback(() => {
    const id = listGen.current.next()
    getDiscs()
      .then((l) => {
        if (listGen.current.isCurrent(id)) applyList(l)
      })
      .catch((e: unknown) => {
        if (listGen.current.isCurrent(id)) setListError(message(e))
      })
  }, [applyList])

  const reloadDetail = useCallback(() => {
    if (selectedRef.current != null) fetchDisc(selectedRef.current)
  }, [fetchDisc])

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

  // 最初の一覧
  useEffect(() => {
    if (enabled) reloadList()
  }, [enabled, reloadList])

  useLocalEvents(enabled, {
    onDrive: (d) => {
      setDrive(d)
      // 新しい取り込みが始まった（一覧にまだ無い）
      if (d.ripping != null && !(listRef.current?.discs ?? []).some((x) => x.id === d.ripping)) reloadList()
    },
    onDisc: (d) => {
      const known = (listRef.current?.discs ?? []).some((x) => x.id === d.id)
      if (known) {
        setList((l) => {
          const next = l == null ? l : upsert(l, d)
          listRef.current = next
          return next
        })
      } else {
        reloadList()
        // 新しい盤の取り込みが始まり、何も開いていなければその盤を開く
        if (selectedRef.current == null && isRipping(d)) select(d.id)
      }
      if (!isRipping(d))
        setProgress((p) => {
          if (!(d.id in p)) return p
          const next = { ...p }
          delete next[d.id]
          return next
        })
      if (selectedRef.current === d.id) fetchDisc(d.id)
    },
    onDraftSaved: (id) => fetchDisc(id),
    onProgress: (disc, p) => setProgress((cur) => ({ ...cur, [disc]: p })),
    onResync: () => {
      reloadList()
      reloadDetail()
    },
  })

  return {
    list,
    listError,
    drive,
    setDrive,
    progress,
    selectedId,
    select,
    detail,
    detailError,
    reloadList,
    reloadDetail,
  }
}
