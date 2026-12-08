// Mac のローカル画面（spindle-agent ui）の入口。配色は OS の設定に従う（local.css の prefers-color-scheme）

import { StrictMode } from 'react'
import { createRoot } from 'react-dom/client'
import { App } from './App'
import './local.css'

const root = document.getElementById('root')
if (root)
  createRoot(root).render(
    <StrictMode>
      <App />
    </StrictMode>,
  )
