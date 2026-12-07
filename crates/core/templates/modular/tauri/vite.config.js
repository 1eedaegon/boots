import { defineConfig } from 'vite'

const host = process.env.TAURI_DEV_HOST

export default defineConfig({
  clearScreen: false,
  server: {
    host: host || false,
    port: {{dev_port}},
    strictPort: true,
    hmr: host ? { protocol: 'ws', host, port: {{dev_port}} } : undefined,
    watch: { ignored: ['**/src-tauri/**'] },
  },
})
