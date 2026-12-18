<script setup lang="ts">
/**
 * 全局快捷跳转命令面板（⌘K / Ctrl+K 呼出）。
 *
 * 支持按关键字检索全部功能页面、按手机号/备注/`#分组标签` 直达任意账号聊天记录，
 * 以及一键切入「全号聚合收件箱」、切换主题和数据刷新等快捷命令。
 */
import { computed, nextTick, ref, watch } from 'vue'
import { Search } from 'lucide-vue-next'
import { store, toggleTheme } from '../../stores/app'

export interface PaletteNavItem {
  key: string
  label: string
  subtitle: string
}

interface PaletteEntry {
  id: string
  group: string
  title: string
  desc: string
  run: () => void
}

const props = defineProps<{
  open: boolean
  navItems: PaletteNavItem[]
}>()

const emit = defineEmits<{
  (e: 'close'): void
  (e: 'select-tab', key: string): void
  (e: 'refresh'): void
}>()

const query = ref('')
const activeIdx = ref(0)
const inputRef = ref<HTMLInputElement | null>(null)

watch(
  () => props.open,
  (val) => {
    if (val) {
      query.value = ''
      activeIdx.value = 0
      nextTick(() => inputRef.value?.focus())
    }
  },
)

const items = computed<PaletteEntry[]>(() => {
  const q = query.value.trim().toLowerCase()
  const list: PaletteEntry[] = []

  for (const nav of props.navItems) {
    list.push({
      id: `nav:${nav.key}`,
      group: '功能页面',
      title: nav.label,
      desc: nav.subtitle,
      run: () => emit('select-tab', nav.key),
    })
  }

  for (const acc of store.accounts) {
    const label = acc.remark ? `${acc.phone} · ${acc.remark}` : acc.phone
    const tagsPart =
      acc.tags && acc.tags.length > 0 ? ` · ${acc.tags.map((t) => `#${t}`).join(' ')}` : ''
    list.push({
      id: `acc:${acc.id}`,
      group: '直达账号聊天记录',
      title: label,
      desc: `${acc.name || acc.username || 'Telegram 账号'} · ${acc.status}${tagsPart}`,
      run: () => {
        store.historyAccountId = acc.id
        emit('select-tab', 'history')
      },
    })
  }

  list.push(
    {
      id: 'act:inbox',
      group: '快捷操作',
      title: '打开全号聚合收件箱',
      desc: '并发汇总多账号未读私聊与 777000 官方验证码，点击卡片就地回复',
      run: () => {
        store.historyOpenInbox = true
        emit('select-tab', 'history')
      },
    },
    {
      id: 'act:theme',
      group: '快捷操作',
      title: store.theme === 'dark' ? '切换到浅色模式' : '切换到暗色模式',
      desc: '立即切换控制台视觉主题',
      run: () => toggleTheme(),
    },
    {
      id: 'act:refresh',
      group: '快捷操作',
      title: '同步最新数据',
      desc: '重新拉取账号、任务、计划与统计状态',
      run: () => emit('refresh'),
    },
  )

  if (!q) return list.slice(0, 14)
  return list
    .filter(
      (i) =>
        i.title.toLowerCase().includes(q) ||
        i.desc.toLowerCase().includes(q) ||
        i.group.toLowerCase().includes(q),
    )
    .slice(0, 14)
})

function runEntry(entry: PaletteEntry) {
  emit('close')
  entry.run()
}

function onKeydown(e: KeyboardEvent) {
  const list = items.value
  if (e.key === 'ArrowDown') {
    e.preventDefault()
    if (list.length > 0) activeIdx.value = (activeIdx.value + 1) % list.length
  } else if (e.key === 'ArrowUp') {
    e.preventDefault()
    if (list.length > 0) activeIdx.value = (activeIdx.value - 1 + list.length) % list.length
  } else if (e.key === 'Enter') {
    e.preventDefault()
    const target = list[activeIdx.value] || list[0]
    if (target) runEntry(target)
  }
}
</script>

<template>
  <div
    v-if="open"
    class="fixed inset-0 z-[75] flex items-start justify-center bg-black/45 p-4 pt-[12vh]"
    @click.self="emit('close')"
  >
    <div class="card w-full max-w-lg overflow-hidden shadow-[var(--shadow-float)]">
      <div class="flex items-center gap-2.5 border-b border-[var(--line-subtle)] px-4 py-3">
        <Search class="h-4 w-4 shrink-0 text-[var(--muted)]" />
        <input
          ref="inputRef"
          v-model="query"
          class="w-full bg-transparent text-sm text-[var(--ink)] outline-none placeholder:text-[var(--muted)]"
          placeholder="搜索页面名称、手机号、#分组标签或快捷操作…"
          @input="activeIdx = 0"
          @keydown="onKeydown"
        />
        <kbd class="mono shrink-0 rounded bg-[var(--surface-alt)] px-1.5 py-0.5 text-[10px] text-[var(--muted)]">
          ESC
        </kbd>
      </div>
      <div class="max-h-80 overflow-y-auto p-1.5">
        <div v-if="items.length === 0" class="py-8 text-center text-xs text-[var(--muted)]">
          没有匹配的页面或账号
        </div>
        <button
          v-for="(item, idx) in items"
          :key="item.id"
          type="button"
          class="flex w-full items-center justify-between gap-3 rounded-[6px] px-3 py-2 text-left transition-colors"
          :class="
            idx === activeIdx
              ? 'bg-[var(--ink-field)] text-[var(--ink-field-text)]'
              : 'text-[var(--ink)] hover:bg-[var(--surface-alt)]'
          "
          @mouseenter="activeIdx = idx"
          @click="runEntry(item)"
        >
          <div class="min-w-0 flex-1">
            <div class="truncate text-[13px] font-medium">{{ item.title }}</div>
            <div
              class="truncate text-[11px]"
              :class="idx === activeIdx ? 'opacity-75' : 'text-[var(--muted)]'"
            >
              {{ item.desc }}
            </div>
          </div>
          <span
            class="shrink-0 rounded px-1.5 py-0.5 text-[10.5px]"
            :class="
              idx === activeIdx
                ? 'bg-white/15 text-current'
                : 'bg-[var(--surface-alt)] text-[var(--muted)]'
            "
          >
            {{ item.group }}
          </span>
        </button>
      </div>
    </div>
  </div>
</template>
