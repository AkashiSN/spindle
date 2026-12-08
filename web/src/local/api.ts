// エージェントのローカル画面の API（`spindle-agent ui` が 127.0.0.1 で出す /api/local/*）。
// 型の名前は API に合わせて catalog のまま（画面の文言では「ライブラリ」と呼ぶ）

import { apiFetch } from '../api/client'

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

export interface LocalStatus {
  server_url: string | null
  device_name: string | null
  catalog_fetched_at: number | null
  tools: { cloudflared: boolean }
}

export interface LocalCatalog {
  fetched_at: number | null
  albums: CatalogAlbum[]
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

/** 目録と縮小画像をサーバから取り直す。409 access_login / busy / not_paired、502 server は ApiError */
export function refreshCatalog(): Promise<RefreshResult> {
  return apiFetch<RefreshResult>('/api/local/catalog/refresh', { method: 'POST' })
}

/** `cloudflared access login`（ブラウザで Cloudflare のログインが開く）。終わるまで返らない */
export async function accessLogin(): Promise<void> {
  await apiFetch<unknown>('/api/local/access/login', { method: 'POST' })
}

export function artworkUrl(hash: string): string {
  return `/api/local/artwork/${encodeURIComponent(hash)}`
}
