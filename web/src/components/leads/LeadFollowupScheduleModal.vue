<script setup lang="ts">
/**
 * CRM 沉默线索定时自动追单计划弹窗（`lead_followup`）。
 *
 * 支持按沉默时长、允许已追次数与标签筛选构建每日/单次无人值守追单计划，
 * 内置动态账号标签池、话术模板插入与掉号热备替补池（`standby_tag`）。
 */
import { computed, onBeforeUnmount, ref, watch } from 'vue'
import { CalendarClock } from 'lucide-vue-next'
import { api, isAccountRestricted, isAccountUnavailable } from '../../api/client'
import { refreshSchedules, store, toast } from '../../stores/app'
import { useEscapeKey } from '../../composables/useEscapeKey'
import AppSelect from '../AppSelect.vue'
import MessageTemplateBar from '../MessageTemplateBar.vue'

const props = defineProps<{
  open: boolean
  initialTag?: string
  initialSilentHours?: number
  initialMaxFollowups?: number
}>()

const emit = defineEmits<{ (e: 'close'): void }>()

const fuName = ref('每日沉默线索自动追单')
const fuKind = ref<'daily' | 'once'>('daily')
const fuDailyTime = ref('10:30')
const fuRunAt = ref('')
const fuJitter = ref(15)
const fuWeekdays = ref<number[]>([])
const fuSilentHours = ref(48)
const fuMaxFollowups = ref(1)
const fuTagFilter = ref('')
const fuMaxLeads = ref(80)
const fuMinIntentScore = ref(0)
const fuSortBy = ref<'intent_desc' | 'oldest'>('intent_desc')
const fuIncludeReplied = ref(false)
const fuAccountTags = ref<Set<string>>(new Set())
const fuDailyLimit = ref(20)
const fuInterval = ref(20)
const fuIntervalMax = ref<number | string>(40)
const fuActiveStart = ref('')
const fuActiveEnd = ref('')
const fuParseMode = ref<'plain' | 'markdown' | 'html'>('plain')
const fuText = ref('')
const fuShowDripSteps = ref(false)
const fuStepTexts = ref<string[]>(['', '', '', ''])
const fuSimulateTyping = ref(true)
const fuStandbyTag = ref('')
const fuSaving = ref(false)
let isUnmounted = false

onBeforeUnmount(() => {
  isUnmounted = true
})

const fuVisibleStepCount = computed(() =>
  Math.min(4, Math.max(1, Number(fuMaxFollowups.value) + 1)),
)
const fuConfiguredStepCount = computed(() =>
  fuStepTexts.value
    .slice(0, fuVisibleStepCount.value)
    .filter((s) => Boolean(s.trim())).length,
)

useEscapeKey(
  () => props.open && !fuSaving.value,
  () => emit('close'),
)

watch(fuKind, (kind) => {
  if (kind === 'once' && !fuRunAt.value.trim()) {
    const next = new Date(Date.now() + 30 * 60000)
    const pad = (n: number) => String(n).padStart(2, '0')
    fuRunAt.value = `${next.getFullYear()}-${pad(next.getMonth() + 1)}-${pad(next.getDate())}T${pad(next.getHours())}:${pad(next.getMinutes())}`
  }
})

const WEEKDAY_LABELS: Record<number, string> = { 1: '一', 2: '二', 3: '三', 4: '四', 5: '五', 6: '六', 7: '日' }
const isAccountScoped = computed(
  () => store.role !== 'admin' && store.allowedTags.length > 0,
)
const availableAccountTags = computed(() => {
  if (isAccountScoped.value) {
    return [...store.allowedTags].sort()
  }
  const s = new Set<string>()
  for (const a of store.accounts) {
    for (const t of a.tags || []) s.add(t)
  }
  return Array.from(s).sort()
})

/** 实时估算当前标签匹配到的健康发送号数量、单日触达容量上限与热备池健康余量 */
const followupPoolPreview = computed(() => {
  const tagsLower = new Set(Array.from(fuAccountTags.value).map((t) => t.trim().toLowerCase()))
  const matched = store.accounts.filter((a) => {
    if (tagsLower.size === 0) return !isAccountScoped.value
    return (a.tags || []).some((t) => tagsLower.has(t.trim().toLowerCase()))
  })
  const healthy = matched.filter(
    (a) => !isAccountUnavailable(a.status) && !isAccountRestricted(a.restriction_status),
  )
  const restricted = matched.filter(
    (a) => !isAccountUnavailable(a.status) && isAccountRestricted(a.restriction_status),
  )
  const perAccLimit =
    Number(fuDailyLimit.value) > 0
      ? Math.floor(Number(fuDailyLimit.value))
      : Number(store.settings?.global_daily_direct_limit || 0)
  const capacity = perAccLimit > 0 ? healthy.length * perAccLimit : 0

  const matchedIdSet = new Set(matched.map((a) => a.id))
  let standbyHealthy = 0
  const sb = fuStandbyTag.value.trim().toLowerCase()
  if (sb) {
    standbyHealthy = store.accounts.filter(
      (a) =>
        !matchedIdSet.has(a.id) &&
        !isAccountUnavailable(a.status) &&
        !isAccountRestricted(a.restriction_status) &&
        (a.tags || []).some((t) => t.trim().toLowerCase() === sb),
    ).length
  }
  return {
    matchedTotal: matched.length,
    healthyCount: healthy.length,
    restrictedCount: restricted.length,
    perAccLimit,
    capacity,
    standbyConfigured: Boolean(sb),
    standbyHealthy,
  }
})

watch(
  () => props.open,
  (val) => {
    if (!val) return
    const validSet = new Set(availableAccountTags.value)
    fuAccountTags.value = new Set(Array.from(fuAccountTags.value).filter((t) => validSet.has(t)))
    if (isAccountScoped.value && fuAccountTags.value.size === 0 && store.allowedTags.length > 0) {
      fuAccountTags.value = new Set(store.allowedTags)
    }
    if (
      isAccountScoped.value &&
      fuStandbyTag.value &&
      !store.allowedTags.some((t) => t.toLowerCase() === fuStandbyTag.value.toLowerCase())
    ) {
      fuStandbyTag.value = ''
    }
    fuTagFilter.value = (props.initialTag || '').trim()
    fuSilentHours.value = props.initialSilentHours && props.initialSilentHours > 0 ? props.initialSilentHours : 48
    fuMaxFollowups.value =
      props.initialMaxFollowups !== undefined && props.initialMaxFollowups >= 0
        ? props.initialMaxFollowups
        : 1
    const parsedRunAt = fuRunAt.value ? new Date(fuRunAt.value).getTime() : NaN
    if (!fuRunAt.value || !Number.isFinite(parsedRunAt) || parsedRunAt <= Date.now()) {
      const next = new Date(Date.now() + 30 * 60000)
      const pad = (n: number) => String(n).padStart(2, '0')
      fuRunAt.value = `${next.getFullYear()}-${pad(next.getMonth() + 1)}-${pad(next.getDate())}T${pad(next.getHours())}:${pad(next.getMinutes())}`
    }
  },
)

function toggleFuWeekday(d: number) {
  const idx = fuWeekdays.value.indexOf(d)
  if (idx >= 0) fuWeekdays.value.splice(idx, 1)
  else fuWeekdays.value.push(d)
  fuWeekdays.value.sort((a, b) => a - b)
}

function toggleFuAccountTag(tag: string) {
  const next = new Set(fuAccountTags.value)
  if (next.has(tag)) next.delete(tag)
  else next.add(tag)
  fuAccountTags.value = next
}

async function submitFollowupSchedule() {
  if (fuSaving.value) return
  if (!fuName.value.trim()) return toast('请填写追单计划名称', 'error')
  if (fuKind.value === 'once') {
    if (!fuRunAt.value.trim()) {
      return toast('请选择单次执行时间', 'error')
    }
    const runTs = new Date(fuRunAt.value).getTime()
    if (!Number.isFinite(runTs) || runTs <= Date.now()) {
      return toast('单次执行时间需晚于当前时刻，请重新选择', 'error')
    }
  }
  if (fuKind.value === 'daily' && !fuDailyTime.value.trim()) {
    return toast('请选择每日执行时刻', 'error')
  }
  if (!fuText.value.trim()) return toast('请填写沉默追单唤醒话术', 'error')
  if (isAccountScoped.value && fuAccountTags.value.size === 0) {
    return toast('标签隔离模式下请至少选择 1 个授权发送号标签', 'error')
  }
  const rawIv = Number(fuInterval.value)
  if (!Number.isFinite(rawIv) || rawIv < 1 || rawIv > 3600) {
    return toast('私信间隔下限需在 1–3600 秒之间', 'error')
  }
  const intervalVal = Math.floor(rawIv)
  const rawMaxIv =
    fuIntervalMax.value === '' || fuIntervalMax.value === null
      ? null
      : Number(fuIntervalMax.value)
  if (rawMaxIv !== null) {
    if (!Number.isFinite(rawMaxIv) || rawMaxIv < 0 || rawMaxIv > 3600) {
      return toast('随机间隔上限需在 0–3600 秒之间（留空表示固定间隔）', 'error')
    }
    if (rawMaxIv > 0 && Math.floor(rawMaxIv) < intervalVal) {
      return toast('随机间隔上限不能小于间隔下限', 'error')
    }
  }
  const maxIntervalVal = rawMaxIv !== null && rawMaxIv > 0 ? Math.floor(rawMaxIv) : null
  const activeStart = fuActiveStart.value.trim()
  const activeEnd = fuActiveEnd.value.trim()
  if ((activeStart && !activeEnd) || (!activeStart && activeEnd)) {
    return toast('活跃发送时段需同时填写开始和结束时间（或同时留空）', 'error')
  }
  const rawTagFilter = fuTagFilter.value.trim()
  const cleanTagFilter = rawTagFilter.replace(/^#+/, '').replace(/[\u0000-\u001F\u007F]/g, '').trim()
  if (rawTagFilter && !cleanTagFilter) {
    return toast('线索标签筛选格式无效（请勿仅包含 # 或控制字符；不限标签请留空）', 'error')
  }
  fuSaving.value = true
  try {
    await api.saveSchedule({
      name: fuName.value.trim(),
      job_type: 'lead_followup',
      schedule_kind: fuKind.value,
      daily_time: fuKind.value === 'daily' ? fuDailyTime.value : '',
      run_at: fuKind.value === 'once' ? fuRunAt.value.replace('T', ' ') : '',
      enabled: true,
      payload: {
        silent_hours: Math.floor(Math.max(1, Math.min(8760, Number(fuSilentHours.value) || 48))),
        max_followups: Math.floor(Math.max(0, Math.min(20, Number(fuMaxFollowups.value) || 0))),
        tag_filter: cleanTagFilter,
        max_leads_per_run: Math.floor(Math.max(1, Math.min(1000, Number(fuMaxLeads.value) || 80))),
        min_intent_score: Math.floor(Math.max(0, Math.min(100, Number(fuMinIntentScore.value) || 0))),
        sort_by: fuSortBy.value,
        include_replied: Boolean(fuIncludeReplied.value),
        sender_account_ids: [],
        account_tags: Array.from(fuAccountTags.value),
        daily_limit_per_account: Math.floor(Math.max(0, Math.min(1000, Number(fuDailyLimit.value) || 0))),
        content: {
          kind: 'text',
          text: fuText.value.trim(),
          link: '',
          parse_mode: fuParseMode.value,
          no_webpage: false,
          silent: false,
        },
        alt_texts: [],
        followup_step_texts: (() => {
          const slice = fuStepTexts.value
            .slice(0, fuVisibleStepCount.value)
            .map((s) => s.trim())
          while (slice.length > 0 && !slice[slice.length - 1]) slice.pop()
          return slice
        })(),
        interval: intervalVal,
        interval_max: maxIntervalVal,
        active_start: activeStart || null,
        active_end: activeEnd || null,
        simulate_typing: fuSimulateTyping.value,
        standby_tag: fuStandbyTag.value,
        jitter_minutes:
          fuKind.value === 'daily'
            ? Math.floor(Math.max(0, Math.min(180, Number(fuJitter.value) || 0)))
            : 0,
        weekdays: fuKind.value === 'daily' ? [...fuWeekdays.value] : [],
      },
    })
    await refreshSchedules()
    if (isUnmounted) return
    emit('close')
    toast('全自动定时沉默追单计划已创建，可在「任务恢复与定时」随时启停或试跑', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '保存追单计划失败', 'error')
  } finally {
    if (!isUnmounted) fuSaving.value = false
  }
}
</script>

<template>
  <div
    v-if="open"
    class="modal-backdrop"
    role="dialog"
    aria-modal="true"
    @click.self="!fuSaving && emit('close')"
  >
    <div class="modal-panel max-h-[90dvh] w-full max-w-xl space-y-3.5 overflow-y-auto p-6">
      <div>
        <h3 class="flex items-center gap-1.5 text-[15.5px] font-semibold text-[var(--ink)]">
          <CalendarClock class="h-4.5 w-4.5 text-[var(--accent)]" />
          新建 CRM 沉默线索定时自动追单计划
        </h3>
        <p class="mt-0.5 text-xs text-[var(--muted)]">
          到期自动查询「已私信且沉默超阈值」客户并轮询健康号发起二次唤醒，强制排除黑名单及已回复/已转化客户，并自动累计追单次数。
        </p>
      </div>

      <div class="grid grid-cols-1 gap-3 sm:grid-cols-2">
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">计划名称</label>
          <input v-model="fuName" maxlength="100" class="input text-xs" />
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">触发方式</label>
          <AppSelect
            v-model="fuKind"
            :options="[
              { value: 'daily', label: '每日定时执行' },
              { value: 'once', label: '单次定时执行' },
            ]"
          />
        </div>
      </div>

      <div v-if="fuKind === 'daily'" class="space-y-2">
        <div class="grid grid-cols-2 gap-3">
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">每日执行时刻</label>
            <input v-model="fuDailyTime" type="time" class="input tabular-nums text-xs" />
          </div>
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">随机抖动（±分）</label>
            <input v-model.number="fuJitter" type="number" min="0" max="180" class="input tabular-nums text-xs" />
          </div>
        </div>
        <div class="flex flex-wrap items-center gap-1.5 text-xs">
          <span class="text-[var(--muted)]">执行星期（不选=每天）：</span>
          <button
            v-for="d in [1, 2, 3, 4, 5, 6, 7]"
            :key="d"
            type="button"
            class="btn btn-xs !px-2"
            :class="fuWeekdays.includes(d) ? '!bg-[var(--ink-field)] !text-[var(--ink-field-text)]' : ''"
            :disabled="fuSaving"
            @click="toggleFuWeekday(d)"
          >
            周{{ WEEKDAY_LABELS[d] }}
          </button>
        </div>
      </div>
      <div v-else>
        <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">单次执行时间</label>
        <input v-model="fuRunAt" type="datetime-local" class="input tabular-nums text-xs" />
      </div>

      <div class="grid grid-cols-2 gap-3 sm:grid-cols-4">
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">沉默阈值</label>
          <AppSelect
            v-model="fuSilentHours"
            :options="[
              { value: 24, label: '> 24 小时' },
              { value: 48, label: '> 48 小时' },
              { value: 72, label: '> 72 小时' },
              { value: 168, label: '> 7 天' },
            ]"
          />
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">允许已追次数</label>
          <AppSelect
            v-model="fuMaxFollowups"
            :options="[
              { value: 0, label: '仅 0 次（首追）' },
              { value: 1, label: '≤ 1 次' },
              { value: 2, label: '≤ 2 次' },
              { value: 3, label: '≤ 3 次' },
            ]"
          />
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">线索标签筛选</label>
          <input v-model="fuTagFilter" maxlength="40" class="input text-xs" placeholder="留空不限标签" />
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">单次上限人数</label>
          <input v-model.number="fuMaxLeads" type="number" min="1" max="1000" class="input tabular-nums text-xs" />
        </div>
      </div>

      <div class="grid grid-cols-1 gap-2.5 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/55 p-2.5 sm:grid-cols-3">
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">最低意向分阈值 (0–100)</label>
          <input v-model.number="fuMinIntentScore" type="number" min="0" max="100" class="input !bg-[var(--surface)] tabular-nums text-xs" placeholder="0 = 不限" />
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">配额择优排序</label>
          <AppSelect
            v-model="fuSortBy"
            :options="[
              { value: 'intent_desc', label: '高意向分优先' },
              { value: 'oldest', label: '最久未跟进优先' },
            ]"
          />
        </div>
        <label class="flex cursor-pointer items-center gap-2 self-end pb-1.5 text-xs text-[var(--ink)]">
          <input v-model="fuIncludeReplied" type="checkbox" />
          <span>同时唤醒「已回复但沉默」客户</span>
        </label>
      </div>

      <div class="grid grid-cols-3 gap-2.5">
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">单号日上限(0=全局)</label>
          <input v-model.number="fuDailyLimit" type="number" min="0" max="1000" class="input tabular-nums text-xs" />
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">间隔下限(秒)</label>
          <input v-model.number="fuInterval" type="number" min="1" max="3600" class="input tabular-nums text-xs" />
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">随机上限(秒)</label>
          <input v-model="fuIntervalMax" type="number" min="1" max="3600" class="input tabular-nums text-xs" placeholder="40" />
        </div>
      </div>

      <div class="grid grid-cols-2 gap-2.5">
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">活跃窗口开始（可选）</label>
          <input v-model="fuActiveStart" type="time" class="input tabular-nums text-xs" />
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">活跃窗口结束（可选）</label>
          <input v-model="fuActiveEnd" type="time" class="input tabular-nums text-xs" />
        </div>
      </div>

      <div v-if="availableAccountTags.length > 0" class="space-y-1">
        <label class="block text-xs font-medium text-[var(--ink-secondary)]">
          {{
            isAccountScoped
              ? '按授权标签动态匹配发送号池（隔离模式下请至少选 1 个授权标签）'
              : '按账号标签动态匹配发送号池（不选=自动轮询全部健康账号）'
          }}
        </label>
        <div class="flex flex-wrap gap-1.5">
          <button
            v-for="tg in availableAccountTags"
            :key="tg"
            type="button"
            class="btn btn-xs"
            :class="fuAccountTags.has(tg) ? '!bg-[var(--accent)] !text-[var(--accent-ink)]' : ''"
            :disabled="fuSaving"
            @click="toggleFuAccountTag(tg)"
          >
            #{{ tg }}
          </button>
        </div>
        <div
          class="flex flex-wrap items-center gap-x-3 gap-y-0.5 rounded-[6px] border px-2.5 py-1.5 text-[11px] tabular-nums"
          :class="
            followupPoolPreview.healthyCount === 0 || (followupPoolPreview.standbyConfigured && followupPoolPreview.standbyHealthy === 0)
              ? 'border-amber-300/75 bg-amber-50/80 text-amber-900 dark:border-amber-500/35 dark:bg-amber-500/12 dark:text-amber-200'
              : 'border-[var(--line-subtle)] bg-[var(--surface-alt)] text-[var(--ink-secondary)]'
          "
        >
          <span>
            匹配健康发送号 <strong class="text-[var(--ink)]">{{ followupPoolPreview.healthyCount }}</strong>
            / {{ followupPoolPreview.matchedTotal }}
          </span>
          <span v-if="followupPoolPreview.restrictedCount > 0" class="text-amber-700 dark:text-amber-300">
            · 受限 {{ followupPoolPreview.restrictedCount }}（自动避让）
          </span>
          <span v-if="followupPoolPreview.capacity > 0">
            · 预计单日私信容量 <strong>{{ followupPoolPreview.capacity }}</strong> 人
            <template v-if="fuMaxLeads > followupPoolPreview.capacity">
              （低于单次上限 {{ fuMaxLeads }}）
            </template>
          </span>
          <span
            v-if="followupPoolPreview.standbyConfigured"
            :class="followupPoolPreview.standbyHealthy === 0 ? 'font-medium text-rose-600 dark:text-rose-400' : 'text-emerald-700 dark:text-emerald-300'"
          >
            · 热备 #{{ fuStandbyTag }}
            {{
              followupPoolPreview.standbyHealthy === 0
                ? '0 可替补（已枯竭或与发送池重合）'
                : `余 ${followupPoolPreview.standbyHealthy} 号可替补`
            }}
          </span>
        </div>
      </div>

      <div class="space-y-1.5">
        <div class="flex items-center justify-between">
          <label class="text-xs font-medium text-[var(--ink-secondary)]">
            二次唤醒追单话术（支持 Spintax 与 <code v-pre>{{name}}</code> / <code v-pre>{{username}}</code>）
          </label>
          <AppSelect
            v-model="fuParseMode"
            :options="[
              { value: 'plain', label: '纯文本' },
              { value: 'markdown', label: 'Markdown' },
              { value: 'html', label: 'HTML' },
            ]"
            size="xs"
            fit
            align="right"
          />
        </div>
        <MessageTemplateBar v-model="fuText" category="direct" :parse-mode="fuParseMode" />
        <textarea
          v-model="fuText"
          rows="3"
          class="textarea text-xs"
          placeholder="{您好|Hi} {{name}}，上次发您的方案不知道有没有机会看？本周有专属优惠，有需要随时回复我~"
        ></textarea>
      </div>

      <!-- 多步递进追单话术（Drip 序列） -->
      <div class="rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/65 p-3">
        <button
          type="button"
          class="flex w-full items-center justify-between text-left text-xs font-medium text-[var(--ink)]"
          @click="fuShowDripSteps = !fuShowDripSteps"
        >
          <span class="flex items-center gap-1.5">
            <span>多步递进追单话术（Drip 序列，可选）</span>
            <span v-if="fuConfiguredStepCount > 0" class="badge badge-blue tabular-nums">
              已配 {{ fuConfiguredStepCount }} 阶
            </span>
          </span>
          <span class="text-[11px] text-[var(--accent)]">
            {{ fuShowDripSteps ? '收起' : `按已追次数定制第 1–${fuVisibleStepCount} 次不同话术` }}
          </span>
        </button>
        <div v-if="fuShowDripSteps" class="mt-2.5 space-y-2">
          <p class="text-[11px] text-[var(--muted)]">
            根据客户当前 CRM 已追次数自动切换话术（0次→第1阶，1次→第2阶…），避免连发重复内容；留空阶段自动回退上方默认追单话术，且 CRM 漏斗会自动按「第N次追单」统计回复转化率。
          </p>
          <div v-for="idx in fuVisibleStepCount" :key="idx" class="space-y-1">
            <label class="block text-[11px] font-medium text-[var(--ink-secondary)]">
              第 {{ idx }} 次追单话术（客户已追 {{ idx - 1 }} 次时发送）
            </label>
            <textarea
              v-model="fuStepTexts[idx - 1]"
              rows="2"
              class="textarea !bg-[var(--surface)] text-xs"
              :placeholder="
                idx === 1
                  ? '第 1 次温和提醒：{{name}} 您好，上次方案方便看下吗？'
                  : idx === 2
                    ? '第 2 次价值补充：附上一份最新客户案例，有疑问随时沟通~'
                    : '第 3 次限时收口：本周名额快满了，若暂不需要也没关系，祝商祺！'
              "
            ></textarea>
          </div>
        </div>
      </div>

      <div class="flex flex-wrap items-center justify-between gap-2 text-xs">
        <label class="flex cursor-pointer items-center gap-2 text-[var(--ink-secondary)]">
          <input v-model="fuSimulateTyping" type="checkbox" :disabled="fuSaving" />
          <span>发送前模拟「正在输入」提升拟真度</span>
        </label>
        <AppSelect
          v-if="availableAccountTags.length > 0"
          v-model="fuStandbyTag"
          :options="[
            { value: '', label: '热备替补池：不启用' },
            ...availableAccountTags.map((tg) => ({ value: tg, label: `热备池 #${tg}` })),
          ]"
          size="xs"
          fit
          align="right"
          :menu-min-width="160"
          title="发送号触发掉线或 PEER_FLOOD 时自动从该标签拉起健康备用号接管追单"
        />
      </div>

      <div class="flex justify-end gap-2 pt-1">
        <button class="btn" :disabled="fuSaving" @click="emit('close')">取消</button>
        <button class="btn btn-primary" :disabled="fuSaving" @click="submitFollowupSchedule">
          <CalendarClock class="h-3.5 w-3.5" />
          {{ fuSaving ? '保存中…' : '创建定时追单计划' }}
        </button>
      </div>
    </div>
  </div>
</template>
