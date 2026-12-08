import { describe, expect, test } from 'vitest'
import { ApiError } from '../../api/client'
import { RefreshError } from '../api'
import { isAccessLogin, isToolMissing, showInstallGuide } from './accessLogin'

describe('accessLogin', () => {
  test('tool_missing が付いた access_login を見分ける', () => {
    const e = new RefreshError(409, 'access_login', 'x', true)
    expect(isAccessLogin(e)).toBe(true)
    expect(isToolMissing(e)).toBe(true)
  })

  test('tool_missing が無い access_login はログインのボタンを出す側', () => {
    const e = new RefreshError(409, 'access_login', 'x', false)
    expect(isToolMissing(e)).toBe(false)
    expect(isToolMissing(new ApiError(409, 'access_login'))).toBe(false)
    expect(isToolMissing(new RefreshError(502, 'server', 'x', true))).toBe(false)
    expect(isToolMissing(new Error('x'))).toBe(false)
  })

  test('入れ方の案内は status が false か tool_missing のとき', () => {
    expect(showInstallGuide(false, false)).toBe(true)
    expect(showInstallGuide(null, true)).toBe(true)
    expect(showInstallGuide(true, false)).toBe(false)
    expect(showInstallGuide(null, false)).toBe(false)
  })
})
