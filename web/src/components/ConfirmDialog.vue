<script setup lang="ts">
/**
 * 全局确认弹窗组件：消费 `store.confirmDialog` 并在点击确认/取消或按下 Esc 时返回布尔结果。
 */
import { nextTick, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { AlertTriangle, HelpCircle } from 'lucide-vue-next'
import { resolveConfirm, store } from '../stores/app'

const cancelBtnRef = ref<HTMLButtonElement | null>(null)
const confirmBtnRef = ref<HTMLButtonElement | null>(null)
let prevFocusedEl: HTMLElement | null = null

watch(
  () => store.confirmDialog,
  (dlg) => {
    if (dlg) {
      prevFocusedEl = document.activeElement instanceof HTMLElement ? document.activeElement : null
      nextTick(() => {
        // 高危操作默认聚焦「取消」防误按回车确认；常规确认聚焦主按钮提升键盘效率
        if (dlg.danger) cancelBtnRef.value?.focus({ preventScroll: true })
        else confirmBtnRef.value?.focus({ preventScroll: true })
      })
    } else if (prevFocusedEl) {
      const target = prevFocusedEl
      prevFocusedEl = null
      nextTick(() => {
        if (target.isConnected) target.focus({ preventScroll: true })
      })
    }
  },
)

function onKey(e: KeyboardEvent) {
  if (!store.confirmDialog || e.defaultPrevented || e.isComposing) return
  if (e.key === 'Escape') {
    e.preventDefault()
    e.stopPropagation()
    e.stopImmediatePropagation()
    resolveConfirm(false)
    return
  }
  if ((e.metaKey || e.ctrlKey) && (e.key.toLowerCase() === 'k' || e.key.toLowerCase() === 's')) {
    e.preventDefault()
    e.stopPropagation()
    e.stopImmediatePropagation()
  }
}

onMounted(() => window.addEventListener('keydown', onKey, true))
onBeforeUnmount(() => window.removeEventListener('keydown', onKey, true))
</script>

<template>
  <div
    v-if="store.confirmDialog"
    class="modal-backdrop !z-[70]"
    role="dialog"
    aria-modal="true"
    @click.self="resolveConfirm(false)"
  >
    <div class="modal-panel w-full max-w-md p-6">
      <div class="flex items-start gap-3.5">
        <div
          class="flex h-10 w-10 shrink-0 items-center justify-center rounded-[6px]"
          :class="
            store.confirmDialog.danger
              ? 'bg-rose-50 text-rose-600 dark:bg-rose-500/15 dark:text-rose-400'
              : 'bg-blue-50 text-blue-600 dark:bg-blue-500/15 dark:text-blue-400'
          "
        >
          <AlertTriangle v-if="store.confirmDialog.danger" class="h-5 w-5" />
          <HelpCircle v-else class="h-5 w-5" />
        </div>
        <div class="min-w-0 flex-1">
          <h3 class="text-[15px] font-semibold text-[var(--ink)]">
            {{ store.confirmDialog.title }}
          </h3>
          <p class="mt-1.5 whitespace-pre-line text-[13px] leading-relaxed text-[var(--ink-secondary)]">
            {{ store.confirmDialog.message }}
          </p>
        </div>
      </div>

      <div class="mt-6 flex justify-end gap-2">
        <button ref="cancelBtnRef" type="button" class="btn" @click="resolveConfirm(false)">
          {{ store.confirmDialog.cancelText || '取消' }}
        </button>
        <button
          ref="confirmBtnRef"
          type="button"
          class="btn"
          :class="store.confirmDialog.danger ? 'btn-danger-solid' : 'btn-primary'"
          @click="resolveConfirm(true)"
        >
          {{ store.confirmDialog.confirmText || '确认继续' }}
        </button>
      </div>
    </div>
  </div>
</template>
