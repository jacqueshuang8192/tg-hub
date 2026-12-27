<script setup lang="ts">
/**
 * 批量退群视图：按自定义随机间隔跨账号批量退出已加群组/频道，后端自动跳过群主保护。
 */
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { ChevronDown, FolderOpen, LogOut, RotateCcw, ShieldCheck, Sparkles, X } from 'lucide-vue-next'
import {
  api,
  canResumeTask,
  canRetryFailedTask,
  isAccountUnavailable,
  isTaskRunning,
  statusBadgeClass,
  type BroadcastTarget,
  type RelayPreset,
} from '../api/client'
import TargetPickerModal from '../components/TargetPickerModal.vue'
import { useEscapeKey } from '../composables/useEscapeKey'
import { askConfirm, store, toast } from '../stores/app'

const pickerOpen = ref(false)
const targets = ref<BroadcastTarget[]>([])
const taskName = ref('')
const interval = ref(5)
const intervalMax = ref<number | string>('')
const starting = ref(false)
const smartLoading = ref(false)
const showSmartFillMenu = ref(false)
const forceLeaveBound = ref(false)
const relayPresetsLocal = ref<RelayPreset[]>([])
let isUnmounted = false

onMounted(() => {
  if (store.role !== 'support') {
    api
      .listRelayPresets()
      .then((list) => {
        if (!isUnmounted) relayPresetsLocal.value = list || []
      })
      .catch(() => {})
  }
})

function extractTgUsernameLower(raw?: string): string {
  let s = (raw || '').trim()
  if (!s) return ''
  s = s.replace(/^https?:\/\/(?:www\.)?(?:t\.me|telegram\.me)\/(?:s\/)?/i, '')
  s = s.replace(/^(?:t\.me|telegram\.me)\/(?:s\/)?/i, '')
  const first = s.replace(/^@+/, '').split(/[/?#\s]/)[0]?.trim() || ''
  if (!first || first.startsWith('+')) return ''
  return first.toLowerCase()
}

const roleBoundUsernamesByAccount = computed(() => {
  const map = new Map<string, Map<string, string>>()
  const addUname = (aid: string, uname: string, reason: string) => {
    const cleanAid = aid.trim()
    if (!cleanAid || !uname) return
    let sub = map.get(cleanAid)
    if (!sub) {
      sub = new Map<string, string>()
      map.set(cleanAid, sub)
    }
    if (!sub.has(uname)) sub.set(uname, reason)
  }
  for (const r of store.accountRoles) {
    if (!r.enabled) continue
    const invU = extractTgUsernameLower(r.invite_group_link)
    const colUs = (r.collector_tg_channels || []).map(extractTgUsernameLower).filter(Boolean)
    for (const aid of r.account_ids || []) {
      if (invU) addUname(aid, invU, `角色「${r.name}」拉群目标`)
      for (const cu of colUs) addUname(aid, cu, `角色「${r.name}」采集源`)
    }
  }
  return map
})

/** 跨模块业务绑定关系：`account_id:group_id` -> 角色/搬运/定时群发说明列表，防智能筛选退群误踢在用账号。 */
const protectedPairReasonsMap = computed(() => {
  const map = new Map<string, string[]>()
  const push = (aid: string | undefined, gid: number | undefined, reason: string) => {
    const cleanAid = (aid || '').trim()
    const cleanGid = Number(gid || 0)
    if (!cleanAid || !Number.isFinite(cleanGid) || cleanGid === 0) return
    const key = `${cleanAid}:${cleanGid}`
    const arr = map.get(key) || []
    if (!arr.includes(reason) && arr.length < 6) {
      arr.push(reason)
      map.set(key, arr)
    }
  }
  for (const r of store.accountRoles) {
    if (!r.enabled) continue
    const targetGids = new Set<number>()
    for (const t of r.target_groups || []) {
      push(t.account_id, t.group_id, `角色「${r.name}」目标群`)
      if (t.group_id) targetGids.add(t.group_id)
    }
    for (const aid of r.account_ids || []) {
      for (const gid of targetGids) push(aid, gid, `角色「${r.name}」执行号`)
    }
  }
  for (const p of relayPresetsLocal.value) {
    for (const s of p.sources || []) push(s.account_id, s.group_id, `搬运预设「${p.name}」源`)
    for (const t of p.targets || []) push(t.account_id, t.group_id, `搬运预设「${p.name}」目标`)
  }
  for (const task of store.tasks) {
    if (task.kind !== 'channel_relay') continue
    if (!['执行中', '正在停止', '已中断，待继续'].includes(task.status)) continue
    for (const s of Array.isArray(task.config?.sources) ? task.config.sources : []) {
      push(s?.account_id, s?.group_id, `实时搬运「${task.name}」源`)
    }
    for (const t of Array.isArray(task.config?.targets) ? task.config.targets : []) {
      push(t?.account_id, t?.group_id, `实时搬运「${task.name}」目标`)
    }
  }
  for (const j of store.schedules) {
    if (!j.enabled || j.job_type !== 'broadcast') continue
    for (const t of Array.isArray(j.payload?.targets) ? j.payload.targets : []) {
      push(t?.account_id, t?.group_id, `定时群发「${j.name}」`)
    }
  }
  return map
})

function targetBindingReasons(t: BroadcastTarget): string[] {
  return protectedPairReasonsMap.value.get(`${t.account_id}:${t.group_id}`) || []
}

const boundSelectedTargetsCount = computed(
  () => targets.value.filter((t) => targetBindingReasons(t).length > 0).length,
)

function removeProtectedTargetsFromDraft() {
  const before = targets.value.length
  targets.value = targets.value.filter((t) => targetBindingReasons(t).length === 0)
  const removed = before - targets.value.length
  if (removed > 0) {
    forceLeaveBound.value = false
    toast(`已从待退群列表中剔除 ${removed} 个角色/搬运/定时在用绑定目标`, 'success')
  }
}

useEscapeKey(
  () => showSmartFillMenu.value,
  () => {
    showSmartFillMenu.value = false
  },
)

onBeforeUnmount(() => {
  isUnmounted = true
})

/** 智能一键从群组资产库载入需清理目标（跨号重复进群去重瘦身、近7日禁言拒发群、禁言/只读群、小群 <50 人、或低群发成功率死群），自动跳过群主保护。 */
async function smartFillLeaveTargets(
  mode: 'duplicate_overlap' | 'write_blocked' | 'readonly' | 'small' | 'low_health',
) {
  if (smartLoading.value || starting.value) return
  smartLoading.value = true
  try {
    const res = await api.listGroupDirectory()
    if (isUnmounted) return
    const entries = res.entries || []
    const existingKeys = new Set(targets.value.map((t) => `${t.account_id}:${t.group_id}`))
    let added = 0
    let skippedProtected = 0
    for (const e of entries) {
      const cov = e.covered_accounts || []
      const entryUname = (e.username || '').trim().replace(/^@+/, '').toLowerCase()
      const isBound = (aid: string) =>
        protectedPairReasonsMap.value.has(`${aid}:${e.group_id}`) ||
        Boolean(entryUname && roleBoundUsernamesByAccount.value.get(aid)?.has(entryUname))
      if (mode === 'duplicate_overlap') {
        if (cov.length < 2) continue
        // 每群保留 1 个最优主力号（健康群主优先，其次群主，其次在用业务绑定健康未禁言号，其次可发言未禁言健康号，最后退而求其次），其余非群主且非业务绑定的冗余号载入退群
        const keeper =
          cov.find((c) => c.is_creator && !isAccountUnavailable(c.status)) ||
          cov.find((c) => c.is_creator) ||
          cov.find((c) => isBound(c.account_id) && !c.write_blocked_reason && !isAccountUnavailable(c.status)) ||
          cov.find((c) => isBound(c.account_id) && !isAccountUnavailable(c.status)) ||
          cov.find((c) => c.can_post && !c.write_blocked_reason && !isAccountUnavailable(c.status)) ||
          cov.find((c) => c.can_post && !isAccountUnavailable(c.status)) ||
          cov.find((c) => !c.write_blocked_reason && !isAccountUnavailable(c.status)) ||
          cov.find((c) => !isAccountUnavailable(c.status)) ||
          cov[0]
        for (const c of cov) {
          if (c.is_creator || (keeper && c.account_id === keeper.account_id)) continue
          if (isBound(c.account_id)) {
            skippedProtected += 1
            continue
          }
          const key = `${c.account_id}:${e.group_id}`
          if (existingKeys.has(key)) continue
          existingKeys.add(key)
          targets.value.push({
            account_id: c.account_id,
            account_label: c.account_label,
            group_id: e.group_id,
            group_title: e.title,
            group_type: e.group_type,
            access_hash: c.access_hash,
            peer_kind: e.peer_kind,
          })
          added += 1
        }
        continue
      }
      if (mode === 'small') {
        const cnt = e.participants_count ?? 0
        if (cnt <= 0 || cnt >= 50) continue
      } else if (mode === 'low_health') {
        const totalSent = (e.sent_ok || 0) + (e.sent_fail || 0)
        if (totalSent < 2 || (e.success_rate_pct ?? 100) >= 50) continue
      }
      for (const c of cov) {
        if (c.is_creator) continue
        if (mode === 'write_blocked' && !c.write_blocked_reason) continue
        if (mode === 'readonly' && (e.is_broadcast || c.can_post)) continue
        if (isBound(c.account_id)) {
          skippedProtected += 1
          continue
        }
        const key = `${c.account_id}:${e.group_id}`
        if (existingKeys.has(key)) continue
        existingKeys.add(key)
        targets.value.push({
          account_id: c.account_id,
          account_label: c.account_label,
          group_id: e.group_id,
          group_title: e.title,
          group_type: e.group_type,
          access_hash: c.access_hash,
          peer_kind: e.peer_kind,
        })
        added += 1
      }
    }
    const lbl =
      mode === 'duplicate_overlap'
        ? '跨号重复重叠群冗余号'
        : mode === 'write_blocked'
          ? '近7日禁言拒发死群'
          : mode === 'readonly'
            ? '只读/禁言群'
            : mode === 'small'
              ? '小群 (<50人)'
              : '低成功率群 (<50%)'
    const protNote =
      skippedProtected > 0 ? `（已自动保护跳过 ${skippedProtected} 条角色/搬运/定时在用关系）` : ''
    if (added > 0) {
      if (!taskName.value.trim()) taskName.value = `智能清理${lbl}`
      toast(
        mode === 'duplicate_overlap'
          ? `已智能筛选 ${added} 个跨号重复进群目标（每群均已保留最优主力号与全部群主号）${protNote}`
          : `已智能载入 ${added} 个${lbl}退群目标（已自动跳过群主）${protNote}`,
        'success',
      )
    } else {
      toast(
        skippedProtected > 0
          ? `命中的${lbl}均已被角色/搬运/定时任务在用保护（跳过 ${skippedProtected} 条），无可退目标`
          : `当前群组资产库缓存中未发现新的${lbl}（请先刷新已加群缓存）`,
        'info',
      )
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '智能筛选退群目标失败', 'error')
  } finally {
    if (!isUnmounted) smartLoading.value = false
  }
}

/** 若某账号被删除，自动从待退群目标列表中清理对应条目。 */
watch(
  () => store.accounts,
  (accs) => {
    if (accs.length === 0 && !store.authenticated) return
    if (targets.value.length === 0) return
    const valid = new Set(accs.map((a) => a.id))
    const filtered = targets.value.filter((t) => valid.has(t.account_id))
    if (filtered.length !== targets.value.length) targets.value = filtered
  },
)

const leaveTasks = computed(() => store.tasks.filter((t) => t.kind === 'leave_groups'))

const leaveDistinctAccountsCount = computed(() => new Set(targets.value.map((t) => t.account_id)).size)

const leaveEstimateLabel = computed(() => {
  const n = targets.value.length
  if (n === 0) return ''
  const ivMin = Math.max(1, Number(interval.value) || 1)
  const rawMax =
    intervalMax.value === '' || intervalMax.value === null ? ivMin : Number(intervalMax.value)
  const ivAvg = Number.isFinite(rawMax) && rawMax > ivMin ? (ivMin + rawMax) / 2 : ivMin
  const totalSecs = Math.round(Math.max(0, n - 1) * ivAvg + n * 1.5)
  if (totalSecs < 60) return `预计约 ${totalSecs} 秒`
  if (totalSecs < 3600) return `预计约 ${Math.ceil(totalSecs / 60)} 分钟`
  return `预计约 ${(totalSecs / 3600).toFixed(1)} 小时`
})

async function startLeave() {
  if (starting.value) return
  if (targets.value.length === 0) return toast('请先选择需要退出的群组 / 频道', 'error')
  const rawIv = Number(interval.value)
  if (!Number.isFinite(rawIv) || rawIv < 1 || rawIv > 86400) {
    return toast('基础退群间隔需在 1–86400 秒之间', 'error')
  }
  const iv = Math.floor(rawIv)
  const rawMax =
    intervalMax.value === '' || intervalMax.value === null ? null : Number(intervalMax.value)
  if (rawMax !== null) {
    if (!Number.isFinite(rawMax) || rawMax < 0 || rawMax > 86400) {
      return toast('退群间隔随机上限需在 0–86400 秒之间（留空表示固定间隔）', 'error')
    }
    if (rawMax > 0 && Math.floor(rawMax) < iv) {
      return toast('退群间隔随机上限不能小于基础退群间隔', 'error')
    }
  }
  const maxVal = rawMax !== null && rawMax > 0 ? Math.floor(rawMax) : null
  const ivText = maxVal && maxVal > iv ? `${iv} ~ ${maxVal} 秒随机` : `${iv} 秒`
  const snapshotTargets = [...targets.value]
  starting.value = true
  try {
    const ok = await askConfirm({
      title: '确认执行批量退群',
      message: `将退出 ${snapshotTargets.length} 个目标，每次退群后间隔 ${ivText}。\n退出后重新加入可能需要邀请或审核；当前账号为群主的群会自动跳过。`,
      confirmText: '确认批量退群',
      danger: true,
    })
    if (!ok || isUnmounted) return
    const validAccIds = new Set(store.accounts.map((a) => a.id))
    const finalTargets = snapshotTargets.filter((t) => validAccIds.has(t.account_id))
    if (finalTargets.length === 0) {
      toast('所选退群目标对应账号已不存在，请重新选择', 'error')
      return
    }
    const task = await api.startLeaveTask({
      name: taskName.value.trim() || undefined,
      targets: finalTargets,
      interval: iv,
      interval_max: maxVal,
      force_leave_bound: forceLeaveBound.value,
    })
    if (isUnmounted) return
    targets.value = []
    taskName.value = ''
    forceLeaveBound.value = false
    toast('批量退群任务已启动', 'success')
    store.detailTaskId = task.id
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '启动批量退群失败', 'error')
  } finally {
    if (!isUnmounted) starting.value = false
  }
}

const taskActionBusy = ref(false)
async function stop(id: string) {
  if (taskActionBusy.value) return
  taskActionBusy.value = true
  try {
    await api.stopTask(id)
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '停止退群任务失败', 'error')
  } finally {
    if (!isUnmounted) taskActionBusy.value = false
  }
}
async function resume(id: string) {
  if (taskActionBusy.value) return
  taskActionBusy.value = true
  try {
    await api.resumeTask(id)
    if (!isUnmounted) toast('退群任务已恢复执行（已退群与结果未知项自动跳过）', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '恢复退群任务失败', 'error')
  } finally {
    if (!isUnmounted) taskActionBusy.value = false
  }
}
async function retryFailed(id: string) {
  if (taskActionBusy.value) return
  taskActionBusy.value = true
  try {
    const t = await api.retryFailedTask(id)
    if (isUnmounted) return
    toast('已启动仅重跑退群失败目标', 'success')
    store.detailTaskId = t.id
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '重跑退群失败项失败', 'error')
  } finally {
    if (!isUnmounted) taskActionBusy.value = false
  }
}
async function del(id: string) {
  if (taskActionBusy.value) return
  taskActionBusy.value = true
  try {
    const ok = await askConfirm({
      title: '删除退群任务记录',
      message: '确定删除此退群任务记录？已退出的群组不会恢复。',
      confirmText: '确认删除',
      danger: true,
    })
    if (!ok || isUnmounted) return
    await api.deleteTask(id)
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '删除退群任务失败', 'error')
  } finally {
    if (!isUnmounted) taskActionBusy.value = false
  }
}
</script>

<template>
  <div class="space-y-3.5">
    <div class="card space-y-4 p-5">
      <div class="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">批量退群 / 退出频道</h3>
          <p class="mt-0.5 text-xs text-[var(--muted)]">
            跨账号选择已加入的群组或频道按间隔依次退出；当前账号为群主时自动跳过保护。
          </p>
        </div>
        <div class="flex flex-wrap items-center gap-2">
          <div class="relative">
            <button
              type="button"
              class="btn btn-sm"
              :disabled="starting || smartLoading"
              @click.stop="showSmartFillMenu = !showSmartFillMenu"
            >
              <Sparkles class="h-3.5 w-3.5 text-amber-500" />
              <span>{{ smartLoading ? '载入中…' : '智能筛选载入' }}</span>
              <ChevronDown class="h-3.5 w-3.5 opacity-65" />
            </button>
            <div v-if="showSmartFillMenu" class="fixed inset-0 z-20" @click="showSmartFillMenu = false"></div>
            <div
              v-if="showSmartFillMenu"
              class="absolute right-0 z-30 mt-1.5 w-60 overflow-hidden rounded-[9px] border border-[var(--line)] bg-[var(--surface)] p-1 text-xs shadow-lg"
            >
              <button
                type="button"
                class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left font-medium text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                title="每群保留 1 个健康可发言主力号，将其余重复蹲同群的小号载入退群列表防连坐风控"
                @click="showSmartFillMenu = false; smartFillLeaveTargets('duplicate_overlap')"
              >
                <span>跨号重叠群去重瘦身（留1退余）</span>
              </button>
              <div class="my-0.5 border-t border-[var(--line-subtle)]"></div>
              <button
                type="button"
                class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left font-medium text-rose-700 hover:bg-rose-50 dark:text-rose-300 dark:hover:bg-rose-500/10"
                title="一键载入近 7 日在群发/活跃/搬运中触发确定性禁言拒发的账号-群（自动跳过群主与在用业务绑定）"
                @click="showSmartFillMenu = false; smartFillLeaveTargets('write_blocked')"
              >
                <span>载入近 7 日禁言拒发死群</span>
              </button>
              <button
                type="button"
                class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                @click="showSmartFillMenu = false; smartFillLeaveTargets('readonly')"
              >
                <span>载入只读 / 禁言群</span>
              </button>
              <button
                type="button"
                class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                @click="showSmartFillMenu = false; smartFillLeaveTargets('small')"
              >
                <span>载入小群（&lt;50 人）</span>
              </button>
              <button
                type="button"
                class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                @click="showSmartFillMenu = false; smartFillLeaveTargets('low_health')"
              >
                <span>载入低群发成功率群（&lt;50%）</span>
              </button>
            </div>
          </div>
          <button class="btn btn-primary btn-sm" :disabled="starting" @click="pickerOpen = true">
            <FolderOpen class="h-3.5 w-3.5" />
            选择退群目标（<span class="tabular-nums">{{ targets.length }}</span>）
          </button>
          <button v-if="targets.length > 0" class="btn btn-sm" :disabled="starting" @click="targets = []">清空</button>
        </div>
      </div>

      <div
        v-if="boundSelectedTargetsCount > 0"
        class="flex flex-wrap items-center justify-between gap-2 rounded-[7px] border border-amber-300/80 bg-amber-50/80 px-3 py-2 text-xs dark:border-amber-500/35 dark:bg-amber-500/10"
      >
        <div class="flex flex-wrap items-center gap-2 text-amber-900 dark:text-amber-200">
          <ShieldCheck class="h-3.5 w-3.5 shrink-0 text-amber-600 dark:text-amber-400" />
          <span>
            检测到 <strong>{{ boundSelectedTargetsCount }}</strong> 个已选目标正被「账号角色矩阵 / 7×24 频道搬运 / 定时群发」绑定在用；默认后台退群时会自动跳过保护。
          </span>
        </div>
        <div class="flex flex-wrap items-center gap-2">
          <button
            type="button"
            class="btn btn-xs"
            :disabled="starting"
            @click="removeProtectedTargetsFromDraft"
          >
            一键剔除在用项 ({{ boundSelectedTargetsCount }})
          </button>
          <label class="flex cursor-pointer items-center gap-1.5 text-[11.5px] font-medium text-rose-700 dark:text-rose-300">
            <input v-model="forceLeaveBound" type="checkbox" :disabled="starting" class="rounded" />
            <span>忽略绑定保护（强制退群）</span>
          </label>
        </div>
      </div>

      <div v-if="targets.length > 0" class="surface-muted max-h-52 overflow-y-auto p-2.5">
        <div class="divide-y divide-[var(--line-subtle)]">
          <div
            v-for="(t, i) in targets"
            :key="`${t.account_id}-${t.group_id}-${i}`"
            class="flex items-center justify-between gap-3 py-1.5 text-xs"
          >
            <div class="flex min-w-0 flex-wrap items-center gap-2">
              <span class="font-medium text-[var(--ink)]">{{ t.account_label }}</span>
              <span class="text-[var(--muted)] opacity-50">→</span>
              <span class="truncate text-[var(--ink-secondary)]">{{ t.group_title }}</span>
              <span class="badge badge-gray shrink-0">{{ t.group_type }}</span>
              <span
                v-if="targetBindingReasons(t).length > 0"
                class="rounded bg-amber-500/15 px-1.5 py-0.5 text-[10px] font-semibold text-amber-800 dark:text-amber-300"
                :title="`在用业务绑定：${targetBindingReasons(t).join('、')}`"
              >
                在用：{{ targetBindingReasons(t)[0] }}
              </span>
            </div>
            <button
              class="rounded p-1 text-[var(--muted)] transition hover:bg-rose-50 hover:text-rose-600 disabled:opacity-40 dark:hover:bg-rose-500/15 dark:hover:text-rose-300"
              :disabled="starting"
              title="移除此目标"
              @click="targets.splice(i, 1)"
            >
              <X class="h-3.5 w-3.5" />
            </button>
          </div>
        </div>
      </div>
      <div v-else class="surface-muted flex items-center justify-between px-4 py-3 text-xs text-[var(--muted)]">
        <span>尚未选择退群目标，点击上方按钮从各账号已加入群组中勾选。</span>
        <span class="badge badge-gray">群主自动跳过</span>
      </div>

      <div class="flex flex-wrap items-center justify-between gap-3 border-t border-[var(--line-subtle)] pt-3">
        <div class="flex flex-wrap items-center gap-3">
          <label class="flex items-center gap-1.5 text-xs text-[var(--ink-secondary)]">
            <span class="shrink-0">任务名称</span>
            <input
              v-model="taskName"
              :disabled="starting"
              class="input !w-44"
              maxlength="80"
              placeholder="选填，如：清理禁言废群"
            />
          </label>
          <label class="flex items-center gap-2 text-xs text-[var(--ink-secondary)]">
            <span>每次退群后间隔</span>
            <input
              v-model.number="interval"
              type="number"
              min="1"
              max="86400"
              :disabled="starting"
              class="input tabular-nums !w-20"
            />
            <span>~</span>
            <input
              v-model="intervalMax"
              type="number"
              min="1"
              max="86400"
              :disabled="starting"
              class="input tabular-nums !w-22"
              placeholder="随机上限"
              title="留空则为固定间隔"
            />
            <span>秒</span>
          </label>
        </div>
        <div class="flex flex-wrap items-center gap-2">
          <span v-if="leaveDistinctAccountsCount > 0" class="badge badge-gray tabular-nums">
            涉及 {{ leaveDistinctAccountsCount }} 个账号
          </span>
          <span v-if="leaveEstimateLabel" class="badge badge-gray tabular-nums">{{ leaveEstimateLabel }}</span>
          <button class="btn btn-danger-solid" :disabled="targets.length === 0 || starting" @click="startLeave">
            <LogOut class="h-3.5 w-3.5" />
            {{ starting ? '启动中…' : `确认批量退群（${targets.length}）` }}
          </button>
        </div>
      </div>
    </div>

    <div class="card overflow-hidden">
      <div class="flex items-center justify-between border-b border-[var(--line-subtle)] px-5 py-3.5">
        <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">
          退群任务记录
          <span class="ml-1.5 text-xs font-normal text-[var(--muted)] tabular-nums">({{ leaveTasks.length }})</span>
        </h3>
      </div>
      <div class="table-wrap">
        <table class="data-table">
          <thead>
            <tr>
              <th>任务名称</th>
              <th>状态</th>
              <th>成功 / 跳过 / 失败</th>
              <th>进度摘要</th>
              <th>创建时间</th>
              <th class="w-52 text-right">操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-if="leaveTasks.length === 0">
              <td colspan="6" class="py-10 text-center text-xs text-[var(--muted)]">暂无退群任务记录</td>
            </tr>
            <tr v-for="t in leaveTasks" :key="t.id">
              <td class="font-medium text-[var(--ink)]">{{ t.name }}</td>
              <td><span class="badge" :class="statusBadgeClass(t.status)">{{ t.status }}</span></td>
              <td class="tabular-nums text-xs">
                <span class="font-medium text-emerald-700 dark:text-emerald-400">{{ t.succeeded }}</span>
                <span class="mx-1 text-[var(--muted)] opacity-50">/</span>
                <span class="text-amber-700 dark:text-amber-400">{{ t.skipped }}</span>
                <span class="mx-1 text-[var(--muted)] opacity-50">/</span>
                <span class="font-medium text-rose-600 dark:text-rose-400">{{ t.failed }}</span>
              </td>
              <td class="max-w-sm text-xs text-[var(--ink-secondary)]">
                <span>{{ t.summary }}</span>
                <span v-if="t.countdown" class="ml-1.5 font-medium text-[var(--accent)]">· {{ t.countdown }}</span>
              </td>
              <td class="tabular-nums text-xs text-[var(--muted)]">{{ t.created_at }}</td>
              <td>
                <div class="flex flex-wrap justify-end gap-1.5">
                  <button class="btn btn-xs" @click="store.detailTaskId = t.id">明细</button>
                  <button
                    v-if="canRetryFailedTask(t)"
                    class="btn btn-xs"
                    :disabled="taskActionBusy"
                    title="仅重跑明确失败的退群目标"
                    @click="retryFailed(t.id)"
                  >
                    <RotateCcw class="h-3 w-3" />
                    重跑失败
                  </button>
                  <button
                    v-if="isTaskRunning(t.status)"
                    class="btn btn-danger btn-xs"
                    :disabled="taskActionBusy"
                    @click="stop(t.id)"
                  >
                    停止
                  </button>
                  <button
                    v-else-if="canResumeTask(t)"
                    class="btn btn-primary btn-xs"
                    :disabled="taskActionBusy"
                    @click="resume(t.id)"
                  >
                    恢复
                  </button>
                  <button
                    v-if="!isTaskRunning(t.status)"
                    class="btn btn-ghost btn-xs"
                    :disabled="taskActionBusy"
                    @click="del(t.id)"
                  >
                    删除
                  </button>
                </div>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
    </div>

    <TargetPickerModal
      :open="pickerOpen"
      title="选择需要退出的群组 / 频道"
      :initial-targets="targets"
      @close="pickerOpen = false"
      @confirm="(list) => (targets = list)"
    />
  </div>
</template>
