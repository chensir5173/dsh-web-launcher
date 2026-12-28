import { StrictMode } from 'react'
import { createRoot } from 'react-dom/client'
import { App } from './App'
import { LauncherProvider } from './state/LauncherContext'
import './styles/tokens.css'
import './styles/app.css'
import './styles/pages.css'
import './styles/close-behavior.css'

createRoot(document.getElementById('root')!).render(
  <StrictMode>
    <LauncherProvider>
      <App />
    </LauncherProvider>
  </StrictMode>,
)
