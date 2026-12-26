<script setup lang="ts">
/**
 * 批量退群视图：按自定义随机间隔跨账号批量退出已加群组/频道，后端自动跳过群主保护。
 */
import { computed, onBeforeUnmount, ref, watch } from 'vue'
import { ChevronDown, FolderOpen, LogOut, RotateCcw, Sparkles, X } from 'lucide-vue-next'
import {
  api,
  canResumeTask,
  canRetryFailedTask,
  isTaskRunning,
  statusBadgeClass,
  type BroadcastTarget,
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
let isUnmounted = false

useEscapeKey(
  () => showSmartFillMenu.value,
  () => {
    showSmartFillMenu.value = false
  },
)

onBeforeUnmount(() => {
  isUnmounted = true
})

/** 智能一键从群组资产库载入需清理目标（禁言/只读群、小群 <50 人、或低群发成功率死群），自动跳过群主保护。 */
async function smartFillLeaveTargets(mode: 'readonly' | 'small' | 'low_health') {
  if (smartLoading.value || starting.value) return
  smartLoading.value = true
  try {
    const res = await api.listGroupDirectory()
    if (isUnmounted) return
    const entries = res.entries || []
    const existingKeys = new Set(targets.value.map((t) => `${t.account_id}:${t.group_id}`))
    let added = 0
    for (const e of entries) {
      if (mode === 'small') {
        const cnt = e.participants_count ?? 0
        if (cnt <= 0 || cnt >= 50) continue
      } else if (mode === 'low_health') {
        const totalSent = (e.sent_ok || 0) + (e.sent_fail || 0)
        if (totalSent < 2 || (e.success_rate_pct ?? 100) >= 50) continue
      }
      for (const c of e.covered_accounts || []) {
        if (c.is_creator) continue
        if (mode === 'readonly' && (e.is_broadcast || c.can_post)) continue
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
      mode === 'readonly' ? '只读/禁言群' : mode === 'small' ? '小群 (<50人)' : '低成功率群 (<50%)'
    if (added > 0) {
      if (!taskName.value.trim()) taskName.value = `智能清理${lbl}`
      toast(`已智能载入 ${added} 个${lbl}退群目标（已自动跳过群主）`, 'success')
    } else {
      toast(`当前群组资产库缓存中未发现新的${lbl}（请先刷新已加群缓存）`, 'info')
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
    })
    if (isUnmounted) return
    targets.value = []
    taskName.value = ''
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
              class="absolute right-0 z-30 mt-1.5 w-52 overflow-hidden rounded-[9px] border border-[var(--line)] bg-[var(--surface)] p-1 text-xs shadow-lg"
            >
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

      <div v-if="targets.length > 0" class="surface-muted max-h-52 overflow-y-auto p-2.5">
        <div class="divide-y divide-[var(--line-subtle)]">
          <div
            v-for="(t, i) in targets"
            :key="`${t.account_id}-${t.group_id}-${i}`"
            class="flex items-center justify-between gap-3 py-1.5 text-xs"
          >
            <div class="flex min-w-0 items-center gap-2">
              <span class="font-medium text-[var(--ink)]">{{ t.account_label }}</span>
              <span class="text-[var(--muted)] opacity-50">→</span>
              <span class="truncate text-[var(--ink-secondary)]">{{ t.group_title }}</span>
              <span class="badge badge-gray shrink-0">{{ t.group_type }}</span>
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
