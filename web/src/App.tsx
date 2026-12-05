// 画面の骨格（SPEC §12.1、D-58: ヘッダ → プレイヤーバー → 左（ツリー / アルバムアート）・右
// （プロパティ領域 / 表））とアプリ全体の状態。
//
// - 認証: GET /api/auth/session が 401 ならログイン画面。API の 401 でもログイン画面へ戻す
// - 表の集合 = サイドバーの scope + 上部ナビの検索語（filter）+ ソート
// - 選択は lib/selection の immutable な値。表の集合（filter）が変わったら解除し、ソート・SSE では変えない
// - SSE は一覧より先に開く（D-36）。library で表示中ページを取り直し、job / batch で下部バーを更新

import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { apiFetch, apiPost, onUnauthorized } from './api/client'
import type { Device, JobState, LibraryEvent, Playlist, TrackRow } from './api/types'
import { AlbumGrid } from './components/AlbumGrid'
import { AlbumArt } from './components/AlbumArt'
import { RecordsView } from './components/RecordsView'
import { JobsView } from './components/JobsView'
import { Login } from './components/Login'
import { CdView } from './components/CdView'
import { DevicesView } from './components/DevicesView'
import { InboxView } from './components/InboxView'
import { SettingsView } from './components/SettingsView'
import { RightPanel, type SelectionSummary } from './components/RightPanel'
import { SmartRuleEditor, type RuleDraft } from './components/SmartRuleEditor'
import { Sidebar } from './components/Sidebar'
import { TopBar } from './components/TopBar'
import { TrackTable } from './components/TrackTable'
import { UploadView } from './components/UploadView'
import { YoutubeView } from './components/YoutubeView'
import { useAlbums } from './hooks/useAlbums'
import type { RecordsFocus, RecordsTab } from './lib/records'
import { notifyCategoriesChanged } from './lib/categories'
import { useBatchEdit } from './hooks/useBatchEdit'
import { useDragSize } from './hooks/useDragSize'
import { useEvents } from './hooks/useEvents'
import { useHistory } from './hooks/useHistory'
import { useJobSummary } from './hooks/useJobSummary'
import { useOperations } from './hooks/useOperations'
import { useDownloads } from './hooks/useDownloads'
import { usePlayer } from './hooks/usePlayer'
import { usePlaylists } from './hooks/usePlaylists'
import { useSettings } from './hooks/useSettings'
import { useTheme } from './hooks/useTheme'
import { useCdDrive } from './hooks/useCdDrive'
import type { DriveStatus } from './lib/cdDrive'
import { useCdLookup } from './hooks/useCdLookup'
import { useCdRip } from './hooks/useCdRip'
import { useInbox } from './hooks/useInbox'
import { useInboxSummary } from './hooks/useInboxSummary'
import { useDevices } from './hooks/useDevices'
import { useLocalStorageState } from './hooks/useLocalStorageState'
import { jobStateChanged, totalBadge } from './lib/devices'
import { useTrackDetails } from './hooks/useTrackDetails'
import { useTracks } from './hooks/useTracks'
import { useSubscriptions } from './hooks/useSubscriptions'
import { useUpload } from './hooks/useUpload'
import { OPENED_WITH_URL, useYoutube } from './hooks/useYoutube'
import { albumsOfRows } from './lib/albumGain'
import { PendingCounter, type PendingCount } from './lib/pendingCount'
import { effectiveSort, scopeAfterPlaylistDelete, sortForScope } from './lib/playlists'
import {
  type AlbumSel,
  clickAlbum,
  EMPTY_ALBUM_SEL,
  selectAllAlbums,
  liveAlbumSel,
  scopeForAlbums,
  scopeForAll,
  gridFilter,
  scopeForPlaylist,
  type SidebarScope,
  tableFilter,
} from './lib/albumSelection'
import { hasSidebar, type View } from './lib/views'
import {
  DEFAULT_SORT,
  filterToParam,
  sortToParam,
  toggleSort,
  type Filter,
  type Sort,
  type SortKey,
} from './lib/filter'
import {
  clickRow,
  rangeSelect,
  isSelected,
  NO_SELECTION,
  selectAll,
  selectionCount,
  settleFilterTotal,
  type ClickModifiers,
  type Selection,
  type VisibleOrder,
} from './lib/selection'

type AuthState = 'checking' | 'in' | 'out'

export default function App() {
  const [auth, setAuth] = useState<AuthState>('checking')
  useEffect(() => {
    apiFetch('/api/auth/session')
      .then(() => setAuth('in'))
      .catch(() => setAuth('out'))
  }, [])
  useEffect(() => onUnauthorized(() => setAuth('out')), [])

  if (auth === 'checking') return <main className="login muted">確認中…</main>
  if (auth === 'out') return <Login onLoggedIn={() => setAuth('in')} />
  return <Shell onLogout={() => setAuth('out')} />
}

/** 端末の一覧が未取得のときの空配列（参照を固定して表の列定義を作り直さない） */
const NO_DEVICES: Device[] = []

function Shell({ onLogout }: { onLogout: () => void }) {
  // `/youtube?url=` で開かれたら YouTube 画面から始める（ブックマークレットの受け口。hooks/useYoutube）
  const [view, setView] = useState<View>(OPENED_WITH_URL ? 'youtube' : 'tracks')
  // YouTube 画面の ④ から Inbox を開いたときに選ぶ件（D-87）
  const [inboxFocus, setInboxFocus] = useState<string | null>(null)
  const clearInboxFocus = useCallback(() => setInboxFocus(null), [])
  // YouTube の ④ とアップロードの ⑤ から: Inbox を開いてその件を選ぶ（一覧に現れるまで待つ。D-87）
  const openInboxAt = useCallback((dir?: string) => {
    setInboxFocus(dir ?? null)
    setView('inbox')
  }, [])
  const [scope, setScope] = useState<SidebarScope>({})
  // ツリーとアルバムグリッドで共有するアルバムの選択（state だけに持ち、F5 で解除。D-117）
  const [albumSelState, setAlbumSel] = useState<AlbumSel>(EMPTY_ALBUM_SEL)
  const [query, setQuery] = useState('')
  const [sort, setSort] = useState<Sort>(DEFAULT_SORT)
  const [selection, setSelection] = useState<Selection>(NO_SELECTION)
  /** filter 形の選択時にサーバが返していた total（選択集合の件数の基準） */
  const [selectionTotal, setSelectionTotal] = useState<number | null>(null)
  /** filter 形の選択の「うち反映待ち」。選択時のフィルタ文字列をキーに持つ（lib/pendingCount） */
  const [pendingCount, setPendingCount] = useState<PendingCount | null>(null)
  const [pendingCounter] = useState(
    () =>
      new PendingCounter(
        (url, signal) => apiFetch<{ total: number }>(url, { signal }),
        setPendingCount,
      ),
  )
  const [sseOpen, setSseOpen] = useState(false)
  const [connected, setConnected] = useState(false)
  // プロパティタブの詳細キャッシュの世代。タグやファイルが変わり得るイベントで進める
  const [detailsVersion, setDetailsVersion] = useState(0)
  const bumpDetails = useCallback(() => setDetailsVersion((v) => v + 1), [])

  // ルール編集中は表を編集中の DSL（WHERE）で差し替える（P1-7）。空なら scope のまま
  const [ruleDraft, setRuleDraft] = useState<RuleDraft | null>(null)
  const [draftDsl, setDraftDsl] = useState('')
  const draftTimer = useRef<number | null>(null)
  // アルバム画面のグリッドはツリーの選択とプレイリストでは絞らない（フラグ・端末に未反映・検索語だけ。D-117）
  const gridParam = filterToParam(gridFilter(scope, query))
  const albums = useAlbums(sseOpen, gridParam, view === 'albums')
  // 一覧の取り直しで消えたアルバムは選択から落とす（存在しない id で表を絞らない）。一覧の初回取得前は落とさない
  const albumSel = useMemo(
    () => liveAlbumSel(albumSelState, albums.loaded ? albums.albums : null),
    [albumSelState, albums.loaded, albums.albums],
  )
  const filter: Filter = useMemo(
    () => (ruleDraft && draftDsl ? { dsl: draftDsl, q: query || undefined } : tableFilter(scope, albumSel, query)),
    [scope, albumSel, query, ruleDraft, draftDsl],
  )
  const filterParam = filterToParam(filter)
  // 表・選択の操作に使うソート（position はプレイリストの中だけ。lib/playlists）
  const tableSort = useMemo(() => effectiveSort(filter, sort), [filter, sort])

  // 一覧は SSE を開いてから取る（開く前のイベントを失わない。D-36）
  const tracks = useTracks(filter, tableSort, sseOpen)
  const playlists = usePlaylists(sseOpen)
  const refreshPlaylists = playlists.refresh
  const jobs = useJobSummary(sseOpen)
  const youtube = useYoutube(sseOpen && view === 'youtube')
  const subs = useSubscriptions(sseOpen && view === 'youtube')
  const upload = useUpload(sseOpen && view === 'upload')
  // 履歴は画面を開いたときに取り、開いている間は batch イベントで取り直す
  const [recordsTab, setRecordsTab] = useState<RecordsTab>('history')
  const history = useHistory(sseOpen && view === 'records' && recordsTab === 'history')
  /** ジョブ / 退避ファイルから「バッチ #n」で飛んできたときに開くバッチ */
  const [historyFocus, setHistoryFocus] = useState<number | null>(null)
  /** ログタブを絞る album（照合結果・プロパティ・ジョブから開いたとき。×で外す） */
  const [logsAlbum, setLogsAlbum] = useState<number | null>(null)
  /** 他の画面から記録画面へ（バッチ #n → 編集履歴、album → ログ） */
  const openRecords = useCallback((f: RecordsFocus) => {
    setRecordsTab(f.tab)
    if (f.tab === 'history' && f.batchId != null) setHistoryFocus(f.batchId)
    if (f.tab === 'logs') setLogsAlbum(f.albumId ?? null)
    setView('records')
  }, [])
  const openBatch = useCallback((id: number) => openRecords({ tab: 'history', batchId: id }), [openRecords])
  const settings = useSettings(sseOpen && view === 'settings')
  const theme = useTheme()
  const cd = useCdLookup()
  const rip = useCdRip()
  // CD 画面を開いている間ドライブを見て、新しいディスクが出たら表を出してから照会を始める
  // （P2-1、P4-20。setDisc が先: 照会を待たずにトラック表を出す）
  const { lookupToc, setDisc } = cd
  const onNewDisc = useCallback(
    (toc: string, s: DriveStatus) => {
      setDisc(toc, s.tracks)
      void lookupToc(toc, { isrcs: s.isrcs, mcn: s.mcn })
    },
    [lookupToc, setDisc],
  )
  const drive = useCdDrive(sseOpen && view === 'cd', onNewDisc)
  // 上部バーのバッジは画面に関わらず要る（取り込んだ次にどこを見るかの導線。P4-20）
  const inboxSummary = useInboxSummary(sseOpen)
  // Inbox は画面を開いたときに取り、開いている間は inbox ジョブの job イベントで取り直す。
  // 承認 / 却下 / 下書きに戻す は件数を変えるので、バッジにも知らせる（却下と下書きに戻すは
  // ジョブを作らないため、job イベントでは拾えない）
  const inbox = useInbox(sseOpen && view === 'inbox', inboxSummary.refresh)
  // 端末の一覧は画面に関わらず取る（ナビの未反映バッジ）。差分は端末タブで選んだ端末だけ（P5-2）
  const [deviceId, setDeviceId] = useLocalStorageState<number | null>(
    'devices.selected',
    null,
    (v): v is number | null => v === null || typeof v === 'number',
  )
  const devices = useDevices(sseOpen, view === 'devices' ? deviceId : null)
  // 書き出し（操作タブ）。自動ダウンロードはライブラリ以外を見ていても効くので、job イベントは常に渡す
  const downloads = useDownloads(selection)
  const refreshDownloads = downloads.refresh
  const visibleEnd = useRef(0)

  // filter 形の選択の「うち反映待ち」。選択集合は immutable でも中の行の pending はバッチの進行で
  // 変わるので、選択時に加えて batch / library / resync / 再接続でも数え直す（世代管理は counter 側）
  const selectionFilterKey = selection.kind === 'filter' ? selection.filter : null
  const refreshPending = useCallback(() => {
    if (selectionFilterKey != null) pendingCounter.refresh(selectionFilterKey)
  }, [pendingCounter, selectionFilterKey])
  useEffect(() => {
    if (selectionFilterKey == null) pendingCounter.clear()
    else pendingCounter.refresh(selectionFilterKey)
  }, [pendingCounter, selectionFilterKey])

  const onLibrary = useCallback(
    (e: LibraryEvent) => {
      albums.refresh()
      // スキャンが Library 直下のフォルダ名から category の語彙を足していることがある（D-92）
      notifyCategoriesChanged()
      // missing の件数が変わる
      refreshPlaylists()
      // 選択集合内の行が変わったかは client で分からないので、library は常に数え直す
      refreshPending()
      bumpDetails()
      const keep = Math.max(visibleEnd.current + 1, 1)
      if (e.kind === 'bulk') {
        tracks.reload(keep)
        return
      }
      // ids: 表示中（読み込み済み）に含まれる id があるときだけ取り直す
      if (e.track_ids.some((id) => tracks.byId.has(id))) tracks.reload(keep)
    },
    [albums, refreshPlaylists, tracks, refreshPending, bumpDetails],
  )
  /** 表示範囲・ジョブ要約・アルバム・反映待ち集計をまとめて取り直す（再接続 / resync） */
  const refreshAll = useCallback(() => {
    jobs.refresh()
    albums.refresh()
    refreshPlaylists()
    tracks.reload(Math.max(visibleEnd.current + 1, 1))
    refreshPending()
    bumpDetails()
    // 切れている間に Inbox が変わっていることがある（周期監視の走査・配置）。
    // バッジは 60 秒の周期でしか直らないので、ここでも取り直す（P4-20）
    inboxSummary.refresh()
    devices.refresh()
    // 切れている間に終わったダウンロードを一覧に出す（このタブで始めたものなら自動で落とす）
    refreshDownloads()
    if (view === 'records' && recordsTab === 'history') history.refresh()
  }, [jobs, albums, refreshPlaylists, tracks, refreshPending, bumpDetails, inboxSummary, devices, refreshDownloads, view, recordsTab, history])
  // SSE が切れたとき（401 で閉じられた場合を含む）にセッションを確かめる。401 なら
  // apiFetch の onUnauthorized 経由でログイン画面へ戻る。連続するエラーは 5 秒に 1 回に間引くが、
  // 最後のエラーは必ず確認する（サーバ再起動直後は接続拒否 → 再接続で 401 の順に来る。
  // 401 の EventSource は再接続しないので、そこで捨てると二度と気付けない）
  const lastAuthCheck = useRef(0)
  const authCheckTimer = useRef<number | null>(null)
  const checkSession = useCallback(() => {
    const run = () => {
      lastAuthCheck.current = Date.now()
      authCheckTimer.current = null
      apiFetch('/api/auth/session').catch(() => {})
    }
    const wait = 5000 - (Date.now() - lastAuthCheck.current)
    if (wait <= 0) run()
    else if (authCheckTimer.current == null) authCheckTimer.current = window.setTimeout(run, wait)
  }, [])
  // ジョブの完了は行の値（RG / FLAC 検査 / Derived のバッジ、プロパティの詳細）を変えるが、
  // `library` イベントは scan だけが流す（SPEC §9）。done / failed のたびに表示ページを取り直すと
  // 一括の transcode で数千回になるので 3 秒に 1 回に間引く（D-58）
  const rowRefreshTimer = useRef<number | null>(null)
  // ジョブごとの直前の状態（端末タブを状態の変化でだけ取り直す）
  const jobStates = useRef(new Map<number, JobState>())
  const scheduleRowRefresh = useCallback(() => {
    if (rowRefreshTimer.current != null) return
    rowRefreshTimer.current = window.setTimeout(() => {
      rowRefreshTimer.current = null
      tracks.reload(Math.max(visibleEnd.current + 1, 1))
      bumpDetails()
    }, 3000)
  }, [tracks, bumpDetails])
  useEffect(
    () => () => {
      if (rowRefreshTimer.current != null) window.clearTimeout(rowRefreshTimer.current)
    },
    [],
  )
  useEvents({
    onOpen: (reconnect) => {
      setSseOpen(true)
      setConnected(true)
      // 切断中に流れた job / batch / library は再送されない（D-40）。開き直したら全部取り直す
      if (reconnect) refreshAll()
    },
    onError: () => {
      setConnected(false)
      checkSession()
    },
    onJob: (e) => {
      jobs.refresh()
      rip.onJob(e)
      devices.onJob(e)
      downloads.onJob(e)
      youtube.refresh()
      subs.refresh()
      // upload ジョブ（展開・公開）の進みで ② ③ ⑤ が変わる。job イベントに種別は無いので毎回（hook 側で間引く）
      upload.refresh()
      if (e.state === 'done' || e.state === 'failed') scheduleRowRefresh()
      // inbox ジョブの完了は件の状態（走査の結果、placed / failed）を変える。job イベントに種別は
      // 無いので、Inbox を開いている間は完了のたびに取り直す（hook 側で 250ms に間引く）
      if (e.state === 'done' || e.state === 'failed') {
        // バッジは画面に関わらず更新する（Inbox を開いていなくても数字が増える）
        inboxSummary.refresh()
        if (view === 'inbox') inbox.refresh()
      }
      // 端末の差分はハッシュ計算・変換・評価の完了で変わり、端末タブの同期の表示（待ち・実行中・取り消し）は
      // 端末ジョブの状態で変わる。job イベントに種別は無いので、どのジョブでも状態が変わったら取り直す
      // （進捗だけのイベントでは取らない。hook 側で静かになってから取る）
      if (jobStateChanged(jobStates.current, e)) devices.refreshAfterJob()
    },
    onBatch: () => {
      jobs.refresh()
      // バッチの状態変化は反映待ち / conflict バッジと「うち反映待ち」を変える
      tracks.reload(Math.max(visibleEnd.current + 1, 1))
      refreshPending()
      bumpDetails()
      if (view === 'records' && recordsTab === 'history') history.refresh()
    },
    onLibrary,
    onResync: refreshAll,
    onDeviceProgress: devices.onProgress,
    onPlaylist: (e) => {
      // 再評価で項目が変わった: 一覧の件数と、表示中ならその表を取り直す
      refreshPlaylists()
      if (scope.playlist_id != null && e.playlist_ids.includes(scope.playlist_id)) {
        tracks.reload(Math.max(visibleEnd.current + 1, 1))
      }
    },
  })

  // ---------------------------------------------------------------- 選択

  const handleRowClick = useCallback(
    (id: number, mods: ClickModifiers, order: VisibleOrder) => {
      // filter 形を持ったまま表示フィルタを変えた後の Ctrl / Shift は無視される（lib/selection）
      setSelection((prev) => clickRow(prev, id, mods, order, filterParam))
    },
    [filterParam],
  )
  const handleRangeSelect = useCallback((id: number, order: VisibleOrder, from: number | null) => {
    setSelection((prev) => rangeSelect(prev, id, order, from))
  }, [])
  const handleSelectAll = useCallback(() => {
    setSelection(selectAll(filterParam))
    // 1 ページ目が届く前なら null。同じフィルタの total が届いた時点で下の effect が一度だけ確定する
    setSelectionTotal(tracks.snapshot.total)
  }, [filterParam, tracks.snapshot.total])
  // Ctrl+A 時に total が無かった場合、同じフィルタの total が届いた描画で一度だけ確定する
  // （描画中の setState は「前回描画の情報を保持する」React の作法。effect 経由より 1 描画早い）
  const settled = settleFilterTotal(selection, selectionTotal, filterParam, tracks.snapshot.total)
  if (settled != null && selectionTotal == null) setSelectionTotal(settled)
  const clearSelection = useCallback(() => {
    setSelection(NO_SELECTION)
    setSelectionTotal(null)
  }, [])
  // 表の集合（scope・検索語・ルール編集中の DSL）が変わったら選択を解除する。右パネルの対象は
  // 表示中の表の行だけにする（前の表示で選んだ行が「選択 N 件」として残らない）。ソートは集合を
  // 変えないので解除しない。描画中の setState は上と同じ「前回描画の情報を保持する」作法
  const [selectionView, setSelectionView] = useState(filterParam)
  if (selectionView !== filterParam) {
    setSelectionView(filterParam)
    setSelection(NO_SELECTION)
    setSelectionTotal(null)
  }

  const pendingInFilter =
    selectionFilterKey != null && pendingCount?.key === selectionFilterKey ? pendingCount.total : null

  const selectedRows: TrackRow[] = useMemo(() => {
    if (selection.kind === 'none') return []
    if (selection.kind === 'ids') {
      const out: TrackRow[] = []
      for (const id of selection.ids) {
        const r = tracks.byId.get(id)
        if (r) out.push(r)
      }
      return out
    }
    // filter 形: 表示フィルタが同じときだけ読み込み済み行から拾う
    if (selection.filter !== filterParam) return []
    return tracks.snapshot.rows.filter((r) => isSelected(selection, r.id))
  }, [selection, tracks.byId, tracks.snapshot.rows, filterParam])

  const summary: SelectionSummary = useMemo(() => {
    const count = selectionCount(selection, selectionTotal)
    if (selection.kind === 'ids') {
      return { count, pending: selectedRows.filter((r) => r.pending_batch_id != null).length }
    }
    if (selection.kind === 'filter') {
      // 除外した行のうち反映待ちだったものは差し引く（読み込み済みで判定できる分だけ）
      let excludedPending = 0
      for (const id of selection.excludeIds) {
        if (tracks.byId.get(id)?.pending_batch_id != null) excludedPending++
      }
      return {
        count,
        pending: pendingInFilter == null ? null : Math.max(0, pendingInFilter - excludedPending),
      }
    }
    return { count: 0, pending: 0 }
  }, [selection, selectionTotal, selectedRows, pendingInFilter, tracks.byId])

  // プロパティタブの詳細（選択行の先頭 50 件）
  const selectedIds = useMemo(() => selectedRows.map((r) => r.id), [selectedRows])
  const details = useTrackDetails(selectedIds, detailsVersion, sseOpen && view === 'tracks')

  // ---------------------------------------------------------------- 一括編集

  const edit = useBatchEdit(selection, sortToParam(tableSort))
  const operations = useOperations(selection, sortToParam(tableSort))
  // 操作タブの album gain 切り替え（選択行が属する album。D-74）
  const [albumGainError, setAlbumGainError] = useState<string | null>(null)
  const albumGainAlbums = useMemo(() => albumsOfRows(selectedRows, albums.albums), [selectedRows, albums.albums])
  const { busy: albumsBusy, setAlbumGain } = albums
  const albumGain = useMemo(
    () => ({
      albums: albumGainAlbums,
      busy: albumsBusy,
      error: albumGainError,
      onToggle: (id: number, on: boolean) => {
        void setAlbumGain(id, on).then((err) => setAlbumGainError(err))
      },
    }),
    [albumGainAlbums, albumsBusy, setAlbumGain, albumGainError],
  )
  const handleInlineEdit = useCallback(
    (id: number, columnId: string, value: string) => edit.applyInline(id, columnId, value),
    [edit],
  )

  // ---------------------------------------------------------------- 再生

  const player = usePlayer(tracks.snapshot.rows, tracks.snapshot.exhausted, tracks.ensure)

  // ---------------------------------------------------------------- 表示

  // 表示中のソート（effectiveSort）を基準に切り替える。position を退避したままルールの編集に入ったとき、
  // 退避した position から切り替えると表示中と同じソートになり、最初のクリックが効かない
  const handleSort = useCallback(
    (key: SortKey) => setSort((s) => toggleSort(effectiveSort(filter, s), key)),
    [filter],
  )
  const handleRange = useCallback((end: number) => {
    visibleEnd.current = end
  }, [])
  // サイドバーの scope（プレイリスト・フラグ・端末に未反映）。ツリーと同じく画面は移らない
  const changeScope = useCallback(
    (s: SidebarScope) => {
      // プレイリストに入ったら position 順、出たら既定ソートへ（lib/playlists）
      setSort((sort) => sortForScope(scope, s, sort))
      setScope(s)
      // プレイリストとアルバムの選択は排他
      if (s.playlist_id != null) setAlbumSel(EMPTY_ALBUM_SEL)
    },
    [scope],
  )
  // サイドバーでプレイリストを選んだとき。アルバム画面ならライブラリへ移る（プレイリストはアルバムの集合ではない）。
  // 移るのはこの操作だけで、プレイリストを開いたまま押したフラグ・All Music などでは移らない
  const openPlaylist = useCallback(
    (id: number) => {
      changeScope(scopeForPlaylist(scope, id))
      if (view === 'albums') setView('tracks')
    },
    [scope, view, changeScope],
  )
  const changeAlbumSel = useCallback(
    (sel: AlbumSel) => {
      setAlbumSel(sel)
      changeScope(scopeForAlbums(scope, sel))
    },
    [scope, changeScope],
  )
  // Inbox・CD の「アルバムを開く」: そのアルバムだけを選んでライブラリへ。フラグも外す（配置直後のアルバムが
  // 残ったフラグで 0 件に見えないように。D-117）
  const openAlbum = useCallback(
    (id: number) => {
      setSort((sort) => sortForScope(scope, {}, sort))
      setScope({})
      setAlbumSel({ ids: new Set([id]), anchor: id })
      setView('tracks')
    },
    [scope],
  )


  // ---------------------------------------------------------------- プレイリスト（P1-6）

  const [playlistNotice, setPlaylistNotice] = useState<string | null>(null)
  const currentPlaylist = useMemo(
    () => (scope.playlist_id == null ? null : (playlists.items.find((p) => p.id === scope.playlist_id) ?? null)),
    [scope.playlist_id, playlists.items],
  )
  const playlistName = (id: number) => playlists.items.find((p) => p.id === id)?.name ?? `#${id}`
  const reloadIfCurrent = useCallback(
    (playlistId: number) => {
      if (scope.playlist_id === playlistId) tracks.reload(Math.max(visibleEnd.current + 1, 1))
    },
    [scope.playlist_id, tracks],
  )
  const failNotice = (e: unknown) => setPlaylistNotice(`失敗: ${e instanceof Error ? e.message : String(e)}`)
  const openRuleEditor = (p: Playlist | null) => {
    setRuleDraft(p ? { id: p.id, name: p.name, rule: p.rule_source ?? '' } : { id: null, name: '', rule: '' })
    setDraftDsl(p?.rule_source ?? '')
    setView('tracks')
  }
  const closeRuleEditor = () => {
    setRuleDraft(null)
    setDraftDsl('')
  }
  const handleDraft = (d: RuleDraft) => {
    setRuleDraft(d)
    // 表への反映は 250ms 遅らせる（検索語と同じ）。不正な DSL は 400 で表が空になるだけ
    if (draftTimer.current != null) window.clearTimeout(draftTimer.current)
    draftTimer.current = window.setTimeout(() => setDraftDsl(d.rule.trim()), 250)
  }
  const addToPlaylist = async (playlistId: number, what: Selection | number[]) => {
    try {
      const r = await playlists.addTracks(playlistId, what, sortToParam(tableSort))
      if (!r) return
      setPlaylistNotice(
        `「${playlistName(playlistId)}」に ${r.added} 件を追加${r.skipped > 0 ? `（${r.skipped} 件は既に入っている）` : ''}`,
      )
      reloadIfCurrent(playlistId)
    } catch (e) {
      failNotice(e)
    }
  }
  const removeSelectedFromPlaylist = async () => {
    if (!currentPlaylist || selection.kind === 'none') return
    try {
      const r = await playlists.removeTracks(currentPlaylist.id, selection)
      if (!r) return
      setPlaylistNotice(`「${currentPlaylist.name}」から ${r.removed} 件を除外`)
      clearSelection()
      reloadIfCurrent(currentPlaylist.id)
    } catch (e) {
      failNotice(e)
    }
  }
  const reorderPlaylist = async (trackIds: number[], before: number | null) => {
    if (!currentPlaylist) return
    try {
      await playlists.moveTracks(currentPlaylist.id, trackIds, before)
      reloadIfCurrent(currentPlaylist.id)
    } catch (e) {
      failNotice(e)
    }
  }
  const logout = async () => {
    try {
      await apiPost('/api/auth/logout', {})
    } finally {
      onLogout()
    }
  }

  // 左右の境界（左カラムの幅）と、左カラム内のアルバムアートの高さ
  const sideDrag = useDragSize({
    key: 'layout.sidebar',
    cssVar: '--sidebar-w',
    fallback: 340,
    min: 200,
    max: 800,
    axis: 'x',
    direction: 1,
  })
  const artDrag = useDragSize({
    key: 'layout.art',
    cssVar: '--art-h',
    fallback: 320,
    min: 0,
    max: 800,
    axis: 'y',
    direction: -1,
  })
  // アートワーク: 選択行（先頭）、無ければ再生中のトラック。表示はトラック自身の画像 → album の画像（D-61）
  const artTrack = selectedRows[0] ?? player.track ?? null
  const artAlbum = useMemo(() => {
    const albumId = artTrack?.album_id ?? null
    return albumId == null ? null : (albums.albums.find((a) => a.id === albumId) ?? null)
  }, [artTrack, albums.albums])

  // ツリーの選択が表に効く画面（ライブラリ / アルバム）だけ左カラムを出す（P4-20、SPEC §12.1）
  const sidebar = hasSidebar(view)

  return (
    <div className={`shell${sidebar ? '' : ' full'}`}>
      <TopBar
        view={view}
        onView={setView}
        summary={jobs.summary}
        inbox={inboxSummary.summary}
        devices={devices.items ? totalBadge(devices.items) : null}
        connected={connected}
        onLogout={logout}
        player={player}
      />
      {sidebar && (
      <>
      <div className="left-col">
      <Sidebar
        albums={albums.albums}
        scope={scope}
        onScope={changeScope}
        onOpenPlaylist={openPlaylist}
        albumSel={albumSel}
        onAlbumSel={changeAlbumSel}
        query={query}
        onQuery={setQuery}
        playlists={playlists}
        onPlaylistDeleted={(id) => {
          // 表示中のプレイリストを消したら「すべて」へ（行キャッシュと position ソートを残さない）
          // フラグ・端末に未反映は残す（All Music と同じ。D-117）
          if (scopeAfterPlaylistDelete(scope, id) !== scope) changeScope(scopeForAll(scope))
        }}
        onDropTracks={(id, ids) => void addToPlaylist(id, ids)}
        onEditRule={openRuleEditor}
        onRefreshed={reloadIfCurrent}
        playlistNotice={playlistNotice ?? devices.error}
        onPlaylistNotice={(t) => {
          setPlaylistNotice(t)
          if (t == null) devices.clearError()
        }}
        devices={devices.items}
        onToggleDevice={(d, pid) => {
          // 失敗は devices.error（deviceMessage 済み）に入り、プレイリスト区画の notice に出る
          setPlaylistNotice(null)
          void devices.toggleDevicePlaylist(d.id, pid)
        }}
      />
      <div className="divider-h" onMouseDown={artDrag.onMouseDown} title="ドラッグで高さを変更" />
      <AlbumArt track={artTrack} album={artAlbum} />
      </div>
      <div className="divider-v" onMouseDown={sideDrag.onMouseDown} title="ドラッグで幅を変更" />
      </>
      )}
      <div className="right-col">
      {view === 'tracks' && (
      <RightPanel
        selection={selection}
        devices={devices.items ?? NO_DEVICES}
        summary={summary}
        selectedRows={selectedRows}
        details={details}
        edit={edit}
        ops={operations}
        downloads={downloads}
        playlists={playlists.items}
        onAddToPlaylist={(id) => void addToPlaylist(id, selection)}
        onOpenLog={(albumId) => openRecords({ tab: 'logs', albumId })}
        albumGain={albumGain}
      />
      )}
      <main className="center">
        {view === 'tracks' && ruleDraft && (
          <SmartRuleEditor
            draft={ruleDraft}
            playlists={playlists}
            onDraft={handleDraft}
            onSaved={(id) => {
              closeRuleEditor()
              setPlaylistNotice('スマートプレイリストを保存して評価した')
              changeScope(scopeForPlaylist(scope, id))
            }}
            onCancel={closeRuleEditor}
          />
        )}
        {view === 'tracks' ? (
          <TrackTable
            devices={devices.items ?? NO_DEVICES}
            rows={tracks.snapshot.rows}
            total={tracks.snapshot.total}
            loading={tracks.snapshot.loading}
            error={tracks.snapshot.error}
            ensure={tracks.ensure}
            sort={tableSort}
            onSort={handleSort}
            selection={selection}
            highlightFilterSelection={selection.kind === 'filter' && selection.filter === filterParam}
            onRowClick={handleRowClick}
            onRangeSelect={handleRangeSelect}
            onSelectAll={handleSelectAll}
            onClearSelection={clearSelection}
            onRangeChange={handleRange}
            preview={edit.preview}
            onInlineEdit={handleInlineEdit}
            onPlay={player.play}
            playingId={player.track?.id ?? null}
            playlist={
              currentPlaylist && currentPlaylist.kind === 'manual' && !ruleDraft
                ? {
                    name: currentPlaylist.name,
                    reorderable: tableSort.key === 'position' && !tableSort.desc,
                    onRemoveSelected: () => void removeSelectedFromPlaylist(),
                    onReorder: (ids, before) => void reorderPlaylist(ids, before),
                  }
                : null
            }
          />
        ) : view === 'albums' ? (
          <AlbumGrid
            albums={albums.filtered}
            total={albums.albums.length}
            filtered={gridParam !== ''}
            pending={albums.filterPending}
            error={albums.filterError ?? albums.error}
            selected={albumSel.ids}
            onClick={(id, mods, order) => changeAlbumSel(clickAlbum(albumSel, id, mods, order))}
            onSelectAll={(order) => changeAlbumSel(selectAllAlbums(order))}
            onClear={() => changeAlbumSel(EMPTY_ALBUM_SEL)}
            onOpen={() => setView('tracks')}
          />
        ) : view === 'inbox' ? (
          <InboxView
            inbox={inbox}
            onOpenAlbum={openAlbum}
            focusDir={inboxFocus}
            onFocused={clearInboxFocus}
          />
        ) : view === 'cd' ? (
          <CdView
            cd={cd}
            drive={drive}
            rip={rip}
            onOpenInbox={() => setView('inbox')}
            onOpenAlbum={openAlbum}
          />
        ) : view === 'youtube' ? (
          <YoutubeView
            youtube={youtube}
            subs={subs}
            jobs={jobs}
            onOpenInbox={openInboxAt}
          />
        ) : view === 'upload' ? (
          <UploadView upload={upload} onOpenInbox={openInboxAt} />
        ) : view === 'devices' ? (
          <DevicesView devices={devices} selectedId={deviceId} onSelect={setDeviceId} playlists={playlists} />
        ) : view === 'jobs' ? (
          <JobsView
            jobs={jobs}
            onOpenBatch={openBatch}
            onOpenLog={(id) => openRecords({ tab: 'logs', albumId: id })}
          />
        ) : view === 'records' ? (
          <RecordsView
            tab={recordsTab}
            onTab={setRecordsTab}
            history={history}
            historyFocus={historyFocus}
            onOpenBatch={openBatch}
            logsAlbum={logsAlbum}
            onClearLogsAlbum={() => setLogsAlbum(null)}
          />
        ) : (
          <SettingsView settings={settings} theme={theme} />
        )}
      </main>
      </div>
    </div>
  )
}
