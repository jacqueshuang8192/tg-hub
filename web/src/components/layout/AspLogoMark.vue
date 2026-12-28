<script setup lang="ts">
/**
 * Asp 品牌标识徽章（Architectural Split-A + Jade Kinetic Fang）。
 *
 * 采用温润黑曜石底座与翡翠青动能切面构型，在 16px–64px 全尺度及深浅双主题下保持锋利识别度。
 * 每个实例生成独立 SVG 渐变 ID，避免侧栏、加载态与命令面板同时挂载时 <defs> 冲突。
 */
import { computed } from 'vue'

let logoSeq = 0

const props = withDefaults(
  defineProps<{
    size?: 'xs' | 'sm' | 'md' | 'lg'
  }>(),
  {
    size: 'md',
  },
)

const uid = `asp-mark-${++logoSeq}`
const bgId = `${uid}-bg`
const glowId = `${uid}-glow`
const ringId = `${uid}-ring`
const ivoryId = `${uid}-ivory`
const jadeId = `${uid}-jade`

const boxClass = computed(() => {
  switch (props.size) {
    case 'xs':
      return 'h-5 w-5 rounded-[6px]'
    case 'sm':
      return 'h-7 w-7 rounded-[8px]'
    case 'lg':
      return 'h-10 w-10 rounded-[11px] shadow-sm'
    default:
      return 'h-8.5 w-8.5 rounded-[10px]'
  }
})
</script>

<template>
  <span
    class="inline-flex shrink-0 items-center justify-center overflow-hidden ring-1 ring-black/10 dark:ring-white/15"
    :class="boxClass"
    aria-hidden="true"
  >
    <svg viewBox="0 0 32 32" class="h-full w-full" fill="none" xmlns="http://www.w3.org/2000/svg">
      <defs>
        <linearGradient :id="bgId" x1="3" y1="2" x2="29" y2="30" gradientUnits="userSpaceOnUse">
          <stop offset="0%" stop-color="#1d2023" />
          <stop offset="100%" stop-color="#111214" />
        </linearGradient>
        <radialGradient :id="glowId" cx="80%" cy="22%" r="70%">
          <stop offset="0%" stop-color="#14b89a" stop-opacity="0.28" />
          <stop offset="100%" stop-color="#14b89a" stop-opacity="0" />
        </radialGradient>
        <linearGradient :id="ringId" x1="28" y1="3" x2="4" y2="29" gradientUnits="userSpaceOnUse">
          <stop offset="0%" stop-color="#2ee5c5" stop-opacity="0.52" />
          <stop offset="55%" stop-color="#14b89a" stop-opacity="0.18" />
          <stop offset="100%" stop-color="#ffffff" stop-opacity="0.1" />
        </linearGradient>
        <linearGradient :id="ivoryId" x1="11" y1="6" x2="18" y2="25" gradientUnits="userSpaceOnUse">
          <stop offset="0%" stop-color="#ffffff" />
          <stop offset="100%" stop-color="#e5e3dc" />
        </linearGradient>
        <linearGradient :id="jadeId" x1="14" y1="18.6" x2="25.5" y2="24.8" gradientUnits="userSpaceOnUse">
          <stop offset="0%" stop-color="#2ee5c5" />
          <stop offset="100%" stop-color="#0d8a72" />
        </linearGradient>
      </defs>
      <rect width="32" height="32" :fill="`url(#${bgId})`" />
      <rect width="32" height="32" :fill="`url(#${glowId})`" />
      <rect
        x="1.25"
        y="1.25"
        width="29.5"
        height="29.5"
        rx="7.5"
        :stroke="`url(#${ringId})`"
        stroke-width="1"
      />
      <!-- Architectural Split-A Apex Arch -->
      <path
        d="M6.5 24.8L15.43 7.32Q16 6.2 16.57 7.32L21.11 16.2H17.01L16 14.23L10.6 24.8H6.5Z"
        :fill="`url(#${ivoryId})`"
      />
      <!-- Jade-Teal Kinetic Fang & Signal Bar -->
      <path
        d="M15.6 18.6H22.33L25.5 24.8H21.4L19.92 21.9H13.92L15.6 18.6Z"
        :fill="`url(#${jadeId})`"
      />
    </svg>
  </span>
</template>
