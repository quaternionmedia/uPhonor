import { defineConfig } from 'vite'

export default defineConfig({
  root: 'app',
  // Relative so the build works from any path (GitHub Pages, a USB stick, …).
  base: './',
  server: { port: 1234, host: '0.0.0.0' },
  build: { outDir: '../dist', emptyOutDir: true },
})
