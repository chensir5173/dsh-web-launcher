import { defineConfig } from 'vite'
import react from '@vitejs/plugin-react'

// https://vite.dev/config/
export default defineConfig({
  plugins: [react()],
  server: {
    proxy: {
      // 开发环境把 /api（含 /api/events SSE）代理到本地启动器后端
      '/api': {
        target: 'http://127.0.0.1:17800',
        changeOrigin: true,
      },
    },
  },
  build: {
    outDir: 'dist',
  },
})
