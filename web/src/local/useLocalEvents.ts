// ローカル画面の SSE（GET /api/local/events）。event 名は drive / disc / draft_saved / progress と、
// 遅れて落とした出来事があったときの resync（data は `{}`）。
//
// EventSource は 401 を見せないので、onerror で /api/local/status を 1 回呼ぶ（401 なら apiFetch が
// onUnauthorized で知らせる）。そのうえで 3 秒後に繋ぎ直す。繋ぎ直したら途中の出来事を落としている
// かもしれないので resync と同じ扱い（一覧と開いている盤を取り直す）にする

import { useEffect, useRef } from 'react'
import { apiFetch } from '../api/client'
import type { DiscSummary, DriveView } from './api'
import type { RipProgress } from '../lib/cdRip'

export interface LocalEventHandlers {
  onDrive: (d: DriveView) => void
  onDisc: (d: DiscSummary) => void
  onDraftSaved: (id: string, rev: number) => void
  onProgress: (disc: string, p: RipProgress) => void
  /** 出来事を落とした・繋ぎ直した。一覧と開いている盤を取り直す */
  onResync: () => void
}

const RECONNECT_MS = 3000

function parse(e: MessageEvent): Record<string, unknown> | null {
  try {
    const v: unknown = JSON.parse(String(e.data))
    return typeof v === 'object' && v !== null ? (v as Record<string, unknown>) : null
  } catch {
    return null
  }
}

/** `enabled` が false の間は繋がない（CD 取り込みが使えない環境） */
export function useLocalEvents(enabled: boolean, handlers: LocalEventHandlers): void {
  // 毎回の描画で変わる handler を、繋ぎ直さずに差し替える
  const ref = useRef(handlers)
  useEffect(() => {
    ref.current = handlers
  })

  useEffect(() => {
    if (!enabled) return
    let es: EventSource | null = null
    let timer: ReturnType<typeof setTimeout> | null = null
    let closed = false
    /** 1 度でも切れたら、次に繋がったとき取り直す */
    let lost = false

    const connect = () => {
      if (closed) return
      const src = new EventSource('/api/local/events')
      es = src
      src.onopen = () => {
        if (lost) {
          lost = false
          ref.current.onResync()
        }
      }
      src.addEventListener('drive', (e) => {
        const d = parse(e)
        if (d) ref.current.onDrive(d as unknown as DriveView)
      })
      src.addEventListener('disc', (e) => {
        const d = parse(e)
        if (d && typeof d.id === 'string') ref.current.onDisc(d as unknown as DiscSummary)
      })
      src.addEventListener('draft_saved', (e) => {
        const d = parse(e)
        if (d && typeof d.id === 'string' && typeof d.rev === 'number') ref.current.onDraftSaved(d.id, d.rev)
      })
      src.addEventListener('progress', (e) => {
        const d = parse(e)
        if (d && typeof d.disc === 'string' && d.progress != null)
          ref.current.onProgress(d.disc, d.progress as RipProgress)
      })
      src.addEventListener('resync', () => ref.current.onResync())
      src.onerror = () => {
        // ブラウザ任せの再接続はせず、自分で間を置いて繋ぎ直す
        src.close()
        if (es === src) es = null
        if (closed) return
        lost = true
        apiFetch<unknown>('/api/local/status').catch(() => {
          // 401 は onUnauthorized が知らせる。ほかの失敗（エージェントが止まった）は繋ぎ直しで待つ
        })
        if (timer != null) clearTimeout(timer)
        timer = setTimeout(() => {
          timer = null
          connect()
        }, RECONNECT_MS)
      }
    }
    connect()
    return () => {
      closed = true
      if (timer != null) clearTimeout(timer)
      es?.close()
    }
  }, [enabled])
}
