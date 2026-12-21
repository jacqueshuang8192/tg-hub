import { onBeforeUnmount, onMounted } from 'vue'
import { store } from '../stores/app'

/**
 * 为弹窗/抽屉注册统一的 Escape 关闭快捷键：
 * - 若全局确认框（ConfirmDialog）处于顶层打开状态或事件已被消费，则自动让步，避免一次 Esc 同时关闭多层弹窗。
 */
export function useEscapeKey(isOpen: () => boolean, onClose: () => void) {
  function handler(e: KeyboardEvent) {
    if (e.key !== 'Escape' || e.defaultPrevented || e.isComposing) return
    if (store.confirmDialog) return
    if (!isOpen()) return
    e.preventDefault()
    onClose()
  }

  onMounted(() => window.addEventListener('keydown', handler))
  onBeforeUnmount(() => window.removeEventListener('keydown', handler))
}
