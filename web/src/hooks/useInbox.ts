// Inbox タブ（SPEC §12.6、D-68）の状態。一覧は画面表示時と inbox ジョブの job イベントのたびに取り直す
// （250ms で間引く）。承認 / 却下 / 再開は成功したら一覧を取り直し、失敗は notice に出す。
//
// 件数が変わる操作は `onChanged` でも知らせる（P4-20）。上部バーのバッジ（useInboxSummary）は
// 別の経路で数えているので、ここで知らせないと次の周期（60 秒）まで古い数字が残る。
// 却下・下書きに戻すはジョブを作らないので、SSE の job イベントでは拾えない

import { useCallback, useEffect, useRef, useState } from 'react'
import { ApiError, apiFetch, apiPost } from '../api/client'
import type { InboxDraft, InboxItem, InboxSubscriptionSync, InboxWatch } from '../lib/inbox'

export type InboxState = {
  items: InboxItem[] | null
  /** 周期監視の状態（最後に確認した時刻）。まだ取れていなければ null */
  watch: InboxWatch | null
  /** 一覧取得のエラー。`unavailable` は [paths].inbox が無い（503） */
  error: string | null
  unavailable: boolean
  /** 直近の操作の結果 */
  notice: string | null
  busy: boolean
  refresh: () => void
  /** 走査を今すぐ投入する（走っていれば 409 → その旨を notice に） */
  scan: () => Promise<void>
  /** 承認して配置を投入する。失敗した理由（文字列）を返す。成功は null */
  approve: (id: number, draft: InboxDraft, query?: string) => Promise<string | null>
  reject: (id: number) => Promise<void>
  reopen: (id: number) => Promise<void>
  /** 却下した件を削除（破棄待ち）にする / 取り消す（D-90） */
  discard: (id: number) => Promise<void>
  undiscard: (id: number) => Promise<void>
  /** 破棄待ちの件を GC が消すまでの日数（`[gc].retention_days`）。旧サーバでは null */
  discardRetentionDays: number | null
  /** 件が参照する購読の直近の同期（承認画面の「同期が番号を空けた経緯」。P4-22）。旧サーバでは空 */
  subscriptions: InboxSubscriptionSync[]
  /** YouTube 機能（`[ytmusic].enabled`）。無効・旧サーバ・取得前は false（再判定のボタンを出さない） */
  ytmusicEnabled: boolean
  setNotice: (s: string | null) => void
}

function describe(e: unknown): string {
  if (e instanceof ApiError) {
    if (e.code === 'state') return '取り込みの状態が変わっている（一覧を取り直した）'
    if (e.code === 'not_found') return '取り込みが無くなっている（一覧を取り直した）'
    if (e.code === 'bad_request' || e.code === 'draft_conflict') return e.message
    if (e.code === 'duplicate') return '走査は既に投入されている'
    if (e.code === 'inbox_unavailable') return 'Inbox のディレクトリが設定されていない'
  }
  return e instanceof Error ? e.message : String(e)
}

export function useInbox(enabled: boolean, onChanged?: () => void): InboxState {
  const [items, setItems] = useState<InboxItem[] | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [watch, setWatch] = useState<InboxWatch | null>(null)
  const [unavailable, setUnavailable] = useState(false)
  const [notice, setNotice] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  const [discardRetentionDays, setDiscardRetentionDays] = useState<number | null>(null)
  const [subscriptions, setSubscriptions] = useState<InboxSubscriptionSync[]>([])
  const [ytmusicEnabled, setYtmusicEnabled] = useState(false)
  const timer = useRef<number | null>(null)

  const fetchNow = useCallback(() => {
    apiFetch<{
      items: InboxItem[]
      watch?: InboxWatch
      discard_retention_days?: number
      subscriptions?: InboxSubscriptionSync[]
      ytmusic_enabled?: boolean
    }>('/api/inbox')
      .then((r) => {
        setItems(r.items)
        setWatch(r.watch ?? null)
        setDiscardRetentionDays(r.discard_retention_days ?? null)
        setSubscriptions(r.subscriptions ?? [])
        setYtmusicEnabled(r.ytmusic_enabled ?? false)
        setError(null)
        setUnavailable(false)
      })
      .catch((e: unknown) => {
        setUnavailable(e instanceof ApiError && e.code === 'inbox_unavailable')
        setError(describe(e))
      })
  }, [])

  const refresh = useCallback(() => {
    if (timer.current != null) return
    timer.current = window.setTimeout(() => {
      timer.current = null
      fetchNow()
    }, 250)
  }, [fetchNow])

  useEffect(() => {
    if (enabled) fetchNow()
  }, [enabled, fetchNow])
  useEffect(
    () => () => {
      if (timer.current != null) window.clearTimeout(timer.current)
    },
    [],
  )

  /** 変更系の共通部分: 実行中フラグ、失敗の notice、終わったら一覧を取り直す */
  const run = useCallback(
    async (f: () => Promise<string | null>, onFail?: (msg: string) => void) => {
      setBusy(true)
      try {
        const msg = await f()
        if (msg != null) (onFail ?? setNotice)(msg)
        return msg
      } catch (e) {
        const msg = describe(e)
        ;(onFail ?? setNotice)(msg)
        return msg
      } finally {
        setBusy(false)
        fetchNow()
        // 承認 / 却下 / 下書きに戻す はどれも状態を変える = 上部バーの件数が変わる。
        // 却下と下書きに戻すはジョブを作らないので、ここで知らせないとバッジが古いまま残る
        onChanged?.()
      }
    },
    [fetchNow, onChanged],
  )

  const scan = useCallback(async () => {
    await run(async () => {
      await apiPost<{ job_id: number }>('/api/inbox/scan', {})
      setNotice('走査を投入した')
      return null
    })
  }, [run])

  const approve = useCallback(
    (id: number, draft: InboxDraft, query = '') =>
      run(
        async () => {
          await apiPost<{ job_id: number }>(`/api/inbox/${id}/approve${query}`, draft)
          setNotice('承認した。配置はジョブで進む')
          return null
        },
        // 400 の理由はフォームの下に出す（呼び出し側が受け取る）
        () => {},
      ),
    [run],
  )

  const reject = useCallback(
    async (id: number) => {
      await run(async () => {
        await apiPost<undefined>(`/api/inbox/${id}/reject`, {})
        setNotice('却下した。ファイルは Inbox に残る')
        return null
      })
    },
    [run],
  )

  const reopen = useCallback(
    async (id: number) => {
      await run(async () => {
        await apiPost<undefined>(`/api/inbox/${id}/reopen`, {})
        setNotice('下書きに戻した')
        return null
      })
    },
    [run],
  )

  const discard = useCallback(
    async (id: number) => {
      await run(async () => {
        await apiPost<undefined>(`/api/inbox/${id}/discard`, {})
        setNotice('削除した。ファイルは期限が来たら GC が消す（それまでは取り消せる）')
        return null
      })
    },
    [run],
  )

  const undiscard = useCallback(
    async (id: number) => {
      await run(async () => {
        await apiPost<undefined>(`/api/inbox/${id}/undiscard`, {})
        setNotice('削除を取り消した（却下のまま）')
        return null
      })
    },
    [run],
  )

  return {
    items,
    watch,
    error,
    unavailable,
    notice,
    busy,
    refresh,
    scan,
    approve,
    reject,
    reopen,
    discard,
    undiscard,
    discardRetentionDays,
    subscriptions,
    ytmusicEnabled,
    setNotice,
  }
}
