<script setup lang="ts" generic="T extends string | number = string | number">
/**
 * 统一质感下拉选择框组件（TG-Hub Atelier）。
 *
 * 替代原生 <select>：
 * - 彻底消除不同 OS / 浏览器原生下拉箭头重叠与系统白灰弹窗割裂问题；
 * - 支持 Warm Porcelain 浅色 / Carbon Obsidian 深色双主题无缝适配；
 * - 自动视口碰撞检测（靠近底部自动向上弹出、靠近右边缘自动左对齐防裁切）；
 * - 超过 10 项自动开启即时搜索筛选，并完整支持键盘 ↑/↓/Home/End/Enter/Esc 操作。
 */
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { Check, ChevronDown, Search } from 'lucide-vue-next'

export interface SelectOption<V extends string | number = string | number> {
  value: V
  label: string
  hint?: string
  disabled?: boolean
}

defineOptions({ inheritAttrs: false })

const props = withDefaults(
  defineProps<{
    modelValue: T
    options: ReadonlyArray<SelectOption<T>>
    placeholder?: string
    emptyText?: string
    size?: 'md' | 'sm' | 'xs' | 'inline'
    surface?: 'field' | 'card'
    fit?: boolean
    disabled?: boolean
    searchable?: boolean | 'auto'
    searchPlaceholder?: string
    align?: 'left' | 'right'
    menuMinWidth?: number
    tabular?: boolean
  }>(),
  {
    placeholder: '请选择…',
    emptyText: '暂无可选项',
    size: 'md',
    surface: 'field',
    fit: false,
    disabled: false,
    searchable: 'auto',
    searchPlaceholder: '搜索选项…',
    align: 'left',
    menuMinWidth: 0,
    tabular: false,
  },
)

const emit = defineEmits<{
  (e: 'update:modelValue', value: T): void
  (e: 'change', value: T): void
}>()

const OPEN_EVENT = 'tg-app-select-open'
const uid = `app-select-${Math.random().toString(36).slice(2, 10)}`

const open = ref(false)
const query = ref('')
const activeIdx = ref(-1)
const placement = ref<'bottom' | 'top'>('bottom')
const menuStyle = ref<Record<string, string>>({})

const triggerRef = ref<HTMLButtonElement | null>(null)
const menuRef = ref<HTMLDivElement | null>(null)
const listRef = ref<HTMLDivElement | null>(null)
const searchInputRef = ref<HTMLInputElement | null>(null)

const selectedOption = computed(() =>
  props.options.find((opt) => opt.value === props.modelValue) ?? null,
)

const displayLabel = computed(() => selectedOption.value?.label ?? props.placeholder)

const isPlaceholderShown = computed(() => !selectedOption.value)

const showSearch = computed(() => {
  if (props.searchable === true) return true
  if (props.searchable === false) return false
  return props.options.length >= 10
})

const filteredOptions = computed(() => {
  const q = query.value.trim().toLowerCase()
  if (!q) return props.options
  return props.options.filter(
    (opt) =>
      opt.label.toLowerCase().includes(q) ||
      (opt.hint && opt.hint.toLowerCase().includes(q)) ||
      String(opt.value).toLowerCase().includes(q),
  )
})

const triggerClasses = computed(() => {
  const base = [
    'app-select-trigger',
    'inline-flex items-center justify-between text-left outline-none select-none cursor-pointer transition-[background-color,border-color,box-shadow,color] duration-150',
    props.fit ? 'w-auto shrink-0' : 'w-full',
    props.tabular ? 'tabular-nums' : '',
    props.disabled ? 'opacity-50 !cursor-not-allowed pointer-events-none' : '',
  ]

  if (props.size === 'inline') {
    base.push(
      'h-full gap-1 rounded-[6px] border-0 bg-transparent px-2 text-[11px] font-medium text-[var(--ink)] hover:bg-[var(--surface-hover)]/75',
    )
    if (open.value) {
      base.push('bg-[var(--surface-hover)]/90 text-[var(--accent)]')
    }
    return base
  }

  // Size tokens aligned with .input / .btn-sm / .btn-xs
  if (props.size === 'xs') {
    base.push('h-[28px] gap-1.5 rounded-[var(--radius-sm)] px-2.5 text-[11.5px] leading-none')
  } else if (props.size === 'sm') {
    base.push('h-[32px] gap-1.5 rounded-[9px] px-2.5 text-[12.5px] leading-tight')
  } else {
    base.push('min-h-[37px] gap-2 rounded-[var(--radius)] px-3 py-[7.5px] text-[13px] leading-[1.35]')
  }

  // Surface + focus/open ring
  base.push('border')
  if (open.value) {
    base.push('border-[var(--accent)] bg-[var(--surface)] shadow-[0_0_0_3px_var(--accent-soft)]')
  } else if (props.surface === 'card') {
    base.push(
      'border-[var(--line-subtle)] bg-[var(--surface)] hover:border-[var(--line)] hover:bg-[var(--surface-hover)]',
    )
  } else {
    base.push(
      'app-select-field border-[var(--line-subtle)] bg-[var(--field-bg)] hover:border-[var(--line)] hover:bg-[var(--surface-hover)]',
    )
  }

  base.push('focus-visible:border-[var(--accent)] focus-visible:bg-[var(--surface)] focus-visible:shadow-[0_0_0_3px_var(--accent-soft)]')

  return base
})

function updatePosition() {
  const trigger = triggerRef.value
  if (!trigger) return
  const rect = trigger.getBoundingClientRect()
  const vw = window.innerWidth
  const vh = window.innerHeight
  const margin = 8
  const gap = 5

  // Close if trigger scrolled completely out of viewport
  if (rect.bottom < -4 || rect.top > vh + 4) {
    closeMenu(false)
    return
  }

  const menuMinW = props.menuMinWidth ?? 0
  const baseMinW = menuMinW > 0
    ? menuMinW
    : props.size === 'inline'
      ? Math.max(rect.width, 104)
      : Math.max(rect.width, 140)
  const maxW = Math.min(380, vw - margin * 2)
  const minW = Math.min(baseMinW, maxW)

  const measuredW = menuRef.value?.offsetWidth || minW
  const effectiveW = Math.min(Math.max(measuredW, minW), maxW)
  const measuredH = menuRef.value?.offsetHeight || Math.min(props.options.length * 34 + (showSearch.value ? 48 : 12), 280)

  const spaceBelow = vh - rect.bottom - margin - gap
  const spaceAbove = rect.top - margin - gap
  const openTop = spaceBelow < Math.min(measuredH, 220) && spaceAbove > spaceBelow
  placement.value = openTop ? 'top' : 'bottom'

  let left = props.align === 'right' ? rect.right - effectiveW : rect.left
  if (left + effectiveW > vw - margin) {
    left = vw - margin - effectiveW
  }
  if (left < margin) {
    left = margin
  }

  const availH = Math.max(120, Math.floor(openTop ? spaceAbove : spaceBelow))
  const style: Record<string, string> = {
    left: `${Math.round(left)}px`,
    minWidth: `${Math.round(minW)}px`,
    maxWidth: `${Math.round(maxW)}px`,
    maxHeight: `${availH}px`,
  }
  if (openTop) {
    style.bottom = `${Math.round(vh - rect.top + gap)}px`
  } else {
    style.top = `${Math.round(rect.bottom + gap)}px`
  }
  menuStyle.value = style
}

function findFirstEnabledIndex(from = 0, dir: 1 | -1 = 1): number {
  const list = filteredOptions.value
  if (list.length === 0) return -1
  let idx = from
  for (let step = 0; step < list.length; step++) {
    const i = ((idx % list.length) + list.length) % list.length
    if (!list[i].disabled) return i
    idx += dir
  }
  return -1
}

function scrollActiveIntoView() {
  nextTick(() => {
    const container = listRef.value
    if (!container || activeIdx.value < 0) return
    const item = container.querySelector<HTMLElement>(`[data-opt-idx="${activeIdx.value}"]`)
    if (item) {
      item.scrollIntoView({ block: 'nearest' })
    }
  })
}

async function openMenu() {
  if (props.disabled) return
  window.dispatchEvent(new CustomEvent(OPEN_EVENT, { detail: uid }))
  query.value = ''
  open.value = true

  const selIdx = props.options.findIndex((o) => o.value === props.modelValue && !o.disabled)
  activeIdx.value = selIdx >= 0 ? selIdx : findFirstEnabledIndex(0, 1)

  updatePosition()
  await nextTick()
  updatePosition()
  scrollActiveIntoView()
  if (showSearch.value) {
    searchInputRef.value?.focus({ preventScroll: true })
  }
}

function closeMenu(restoreFocus = false) {
  if (!open.value) return
  open.value = false
  query.value = ''
  activeIdx.value = -1
  if (restoreFocus) {
    triggerRef.value?.focus({ preventScroll: true })
  }
}

function toggleMenu() {
  if (open.value) closeMenu(false)
  else openMenu()
}

function selectOption(opt: SelectOption<T>) {
  if (opt.disabled) return
  emit('update:modelValue', opt.value)
  emit('change', opt.value)
  closeMenu(true)
}

function onTriggerKeydown(e: KeyboardEvent) {
  if (props.disabled || open.value) return
  if (e.key === 'ArrowDown' || e.key === 'ArrowUp' || e.key === 'Enter' || e.key === ' ') {
    e.preventDefault()
    openMenu()
  }
}

function onGlobalKeydown(e: KeyboardEvent) {
  if (!open.value || e.defaultPrevented || e.isComposing || e.keyCode === 229) return
  const inSearch = document.activeElement === searchInputRef.value
  if (e.key === 'Escape') {
    e.preventDefault()
    e.stopPropagation()
    closeMenu(true)
    return
  }
  if (e.key === 'Tab') {
    closeMenu(false)
    return
  }
  if (e.key === 'ArrowDown') {
    e.preventDefault()
    e.stopPropagation()
    activeIdx.value = findFirstEnabledIndex(activeIdx.value + 1, 1)
    scrollActiveIntoView()
    return
  }
  if (e.key === 'ArrowUp') {
    e.preventDefault()
    e.stopPropagation()
    activeIdx.value = findFirstEnabledIndex(activeIdx.value - 1, -1)
    scrollActiveIntoView()
    return
  }
  if (!inSearch && e.key === 'Home') {
    e.preventDefault()
    e.stopPropagation()
    activeIdx.value = findFirstEnabledIndex(0, 1)
    scrollActiveIntoView()
    return
  }
  if (!inSearch && e.key === 'End') {
    e.preventDefault()
    e.stopPropagation()
    activeIdx.value = findFirstEnabledIndex(filteredOptions.value.length - 1, -1)
    scrollActiveIntoView()
    return
  }
  if (e.key === 'Enter' || (!inSearch && e.key === ' ')) {
    const opt = filteredOptions.value[activeIdx.value]
    if (opt && !opt.disabled) {
      e.preventDefault()
      e.stopPropagation()
      selectOption(opt)
    } else if (inSearch) {
      e.preventDefault()
      e.stopPropagation()
    }
  }
}

function onPointerDownOutside(e: PointerEvent) {
  if (!open.value) return
  const target = e.target as Node | null
  if (!target) return
  if (triggerRef.value?.contains(target) || menuRef.value?.contains(target)) return
  closeMenu(false)
}

function onWindowScroll(e: Event) {
  if (!open.value) return
  const target = e.target as Node | null
  if (target && menuRef.value?.contains(target)) return
  updatePosition()
}

function onWindowResize() {
  if (!open.value) return
  updatePosition()
}

function onOtherSelectOpened(e: Event) {
  const detail = (e as CustomEvent<string>).detail
  if (detail !== uid && open.value) {
    closeMenu(false)
  }
}

watch(query, () => {
  if (!open.value) return
  activeIdx.value = findFirstEnabledIndex(0, 1)
  nextTick(updatePosition)
})

watch(
  () => props.disabled,
  (isDisabled) => {
    if (isDisabled && open.value) {
      closeMenu(false)
    }
  },
)

watch(filteredOptions, (list) => {
  if (!open.value) return
  if (list.length === 0) {
    activeIdx.value = -1
  } else if (activeIdx.value < 0 || activeIdx.value >= list.length || list[activeIdx.value]?.disabled) {
    activeIdx.value = findFirstEnabledIndex(0, 1)
  }
  nextTick(updatePosition)
})

watch(open, (isOpen) => {
  if (isOpen) {
    document.addEventListener('pointerdown', onPointerDownOutside, true)
    window.addEventListener('keydown', onGlobalKeydown, true)
    window.addEventListener('scroll', onWindowScroll, true)
    window.addEventListener('resize', onWindowResize, { passive: true })
  } else {
    document.removeEventListener('pointerdown', onPointerDownOutside, true)
    window.removeEventListener('keydown', onGlobalKeydown, true)
    window.removeEventListener('scroll', onWindowScroll, true)
    window.removeEventListener('resize', onWindowResize)
  }
})

onMounted(() => {
  window.addEventListener(OPEN_EVENT, onOtherSelectOpened)
})

onBeforeUnmount(() => {
  window.removeEventListener(OPEN_EVENT, onOtherSelectOpened)
  document.removeEventListener('pointerdown', onPointerDownOutside, true)
  window.removeEventListener('keydown', onGlobalKeydown, true)
  window.removeEventListener('scroll', onWindowScroll, true)
  window.removeEventListener('resize', onWindowResize)
})
</script>

<template>
  <button
    ref="triggerRef"
    type="button"
    role="combobox"
    :aria-expanded="open"
    aria-haspopup="listbox"
    :disabled="disabled"
    :class="triggerClasses"
    v-bind="$attrs"
    @click="toggleMenu"
    @keydown="onTriggerKeydown"
  >
    <span
      class="min-w-0 flex-1 truncate"
      :class="isPlaceholderShown ? 'text-[var(--muted)]' : 'text-[var(--ink)]'"
    >
      {{ displayLabel }}
    </span>
    <ChevronDown
      class="shrink-0 transition-transform duration-150 ease-out"
      :class="[
        size === 'inline' ? 'h-3 w-3' : 'h-3.5 w-3.5',
        open ? 'rotate-180 text-[var(--accent)]' : 'text-[var(--muted)]',
      ]"
    />
  </button>

  <Teleport to="body">
    <Transition :name="placement === 'top' ? 'app-select-pop-up' : 'app-select-pop-down'">
      <div
        v-if="open"
        ref="menuRef"
        role="listbox"
        :style="menuStyle"
        class="app-select-menu fixed z-[95] flex flex-col overflow-hidden rounded-[12px] border border-[var(--line)] bg-[var(--surface)] shadow-[var(--shadow-float)]"
        :class="placement === 'top' ? 'origin-bottom' : 'origin-top'"
      >
        <div
          v-if="showSearch"
          class="border-b border-[var(--line-subtle)] bg-[var(--surface-alt)]/60 p-1.5"
        >
          <div class="relative">
            <Search class="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
            <input
              ref="searchInputRef"
              v-model="query"
              type="text"
              class="h-7 w-full rounded-[7px] border border-[var(--line-subtle)] bg-[var(--surface)] pl-7 pr-2.5 text-xs text-[var(--ink)] outline-none transition placeholder:text-[var(--muted)]/75 focus:border-[var(--accent)]"
              :placeholder="searchPlaceholder"
              @click.stop
            />
          </div>
        </div>

        <div
          ref="listRef"
          class="min-h-0 flex-1 max-h-[264px] overflow-y-auto overscroll-contain p-1"
        >
          <div
            v-if="filteredOptions.length === 0"
            class="px-3 py-5 text-center text-xs text-[var(--muted)]"
          >
            {{ query.trim() ? '无匹配选项' : emptyText }}
          </div>

          <button
            v-for="(opt, idx) in filteredOptions"
            :key="String(opt.value)"
            type="button"
            role="option"
            :data-opt-idx="idx"
            :aria-selected="opt.value === modelValue"
            :disabled="opt.disabled"
            class="flex w-full cursor-pointer items-center justify-between gap-2.5 rounded-[8px] px-2.5 py-[7px] text-left text-[12.5px] leading-[1.35] transition-colors"
            :class="[
              opt.disabled
                ? 'cursor-not-allowed opacity-40'
                : opt.value === modelValue
                  ? 'bg-[var(--accent-soft)] font-semibold text-[var(--accent)]'
                  : idx === activeIdx
                    ? 'bg-[var(--surface-hover)] text-[var(--ink)]'
                    : 'text-[var(--ink)] hover:bg-[var(--surface-hover)]',
            ]"
            @mouseenter="!opt.disabled && (activeIdx = idx)"
            @click="selectOption(opt)"
          >
            <div class="min-w-0 flex-1">
              <div class="truncate">{{ opt.label }}</div>
              <div
                v-if="opt.hint"
                class="mt-0.5 truncate text-[11px] font-normal text-[var(--muted)]"
              >
                {{ opt.hint }}
              </div>
            </div>
            <Check
              v-if="opt.value === modelValue"
              class="h-3.5 w-3.5 shrink-0 text-[var(--accent)]"
            />
          </button>
        </div>
      </div>
    </Transition>
  </Teleport>
</template>
