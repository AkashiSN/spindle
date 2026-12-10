// エージェントのローカル画面の API（`spindle-agent ui` が 127.0.0.1 で出す /api/local/*）。
// 型の名前は API に合わせて catalog のまま（画面の文言では「ライブラリ」と呼ぶ）

import { ApiError, apiFetch, apiPost, parseErrorBody } from '../api/client'
import type { DiscMetadata, TocTrackInfo, TypedIds } from '../lib/cd'
import type { RipProgress } from '../lib/cdRip'

export interface CatalogTrack {
  disc_no: number | null
  track_no: number | null
  title: string
  artist: string
  duration_ms: number | null
}

export interface CatalogAlbum {
  id: number
  category: string
  albumartist: string
  album: string
  date: string | null
  /** 品番（重複なし・昇順） */
  catalog_numbers: string[]
  /** JAN / バーコード（重複なし・昇順） */
  barcodes: string[]
  /** 画像の sha256（16 進）。無ければ null */
  artwork: string | null
  tracks: CatalogTrack[]
}

export interface ToolView {
  found: boolean
  /** 入れ方の案内（見つからないときだけ。`brew install flac` など） */
  hint: string | null
  problem: string | null
}

export interface RipSettingsView {
  flac_compression: number
  retry_on_mismatch: number
  /** 削除待ちを物理削除するまでの日数 */
  trash_retention_days: number
  /** サーバから写した時刻。まだなら null（既定値で吸う） */
  fetched_at: number | null
}

export interface LocalStatus {
  server_url: string | null
  device_name: string | null
  catalog_fetched_at: number | null
  tools: { cloudflared: boolean }
  /** ドライブの今の様子。取り込みの機能が無ければ null */
  drive: DriveView | null
  cd_tools: { cd_paranoia: ToolView; flac: ToolView }
  rip_settings: RipSettingsView
  /** CD 取り込みを使えない理由（使えれば null） */
  cd_unavailable: string | null
}

export interface LocalCatalog {
  fetched_at: number | null
  albums: CatalogAlbum[]
  /** catalog.json が壊れていて読めない。「ライブラリを更新」で取り直せる */
  unreadable?: boolean
}

export interface RefreshResult {
  changed: boolean
  albums: number
  thumbs_fetched: number
  thumbs_failed: number
}

export function getStatus(signal?: AbortSignal): Promise<LocalStatus> {
  return apiFetch<LocalStatus>('/api/local/status', { signal })
}

export function getCatalog(signal?: AbortSignal): Promise<LocalCatalog> {
  return apiFetch<LocalCatalog>('/api/local/catalog', { signal })
}

/** 更新・送信の失敗。409 access_login の本文の `tool_missing`（cloudflared が見つからない）を持つ */
export class RefreshError extends ApiError {
  readonly toolMissing: boolean
  constructor(status: number, code: string, message: string | undefined, toolMissing: boolean) {
    super(status, code, message)
    this.toolMissing = toolMissing
  }
}

/** POST して、失敗は RefreshError（`tool_missing` を読む）にする */
async function postReadingAccess<T>(path: string, body?: unknown): Promise<T> {
  const r = await parseErrorBody<T>(path, {
    method: 'POST',
    body: body === undefined ? undefined : JSON.stringify(body),
  })
  if (r.ok) return r.body
  const b = (typeof r.body === 'object' && r.body !== null ? r.body : {}) as {
    error?: unknown
    message?: unknown
    tool_missing?: unknown
  }
  throw new RefreshError(
    r.status,
    typeof b.error === 'string' ? b.error : 'http_error',
    typeof b.message === 'string' ? b.message : undefined,
    b.tool_missing === true,
  )
}

/** 目録とサムネイルをサーバから取り直す。409 access_login / busy / not_paired、502 server は ApiError */
export function refreshCatalog(): Promise<RefreshResult> {
  return postReadingAccess<RefreshResult>('/api/local/catalog/refresh')
}

/** `cloudflared access login`（ブラウザで Cloudflare のログインが開く）。終わるまで返らない */
export async function accessLogin(): Promise<void> {
  await apiFetch<unknown>('/api/local/access/login', { method: 'POST' })
}

export function artworkUrl(hash: string): string {
  return `/api/local/artwork/${encodeURIComponent(hash)}`
}

// ------------------------------------------------------------ CD 取り込み（Mac のステージング）

export type DriveState = 'unknown' | 'no_drive' | 'no_disc' | 'tray_open' | 'not_ready' | 'disc_ok'
export type OffsetSource = 'manual' | 'learned' | 'table' | 'detected' | 'unknown'
export type RipState = 'reading' | 'encoding' | 'done' | 'failed' | 'interrupted' | 'cancelled'
export type DiscVerdict = 'ok' | 'partial_mismatch' | 'not_in_db' | 'unverified'
export type LookupKind = 'ctdb' | 'accuraterip'

/** ドライブの帯（`GET /api/local/status` の `drive` と SSE の `drive`） */
export interface DriveView {
  state: DriveState
  model: string | null
  offset: number | null
  offset_source: OffsetSource | null
  error: string | null
  /** 入っている盤の TOC の音声トラック */
  tracks: TocTrackInfo[]
  /** 入っている盤が取り込み済み（`done`）ならその盤の id */
  known_disc: string | null
  /** いま吸い出している盤の id */
  ripping: string | null
  /** 自動で取り込みを始めない理由（空き容量・道具が無い等） */
  blocked: string | null
}

/** 一覧の 1 件 */
export interface DiscSummary {
  id: string
  rip_id: string
  created_at: number
  state: RipState
  error: string | null
  verdict: DiscVerdict | null
  album: string
  album_artist: string
  track_count: number
  /** 完成した FLAC の合計バイト数 */
  bytes: number
  /** サーバへの送信の状態（今の取り込みを送ったことが無ければ null） */
  send: SendSummary | null
}

// ------------------------------------------------------------ 送信（Mac → サーバ）

export type SendPhase = 'queued' | 'sending' | 'publishing' | 'sent' | 'paused' | 'failed'
export type FailureKind =
  | 'network'
  | 'access_login'
  | 'verify_mismatch'
  | 'no_space'
  | 'conflict'
  | 'already_placed'
  | 'server'
  | 'not_paired'
export type ServerRipState =
  | 'receiving'
  | 'pending_approval'
  | 'approved'
  | 'placed'
  | 'discarded'
  | 'unconfirmed'
  | 'unknown'

export interface SendFailure {
  kind: FailureKind
  message: string
}

/** 盤の送信の要約（disc.json の `send` から。送信中の刻々の値は SendView） */
export interface SendSummary {
  phase: SendPhase
  failure: SendFailure | null
  /** 最後に反映したサーバでの状態 */
  server_state: ServerRipState | null
  /** サーバが受け取り済みと最後に答えたバイト数 */
  bytes_sent: number
  bytes_total: number
  /** 今の下書きがサーバの持っている下書きと違う */
  draft_dirty: boolean
  server_edited: boolean
  can_resend: boolean
  /** 最後に確かめた状態が承認済み・配置済みの後でサーバの受信記録が整理された */
  record_gone: boolean
  /** 一度でも公開された（候補を選び直せず、破棄・記録無しと確かめるまで照合し直せない） */
  published: boolean
  /** 最後に Library の実ファイルで確かめた答え（確かめていなければ null） */
  library_check: LibraryAudio | null
}

export type LibraryAudio = 'verified' | 'absent' | 'unconfirmed'

/** 送信の待ち行列の進み具合（`GET /api/local/send` と SSE の `send`） */
export interface SendView {
  active: string | null
  queued: string[]
  done_in_run: number
  total_in_run: number
  bytes_sent: number
  bytes_total: number
  /** 整数のバイト/秒 */
  bytes_per_sec: number | null
  eta_secs: number | null
  blocked: FailureKind | null
}

export interface BrokenDisc {
  dir: string
  reason: string
}

export interface DiscList {
  discs: DiscSummary[]
  broken: BrokenDisc[]
}

export interface MethodTrack {
  matched: boolean
  confidence: number
}

export interface TrackCheck {
  number: number
  ctdb: MethodTrack | null
  accuraterip: MethodTrack | null
  ok: boolean
}

export interface VerdictSummary {
  verdict: DiscVerdict
  tracks: TrackCheck[]
  /** 照会できなかった手法 */
  failed_lookups: LookupKind[]
}

export interface DiscIds {
  isrcs: Array<string | null>
  mcn: string | null
}

export interface LookupFailure {
  kind: LookupKind
  error: string
}

export interface RipReportView {
  read_offset: number
  offset_source: OffsetSource
  attempts: number
  repaired_words: number | null
  lookup_failures: LookupFailure[]
  drive: string | null
}

/** 下書き（draft.json） */
export interface DraftFile {
  version: number
  metadata: DiscMetadata
  /** 候補を写した直後の値（「直した欄」の比較元） */
  base: DiscMetadata
  typed: TypedIds
  rev: number
  updated_at: number
}

export interface DiscDetail {
  summary: DiscSummary
  /** 盤の TOC（CTDB 形式）。照会（`/api/local/cd/lookup`）にそのまま渡す */
  toc: string
  tracks: TocTrackInfo[]
  ids: DiscIds
  draft: DraftFile
  verdict: VerdictSummary | null
  report: RipReportView | null
  progress: RipProgress | null
}

/** SSE の出来事（event 名は type と同じ。`resync` は data が `{}` で type を持たない） */
export type LocalEvent =
  | ({ type: 'drive' } & DriveView)
  | ({ type: 'disc' } & DiscSummary)
  | { type: 'draft_saved'; id: string; rev: number }
  | { type: 'progress'; disc: string; progress: RipProgress }
  | ({ type: 'send' } & SendView)
  | { type: 'send_changed'; id: string }
  | { type: 'trash_changed' }

export type RecheckOutcome =
  | ({ outcome: 'unchanged' | 'updated' } & VerdictSummary)
  | { outcome: 'repaired'; verdict: VerdictSummary; rip_id: string }

export function getDiscs(signal?: AbortSignal): Promise<DiscList> {
  return apiFetch<DiscList>('/api/local/discs', { signal })
}

export function getDisc(id: string, signal?: AbortSignal): Promise<DiscDetail> {
  return apiFetch<DiscDetail>(`/api/local/discs/${encodeURIComponent(id)}`, { signal })
}

/**
 * 下書きを保存する（rev を 1 つ上げて返る）。400 bad_request は TOC と合わない内容。
 * `base_rev`（編集の元にした rev）が今の rev と違えば 409 draft_conflict で、下書きは変わらない
 */
export function putDraft(
  id: string,
  body: { metadata: DiscMetadata; base?: DiscMetadata; typed: TypedIds; base_rev?: number },
  opts?: { keepalive?: boolean },
): Promise<DraftFile> {
  return apiFetch<DraftFile>(`/api/local/discs/${encodeURIComponent(id)}/draft`, {
    method: 'PUT',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(body),
    // タブを閉じるときの送信（ページが消えても要求を最後まで送る）
    keepalive: opts?.keepalive,
  })
}

/** 新しい盤として取り込み直す（202 `{ id }`）。409 busy / no_disc / different_disc / blocked */
export function rerip(id: string): Promise<{ id: string }> {
  return apiPost<{ id: string }>(`/api/local/discs/${encodeURIComponent(id)}/rerip`, {})
}

/** 取り込みを取り消す（202）。409 not_ripping */
export async function cancelRip(id: string): Promise<void> {
  await apiPost<unknown>(`/api/local/discs/${encodeURIComponent(id)}/cancel`, {})
}

/** 排出する。吸い出し中は 409 busy */
export async function eject(): Promise<void> {
  await apiPost<unknown>('/api/local/drive/eject', {})
}

/**
 * 盤なしで照合し直す（終わるまで返らない）。失敗は ApiError: 409 busy / not_done / blocked、
 * 502 lookup_failed（今の照合の結果のまま）、500 recheck_failed、503 cd_unavailable
 */
export function recheck(id: string): Promise<RecheckOutcome> {
  return apiPost<RecheckOutcome>(`/api/local/discs/${encodeURIComponent(id)}/recheck`, {})
}

// ------------------------------------------------------------ 送信

/** 選んだ盤を送信の待ち行列へ積む（202）。1 枚でも送れなければ何も積まずに 409 not_done / busy / already_placed */
export async function sendDiscs(ids: string[], resend = false): Promise<void> {
  await apiPost<unknown>('/api/local/send', { ids, resend })
}

/** 送信を止める（202）。送っている盤は今のチャンクの後で止まり、次は続きから */
export async function stopSend(): Promise<void> {
  await apiPost<unknown>('/api/local/send/stop', {})
}

/**
 * 続きから送る（202）。`ids` が無ければ止まった待ち行列と止めた盤のすべて（失敗した盤は含まない）、
 * あれば選んだ盤
 */
export async function resumeSend(ids?: string[]): Promise<void> {
  await apiPost<unknown>('/api/local/send/resume', ids != null ? { ids } : {})
}

export function getSend(signal?: AbortSignal): Promise<SendView> {
  return apiFetch<SendView>('/api/local/send', { signal })
}

export type RefreshSendResult = { updated: number } | { access_login: true }

/**
 * 送った盤のサーバでの状態を問い合わせる。`quiet` なら Access のログインが要るとき 200 `{ access_login: true }`、
 * でなければ 409 access_login（RefreshError）
 */
export function refreshSend(quiet: boolean): Promise<RefreshSendResult> {
  return postReadingAccess<RefreshSendResult>('/api/local/send/refresh', { quiet })
}

/**
 * 下書きを送り直す（承認待ちの件だけ）。409 server_edited / not_pending / not_sent / busy / server_draft_conflict、
 * access_login（RefreshError）
 */
export function sendDraft(id: string): Promise<{ rev: number }> {
  return postReadingAccess<{ rev: number }>(`/api/local/discs/${encodeURIComponent(id)}/draft/send`)
}

// ------------------------------------------------------------ 削除待ち（Mac から消す予定の盤）

export type TrashReason = 'placed' | 'already_placed' | 'discarded'

export interface TrashItem {
  key: string
  id: string
  rip_id: string
  reason: TrashReason
  trashed_at: number
  purge_at: number
  album: string
  album_artist: string
  track_count: number
  bytes: number
  verdict: VerdictSummary | null
}

export interface TrashBroken {
  dir: string
  reason: string
  /** 名前の時刻から（読めなければ null） */
  purge_at: number | null
}

export interface TrashList {
  retention_days: number
  items: TrashItem[]
  broken: TrashBroken[]
}

export function getTrash(signal?: AbortSignal): Promise<TrashList> {
  return apiFetch<TrashList>('/api/local/trash', { signal })
}

/** 削除待ちの盤を取り込んだ盤へ戻す。409 restore_conflict は同じ盤がステージングにある */
export function restoreTrash(key: string): Promise<{ id: string }> {
  return apiPost<{ id: string }>(`/api/local/trash/${encodeURIComponent(key)}/restore`, {})
}

/** サーバで破棄された盤を Mac の削除待ちへ移す。409 は not_discarded / busy */
export function trashDisc(id: string): Promise<{ key: string; purge_at: number }> {
  return apiPost<{ key: string; purge_at: number }>(`/api/local/discs/${encodeURIComponent(id)}/trash`, {})
}
