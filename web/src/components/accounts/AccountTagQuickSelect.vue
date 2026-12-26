<script setup lang="ts">
/**
 * 按账号分组标签一键勾选工具条组件（可选内置轻量搜索框）。
 *
 * 在批量加群、批量改资料、自动回复、自动养号及发送池等页面复用，
 * 支持一键按标签勾选健康账号（自动跳过登录失效与疑似冻结号）、全选可用未受限账号及按手机号/备注/标签即时过滤。
 */
import { computed } from 'vue'
import { Search, Tag, X } from 'lucide-vue-next'
import { isAccountRestricted, isAccountUnavailable } from '../../api/client'
import { store } from '../../stores/app'

const props = defineProps<{
  excludeId?: string
  showSearch?: boolean
  search?: string
  searchPlaceholder?: string
}>()

const emit = defineEmits<{
  (e: 'select-ids', ids: string[]): void
  (e: 'update:search', val: string): void
}>()

const tagGroups = computed(() => {
  const map = new Map<string, string[]>()
  for (const a of store.accounts) {
    if (props.excludeId && a.id === props.excludeId) continue
    if (isAccountUnavailable(a.status)) continue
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
        !isAccountRestricted(a.restriction_status),
    )
    .map((a) => a.id)
  emit('select-ids', ids)
}
</script>

<template>
  <div v-if="store.accounts.length > 0" class="flex flex-wrap items-center justify-between gap-2 text-[11.5px]">
    <div class="flex flex-wrap items-center gap-1.5">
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
        title="按该分组标签快选健康账号（自动跳过登录失效与疑似冻结号）"
        @click="emit('select-ids', [...g.ids])"
      >
        #{{ g.tag }} ({{ g.ids.length }})
      </button>
    </div>
    <div v-if="showSearch" class="relative w-48 max-w-full">
      <Search class="pointer-events-none absolute left-2 top-1/2 h-3 w-3 -translate-y-1/2 text-[var(--muted)]" />
      <input
        :value="search || ''"
        class="input !h-7 !bg-[var(--surface)] !pl-6 !pr-6 !text-[11.5px]"
        :placeholder="searchPlaceholder || '搜手机号 / 备注 / 标签…'"
        @input="emit('update:search', ($event.target as HTMLInputElement).value)"
      />
      <button
        v-if="search"
        type="button"
        class="absolute right-1.5 top-1/2 -translate-y-1/2 rounded p-0.5 text-[var(--muted)] hover:text-[var(--ink)]"
        title="清除搜索词"
        @click="emit('update:search', '')"
      >
        <X class="h-3 w-3" />
      </button>
    </div>
  </div>
</template>
