// ローカル画面の SSE（GET /api/local/events）。event 名は drive / disc / draft_saved / progress / send /
// send_changed / trash_changed と、遅れて落とした出来事があったときの resync（data は `{}`）。
//
// EventSource は 401 を見せないので、onerror で /api/local/status を 1 回呼ぶ（401 なら apiFetch が
// onUnauthorized で知らせる）。そのうえで 3 秒後に繋ぎ直す。繋がるたびに（最初も）resync と同じ扱いで
// 取り直す（最初の取得と SSE が繋がるまでの間・切れていた間の出来事を落としているかもしれない）

import { useEffect, useRef } from 'react'
import { apiFetch } from '../api/client'
import type { DiscSummary, DriveView, SendView } from './api'
import type { RipProgress } from '../lib/cdRip'

export interface LocalEventHandlers {
  onDrive: (d: DriveView) => void
  onDisc: (d: DiscSummary) => void
  onDraftSaved: (id: string, rev: number) => void
  onProgress: (disc: string, p: RipProgress) => void
  /** 送信の待ち行列の進み具合 */
  onSend: (v: SendView) => void
  /** 盤の送信の状態が変わった（状態を持たない。その盤を取り直す） */
  onSendChanged: (id: string) => void
  /** 削除待ちが変わった（一覧と削除待ちを取り直す） */
  onTrashChanged: () => void
  /** 出来事を落とした・繋がった。一覧・開いている盤・ドライブを取り直す */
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

    const connect = () => {
      if (closed) return
      const src = new EventSource('/api/local/events')
      es = src
      src.onopen = () => ref.current.onResync()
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
      src.addEventListener('send', (e) => {
        const d = parse(e)
        if (d && Array.isArray(d.queued)) {
          const { type: _type, ...v } = d
          ref.current.onSend(v as unknown as SendView)
        }
      })
      src.addEventListener('send_changed', (e) => {
        const d = parse(e)
        if (d && typeof d.id === 'string') ref.current.onSendChanged(d.id)
      })
      src.addEventListener('trash_changed', () => ref.current.onTrashChanged())
      src.addEventListener('resync', () => ref.current.onResync())
      src.onerror = () => {
        // ブラウザ任せの再接続はせず、自分で間を置いて繋ぎ直す
        src.close()
        if (es === src) es = null
        if (closed) return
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
