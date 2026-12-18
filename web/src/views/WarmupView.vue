<script setup lang="ts">
/**
 * 自动化养号 / 账号保活工作台视图。
 *
 * 支持多账号按标签快速勾选、模拟真实人类浏览公开频道并标记已读、随机发送正向 Emoji 表情互动、
 * 向自身收藏夹发送 Spintax 日常备忘保活，以及一键保存为每日定时养号计划。
 */
import { computed, ref } from 'vue'
import {
  CalendarClock,
  Flame,
  Play,
  Power,
  RotateCcw,
  Square,
  Trash2,
} from 'lucide-vue-next'
import { accountLabel, api, statusBadgeClass, type ScheduledJob } from '../api/client'
import AccountTagQuickSelect from '../components/accounts/AccountTagQuickSelect.vue'
import { askConfirm, refreshSchedules, store, toast } from '../stores/app'

const selectedIds = ref<Set<string>>(new Set())
const channelsText = ref('@telegram\n@durov\n@tginfoen')
const readMessages = ref(true)
const sendReactions = ref(true)
const emojisText = ref('👍 ❤️ 🔥 👏 🎉')
const saveNoteToSelf = ref(false)
const selfNotesText = ref(
  '{早安|今日记录|打卡}：整理待办清单\n{学习笔记|备忘}：保持节奏，稳步推进\n{日常记录|状态}：一切正常',
)
const actionMin = ref(4)
const actionMax = ref(12)
const accountInterval = ref(5)
const dailyTime = ref('09:30')
const scheduleName = ref('')
const launching = ref(false)
const savingSchedule = ref(false)

const warmupTasks = computed(() => store.tasks.filter((t) => t.kind === 'warmup'))
const warmupSchedules = computed(() => store.schedules.filter((s) => s.job_type === 'warmup'))

function toggleAccount(id: string) {
  const next = new Set(selectedIds.value)
  if (next.has(id)) next.delete(id)
  else next.add(id)
  selectedIds.value = next
}

function buildPayload() {
  const account_ids = Array.from(selectedIds.value)
  const channel_links = channelsText.value
    .split('\n')
    .map((s) => s.trim())
    .filter(Boolean)
  const reaction_emojis = emojisText.value
    .split(/[\s,，]+/)
    .map((s) => s.trim())
    .filter(Boolean)
  const self_messages = selfNotesText.value
    .split('\n')
    .map((s) => s.trim())
    .filter(Boolean)
  return {
    account_ids,
    channel_links,
    read_messages: readMessages.value,
    send_reactions: sendReactions.value,
    reaction_emojis: reaction_emojis.length > 0 ? reaction_emojis : ['👍', '❤️', '🔥'],
    save_note_to_self: saveNoteToSelf.value,
    self_messages,
    action_interval_min: Math.max(1, Number(actionMin.value) || 4),
    action_interval_max: Math.max(Number(actionMin.value) || 4, Number(actionMax.value) || 12),
    account_interval: Math.max(0, Number(accountInterval.value) || 5),
  }
}

async function startNow() {
  const payload = buildPayload()
  if (payload.account_ids.length === 0) return toast('请至少勾选一个需要养号的账号', 'error')
  if (payload.channel_links.length === 0 && !payload.save_note_to_self) {
    return toast('请至少填写一个公开频道，或启用收藏夹日常备忘', 'error')
  }
  launching.value = true
  try {
    const task = await api.startWarmup(payload)
    toast(`已启动自动养号任务（${payload.account_ids.length} 个账号）`, 'success')
    store.detailTaskId = task.id
  } catch (e: any) {
    toast(e.message || '启动养号失败', 'error')
  } finally {
    launching.value = false
  }
}

async function saveDailySchedule() {
  const payload = buildPayload()
  if (payload.account_ids.length === 0) return toast('请先勾选定时养号账号', 'error')
  if (payload.channel_links.length === 0 && !payload.save_note_to_self) {
    return toast('请至少填写一个公开频道，或启用收藏夹日常备忘', 'error')
  }
  savingSchedule.value = true
  try {
    await api.saveSchedule({
      name: scheduleName.value.trim() || `每日养号 ${dailyTime.value} (${payload.account_ids.length}号)`,
      job_type: 'warmup',
      schedule_kind: 'daily',
      daily_time: dailyTime.value,
      enabled: true,
      payload,
    })
    scheduleName.value = ''
    await refreshSchedules()
    toast(`已保存每日 ${dailyTime.value} 自动养号定时计划`, 'success')
  } catch (e: any) {
    toast(e.message || '保存定时计划失败', 'error')
  } finally {
    savingSchedule.value = false
  }
}

async function toggleSchedule(s: ScheduledJob) {
  try {
    await api.toggleSchedule(s.id, !s.enabled)
    await refreshSchedules()
  } catch (e: any) {
    toast(e.message, 'error')
  }
}

async function runScheduleNow(s: ScheduledJob) {
  try {
    const res = await api.runScheduleNow(s.id)
    toast(res.message || '已触发执行', 'success')
  } catch (e: any) {
    toast(e.message, 'error')
  }
}

async function deleteSchedule(s: ScheduledJob) {
  const ok = await askConfirm({
    title: `删除养号计划「${s.name}」`,
    message: '删除后该每日自动养号计划将不再触发。确认删除？',
    confirmText: '确认删除',
    danger: true,
  })
  if (!ok) return
  await api.deleteSchedule(s.id).catch((e) => toast(e.message, 'error'))
  await refreshSchedules()
}

async function stopWarmupTask(id: string) {
  await api.stopTask(id).catch((e) => toast(e.message || '停止养号任务失败', 'error'))
}

async function resumeWarmupTask(id: string) {
  await api.resumeTask(id).catch((e) => toast(e.message || '恢复养号任务失败', 'error'))
}

async function deleteWarmupTask(id: string) {
  const ok = await askConfirm({
    title: '删除养号任务记录',
    message: '确定删除此养号任务记录？已完成的互动操作不受影响。',
    confirmText: '确认删除',
    danger: true,
  })
  if (!ok) return
  await api.deleteTask(id).catch((e) => toast(e.message || '删除养号任务失败', 'error'))
}
</script>

<template>
  <div class="space-y-2">
    <div class="grid grid-cols-1 gap-2 xl:grid-cols-12">
      <!-- 左 7 列：养号动作与账号选择 -->
      <div class="card space-y-4 p-5 xl:col-span-7">
        <div class="flex items-start justify-between gap-2">
          <div class="flex items-start gap-2.5">
            <div class="flex h-9 w-9 shrink-0 items-center justify-center rounded-[6px] bg-[var(--ink-field)] text-[var(--ink-field-text)]">
              <Flame class="h-4.5 w-4.5" />
            </div>
            <div>
              <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">自动化养号 / 账号保活配置</h3>
              <p class="mt-0.5 text-xs text-[var(--muted)]">
                通过模拟自然人类浏览公开频道、标记已读、随机正向 Emoji 点赞与收藏夹备忘，温和提升新号/协议号活跃度与健康分。
              </p>
            </div>
          </div>
        </div>

        <div class="space-y-2">
          <div class="flex items-center justify-between gap-2">
            <label class="text-xs font-medium text-[var(--ink-secondary)]">
              养号目标账号（已选 {{ selectedIds.size }} / {{ store.accounts.length }}）
            </label>
            <div class="flex items-center gap-2">
              <button
                type="button"
                class="text-xs text-[var(--accent)] hover:underline"
                @click="selectedIds = new Set(store.accounts.map((a) => a.id))"
              >
                全选
              </button>
              <button
                v-if="selectedIds.size > 0"
                type="button"
                class="text-xs text-[var(--muted)] hover:underline"
                @click="selectedIds = new Set()"
              >
                清空
              </button>
            </div>
          </div>
          <AccountTagQuickSelect @select-ids="(ids) => (selectedIds = new Set(ids))" />
          <div class="flex max-h-36 flex-wrap gap-1.5 overflow-y-auto rounded-[6px] bg-[var(--surface-alt)] p-2.5">
            <button
              v-for="a in store.accounts"
              :key="a.id"
              type="button"
              class="btn btn-xs"
              :class="
                selectedIds.has(a.id)
                  ? '!bg-[var(--ink-field)] !text-[var(--ink-field-text)]'
                  : '!bg-[var(--surface)]'
              "
              @click="toggleAccount(a.id)"
            >
              {{ accountLabel(a) }}
            </button>
          </div>
        </div>

        <div>
          <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">
            浏览互动的公开频道 / 群组列表（每行一个，支持 @username 或 https://t.me/xxx，每次随机打乱顺序）
          </label>
          <textarea
            v-model="channelsText"
            rows="3"
            class="textarea mono text-xs"
            placeholder="@telegram&#10;@durov&#10;https://t.me/tginfoen"
          ></textarea>
        </div>

        <div class="surface-muted space-y-3 p-4 text-xs">
          <div class="flex flex-wrap items-center gap-4 text-[var(--ink)]">
            <label class="flex cursor-pointer items-center gap-1.5 font-medium">
              <input v-model="readMessages" type="checkbox" />
              <span>浏览最新帖子并标记已读</span>
            </label>
            <label class="flex cursor-pointer items-center gap-1.5 font-medium">
              <input v-model="sendReactions" type="checkbox" />
              <span>随机发送正向 Emoji 表情互动</span>
            </label>
            <label class="flex cursor-pointer items-center gap-1.5 font-medium">
              <input v-model="saveNoteToSelf" type="checkbox" />
              <span>向自身收藏夹发一条日常备忘</span>
            </label>
          </div>

          <div v-if="sendReactions" class="grid grid-cols-1 gap-2 sm:grid-cols-12 sm:items-center">
            <label class="text-[var(--muted)] sm:col-span-3">Emoji 候选池</label>
            <input v-model="emojisText" class="input !bg-[var(--surface)] sm:col-span-9" placeholder="👍 ❤️ 🔥 👏 🎉" />
          </div>

          <div v-if="saveNoteToSelf">
            <label class="mb-1 block text-[var(--muted)]">收藏夹日常备忘文案池（每行一条，支持 Spintax）</label>
            <textarea v-model="selfNotesText" rows="2" class="textarea !bg-[var(--surface)] text-xs"></textarea>
          </div>
        </div>

        <div class="grid grid-cols-3 gap-3">
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">单频道间隔下限(秒)</label>
            <input v-model.number="actionMin" type="number" min="1" max="300" class="input tabular-nums" />
          </div>
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">单频道间隔上限(秒)</label>
            <input v-model.number="actionMax" type="number" min="1" max="600" class="input tabular-nums" />
          </div>
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">切换账号等待(秒)</label>
            <input v-model.number="accountInterval" type="number" min="0" max="600" class="input tabular-nums" />
          </div>
        </div>

        <div class="flex flex-wrap items-center justify-end gap-2 border-t border-[var(--line-subtle)] pt-3">
          <button
            type="button"
            class="btn btn-primary"
            :disabled="launching || selectedIds.size === 0"
            @click="startNow"
          >
            <Play class="h-3.5 w-3.5" />
            {{ launching ? '正在启动…' : `立即开始养号 (${selectedIds.size} 号)` }}
          </button>
        </div>
      </div>

      <!-- 右 5 列：每日定时养号计划 -->
      <div class="card space-y-4 p-5 xl:col-span-5">
        <div class="flex items-start gap-2.5">
          <div class="flex h-8 w-8 shrink-0 items-center justify-center rounded-[6px] bg-[var(--ink-field)] text-[var(--ink-field-text)]">
            <CalendarClock class="h-4 w-4" />
          </div>
          <div>
            <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">每日无人值守定时养号</h3>
            <p class="mt-0.5 text-xs text-[var(--muted)]">
              将左侧当前勾选的账号与养号动作保存为每日定时任务，服务端按时自动触发（关闭浏览器也照常执行）。
            </p>
          </div>
        </div>

        <div class="surface-muted space-y-2.5 p-3.5">
          <div class="grid grid-cols-1 gap-2.5 sm:grid-cols-12">
            <div class="sm:col-span-7">
              <label class="mb-1 block text-[11.5px] font-medium text-[var(--ink-secondary)]">计划名称（选填）</label>
              <input v-model="scheduleName" class="input !bg-[var(--surface)] text-xs" placeholder="如：新号池早间养号" />
            </div>
            <div class="sm:col-span-5">
              <label class="mb-1 block text-[11.5px] font-medium text-[var(--ink-secondary)]">每日触发时间</label>
              <input v-model="dailyTime" type="time" class="input !bg-[var(--surface)] text-xs tabular-nums" />
            </div>
          </div>
          <div class="flex justify-end">
            <button
              type="button"
              class="btn btn-accent btn-xs"
              :disabled="savingSchedule || selectedIds.size === 0"
              @click="saveDailySchedule"
            >
              <CalendarClock class="h-3.5 w-3.5" />
              {{ savingSchedule ? '保存中…' : '保存为每日养号计划' }}
            </button>
          </div>
        </div>

        <div class="space-y-2">
          <div class="text-xs font-semibold text-[var(--ink)]">
            已配置定时养号计划 ({{ warmupSchedules.length }})
          </div>
          <div
            v-if="warmupSchedules.length === 0"
            class="rounded-[6px] bg-[var(--surface-alt)] p-5 text-center text-xs text-[var(--muted)]"
          >
            暂无定时养号计划
          </div>
          <div
            v-for="s in warmupSchedules"
            :key="s.id"
            class="rounded-[6px] bg-[var(--surface-alt)] p-3 text-xs"
          >
            <div class="flex items-center justify-between gap-2">
              <div class="min-w-0">
                <div class="truncate font-semibold text-[var(--ink)]">{{ s.name }}</div>
                <div class="mt-0.5 text-[11px] text-[var(--muted)]">
                  每日 {{ s.daily_time }} · {{ s.last_run_at ? `上次 ${s.last_run_at}` : '尚未触发' }}
                </div>
              </div>
              <div class="flex shrink-0 items-center gap-1">
                <button
                  type="button"
                  class="btn btn-xs"
                  :class="s.enabled ? '!bg-[#dcf2e7] !text-[#0a6b48] dark:!bg-emerald-500/20 dark:!text-emerald-300' : ''"
                  @click="toggleSchedule(s)"
                >
                  <Power class="h-3 w-3" />
                </button>
                <button type="button" class="btn btn-xs" title="立即执行一次" @click="runScheduleNow(s)">
                  <Play class="h-3 w-3" />
                </button>
                <button type="button" class="btn btn-danger btn-xs" @click="deleteSchedule(s)">
                  <Trash2 class="h-3 w-3" />
                </button>
              </div>
            </div>
          </div>
        </div>
      </div>
    </div>

    <!-- 养号任务表 -->
    <div class="card overflow-hidden">
      <div class="flex items-center justify-between border-b border-[var(--line-subtle)] px-5 py-3.5">
        <h3 class="text-[14px] font-semibold text-[var(--ink)]">
          养号执行记录 <span class="tabular-nums text-xs font-normal text-[var(--muted)]">({{ warmupTasks.length }})</span>
        </h3>
      </div>
      <div class="table-wrap">
        <table class="data-table">
          <thead>
            <tr>
              <th>任务名称</th>
              <th>状态</th>
              <th>进度（成功 / 失败）</th>
              <th>摘要</th>
              <th class="w-52 text-right">操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-if="warmupTasks.length === 0">
              <td colspan="5" class="py-8 text-center text-xs text-[var(--muted)]">暂无养号执行记录</td>
            </tr>
            <tr v-for="t in warmupTasks" :key="t.id">
              <td class="font-medium text-[var(--ink)]">{{ t.name }}</td>
              <td><span class="badge" :class="statusBadgeClass(t.status)">{{ t.status }}</span></td>
              <td class="tabular-nums text-xs">
                <span class="font-semibold text-emerald-700">{{ t.succeeded }}</span> /
                <span class="font-semibold text-rose-600">{{ t.failed }}</span>
                <span class="text-[var(--muted)]"> / 共 {{ t.total }}</span>
              </td>
              <td class="text-xs text-[var(--muted)]">
                {{ t.summary }}
                <span v-if="t.countdown" class="ml-1 font-medium text-[var(--accent)]">· {{ t.countdown }}</span>
              </td>
              <td class="text-right">
                <div class="inline-flex items-center gap-1.5">
                  <button class="btn btn-xs" @click="store.detailTaskId = t.id">明细</button>
                  <button
                    v-if="['执行中', '正在停止'].includes(t.status)"
                    class="btn btn-danger btn-xs"
                    @click="stopWarmupTask(t.id)"
                  >
                    <Square class="h-3 w-3" />
                    停止
                  </button>
                  <button v-else class="btn btn-primary btn-xs" @click="resumeWarmupTask(t.id)">
                    <RotateCcw class="h-3 w-3" />
                    恢复
                  </button>
                  <button
                    v-if="!['执行中', '正在停止'].includes(t.status)"
                    class="btn btn-ghost btn-xs"
                    @click="deleteWarmupTask(t.id)"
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
  </div>
</template>
