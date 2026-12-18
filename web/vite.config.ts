/**
 * Vite 构建与开发代理配置。
 *
 * - 开发环境将 `/api` 代理至本地 Rust 后端 `http://127.0.0.1:8080`；
 * - 生产构建将 `vue` 与 `lucide-vue-next` 拆分为独立长缓存 vendor chunk，
 *   配合 `App.vue` 的路由视图按需懒加载，大幅降低控制台首屏加载体积。
 */
import { defineConfig } from 'vite'
import vue from '@vitejs/plugin-vue'
import tailwindcss from '@tailwindcss/vite'

export default defineConfig({
  plugins: [vue(), tailwindcss()],
  server: {
    port: 5173,
    proxy: {
      '/api': {
        target: 'http://127.0.0.1:8080',
        changeOrigin: true,
      },
    },
  },
  build: {
    outDir: 'dist',
    emptyOutDir: true,
    rollupOptions: {
      output: {
        /** 按依赖稳定性拆分基础 vendor，避免业务页面改动导致第三方库缓存失效 */
        manualChunks(id) {
          if (id.includes('node_modules/lucide-vue-next')) return 'vendor-icons'
          if (id.includes('node_modules/vue') || id.includes('node_modules/@vue')) {
            return 'vendor-vue'
          }
          return undefined
        },
      },
    },
  },
})
