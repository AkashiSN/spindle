// refresh の 409 access_login の読み取り。cloudflared が無いとき（tool_missing）は
// ログインのボタンではなく、入れ方の案内を出す

import { ApiError } from '../../api/client'
import { RefreshError } from '../api'

/** 409 access_login か */
export function isAccessLogin(e: unknown): e is ApiError {
  return e instanceof ApiError && e.code === 'access_login'
}

/** access_login の本文に `tool_missing: true`（cloudflared が見つからない）が付いているか */
export function isToolMissing(e: unknown): boolean {
  return isAccessLogin(e) && e instanceof RefreshError && e.toolMissing
}

/** ダイアログで入れ方の案内を出すか。status で分かっている（false）か、更新の応答が tool_missing のとき */
export function showInstallGuide(cloudflared: boolean | null, toolMissing: boolean): boolean {
  return cloudflared === false || toolMissing
}
