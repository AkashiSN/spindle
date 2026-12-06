// サーバの JSON 形（SPEC §9）。Rust 側の Serialize と 1 対 1

export type Verification =
  | 'verified_ar'
  | 'verified_ctdb'
  | 'mismatch'
  | 'unverifiable'
  | 'not_attempted'

export type Derived = { codec: string; stale_tags: boolean }
/** 系統ごとの Derived（SPEC §7.6、D-75）。opus = 配布ビュー・D バッジ、aac = Apple 向け。無い系統は null */
export type DerivedVariants = { opus: Derived | null; aac: Derived | null }
/** FLAC 健全性チェックの結果（P1-5）。stale は検査後に audio_version が進んだ */
export type FlacCheck = {
  status: 'ok' | 'md5_missing' | 'decode_error'
  checked_at: number | null
  stale: boolean
  error: string | null
}
export type HiresCheck = {
  status: 'ok' | 'upsampled' | 'padded' | 'both' | 'inconclusive' | 'decode_error'
  checked_at: number | null
  stale: boolean
  error: string | null
  /** 計測値。計測しなかった側は null（SPEC §7.10） */
  cutoff_hz: number | null
  cliff_db: number | null
  effective_bits: number | null
}
export type RgValues = { track_gain: number; track_peak: number; album_gain: number | null; album_peak: number | null }

export type TrackRow = {
  id: number
  title: string | null
  artist_display: string | null
  album: string | null
  albumartist: string | null
  track_no: number | null
  disc_no: number | null
  date: string | null
  category: string | null
  duration_ms: number | null
  codec: string
  lossless: boolean
  verification: Verification
  rg_scanned_at: number | null
  rg_written_at: number | null
  /** 解析値（-18 LUFS 基準の dB）。未解析なら null */
  rg: RgValues | null
  derived: DerivedVariants
  flac_check: FlacCheck | null
  hires_check: HiresCheck | null
  pending_batch_id: number | null
  conflict_batch_id: number | null
  duplicate_group: string | null
  hardlink: boolean
  missing_since: number | null
  rel_path: string
  /** 所属アルバム（アルバムアートの解決に使う。P1-12） */
  album_id: number | null
  /** トラック自身の埋め込み画像の SHA-256（hex）。無ければ null（D-61） */
  artwork_hash: string | null
  /** 端末ごとの状態（対象外の端末は含まない。旧サーバでは無い） */
  devices?: TrackDeviceState[]
}

/** `GET /api/tracks/:id`（セッションあり）が行に加えて返す詳細（D-58）。一覧には付かない */
export type TrackDetail = {
  /** キー（大文字）→ 値の並び（多値は idx 順）。`track_tags` 全部 */
  tags: Record<string, string[]>
  size: number
  /** epoch 秒 */
  mtime: number
  sample_rate: number | null
  bit_depth: number | null
  channels: number | null
  bitrate: number | null
  /** hex（小文字）。無ければ null */
  audio_md5: string | null
  original_codec: string | null
  added_at: number
  /** 手法ごとの最新の照合（CTDB → AccurateRip の順。記録の無い手法は無い） */
  verifications: TrackVerification[]
}

/** トラック 1 本の、ある手法での最新の照合（プロパティがどちらで一致したかを出す） */
export type TrackVerification = {
  method: 'ctdb' | 'accuraterip'
  /** ディスク単位の結論 */
  result: 'verified' | 'mismatch' | 'not_found' | 'unverifiable'
  /** このトラックが一致したか */
  matched: boolean
  source: 'rip' | 'retro'
  detected_offset: number | null
  /** ディスクの信頼度（全トラックの最小。不一致があれば 0） */
  confidence: number | null
  verified_at: number
  disc_no: number | null
}

export type TrackWithDetail = TrackRow & { detail: TrackDetail }

export type TrackPage = {
  items: TrackRow[]
  next_cursor: string | null
  total: number
}

export type AlbumRow = {
  id: number
  rel_dir: string
  category: string | null
  albumartist: string | null
  album: string | null
  date: string | null
  original_date: string | null
  edition: string | null
  mb_release_id: string | null
  disc_count: number | null
  artwork_id: number | null
  artwork_hash: string | null
  track_count: number
  duration_ms: number
  missing_since: number | null
  /** album gain を計算・書き出しする album か（D-74） */
  album_gain: boolean
}

export type JobState = 'queued' | 'running' | 'done' | 'failed' | 'cancelled'

export type Job = {
  id: number
  type: string
  state: JobState
  progress: number | null
  done: number | null
  total: number | null
  attempts: number
  max_attempts: number
  last_error: string | null
  run_after: number | null
  edit_batch_id: number | null
  created_at: number
  started_at: number | null
  finished_at: number | null
  /** 完了時の結果 1 行（ytdl の「Inbox に置いた: …」等。無ければ null） */
  note?: string | null
  /** 対象（トラックのパス / アルバムのディレクトリ / バッチの説明など。種別に対象が無ければ null） */
  subject: string | null
  /** ジョブの入力（種別ごと。ytdl は url と、再生リストの展開なら parent_job_id。D-87） */
  payload?: Record<string, unknown>
}

export type JobSummary = {
  running: number
  queued: number
  pending_ops: number
  failed: number
  /** 終端（GC までの全件） */
  done: number
  cancelled: number
}

/** 種別ごとの件数（全件の集計） */
export type TypeCounts = {
  queued: number
  running: number
  done: number
  failed: number
  cancelled: number
}

export type JobList = {
  /** 状態ごとに上限付き（実行中・待ちはキューの順、完了と失敗・取り消しは新しい順。`limits`） */
  items: Job[]
  summary: JobSummary
  concurrency: Record<string, number>
  /** CPU 系（rg / transcode / flaccheck / hirescheck / source_hash）が共有する並列予算（= コア数。D-73） */
  cpu_budget: number
  /** 種別ごとの queued / running / failed。`items` は上限付きなのでこちらで数える */
  by_type: Record<string, TypeCounts>
  /** `items` の状態ごとの上限（実行中・待ち / 完了 / 失敗・取り消し）。達していれば切れている */
  limits: ListLimits
}

export type ListLimits = {
  active: number
  done: number
  failed: number
}

// SSE /api/events
export type JobEvent = {
  id: number
  state: JobState
  progress: number | null
  done: number | null
  total: number | null
  /** 種別ごとの進捗の詳細（rip の相とトラック。lib/cdRip.ts の ripProgressFrom で読む）。無いことが多い */
  detail?: unknown
}
export type BatchEvent = {
  id: number
  state: string
  applied: number
  conflict: number
  failed: number
}
export type LibraryEvent =
  | { kind: 'ids'; scan_run_id: number; track_ids: number[] }
  | { kind: 'bulk'; scan_run_id: number }
export type ResyncEvent = { skipped: number }
export type PlaylistEvent = { playlist_ids: number[] }

export type ErrorBody = { error: string; message?: string }

// 一括編集（SPEC §9、P0-10）
export type TagChange = { old: string[] | null; new: string[] | null }
export type PreviewItem = { id: number; changes: Record<string, TagChange> }
export type PreviewResponse = {
  selection_token: string
  count: number
  changed: number
  unchanged: number
  pending_excluded: number
  items: PreviewItem[]
}
export type ApplyResponse = { batch_id: number; affected: number }
export type PendingConflict = { error: 'pending'; count: number; track_ids: number[] }

// 編集履歴（SPEC §9、P0-12）
export type BatchState = 'prepared' | 'applying' | 'applied' | 'partial' | 'failed' | 'cancelled'
export type OpKind = 'tags' | 'rename' | 'delete' | 'archive' | 'md5'
export type OpResult = 'pending' | 'applied' | 'skipped_conflict' | 'failed' | 'superseded'

export type HistoryItem = {
  id: number
  created_at: number
  description: string | null
  kind: OpKind | null
  state: BatchState
  affected: number | null
  applied: number
  conflict: number
  failed: number
  reverts_batch_id: number | null
  reverted_by: number | null
  finished_at: number | null
  reverted_at: number | null
}
export type HistoryList = { items: HistoryItem[] }

export type EditView = { old: unknown; new: unknown }
export type OpView = {
  id: number
  track_id: number
  kind: OpKind
  result: OpResult
  error: string | null
  rel_path: string | null
  edits: Record<string, EditView>
  /** skipped_conflict の op だけ: 編集キーの現在値 */
  current?: Record<string, unknown>
}
export type HistoryDetail = HistoryItem & { ops: OpView[] }
export type RevertResponse = { batch_id: number; affected: number; conflict: number }

// ---------------------------------------------------------------- プレイリスト（P1-6）

export type PlaylistExport = { profile: string; out_path: string; exported_at: number | null }
export type Playlist = {
  id: number
  name: string
  kind: 'manual' | 'smart'
  /** smart のルール原文（docs/user-guide/dsl.md）。manual は null */
  rule_source: string | null
  auto_export: boolean
  created_at: number
  updated_at: number
  track_count: number
  missing_count: number
  duration_ms: number
  exports: PlaylistExport[]
}
export type PlaylistList = { items: Playlist[] }
export type AppendResponse = { added: number; skipped: number }
export type ExportResponse = { out_path: string; count: number; skipped_missing: number; stale_tags: number }
/** `GET /api/playlists/:id/fb2k_query`: foobar Autoplaylist のクエリとソートパターン、変換できなかった指定 */
export type Fb2kQuery = { query: string; sort: string | null; notes: string[] }
export type ImportCandidate = { path: string; size: number }
export type ImportResponse = { playlist: Playlist; matched: number; duplicates: number; unresolved: string[] }
export type RulePreview = { count: number; ast: unknown }
export type RefreshResponse = { count: number; changed: boolean }

/** 書き出しプロファイル名（`export_profiles` の seed。CRUD は P1-8） */
export const EXPORT_PROFILES = ['internal', 'foobar', 'android'] as const
export type ExportProfileName = (typeof EXPORT_PROFILES)[number]

// ---------------------------------------------------------------- 再生リストの購読（P4-16、D-78）

export type UnavailableKind = 'private' | 'deleted' | 'unknown'

export type SyncBatch = { batch_id: number; total?: number; pending?: number; applied: number; conflict: number; failed: number }

export type SyncBlocked = {
  track_id: number
  position: number
  current_no: number | null
  reason:
    | { kind: 'number_taken'; by_track_id: number }
    | { kind: 'duplicate_source_url' }
    | { kind: 'other_disc'; disc_no: number }
    | { kind: 'duplicate_entry'; positions: number[] }
}

export type SyncAlign = {
  moved: number
  unchanged: number
  blocked: SyncBlocked[]
  outsiders: number
  unnumbered: number
  tags?: SyncBatch
  renamed: number
  rename?: SyncBatch
  rename_conflicts?: { track_id: number; reason: string }[]
}

/** 最終同期の結果（`playlist_subscriptions.last_result`） */
export type SyncResult = {
  state: 'done' | 'failed' | 'cancelled'
  error?: string
  synced_at: number
  title?: string
  entries: number
  playlist_count?: number
  album_id?: number
  in_library: number
  in_inbox: number
  elsewhere: { position: number; id: string; track_id: number; rel_path: string }[]
  enqueued: number[]
  running: number[]
  deferred: number
  unavailable: { position: number; id: string; kind: UnavailableKind }[]
  align?: SyncAlign
}

export interface Subscription {
  id: number
  list_id: string
  url: string
  album_id: number | null
  albumartist: string
  album: string
  category: string | null
  align: boolean
  enabled: boolean
  max_enqueue: number
  created_at: number
  updated_at: number
  last_attempted_at: number | null
  last_synced_at: number | null
  sync_requested_at: number | null
  last_result: SyncResult | null
}

export interface SubscriptionList {
  items: Subscription[]
}

// ---------------------------------------------------------------- 端末（P5-2、D-95）
export type DeviceTransport = 'adb' | 'agent'
export type DeviceVariant = 'opus' | 'aac'
export type DeviceSelection = 'all' | 'playlists'
export type DeviceCounts = {
  add: number
  update: number
  move: number
  delete: number
  waiting: number
  error: number
  synced: number
}
export type Device = {
  id: number
  name: string
  transport: DeviceTransport
  variant: DeviceVariant
  selection: DeviceSelection
  generation: number
  /** 接続状態（Android は監視が見た状態。iPhone は常に null） */
  connected: boolean | null
  adb_state: string | null
  adb_volume: string | null
  adb_root: string | null
  counts: DeviceCounts
  last_synced_at: number | null
  playlist_ids: number[]
  /** プレイリストごとの同期の状況（選曲のものと、外したが端末に残るもの。少し古いことがある） */
  playlist_states: PlaylistSyncState[]
  /** 同期が途中か実行中（設定を変えられない） */
  open_plan: boolean
  /** open な計画がある（続きを実行か破棄の対象） */
  plan_open: boolean
  /** その端末の queued / running の同期ジョブ */
  sync_job: { id: number; state: 'queued' | 'running' } | null
  /** Mac の同期の進捗（open な計画のものだけ。無ければ null）。receivedAt は受信時にクライアントが付ける */
  sync_progress?: (SyncProgress & { receivedAt?: number }) | null
}
export type SyncProgress = {
  plan_id: number
  done: number
  total: number
  bytes_done: number
  bytes_total: number
  /** bytes/s */
  rate: number
  phase: 'delete' | 'move' | 'fetch' | 'add' | 'send' | 'playlist'
  current: string | null
  updated_at: number
  /** サーバが数えた、最後の進捗からの経過秒 */
  age: number
}
/**
 * Android の同期（device_sync ジョブ）の進捗。job イベントの detail と件数（done / total）から作る
 * （lib/syncProgress.ts の adbProgressFrom）。Mac と違い計画の id・経過時間は持たない
 */
export type AdbProgress = Pick<SyncProgress, 'done' | 'total' | 'bytes_done' | 'bytes_total' | 'rate' | 'current'> & {
  phase: 'delete' | 'move' | 'send' | 'playlist'
}
/** SSE device_progress。計画が閉じたら progress は null */
export type DeviceProgressEvent = { device_id: number; progress: SyncProgress | null }
/**
 * pending: 次の同期で送る収録曲の数。waiting: 準備待ち（Derived 未生成など。同期しても送られない）の収録曲の数。
 * errors: 送れない収録曲の数。reason: プレイリストのファイル自体のエラー
 */
export type PlaylistSyncState = {
  playlist_id: number
  state: 'synced' | 'pending' | 'error' | 'removing'
  pending: number
  waiting: number
  errors: number
  reason: string | null
}
export type DeviceList = { items: Device[] }
/** iPhone のエージェントのワンタイムコード（`POST /api/devices/{id}/pair-code`）。画面の state にだけ持つ */
export interface PairCode {
  code: string
  expires_at: number
}
export type AdbVolume = { volume: string; path: string; free: number; state: 'missing' | 'empty' | 'nonempty' | 'adoptable' }
export type UnregisteredAdb = {
  serial: string
  model: string | null
  state: string
  volumes: AdbVolume[]
  error: string | null
}
/** 既存の保存先を引き継ぐ前のプレビュー（`GET /api/devices/adb/adopt-preview`） */
export type AdoptPreview = {
  device_uuid: string
  tracks_adopted: number
  tracks_dropped: number
  playlists_adopted: number
  playlists_dropped: number
  unmanaged: number
  library_busy: boolean
}
export type UnregisteredList = { items: UnregisteredAdb[] }
export type DiffOp = 'add' | 'update' | 'move' | 'update_move' | 'delete' | 'waiting' | 'error' | 'adopted'
export type DiffItem = {
  op: DiffOp
  track_id: number
  title: string | null
  artist: string | null
  from: string | null
  dest_path: string | null
  reason: string | null
  size: number
  has_copy: boolean
}
export type DiffPlaylist = {
  op: 'add' | 'update' | 'delete' | 'error'
  playlist_id: number
  name: string | null
  dest_path: string | null
  reason: string | null
}
export type DeviceDiff = {
  generation: number
  plan_token: string
  pending_reevaluation: boolean
  items: DiffItem[]
  playlists: DiffPlaylist[]
  estimate: { transfer_bytes: number; peak_bytes: number; free: number | null }
  evaluations: { playlist_id: number; name: string; evaluated_at: number | null; pending: boolean }[]
  counts: DeviceCounts
}
/**
 * bytes: 容量の合計（確定と推定の和）。estimated: そのうち推定で数えた曲の数（送る元のハッシュがまだ無い・古い。
 * 長さ × ビットレートか原本の size。D-107）。unhashed: 推定もできない曲の数。bytes に含まれない
 */
export type SelectionEstimate = { tracks: number; bytes: number; estimated: number; unhashed: number }
/** トラック行の端末ごとの状態（Task 9） */
export type TrackDeviceState =
  | { device_id: number; state: 'synced'; synced_at: number | null }
  | { device_id: number; state: 'pending'; op: 'add' | 'update' | 'move' | 'update_move'; reason: string | null }
  | { device_id: number; state: 'waiting'; reason: string; has_copy: boolean }
  | { device_id: number; state: 'error'; reason: string; has_copy: boolean }
  | { device_id: number; state: 'removing' }

// ── ブラウザからのアップロード（src/import/upload/view.rs・src/api/upload.rs と 1 対 1） ──

/** 送ったもの・ステージングのファイルの種類 */
export type UploadFileClass = 'audio' | 'zip' | 'companion' | 'ignored'
/** 件の状態（強い順。serde tag = kind） */
export type UploadStatus =
  | { kind: 'library_duplicate'; paths: string[] }
  | { kind: 'inbox_exists'; dir: string }
  | { kind: 'append_to'; album: string; track_count: number }
  | { kind: 'needs_name' }
  | { kind: 'new' }
export type UploadRejected = { entry: string; reason: string }
export type UploadZipError = { reason: string; retryable: boolean }
export type UploadZipView = {
  /** 成功した世代（0 = 未展開） */
  generation: number
  unpacking: boolean
  rejected: UploadRejected[]
  error: UploadZipError | null
}
export type UploadOriginView = {
  id: string
  client_path: string
  class: UploadFileClass
  total: number
  received: number
  complete: boolean
  removed: boolean
  damaged: boolean
  zip: UploadZipView | null
}
export type UploadMemberView = {
  /** ファイルのチェックのキー */
  staged: string
  display: string
  publish_name: string
  renamed: boolean
  included: boolean
  library_match: string | null
}
export type UploadGroupView = {
  key: string
  albumartist: string
  album: string | null
  included: boolean
  selectable: boolean
  track_count: number
  format: string
  status: UploadStatus
  statuses: UploadStatus[]
  tracks: UploadMemberView[]
  companions: UploadMemberView[]
}
/** 凍結した件の段階（serde tag = stage。PublishGroupView に平らに入る） */
export type UploadStage =
  | { stage: 'planned' }
  | { stage: 'assembled' }
  | { stage: 'publishing'; dest: string }
  | { stage: 'published'; dest: string }
export type UploadPublishGroupView = {
  key: string
  albumartist: string
  album: string | null
  track_count: number
  companion_count: number
  base_dest: string
} & UploadStage
export type UploadPublishView = { frozen_at: number; groups: UploadPublishGroupView[] }
/** ③ のいまの選択（PATCH は与えた項目を置き換えるので、これを元に足し引きして送る） */
export type UploadChoices = {
  merges: string[][]
  excluded_files: string[]
  excluded_groups: string[]
  included_files: string[]
  included_groups: string[]
}
export type UploadView = {
  id: string
  created_at: number
  updated_at: number
  expires_at: number
  origins: UploadOriginView[]
  busy: boolean
  groups: UploadGroupView[]
  ignored: string[]
  unassigned_companions: string[]
  publish: UploadPublishView | null
  publish_requested_at: number | null
  publish_error: string | null
  discarded_at: number | null
  choices: UploadChoices
}
/** `deletable` が false のもの（読み取りの失敗・新しい版）は捨てられず、GC も消さない */
export type UploadBrokenView = { dir: string; mtime_ns: number; reason: string; deletable: boolean }
export type UploadList = { items: UploadView[]; broken: UploadBrokenView[] }
export type UploadPatch = Partial<UploadChoices> & { removed_origins?: string[] }

/** ダウンロード（操作タブ「書き出し」）の形式 */
export type DownloadFormat = 'flac' | 'aac' | 'opus' | 'mp3' | 'wav'

/** `POST /api/downloads/preview` の応答 */
export type DownloadPreview = {
  selection_token: string
  /** 固めた集合の曲数（見つからない曲を含む） */
  total: number
  copy: number
  transcode: number
  /** 変換のうち、非可逆 → 別の非可逆（音質が落ちる） */
  lossy_to_lossy: number
  missing: number
  estimated_bytes: number
  max_tracks: number
  max_bytes: number
  over_limit: 'tracks' | 'bytes' | null
}

/** `GET /api/downloads` の 1 行 */
export type DownloadItem = {
  job_id: number
  state: JobState
  done: number | null
  total: number | null
  format: DownloadFormat | null
  bitrate: number | null
  /** 組の名前（「アルバム — アーティスト」「アルバム ほか 2 アルバム」など）。古いジョブは null */
  label: string | null
  tracks: number
  created_at: number
  finished_at: number | null
  expires_at: number | null
  bytes: number | null
  /** 完了・期限内・zip がある */
  available: boolean
  /** サーバが zip を最後まで送り出したことがある（目安。ブラウザが保存し終えたかは分からない） */
  received: boolean
  error: string | null
}

export type DownloadList = {
  /** サーバの今（epoch 秒） */
  now: number
  items: DownloadItem[]
}
