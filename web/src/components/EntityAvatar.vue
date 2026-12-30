<script setup lang="ts">
/**
 * 统一精工实体头像组件（EntityAvatar）。
 *
 * 优先渲染传入的真实远程头像 `src`；若无远程头像或加载失败，自动无感切换为
 * 与实体类型、稳定种子匹配的 3D 工作室生成头像，绝不退回生硬的纯文字方块或裂图。
 */
import { computed, ref, watch } from 'vue'
import { resolveEntityAvatarUrl, type EntityAvatarKind } from '../utils/avatarAssets'

const props = withDefaults(
  defineProps<{
    src?: string | null
    kind?: EntityAvatarKind
    seed?: string | number | null
    alt?: string
    title?: string
    size?: 'xs' | 'sm' | 'md' | 'lg' | 'xl' | '2xl'
    shape?: 'rounded' | 'circle'
    statusDot?: 'green' | 'amber' | 'red' | 'blue' | 'gray' | ''
    pulseDot?: boolean
  }>(),
  {
    src: '',
    kind: 'user',
    seed: '',
    alt: '',
    title: '',
    size: 'md',
    shape: 'rounded',
    statusDot: '',
    pulseDot: false,
  },
)

const remoteFailed = ref(false)

watch(
  () => props.src,
  () => {
    remoteFailed.value = false
  },
)

const safeRemoteSrc = computed(() => {
  const raw = (props.src || '').trim()
  if (!raw || remoteFailed.value) return ''
  if (/^(https?:\/\/|\/|data:image\/)/i.test(raw)) return raw
  return ''
})

const fallbackSrc = computed(() => resolveEntityAvatarUrl(props.kind, props.seed))
const resolvedSrc = computed(() => safeRemoteSrc.value || fallbackSrc.value)

const sizeClass = computed(() => {
  switch (props.size) {
    case 'xs':
      return 'h-6 w-6'
    case 'sm':
      return 'h-7 w-7'
    case 'lg':
      return 'h-10 w-10'
    case 'xl':
      return 'h-11 w-11'
    case '2xl':
      return 'h-14 w-14'
    case 'md':
    default:
      return 'h-9 w-9'
  }
})

const shapeClass = computed(() => {
  if (props.shape === 'circle') return 'rounded-full'
  if (props.size === 'xs' || props.size === 'sm') return 'rounded-[6px]'
  if (props.size === 'xl' || props.size === '2xl') return 'rounded-[11px]'
  return 'rounded-[8px]'
})

const dotColorClass = computed(() => {
  switch (props.statusDot) {
    case 'green':
      return 'bg-emerald-500'
    case 'amber':
      return 'bg-amber-500'
    case 'red':
      return 'bg-rose-500'
    case 'blue':
      return 'bg-sky-500'
    case 'gray':
      return 'bg-zinc-400'
    default:
      return ''
  }
})

const dotSizeClass = computed(() =>
  props.size === 'xs' || props.size === 'sm' ? 'h-2 w-2' : 'h-2.5 w-2.5',
)

function onImgError() {
  if (safeRemoteSrc.value) {
    remoteFailed.value = true
  }
}
</script>

<template>
  <span
    class="relative inline-flex shrink-0 select-none"
    :class="sizeClass"
    :title="title || alt || undefined"
  >
    <img
      :src="resolvedSrc"
      :alt="alt || title || '头像'"
      decoding="async"
      draggable="false"
      class="h-full w-full bg-[var(--surface-alt)] object-cover ring-1 ring-inset ring-black/8 dark:ring-white/12"
      :class="shapeClass"
      @error="onImgError"
    />
    <span
      v-if="statusDot"
      class="absolute -bottom-0.5 -right-0.5 inline-flex rounded-full ring-2 ring-[var(--surface)]"
      :class="dotSizeClass"
    >
      <span
        v-if="pulseDot"
        class="absolute inline-flex h-full w-full animate-ping rounded-full opacity-55"
        :class="dotColorClass"
      ></span>
      <span
        class="relative inline-flex h-full w-full rounded-full"
        :class="dotColorClass"
      ></span>
    </span>
  </span>
</template>
