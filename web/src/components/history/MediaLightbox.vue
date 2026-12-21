<script setup lang="ts">
/**
 * 聊天图片全屏灯箱预览组件（支持查看原图、展示配文与一键下载）。
 */
import { ref } from 'vue'
import { Download, X } from 'lucide-vue-next'
import { downloadAuthenticatedFile } from '../../api/client'
import { toast } from '../../stores/app'
import { useEscapeKey } from '../../composables/useEscapeKey'

export interface LightboxPayload {
  url: string
  downloadUrl: string
  title: string
  caption: string
  time: string
}

const props = defineProps<{
  item: LightboxPayload | null
}>()

const emit = defineEmits<{
  (e: 'close'): void
}>()

const downloading = ref(false)

async function downloadOriginal() {
  if (!props.item || downloading.value) return
  downloading.value = true
  try {
    await downloadAuthenticatedFile(props.item.downloadUrl, props.item.title || 'image.jpg')
  } catch (e: any) {
    toast(e?.message || '下载原图失败', 'error')
  } finally {
    downloading.value = false
  }
}

useEscapeKey(
  () => Boolean(props.item),
  () => emit('close'),
)
</script>

<template>
  <div
    v-if="item"
    class="modal-backdrop !z-[70]"
    role="dialog"
    aria-modal="true"
    @click.self="emit('close')"
  >
    <div class="relative flex max-h-[92dvh] max-w-[92vw] flex-col items-center gap-3">
      <div class="flex w-full items-center justify-between gap-4 rounded-[6px] bg-[#0b0c0e]/90 px-4 py-2 text-xs text-white">
        <div class="min-w-0">
          <div class="truncate font-semibold">{{ item.title }}</div>
          <div class="text-[11px] text-white/65">{{ item.time }}</div>
        </div>
        <div class="flex shrink-0 items-center gap-2">
          <button
            type="button"
            class="btn btn-xs !bg-white/15 !text-white hover:!bg-white/25 disabled:opacity-50"
            :disabled="downloading"
            @click="downloadOriginal"
          >
            <Download class="h-3.5 w-3.5" />
            {{ downloading ? '下载中…' : '下载原图' }}
          </button>
          <button
            type="button"
            class="btn btn-xs !bg-white/15 !text-white hover:!bg-white/25"
            @click="emit('close')"
          >
            <X class="h-3.5 w-3.5" />
          </button>
        </div>
      </div>
      <img
        :src="item.url"
        :alt="item.title"
        class="max-h-[76dvh] max-w-[90vw] rounded-[6px] object-contain shadow-[var(--shadow-float)]"
      />
      <div
        v-if="item.caption"
        class="max-w-2xl rounded-[6px] bg-[#0b0c0e]/90 px-4 py-2 text-center text-xs text-white/90"
      >
        {{ item.caption }}
      </div>
    </div>
  </div>
</template>
