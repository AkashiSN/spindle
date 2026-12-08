import react from '@vitejs/plugin-react'
import { defineConfig } from 'vite'

// Mac のローカル画面（spindle-agent ui）。PC・スマホとは別の vite ビルドで dist-local へ出し、
// spindle-agent に rust-embed で同梱する（PC の dist には何も足さない）。
//
// `npm run dev:local` で開発するときは、`spindle-agent ui --no-open` が出した URL
// （http://127.0.0.1:<port>/?k=<乱数>）を SPINDLE_AGENT_UI に渡す。/api/local をそこへ中継し、
// エージェントの検査（Host・セッション Cookie・CSRF）を通るように Host・Origin・Cookie を付け替える
function agentProxy() {
  const raw = process.env.SPINDLE_AGENT_UI
  if (!raw) return undefined
  const url = new URL(raw)
  const target = url.origin
  const k = url.searchParams.get('k') ?? ''
  return {
    '/api/local': {
      target,
      changeOrigin: true,
      headers: { origin: target, cookie: `spindle_agent_${url.port}=${k}` },
    },
  }
}

export default defineConfig({
  root: 'local',
  base: '/',
  plugins: [react()],
  build: {
    outDir: '../dist-local',
    emptyOutDir: true,
  },
  server: {
    proxy: agentProxy(),
  },
})
