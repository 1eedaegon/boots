import { defineConfig } from 'vite'
import react from '@vitejs/plugin-react'

// Set by Tauri if the app runs on a phone: the address of this machine.
const host = process.env.TAURI_DEV_HOST

export default defineConfig(({ mode }) => ({
  plugins: [react()],
  clearScreen: false,
  server: {
    host: host || 'localhost',
    port: 3000,
    strictPort: true,
    proxy: { '/api': 'http://127.0.0.1:8080' },
  },
  // The desktop and mobile apps have a separate build that contains the server address.
  build: { outDir: mode === 'native' ? 'dist-native' : 'dist' },
}))
