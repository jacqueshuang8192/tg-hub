<script setup lang="ts">
/**
 * 批量加群视图：支持公开链接、私有邀请码、共享文件夹与主号群组同步，自动暂存草稿至 sessionStorage。
 */
import { computed, ref, watch } from 'vue'
import { FolderSync, Sparkles } from 'lucide-vue-next'
import { accountLabel, api, statusBadgeClass } from '../api/client'
import AccountTagQuickSelect from '../components/accounts/AccountTagQuickSelect.vue'
import {
  createDraftController,
  readSessionDraft,
  removeSessionDraft,
  writeSessionDraft,
} from '../composables/useSessionDraft'
import { askConfirm, store, toast } from '../stores/app'

const DRAFT_KEY = 'tg_panel_draft_join'
const draftCtrl = createDraftController()
const initDraft = readSessionDraft(DRAFT_KEY)

const selectedIds = ref<Set<string>>(
  new Set(Array.isArray(initDraft.selectedIds) ? initDraft.selectedIds : []),
)
const taskName = ref<string>(typeof initDraft.taskName === 'string' ? initDraft.taskName : '')
const linksText = ref<string>(typeof initDraft.linksText === 'string' ? initDraft.linksText : '')
const groupInterval = ref<number>(
  typeof initDraft.groupInterval === 'number'
    ? initDraft.groupInterval
    : store.settings?.group_interval || 10,
)
const groupIntervalMax = ref<number | string>(
  initDraft.groupIntervalMax !== undefined
    ? initDraft.groupIntervalMax
    : (store.settings?.group_interval_max ?? ''),
)
const accountInterval = ref<number>(
  typeof initDraft.accountInterval === 'number'
    ? initDraft.accountInterval
    : store.settings?.account_interval || 3,
)
const concurrency = ref<number>(
  typeof initDraft.concurrency === 'number' ? initDraft.concurrency : 1,
)
const dailyLimitPerAccount = ref<number>(
  typeof initDraft.dailyLimitPerAccount === 'number' ? initDraft.dailyLimitPerAccount : 0,
)
const shuffleTargets = ref<boolean>(Boolean(initDraft.shuffleTargets))
const autoMuteArchive = ref<boolean>(Boolean(initDraft.autoMuteArchive))
const parseInfo = ref<{ count: number; folder_count: number } | null>(null)

watch(
  [
    selectedIds,
    taskName,
    linksText,
    groupInterval,
    groupIntervalMax,
    accountInterval,
    concurrency,
    dailyLimitPerAccount,
    shuffleTargets,
    autoMuteArchive,
  ],
  () => {
    if (draftCtrl.isSuppressed()) return
    writeSessionDraft(DRAFT_KEY, {
      selectedIds: Array.from(selectedIds.value),
      taskName: taskName.value,
      linksText: linksText.value,
      groupInterval: groupInterval.value,
      groupIntervalMax: groupIntervalMax.value,
      accountInterval: accountInterval.value,
      concurrency: concurrency.value,
      dailyLimitPerAccount: dailyLimitPerAccount.value,
      shuffleTargets: shuffleTargets.value,
      autoMuteArchive: autoMuteArchive.value,
    })
  },
)

const showSyncModal = ref(false)
const syncMasterId = ref('')
const syncIncludeChannels = ref(false)
const syncLoading = ref(false)
const syncExcludeMasterId = ref('')
const organizing = ref(false)
const creating = ref(false)

/** 同步裁剪从草稿恢复或已删除的账号勾选 ID，避免幽灵计数和提交已删账号。 */
watch(
  () => store.accounts,
  (accs) => {
    if (accs.length === 0 && !store.authenticated) return
    const valid = new Set(accs.map((a) => a.id))
    let changed = false
    const next = new Set<string>()
    for (const id of selectedIds.value) {
      if (valid.has(id)) next.add(id)
      else changed = true
    }
    if (changed) selectedIds.value = next
    if (syncExcludeMasterId.value && !valid.has(syncExcludeMasterId.value)) {
      syncExcludeMasterId.value = ''
    }
  },
  { immediate: true },
)

function toggleAccount(id: string) {
  const next = new Set(selectedIds.value)
  if (next.has(id)) next.delete(id)
  else next.add(id)
  selectedIds.value = next
}

function selectAllAccounts() {
  selectedIds.value = new Set(
    store.accounts.filter((a) => a.id !== syncExcludeMasterId.value).map((a) => a.id),
  )
}

async function organizeLinks() {
  if (organizing.value) return
  if (!linksText.value.trim()) return toast('请先粘贴群组或频道链接', 'error')
  organizing.value = true
  try {
    const res = await api.parseLinks(linksText.value)
    linksText.value = res.formatted
    parseInfo.value = { count: res.count, folder_count: res.folder_count }
    toast(`整理完成：共 ${res.count} 个去重目标（含 ${res.folder_count} 个共享文件夹）`, 'success')
  } catch (e: any) {
    toast(e.message, 'error')
  } finally {
    organizing.value = false
  }
}

async function refreshAndSyncMaster() {
  if (!syncMasterId.value) return toast('请先选择主号', 'error')
  syncLoading.value = true
  try {
    await api.refreshJoinedGroups(syncMasterId.value)
    const res = await api.syncFromMaster(syncMasterId.value, syncIncludeChannels.value)
    if (res.syncable_count === 0) {
      toast(`主号中未找到可同步的有效公开链接（缺少链接跳过 ${res.skipped_no_link} 个）`, 'info')
    } else {
      linksText.value = res.formatted
      syncExcludeMasterId.value = syncMasterId.value
      const next = new Set(selectedIds.value)
      next.delete(syncMasterId.value)
      selectedIds.value = next
      if (!taskName.value.trim()) {
        const m = store.accounts.find((a) => a.id === syncMasterId.value)
        taskName.value = `同步主号 ${m?.phone || ''}`
      }
      toast(
        `已导入 ${res.syncable_count} 个可加入链接（缺少邀请链接跳过 ${res.skipped_no_link} 个），主号已排除`,
        'success',
      )
      showSyncModal.value = false
    }
  } catch (e: any) {
    toast(e.message, 'error')
  } finally {
    syncLoading.value = false
  }
}

async function createJoinTask() {
  if (creating.value) return
  const ids = Array.from(selectedIds.value).filter((id) => id !== syncExcludeMasterId.value)
  if (ids.length === 0) return toast('请先选择加群账号', 'error')
  if (!linksText.value.trim()) return toast('请填写目标群组/频道链接', 'error')
  creating.value = true
  try {
    const parsed = await api.parseLinks(linksText.value)
    linksText.value = parsed.formatted
    const maxVal =
      groupIntervalMax.value === '' || groupIntervalMax.value === null
        ? null
        : Number(groupIntervalMax.value)
    const giText =
      maxVal && maxVal > Number(groupInterval.value)
        ? `${groupInterval.value} ~ ${maxVal} 秒随机`
        : `${groupInterval.value} 秒`
    const extraNotes: string[] = [`并发 ${concurrency.value} 号`]
    if (dailyLimitPerAccount.value > 0) extraNotes.push(`单号日上限 ${dailyLimitPerAccount.value} 群`)
    if (shuffleTargets.value) extraNotes.push('每号随机乱序加群')
    if (autoMuteArchive.value) extraNotes.push('入群自动静音归档')
    const ok = await askConfirm({
      title: '确认创建批量加群任务',
      message: `${ids.length} 个账号 × ${parsed.count} 个链接（含 ${parsed.folder_count} 个共享文件夹）\n单群间隔 ${giText}，切换账号间隔 ${accountInterval.value} 秒（${extraNotes.join(' · ')}）。\n加群成功后将自动刷新本地已加群缓存，方便直接勾选群发。\n\n停止任务不会退群或撤回已提交的入群申请。`,
      confirmText: '确认加群',
    })
    if (!ok) return
    const task = await api.startJoinTask({
      name: taskName.value.trim() || undefined,
      account_ids: ids,
      text: linksText.value,
      group_interval: Number(groupInterval.value),
      group_interval_max: maxVal && maxVal > 0 ? maxVal : null,
      account_interval: Number(accountInterval.value),
      concurrency: Number(concurrency.value) || 1,
      daily_limit_per_account: Math.max(0, Number(dailyLimitPerAccount.value) || 0),
      shuffle_targets: shuffleTargets.value,
      auto_mute_archive: autoMuteArchive.value,
    })
    draftCtrl.runSilently(() => {
      taskName.value = ''
      removeSessionDraft(DRAFT_KEY)
    })
    toast('批量加群任务已创建并启动', 'success')
    store.detailTaskId = task.id
  } catch (e: any) {
    toast(e.message, 'error')
  } finally {
    creating.value = false
  }
}

const joinTasks = computed(() => store.tasks.filter((t) => t.kind === 'join_groups'))

async function stop(id: string) {
  await api.stopTask(id).catch((e) => toast(e.message, 'error'))
}
async function resume(id: string) {
  await api.resumeTask(id).catch((e) => toast(e.message, 'error'))
}
async function del(id: string) {
  const ok = await askConfirm({
    title: '删除加群任务',
    message: '删除此加群任务及进度记录？已加入的群组不受影响。',
    confirmText: '确认删除',
    danger: true,
  })
  if (!ok) return
  await api.deleteTask(id).catch((e) => toast(e.message, 'error'))
}
</script>

<template>
  <div class="space-y-2">
    <div class="grid grid-cols-1 gap-2 xl:grid-cols-12">
      <!-- Account Selection -->
      <div class="card flex flex-col p-5 xl:col-span-5">
        <div class="flex items-center justify-between gap-2">
          <h3 class="text-[14.5px] font-semibold text-slate-900">
            选择加群账号 <span class="tabular-nums text-xs font-normal text-slate-500">（已选 {{ selectedIds.size }}）</span>
          </h3>
          <div class="flex gap-1.5">
            <button class="btn btn-xs" @click="selectAllAccounts">全选全部</button>
            <button class="btn btn-ghost btn-xs" @click="selectedIds = new Set()">清空</button>
          </div>
        </div>
        <div class="mt-2">
          <AccountTagQuickSelect
            :exclude-id="syncExcludeMasterId"
            @select-ids="(ids) => (selectedIds = new Set(ids))"
          />
        </div>
        <div
          v-if="syncExcludeMasterId"
          class="mt-2.5 flex items-center justify-between rounded-lg border border-[#c3d5fa] bg-[#edf3fe] px-3 py-1.5 text-xs text-[#1e56d9] dark:border-blue-500/30 dark:bg-blue-500/15 dark:text-blue-200"
        >
          <span>同步模式：已排除主号不参与加群</span>
          <button class="font-semibold underline" @click="syncExcludeMasterId = ''">退出同步</button>
        </div>
        <div class="mt-3 max-h-80 space-y-1.5 overflow-y-auto pr-1">
          <div v-if="store.accounts.length === 0" class="py-12 text-center text-xs text-slate-400">
            请先在「账号管理」导入账号
          </div>
          <label
            v-for="a in store.accounts"
            :key="a.id"
            class="flex cursor-pointer items-center justify-between rounded-[6px] px-3 py-2 text-xs transition-colors"
            :class="[
              a.id === syncExcludeMasterId ? 'cursor-not-allowed opacity-45' : '',
              selectedIds.has(a.id) ? 'bg-[var(--accent-soft)]' : 'bg-[var(--surface-alt)] hover:bg-[var(--surface-hover)]',
            ]"
          >
            <div class="flex items-center gap-2">
              <input
                type="checkbox"
                :disabled="a.id === syncExcludeMasterId"
                :checked="selectedIds.has(a.id)"
                @change="toggleAccount(a.id)"
              />
              <span class="font-medium text-slate-800">{{ accountLabel(a) }}</span>
              <span v-if="a.is_master" class="badge badge-blue">主号</span>
            </div>
            <span class="badge" :class="statusBadgeClass(a.status)">{{ a.status }}</span>
          </label>
        </div>
      </div>

      <!-- Target Links Form -->
      <div class="card space-y-3.5 p-5 xl:col-span-7">
        <div class="flex flex-wrap items-center justify-between gap-2">
          <h3 class="text-[14.5px] font-semibold text-slate-900">目标群组 / 频道 / 共享文件夹链接</h3>
          <div class="flex gap-2">
            <button class="btn btn-sm" @click="showSyncModal = true">
              <FolderSync class="h-3.5 w-3.5" />
              从主号同步群组
            </button>
            <button class="btn btn-sm" :disabled="organizing" @click="organizeLinks">
              <Sparkles class="h-3.5 w-3.5" />
              {{ organizing ? '整理中…' : '整理去重' }}
            </button>
          </div>
        </div>
        <input v-model="taskName" class="input" placeholder="任务名称（可选，留空自动生成）" />
        <textarea
          v-model="linksText"
          rows="7"
          class="textarea mono text-xs leading-relaxed"
          placeholder="粘贴后可自动分行去重，支持空格、换行和逗号：&#10;@群组或频道用户名&#10;https://t.me/+邀请代码&#10;https://t.me/addlist/共享文件夹代码"
        ></textarea>
        <div class="space-y-3 pt-1">
          <div class="flex flex-wrap items-center gap-3 text-xs text-slate-600">
            <label class="flex items-center gap-1.5">
              单群间隔
              <input v-model.number="groupInterval" type="number" min="0" max="3600" class="input tabular-nums !w-18" />
              <span>~</span>
              <input
                v-model="groupIntervalMax"
                type="number"
                min="0"
                max="3600"
                class="input tabular-nums !w-20"
                placeholder="上限"
                title="随机间隔上限（留空则固定）"
              />
              秒
            </label>
            <label class="flex items-center gap-1.5">
              账号间隔
              <input v-model.number="accountInterval" type="number" min="0" max="3600" class="input tabular-nums !w-18" />
              秒
            </label>
            <label class="flex items-center gap-1.5">
              并发数
              <select v-model.number="concurrency" class="select tabular-nums !w-auto !py-1 !text-xs">
                <option :value="1">1（串行）</option>
                <option :value="2">2 号并发</option>
                <option :value="3">3 号并发</option>
                <option :value="4">4 号并发</option>
                <option :value="5">5 号并发</option>
              </select>
            </label>
            <label
              class="flex items-center gap-1.5"
              title="每个账号每日最多加入群组/频道上限（跨任务持久化），填 0 表示不限制"
            >
              单号日上限
              <input
                v-model.number="dailyLimitPerAccount"
                type="number"
                min="0"
                max="1000"
                class="input tabular-nums !w-18"
                placeholder="0"
              />
              群
            </label>
          </div>
          <div class="flex flex-wrap items-center justify-between gap-3">
            <div class="flex flex-wrap items-center gap-3 text-xs text-slate-600">
              <label class="flex cursor-pointer items-center gap-1.5">
                <input v-model="shuffleTargets" type="checkbox" />
                <span>每号随机打乱加群顺序</span>
              </label>
              <label
                class="flex cursor-pointer items-center gap-1.5"
                title="加入群组/频道成功后自动执行静音通知并移入归档文件夹，避免大群刷屏污染收件箱"
              >
                <input v-model="autoMuteArchive" type="checkbox" />
                <span>入群后自动静音归档</span>
              </label>
              <span v-if="parseInfo" class="badge badge-blue tabular-nums">
                已解析 {{ parseInfo.count }} 个（文件夹 {{ parseInfo.folder_count }}）
              </span>
            </div>
            <button class="btn btn-primary" :disabled="creating" @click="createJoinTask">
              {{ creating ? '创建中…' : '创建加群任务' }}
            </button>
          </div>
        </div>
      </div>
    </div>

    <!-- Join Tasks List -->
    <div class="card overflow-hidden">
      <div class="border-b border-[var(--line-subtle)] px-5 py-3.5">
        <h3 class="text-[14px] font-semibold text-slate-900">
          加群任务队列 <span class="tabular-nums text-xs font-normal text-slate-400">({{ joinTasks.length }})</span>
        </h3>
      </div>
      <div class="table-wrap">
        <table class="data-table">
          <thead>
            <tr>
              <th>任务名称</th>
              <th>状态</th>
              <th>进度</th>
              <th>倒计时 / 摘要</th>
              <th>创建时间</th>
              <th class="w-52 text-right">操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-if="joinTasks.length === 0">
              <td colspan="6" class="py-10 text-center text-xs text-slate-400">暂无加群任务</td>
            </tr>
            <tr v-for="t in joinTasks" :key="t.id">
              <td class="font-medium text-slate-900">{{ t.name }}</td>
              <td><span class="badge" :class="statusBadgeClass(t.status)">{{ t.status }}</span></td>
              <td class="tabular-nums text-xs text-slate-600">
                {{ t.processed }} / {{ t.total }}（成功 {{ t.succeeded }} · 跳过/待审 {{ t.skipped }} · 失败 {{ t.failed }}）
              </td>
              <td class="text-xs text-slate-600">
                {{ t.summary }}
                <span v-if="t.countdown" class="tabular-nums ml-1 font-medium text-[var(--accent)]">· {{ t.countdown }}</span>
              </td>
              <td class="tabular-nums text-xs text-slate-400">{{ t.created_at }}</td>
              <td class="text-right">
                <div class="inline-flex gap-1.5">
                  <button class="btn btn-xs" @click="store.detailTaskId = t.id">明细</button>
                  <button v-if="['执行中', '正在停止'].includes(t.status)" class="btn btn-danger btn-xs" @click="stop(t.id)">停止</button>
                  <button v-else class="btn btn-primary btn-xs" @click="resume(t.id)">恢复</button>
                  <button v-if="!['执行中', '正在停止'].includes(t.status)" class="btn btn-ghost btn-xs" @click="del(t.id)">删除</button>
                </div>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
    </div>

    <!-- Sync Master Modal -->
    <div v-if="showSyncModal" class="modal-backdrop" role="dialog" aria-modal="true" @click.self="showSyncModal = false">
      <div class="modal-panel w-full max-w-md p-6">
        <h3 class="text-[15.5px] font-semibold text-slate-900">从主号同步群组</h3>
        <p class="mt-1 text-xs text-slate-500">
          读取主号已加入的公开群组/频道链接并填入目标框；主号本身自动排除不参与加群。
        </p>
        <div class="mt-4 space-y-3">
          <div>
            <label class="mb-1 block text-xs font-medium text-slate-600">选择主号</label>
            <select v-model="syncMasterId" class="select">
              <option value="">请选择主号…</option>
              <option v-for="a in store.accounts" :key="a.id" :value="a.id">
                {{ accountLabel(a) }} {{ a.is_master ? '(主号)' : '' }}
              </option>
            </select>
          </div>
          <label class="flex cursor-pointer items-center gap-2 text-xs text-slate-700">
            <input type="checkbox" v-model="syncIncludeChannels" />
            同时同步主号已加入的频道
          </label>
        </div>
        <div class="mt-6 flex justify-end gap-2">
          <button class="btn" @click="showSyncModal = false">取消</button>
          <button class="btn btn-primary" :disabled="syncLoading || !syncMasterId" @click="refreshAndSyncMaster">
            {{ syncLoading ? '读取主号群组中…' : '读取并导入链接' }}
          </button>
        </div>
      </div>
    </div>
  </div>
</template>
