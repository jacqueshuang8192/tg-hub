import { onBeforeUnmount, onMounted, watch, type WatchStopHandle } from 'vue'
import { store } from '../stores/app'

interface EscapeEntry {
  isOpen: () => boolean
  onClose: () => void
}

const escapeStack: EscapeEntry[] = []
let listenerAttached = false

function onWindowKeydown(e: KeyboardEvent) {
  if (e.key !== 'Escape' || e.defaultPrevented || e.isComposing || e.keyCode === 229) return
  if (store.confirmDialog) return
  for (let i = escapeStack.length - 1; i >= 0; i--) {
    const entry = escapeStack[i]
    if (entry.isOpen()) {
      e.preventDefault()
      entry.onClose()
      return
    }
  }
}

function syncListener() {
  if (typeof window === 'undefined') return
  if (escapeStack.length > 0 && !listenerAttached) {
    window.addEventListener('keydown', onWindowKeydown)
    listenerAttached = true
  } else if (escapeStack.length === 0 && listenerAttached) {
    window.removeEventListener('keydown', onWindowKeydown)
    listenerAttached = false
  }
}

function removeEntry(entry: EscapeEntry) {
  const idx = escapeStack.indexOf(entry)
  if (idx >= 0) escapeStack.splice(idx, 1)
  syncListener()
}

/** 判断当前是否存在已打开并等待 Escape 关闭的模态框/抽屉。 */
export function hasActiveEscapeHandler(): boolean {
  return escapeStack.some((entry) => entry.isOpen())
}

/**
 * 为弹窗/抽屉注册统一的 LIFO（后开先关）Escape 关闭快捷键：
 * - 单一全局监听器按打开顺序压栈，按 Esc 仅关闭最顶层弹窗，避免先挂载的子弹窗抢在后打开的嵌套弹窗前关闭；
 * - 若全局确认框（ConfirmDialog）处于顶层打开状态或事件已被消费，则自动让步。
 */
export function useEscapeKey(isOpen: () => boolean, onClose: () => void) {
  const entry: EscapeEntry = { isOpen, onClose }
  let stopWatch: WatchStopHandle | null = null

  onMounted(() => {
    // 延迟至 onMounted 启动 watch(..., { immediate: true })，避免在 <script setup> 顶部调用时
    // 访问后声明的 ref/computed 触发 TDZ ReferenceError 导致 Esc 监听静默失效。
    stopWatch = watch(
      isOpen,
      (open) => {
        const idx = escapeStack.indexOf(entry)
        if (idx >= 0) escapeStack.splice(idx, 1)
        if (open) {
          escapeStack.push(entry)
        }
        syncListener()
      },
      { immediate: true },
    )
  })

  onBeforeUnmount(() => {
    stopWatch?.()
    stopWatch = null
    removeEntry(entry)
  })
}
