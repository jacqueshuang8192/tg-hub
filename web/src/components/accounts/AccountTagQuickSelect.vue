<script setup lang="ts">
/**
 * 按账号分组标签一键勾选工具条组件。
 *
 * 在批量加群、批量改资料、自动回复、自动养号及发送池等页面复用，
 * 支持一键按标签勾选对应账号、全选可用账号或清空当前勾选。
 */
import { computed } from 'vue'
import { Tag } from 'lucide-vue-next'
import { store } from '../../stores/app'

const props = defineProps<{
  excludeId?: string
}>()

const emit = defineEmits<{
  (e: 'select-ids', ids: string[]): void
}>()

const tagGroups = computed(() => {
  const map = new Map<string, string[]>()
  for (const a of store.accounts) {
    if (props.excludeId && a.id === props.excludeId) continue
    for (const t of a.tags || []) {
      const list = map.get(t) || []
      list.push(a.id)
      map.set(t, list)
    }
  }
  return Array.from(map.entries())
    .sort((a, b) => b[1].length - a[1].length || a[0].localeCompare(b[0]))
    .map(([tag, ids]) => ({ tag, ids }))
})

function pickValid() {
  const ids = store.accounts
    .filter(
      (a) =>
        a.id !== props.excludeId &&
        a.status === '可用' &&
        !['双向受限', '永久受限'].includes(a.restriction_status),
    )
    .map((a) => a.id)
  emit('select-ids', ids)
}
</script>

<template>
  <div v-if="store.accounts.length > 0" class="flex flex-wrap items-center gap-1.5 text-[11.5px]">
    <span class="inline-flex items-center gap-1 text-[var(--muted)]">
      <Tag class="h-3 w-3" />
      快选：
    </span>
    <button type="button" class="btn btn-xs !py-0.5 !text-[11px]" @click="pickValid">
      可用未受限
    </button>
    <button
      v-for="g in tagGroups"
      :key="g.tag"
      type="button"
      class="cursor-pointer rounded-[4px] bg-[var(--accent-soft)] px-2 py-0.5 text-[11px] font-medium text-[var(--accent)] transition hover:opacity-80"
      @click="emit('select-ids', g.ids)"
    >
      #{{ g.tag }} ({{ g.ids.length }})
    </button>
  </div>
</template>
