import { defineConfig } from 'vite'
import react from '@vitejs/plugin-react'

// Set by Tauri when the app runs on a phone, which reaches this machine by it.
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
  // The desktop and mobile apps have their own build, with the server's address in it.
  build: { outDir: mode === 'native' ? 'dist-native' : 'dist' },
}))
