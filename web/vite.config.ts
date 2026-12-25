import { defineConfig } from 'vite'
import react from '@vitejs/plugin-react'
import tailwind from '@tailwindcss/vite'
export default defineConfig({
  plugins: [react(), tailwind()],
  // Embedded pages permit only same-origin fonts. Emit even tiny font subsets as files.
  build: { assetsInlineLimit: 0, license: { fileName: 'THIRD-PARTY-NOTICES.txt' } },
  server: { proxy: { '/api': { target: 'http://127.0.0.1:7391', changeOrigin: false } } },
})
