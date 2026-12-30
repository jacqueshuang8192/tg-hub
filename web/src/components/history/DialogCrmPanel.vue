<script setup lang="ts">
/**
 * 聊天窗口头部下方的客服 CRM 面板组件。
 *
 * 聚合三个紧密协作的运营工具条：
 * 1. 私聊客户 CRM 档案直显条（来源/标签/追单次数/阶段切换，或一键建档/标已转化）；
 * 2. AI 对话洞察与意向评级卡片（支持一键将摘要与标签写入 CRM）；
 * 3. 可展开的客服协同备注、定时回访提醒（+2h / 明早 10:00 / 24h）与拉黑防重栏。
 */
import { computed, onBeforeUnmount, ref, watch } from 'vue'
import {
  AlertTriangle,
  Ban,
  Bot,
  CheckCircle2,
  Clock,
  Database,
  ExternalLink,
  History,
  Pencil,
  ShieldCheck,
  Sparkles,
  UserPlus,
  Users,
  X,
} from 'lucide-vue-next'
import {
  api,
  type CustomerCrossTouchpoints,
  type DialogNoteRecord,
  type DialogSummary,
  type InboxSummaryResult,
  type LeadCrmStatus,
  type LeadPoolEntry,
  type LeadTimelineEvent,
} from '../../api/client'
import { askConfirm, store, toast } from '../../stores/app'
import { timelineEventMeta } from '../../utils/chatFormat'
import AppSelect from '../AppSelect.vue'

const props = defineProps<{
  accountId: string
  dialog: DialogSummary
  dialogNote: DialogNoteRecord | null
  activeLead: LeadPoolEntry | null
  intentScore?: number
  timelineCount?: number
  recentTimeline?: LeadTimelineEvent[]
  crossTouchpoints?: CustomerCrossTouchpoints | null
  blacklisted?: boolean
  loadingActiveLead: boolean
  isPrivateCustomer: boolean
  showCrmBar: boolean
  aiSummary: InboxSummaryResult | null
  externalNoteSaving?: boolean
}>()

const emit = defineEmits<{
  (e: 'note-saved', note: DialogNoteRecord): void
  (e: 'note-cleared', payload: { accountId: string; dialogId: number }): void
  (e: 'note-saving', val: boolean): void
  (e: 'lead-updated', lead: LeadPoolEntry): void
  (
    e: 'timeline-updated',
    payload: { intentScore: number; timelineCount: number; recentTimeline: LeadTimelineEvent[] },
  ): void
  (e: 'handoff-role-inviter'): void
  (e: 'jump-account', payload: { accountId: string; dialogId: number }): void
  (e: 'jump-bot', payload: { botId: string; chatId: number }): void
  (e: 'blacklisted-changed', val: boolean): void
  (e: 'open-in-crm'): void
  (e: 'reload-lead', userId: number): void
  (e: 'dismiss-ai-summary'): void
}>()

const CRM_STAGE_OPTIONS: { value: LeadCrmStatus; label: string }[] = [
  { value: 'new', label: '未触达' },
  { value: 'contacted', label: '已触达' },
  { value: 'replied', label: '已回复' },
  { value: 'converted', label: '已转化' },
  { value: 'ignored', label: '已忽略' },
]

const crmNoteDraft = ref('')
const crmQuickTagDraft = ref('')
const crmFollowUpDraft = ref('')
const crmSaving = ref(false)
const isNoteSaving = computed(() => crmSaving.value || Boolean(props.externalNoteSaving))
watch(crmSaving, (val) => emit('note-saving', val))
const quickSavingLead = ref(false)
const blacklisting = ref(false)
const savingSummaryToCrm = ref(false)
// 已建档线索的行内 CRM 标签/备注编辑态与跟进轨迹展开态
const editingLeadProfile = ref(false)
const showRecentTimeline = ref(false)
const leadTagDraft = ref('')
const leadNoteDraft = ref('')
let isUnmounted = false

onBeforeUnmount(() => {
  isUnmounted = true
})

function openLeadProfileEditor() {
  if (!props.activeLead) return
  if (editingLeadProfile.value) {
    editingLeadProfile.value = false
    return
  }
  leadTagDraft.value = props.activeLead.tag || ''
  leadNoteDraft.value = props.activeLead.note || ''
  editingLeadProfile.value = true
}

async function saveLeadProfileInline() {
  if (!props.isPrivateCustomer || !props.activeLead || quickSavingLead.value) return
  const reqDialogId = props.dialog.dialog_id
  const reqKey = `${props.accountId}:${reqDialogId}`
  const rawTag = leadTagDraft.value.trim()
  const cleanTag = rawTag.replace(/^#+/, '').replace(/[\u0000-\u001F\u007F]/g, '').trim()
  if (rawTag && !cleanTag) {
    return toast('CRM 标签格式无效（请勿仅包含 # 或控制字符；如需清空标签请留空）', 'error')
  }
  const cleanNote = leadNoteDraft.value.trim()
  quickSavingLead.value = true
  try {
    const res = await api.quickSaveInboxLead({
      user_id: reqDialogId,
      username: props.dialog.username || '',
      name: props.dialog.title || '',
      phone: props.dialog.phone || '',
      status: props.activeLead.status,
      tag: cleanTag,
      note: cleanNote,
      clear_tag: !cleanTag,
      clear_note: !cleanNote,
    })
    if (!isUnmounted && `${props.accountId}:${props.dialog.dialog_id}` === reqKey) {
      editingLeadProfile.value = false
      if (res.lead) emit('lead-updated', res.lead)
      else emit('reload-lead', reqDialogId)
      if (Array.isArray(res.recent_timeline)) {
        emit('timeline-updated', {
          intentScore: res.intent_score ?? props.intentScore ?? 0,
          timelineCount: res.timeline_count ?? res.recent_timeline.length,
          recentTimeline: res.recent_timeline,
        })
      }
    }
    if (!isUnmounted) toast('已更新该客户的 CRM 标签与档案备注', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '保存 CRM 档案失败', 'error')
  } finally {
    if (!isUnmounted) quickSavingLead.value = false
  }
}

function toLocalDatetimeInputValue(raw?: string): string {
  const s = (raw || '').trim()
  if (!s) return ''
  return s.replace(' ', 'T').slice(0, 16)
}

function formatLocalDateTime(dt: Date): string {
  const pad = (n: number) => String(n).padStart(2, '0')
  return `${dt.getFullYear()}-${pad(dt.getMonth() + 1)}-${pad(dt.getDate())} ${pad(dt.getHours())}:${pad(dt.getMinutes())}`
}

let lastSyncedDialogKey = ''
let lastSyncedNote = ''
let lastSyncedFollowUp = ''

const canUnblacklist = computed(
  () => store.role === 'admin' || store.allowedTags.length === 0,
)

watch(
  () => `${props.accountId}:${props.dialog.dialog_id}:${props.dialogNote?.updated_at ?? ''}`,
  () => {
    const dialogKey = `${props.accountId}:${props.dialog.dialog_id}`
    const nextNote = props.dialogNote?.note || ''
    const nextFollowUp = toLocalDatetimeInputValue(props.dialogNote?.follow_up_at)
    if (dialogKey !== lastSyncedDialogKey) {
      crmNoteDraft.value = nextNote
      crmFollowUpDraft.value = nextFollowUp
      lastSyncedDialogKey = dialogKey
    } else {
      if (crmNoteDraft.value === lastSyncedNote) {
        crmNoteDraft.value = nextNote
      }
      if (crmFollowUpDraft.value === lastSyncedFollowUp) {
        crmFollowUpDraft.value = nextFollowUp
      }
    }
    lastSyncedNote = nextNote
    lastSyncedFollowUp = nextFollowUp
  },
  { immediate: true },
)

watch(
  () => `${props.accountId}:${props.dialog.dialog_id}`,
  () => {
    editingLeadProfile.value = false
    showRecentTimeline.value = false
    crmQuickTagDraft.value = ''
  },
)

async function saveDialogFollowUp(value: string) {
  if (!props.accountId || isNoteSaving.value) return
  const reqAccountId = props.accountId
  const reqDialogId = props.dialog.dialog_id
  const reqKey = `${reqAccountId}:${reqDialogId}`
  crmSaving.value = true
  try {
    const cur = props.dialogNote
    const cleaned = value.trim().replace('T', ' ').slice(0, 16)
    const saved = await api.saveInboxNote({
      account_id: reqAccountId,
      dialog_id: reqDialogId,
      assignee: cur?.assignee || '__self__',
      note: crmNoteDraft.value.trim() || cur?.note || '',
      status: cur?.status || 'following',
      follow_up_at: cleaned,
    })
    if (isUnmounted) return
    emit('note-saved', saved)
    if (`${props.accountId}:${props.dialog.dialog_id}` === reqKey) {
      crmFollowUpDraft.value = toLocalDatetimeInputValue(saved.follow_up_at)
    }
    toast(cleaned ? `已设定回访提醒：${cleaned}` : '已清除该对话回访提醒', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '保存回访提醒失败', 'error')
  } finally {
    if (!isUnmounted) crmSaving.value = false
  }
}

function applyQuickFollowUp(preset: '2h' | 'tomorrow10' | '24h' | 'clear') {
  if (preset === 'clear') {
    void saveDialogFollowUp('')
    return
  }
  const dt = new Date()
  if (preset === '2h') {
    dt.setTime(dt.getTime() + 2 * 3600 * 1000)
  } else if (preset === '24h') {
    dt.setTime(dt.getTime() + 24 * 3600 * 1000)
  } else {
    dt.setDate(dt.getDate() + 1)
    dt.setHours(10, 0, 0, 0)
  }
  void saveDialogFollowUp(formatLocalDateTime(dt))
}

async function saveDialogCrmNote() {
  if (!props.accountId || isNoteSaving.value) return
  const reqAccountId = props.accountId
  const reqDialogId = props.dialog.dialog_id
  const reqKey = `${reqAccountId}:${reqDialogId}`
  crmSaving.value = true
  try {
    const cur = props.dialogNote
    const followUpChanged = crmFollowUpDraft.value !== lastSyncedFollowUp
    const followUpVal = followUpChanged
      ? crmFollowUpDraft.value.trim().replace('T', ' ').slice(0, 16)
      : cur?.follow_up_at || undefined
    const saved = await api.saveInboxNote({
      account_id: reqAccountId,
      dialog_id: reqDialogId,
      assignee: cur?.assignee || '__self__',
      note: crmNoteDraft.value.trim(),
      status: cur?.status || 'following',
      follow_up_at: followUpVal,
    })
    if (isUnmounted) return
    emit('note-saved', saved)
    if (`${props.accountId}:${props.dialog.dialog_id}` === reqKey) {
      crmFollowUpDraft.value = toLocalDatetimeInputValue(saved.follow_up_at)
    }
    toast('客服会话备注已保存', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '保存备注失败', 'error')
  } finally {
    if (!isUnmounted) crmSaving.value = false
  }
}

async function clearDialogCrmNote() {
  if (!props.accountId || isNoteSaving.value) return
  const reqAccountId = props.accountId
  const reqDialogId = props.dialog.dialog_id
  const reqTitle = props.dialog.title
  const reqKey = `${reqAccountId}:${reqDialogId}`
  crmSaving.value = true
  try {
    const ok = await askConfirm({
      title: '清空会话协同备注与认领',
      message: `确定清空与「${reqTitle}」的客服协同备注、认领人与定时回访提醒？清空后不可恢复。`,
      confirmText: '确认清空',
      danger: true,
    })
    if (!ok || isUnmounted) return
    await api.deleteInboxNote(reqAccountId, reqDialogId)
    if (isUnmounted) return
    emit('note-cleared', { accountId: reqAccountId, dialogId: reqDialogId })
    if (`${props.accountId}:${props.dialog.dialog_id}` === reqKey) {
      crmNoteDraft.value = ''
      crmFollowUpDraft.value = ''
    }
    toast('已清空该会话的协同备注与认领记录', 'info')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '清空备注失败', 'error')
  } finally {
    if (!isUnmounted) crmSaving.value = false
  }
}

async function quickSaveCustomerToPool(status: LeadCrmStatus, preserveExistingNote = false) {
  if (!props.isPrivateCustomer || quickSavingLead.value) return
  const reqDialogId = props.dialog.dialog_id
  const reqKey = `${props.accountId}:${reqDialogId}`
  const rawQuickTag = crmQuickTagDraft.value.trim()
  const cleanQuickTag = rawQuickTag.replace(/^#+/, '').replace(/[\u0000-\u001F\u007F]/g, '').trim()
  if (rawQuickTag && !cleanQuickTag) {
    return toast('客户标签格式无效（请勿仅包含 # 或控制字符；不打标签请留空）', 'error')
  }
  quickSavingLead.value = true
  try {
    const res = await api.quickSaveInboxLead({
      user_id: reqDialogId,
      username: props.dialog.username || '',
      name: props.dialog.title || '',
      phone: props.dialog.phone || '',
      status,
      tag: cleanQuickTag || undefined,
      note: preserveExistingNote ? '' : crmNoteDraft.value.trim(),
    })
    if (isUnmounted) return
    if (`${props.accountId}:${props.dialog.dialog_id}` === reqKey) {
      crmQuickTagDraft.value = ''
      if (res.lead) {
        emit('lead-updated', res.lead)
      } else {
        emit('reload-lead', reqDialogId)
      }
      if (Array.isArray(res.recent_timeline)) {
        emit('timeline-updated', {
          intentScore: res.intent_score ?? props.intentScore ?? 0,
          timelineCount: res.timeline_count ?? res.recent_timeline.length,
          recentTimeline: res.recent_timeline,
        })
      }
    }
    const labelMap: Record<LeadCrmStatus, string> = {
      new: '未触达',
      contacted: '已触达',
      replied: '已回复',
      converted: '已转化',
      ignored: '已忽略',
    }
    toast(`已更新客户 CRM 状态为「${labelMap[status]}」`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '线索建档失败', 'error')
  } finally {
    if (!isUnmounted) quickSavingLead.value = false
  }
}

async function quickBlacklistCustomer() {
  if (!props.isPrivateCustomer || blacklisting.value) return
  const reqDialogId = props.dialog.dialog_id
  const reqTitle = props.dialog.title
  blacklisting.value = true
  try {
    const ok = await askConfirm({
      title: '一键拉黑该客户（加入私信防重黑名单）',
      message: `确定将「${reqTitle}」(${reqDialogId}) 加入全局私信黑名单？后续监控与私信任务将永久跳过该用户。`,
      confirmText: '确认拉黑',
      danger: true,
    })
    if (!ok || isUnmounted) return
    const res = await api.quickBlacklistInboxUser(reqDialogId, reqTitle)
    if (isUnmounted) return
    if (props.dialog.dialog_id === reqDialogId) {
      emit('blacklisted-changed', true)
      if (res.lead) emit('lead-updated', res.lead)
      else emit('reload-lead', reqDialogId)
    }
    toast('已加入全局私信黑名单并同步标记 CRM 为「已忽略」', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '拉黑失败', 'error')
  } finally {
    if (!isUnmounted) blacklisting.value = false
  }
}

async function quickUnblacklistCustomer() {
  if (!props.isPrivateCustomer || !canUnblacklist.value || blacklisting.value) return
  const reqDialogId = props.dialog.dialog_id
  const reqTitle = props.dialog.title
  blacklisting.value = true
  try {
    const ok = await askConfirm({
      title: '将客户移出全局私信黑名单',
      message: `确定将「${reqTitle}」(${reqDialogId}) 移出全局私信黑名单？移出后若需恢复跟进，可在上方调整其 CRM 跟进阶段。`,
      confirmText: '确认移出',
    })
    if (!ok || isUnmounted) return
    const res = await api.quickUnblacklistInboxUser(reqDialogId)
    if (isUnmounted) return
    if (props.dialog.dialog_id === reqDialogId) {
      emit('blacklisted-changed', false)
      if (res.lead) emit('lead-updated', res.lead)
      else emit('reload-lead', reqDialogId)
    }
    toast(res.removed ? '已将该客户移出全局私信黑名单' : '该客户当前不在全局黑名单中', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '移出黑名单失败', 'error')
  } finally {
    if (!isUnmounted) blacklisting.value = false
  }
}

async function applyAiSummaryToCrm() {
  if (!props.aiSummary || savingSummaryToCrm.value) return
  const reqDialogId = props.dialog.dialog_id
  const reqKey = `${props.accountId}:${reqDialogId}`
  savingSummaryToCrm.value = true
  try {
    const s = props.aiSummary
    const noteText = s.next_action ? `${s.summary}｜下一步：${s.next_action}` : s.summary
    const primaryTag = s.suggested_tags[0] || ''
    const res = await api.quickSaveInboxLead({
      user_id: reqDialogId,
      username: props.dialog.username || undefined,
      name: props.dialog.title,
      phone: props.dialog.phone || undefined,
      status: s.suggested_status,
      tag: primaryTag || undefined,
      note: noteText,
    })
    if (isUnmounted) return
    if (`${props.accountId}:${props.dialog.dialog_id}` === reqKey) {
      if (res.lead) emit('lead-updated', res.lead)
      else emit('reload-lead', reqDialogId)
      if (Array.isArray(res.recent_timeline)) {
        emit('timeline-updated', {
          intentScore: res.intent_score ?? props.intentScore ?? 0,
          timelineCount: res.timeline_count ?? res.recent_timeline.length,
          recentTimeline: res.recent_timeline,
        })
      }
    }
    toast('已将 AI 对话摘要、意向标签与建议阶段写入 CRM 档案', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '写入 CRM 失败', 'error')
  } finally {
    if (!isUnmounted) savingSummaryToCrm.value = false
  }
}

function intentBadgeClass(level: string): string {
  if (level === 'high') return 'badge-green'
  if (level === 'low') return 'badge-gray'
  return 'badge-amber'
}

function intentLabel(level: string): string {
  if (level === 'high') return '高意向'
  if (level === 'low') return '低意向'
  return '中意向'
}

const displayIntentScore = computed(
  () => props.intentScore ?? props.activeLead?.intent_score ?? 0,
)
const displayTimelineCount = computed(
  () => props.timelineCount ?? props.activeLead?.timeline_count ?? (props.recentTimeline?.length || 0),
)
const hasCrossCollisions = computed(() => {
  const ct = props.crossTouchpoints
  if (!ct) return false
  return (
    (ct.other_accounts?.length || 0) > 0 ||
    (ct.other_bots?.length || 0) > 0 ||
    ct.dm_dedup_status === 'sent'
  )
})
function dialogNoteStatusText(status: string): string {
  if (status === 'following') return '跟进中'
  if (status === 'resolved') return '已结单'
  return '待跟进'
}
function scoreBadgeClass(score: number): string {
  if (score >= 75) return 'badge-green'
  if (score >= 45) return 'badge-amber'
  return 'badge-gray'
}
</script>

<template>
  <!-- 私聊客户 CRM 档案直显条（已建档展示来源/标签/阶段切换；未建档支持一键建档入 CRM） -->
  <div
    v-if="isPrivateCustomer"
    class="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--line-subtle)] px-4 py-1.5 text-[11.5px]"
    :class="activeLead ? 'bg-[var(--accent-soft)]/45' : 'bg-[var(--surface-alt)]/75'"
  >
    <div class="flex min-w-0 flex-wrap items-center gap-1.5">
      <span class="inline-flex items-center gap-1 font-semibold text-[var(--accent)]">
        <Database class="h-3 w-3" />
        CRM 档案
      </span>
      <span
        v-if="blacklisted"
        class="badge badge-red !py-0.5 !text-[10.5px]"
        title="该用户位于全局私信黑名单中，自动私信与监控任务将永久跳过"
      >
        全局黑名单
      </span>
      <button
        v-if="blacklisted && canUnblacklist"
        type="button"
        class="btn btn-xs !py-0 !text-[10.5px]"
        :disabled="blacklisting"
        @click="quickUnblacklistCustomer"
      >
        <ShieldCheck class="h-3 w-3 text-emerald-600 dark:text-emerald-400" />
        {{ blacklisting ? '处理中…' : '移出黑名单' }}
      </button>
      <template v-if="activeLead">
        <span
          class="badge !py-0.5 !text-[10.5px] tabular-nums"
          :class="scoreBadgeClass(displayIntentScore)"
          title="基于跟进阶段、标签、回访互动与近期触达轨迹自动计算的客户意向评分 (0–100)"
        >
          意向分 {{ displayIntentScore }}
        </span>
        <span v-if="activeLead.source_group" class="badge badge-gray !py-0.5 !text-[10.5px]">
          来源: {{ activeLead.source_group }}
        </span>
        <span v-if="activeLead.tag" class="badge badge-blue !py-0.5 !text-[10.5px]">
          #{{ activeLead.tag }}
        </span>
        <span
          v-if="(activeLead.follow_up_count ?? 0) > 0"
          class="badge badge-amber !py-0.5 !text-[10.5px] tabular-nums"
        >
          已追单 {{ activeLead.follow_up_count }} 次
        </span>
        <button
          v-if="displayTimelineCount > 0 && (recentTimeline?.length || 0) > 0"
          type="button"
          class="inline-flex cursor-pointer items-center gap-1 rounded px-1.5 py-0.5 text-[10.5px] font-medium transition"
          :class="
            showRecentTimeline
              ? 'bg-[var(--accent)] text-[var(--accent-ink)]'
              : 'bg-[var(--surface)] text-[var(--ink-secondary)] hover:text-[var(--ink)]'
          "
          title="展开/收起该客户最近的跨渠道跟进时间线"
          @click="showRecentTimeline = !showRecentTimeline"
        >
          <History class="h-3 w-3" />
          轨迹 ({{ displayTimelineCount }})
        </button>
        <span v-if="activeLead.note" class="truncate max-w-[220px] text-[var(--ink-secondary)]" :title="activeLead.note">
          · {{ activeLead.note }}
        </span>
      </template>
      <span v-else-if="loadingActiveLead" class="text-[var(--muted)]">读取客户线索档案中…</span>
      <span v-else class="text-[var(--muted)]">该私聊客户尚未收录至 CRM 线索池</span>
    </div>
    <div v-if="activeLead" class="flex shrink-0 flex-wrap items-center gap-1.5">
      <button
        type="button"
        class="btn btn-xs !bg-[var(--surface)]"
        :class="editingLeadProfile ? '!border-[var(--accent)] !text-[var(--accent)]' : ''"
        title="行内编辑该客户的 CRM 标签与档案备注"
        @click="openLeadProfileEditor"
      >
        <Pencil class="h-3 w-3" />
        {{ editingLeadProfile ? '收起编辑' : '标签/备注' }}
      </button>
      <button
        v-if="store.role !== 'support' && (dialog.username || activeLead?.phone || dialog.dialog_id > 0)"
        type="button"
        class="btn btn-xs !bg-[var(--surface)]"
        title="一键将该客户（@username / +手机号 / TG UID）转交给「账号角色矩阵 · 拉群专员」执行拉群"
        @click="emit('handoff-role-inviter')"
      >
        <UserPlus class="h-3 w-3 text-emerald-600 dark:text-emerald-400" />
        转交拉群
      </button>
      <button
        v-if="store.role !== 'support'"
        type="button"
        class="btn btn-xs !bg-[var(--surface)]"
        title="跳转至线索 CRM 线索池查看完整档案"
        @click="emit('open-in-crm')"
      >
        <ExternalLink class="h-3 w-3" />
        线索池
      </button>
      <span class="text-[11px] text-[var(--muted)]">跟进阶段</span>
      <AppSelect
        :model-value="activeLead.status"
        :options="CRM_STAGE_OPTIONS"
        size="xs"
        surface="card"
        fit
        align="right"
        :menu-min-width="118"
        :disabled="quickSavingLead"
        @update:model-value="(val) => quickSaveCustomerToPool(val as LeadCrmStatus, true)"
      />
    </div>
    <div v-else-if="!loadingActiveLead" class="flex shrink-0 flex-wrap items-center gap-1.5">
      <button
        v-if="store.role !== 'support' && (dialog.username || activeLead?.phone || dialog.dialog_id > 0)"
        type="button"
        class="btn btn-xs !bg-[var(--surface)]"
        title="一键将该客户（@username / +手机号 / TG UID）转交给「账号角色矩阵 · 拉群专员」执行拉群"
        @click="emit('handoff-role-inviter')"
      >
        <UserPlus class="h-3 w-3 text-emerald-600 dark:text-emerald-400" />
        转交拉群
      </button>
      <input
        v-model="crmQuickTagDraft"
        maxlength="40"
        class="input !h-6 !w-28 !bg-[var(--surface)] !px-2 !py-0 !text-[11px]"
        placeholder="客户标签(选填)"
        @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); quickSaveCustomerToPool('replied') } }"
      />
      <button
        type="button"
        class="btn btn-xs !bg-[var(--surface)]"
        :disabled="quickSavingLead"
        @click="quickSaveCustomerToPool('replied')"
      >
        一键入 CRM
      </button>
      <button
        type="button"
        class="btn btn-primary btn-xs"
        :disabled="quickSavingLead"
        @click="quickSaveCustomerToPool('converted')"
      >
        直接标已转化
      </button>
    </div>
  </div>

  <!-- 跨号 / 跨 Bot 防撞单触达预警条（防多客服/多账号/多 Bot 重复营销同一客户） -->
  <div
    v-if="isPrivateCustomer && hasCrossCollisions && crossTouchpoints"
    class="flex flex-wrap items-center gap-1.5 border-b border-amber-500/25 bg-amber-500/8 px-4 py-1.5 text-[11px] text-amber-900 dark:text-amber-200"
  >
    <span class="inline-flex shrink-0 items-center gap-1 font-semibold text-amber-700 dark:text-amber-300">
      <AlertTriangle class="h-3 w-3" />
      防撞单 · 多渠道触达
    </span>
    <button
      v-for="oa in crossTouchpoints.other_accounts"
      :key="`oa_${oa.account_id}`"
      type="button"
      class="inline-flex cursor-pointer items-center gap-1 rounded bg-amber-500/15 px-1.5 py-0.5 text-[10.5px] font-medium text-amber-900 transition hover:bg-amber-500/25 dark:text-amber-100"
      :title="`其他个人号已跟进此客户：${oa.account_label} · ${dialogNoteStatusText(oa.status)}${oa.assignee ? ` (${oa.assignee})` : ''}${oa.note_preview ? ` · ${oa.note_preview}` : ''}，点击切换查看该号会话`"
      @click="emit('jump-account', { accountId: oa.account_id, dialogId: dialog.dialog_id })"
    >
      <Users class="h-2.5 w-2.5" />
      {{ oa.account_label }}
      <span class="opacity-80">· {{ dialogNoteStatusText(oa.status) }}{{ oa.assignee ? `(${oa.assignee})` : '' }}</span>
    </button>
    <button
      v-for="ob in crossTouchpoints.other_bots"
      :key="`ob_${ob.bot_id}`"
      type="button"
      class="inline-flex cursor-pointer items-center gap-1 rounded bg-blue-500/14 px-1.5 py-0.5 text-[10.5px] font-medium text-blue-800 transition hover:bg-blue-500/24 dark:text-blue-200"
      :title="`托管 Bot 已触达此客户：${ob.bot_name}${ob.bot_username ? ` (@${ob.bot_username})` : ''} · 消息 ${ob.message_count} 条，点击直达 Bot 客服会话`"
      @click="emit('jump-bot', { botId: ob.bot_id, chatId: dialog.dialog_id })"
    >
      <Bot class="h-2.5 w-2.5" />
      {{ ob.bot_name }}
      <span v-if="ob.unread_count > 0" class="rounded bg-rose-500 px-1 text-[9.5px] font-bold text-white tabular-nums">
        {{ ob.unread_count }} 未读
      </span>
      <span v-else-if="ob.message_count > 0" class="opacity-80 tabular-nums">· {{ ob.message_count }}条</span>
      <span v-else class="opacity-80">· 已订阅</span>
    </button>
    <span
      v-if="crossTouchpoints.dm_dedup_status === 'sent'"
      class="rounded bg-[var(--surface)] px-1.5 py-0.5 text-[10.5px] text-[var(--muted)]"
      title="该用户位于全局私信防重账本（曾通过批量/监控私信触达过）"
    >
      曾发过批量私信
    </span>
  </div>

  <!-- 客户最近跨渠道跟进轨迹速览条 -->
  <div
    v-if="isPrivateCustomer && activeLead && showRecentTimeline && (recentTimeline?.length || 0) > 0"
    class="space-y-1 border-b border-[var(--line-subtle)] bg-[var(--surface-alt)]/85 px-4 py-2 text-[11px]"
  >
    <div class="flex items-center justify-between gap-2 text-[10.5px] font-medium text-[var(--muted)]">
      <span>最近 {{ recentTimeline!.length }} 条全渠道触达与状态变更轨迹（共 {{ displayTimelineCount }} 条）</span>
      <button
        type="button"
        class="cursor-pointer hover:text-[var(--ink)]"
        @click="showRecentTimeline = false"
      >
        收起
      </button>
    </div>
    <div class="divide-y divide-[var(--line-subtle)]/60">
      <div
        v-for="ev in recentTimeline"
        :key="ev.id"
        class="flex flex-wrap items-baseline justify-between gap-2 py-1"
      >
        <div class="min-w-0 flex-1">
          <span
            class="mr-1.5 inline-block rounded px-1.5 py-0 text-[9.5px] font-semibold"
            :class="timelineEventMeta(ev.event_type).badgeClass"
          >
            {{ timelineEventMeta(ev.event_type).label }}
          </span>
          <span class="font-semibold text-[var(--ink)]">{{ ev.title }}</span>
          <span v-if="ev.detail" class="ml-1.5 text-[var(--ink-secondary)]">· {{ ev.detail }}</span>
        </div>
        <span class="shrink-0 tabular-nums text-[10px] text-[var(--muted)]">
          {{ ev.actor ? `@${ev.actor} · ` : '' }}{{ ev.created_at.slice(5, 16) }}
        </span>
      </div>
    </div>
  </div>

  <!-- 行内编辑已建档客户的 CRM 标签与档案备注 -->
  <div
    v-if="isPrivateCustomer && activeLead && editingLeadProfile"
    class="flex flex-wrap items-center gap-2 border-b border-[var(--line-subtle)] bg-[var(--surface-alt)] px-4 py-2 text-xs"
  >
    <input
      v-model="leadTagDraft"
      maxlength="40"
      class="input !h-7 !w-36 !bg-[var(--surface)] !py-0 !text-xs"
      placeholder="CRM 标签（留空清空）"
      @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); saveLeadProfileInline() } }"
      @keydown.escape.stop="(e) => { if (!e.isComposing && !quickSavingLead) editingLeadProfile = false }"
    />
    <input
      v-model="leadNoteDraft"
      maxlength="400"
      class="input !h-7 min-w-[200px] flex-1 !bg-[var(--surface)] !py-0 !text-xs"
      placeholder="CRM 客户档案备注（留空清空，回车保存）…"
      @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); saveLeadProfileInline() } }"
      @keydown.escape.stop="(e) => { if (!e.isComposing && !quickSavingLead) editingLeadProfile = false }"
    />
    <button
      type="button"
      class="btn btn-primary btn-xs shrink-0"
      :disabled="quickSavingLead"
      @click="saveLeadProfileInline"
    >
      {{ quickSavingLead ? '保存中…' : '保存档案' }}
    </button>
    <button
      type="button"
      class="btn btn-ghost btn-xs shrink-0"
      :disabled="quickSavingLead"
      @click="editingLeadProfile = false"
    >
      取消
    </button>
  </div>

  <!-- AI 对话摘要与客户意向评级卡片 -->
  <div
    v-if="aiSummary"
    class="space-y-1.5 border-b border-violet-300/60 bg-violet-50/75 px-4 py-2.5 text-xs dark:border-violet-500/30 dark:bg-violet-500/10"
  >
    <div class="flex flex-wrap items-center justify-between gap-2">
      <div class="flex flex-wrap items-center gap-1.5">
        <Sparkles class="h-3.5 w-3.5 text-violet-600 dark:text-violet-300" />
        <span class="font-semibold text-violet-900 dark:text-violet-100">AI 对话洞察</span>
        <span class="badge" :class="intentBadgeClass(aiSummary.intent_level)">
          {{ intentLabel(aiSummary.intent_level) }}
        </span>
        <span
          v-for="tg in aiSummary.suggested_tags"
          :key="tg"
          class="badge badge-blue !py-0 !text-[10.5px]"
        >
          #{{ tg }}
        </span>
      </div>
      <div class="flex items-center gap-1.5">
        <button
          v-if="isPrivateCustomer"
          type="button"
          class="btn btn-primary btn-xs"
          :disabled="savingSummaryToCrm"
          @click="applyAiSummaryToCrm"
        >
          <Database class="h-3 w-3" />
          {{ savingSummaryToCrm ? '写入中…' : '一键写入 CRM' }}
        </button>
        <button
          type="button"
          class="btn btn-ghost btn-xs !px-1.5"
          title="收起 AI 摘要"
          @click="emit('dismiss-ai-summary')"
        >
          <X class="h-3.5 w-3.5" />
        </button>
      </div>
    </div>
    <p class="leading-relaxed text-[var(--ink)]">{{ aiSummary.summary }}</p>
    <p v-if="aiSummary.next_action" class="text-[11.5px] font-medium text-violet-800 dark:text-violet-200">
      建议下一步：{{ aiSummary.next_action }}
    </p>
  </div>

  <!-- 客服协同备注、定时回访提醒 & 快捷 CRM 建档栏 -->
  <div
    v-if="showCrmBar"
    class="space-y-2 border-b border-[var(--line-subtle)] bg-[var(--surface-alt)] px-4 py-2 text-xs"
  >
    <div class="flex flex-wrap items-center justify-between gap-2">
      <div class="flex min-w-[220px] flex-1 items-center gap-1.5">
        <input
          v-model="crmNoteDraft"
          maxlength="480"
          class="input flex-1 !bg-[var(--surface)] !py-1 !text-xs"
          placeholder="输入客户跟进备注（所有客服可见）…"
          @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); saveDialogCrmNote() } }"
        />
        <button class="btn btn-primary btn-xs shrink-0" :disabled="isNoteSaving" @click="saveDialogCrmNote">
          存备注
        </button>
        <button
          v-if="dialogNote"
          class="btn btn-ghost btn-xs shrink-0 text-rose-600 dark:text-rose-400"
          :disabled="isNoteSaving"
          title="删除该会话的协同备注与跟进认领记录"
          @click="clearDialogCrmNote"
        >
          清空备注
        </button>
      </div>
      <div v-if="isPrivateCustomer" class="flex flex-wrap items-center gap-1.5">
        <button class="btn btn-xs" :disabled="quickSavingLead" @click="quickSaveCustomerToPool('replied')">
          <Database class="h-3 w-3" />
          入线索池
        </button>
        <button
          class="btn btn-xs !bg-[#dcf2e7] !text-[#0a6b48] dark:!bg-emerald-500/20 dark:!text-emerald-200"
          :disabled="quickSavingLead"
          @click="quickSaveCustomerToPool('converted')"
        >
          <CheckCircle2 class="h-3 w-3" />
          标已转化
        </button>
        <button
          v-if="blacklisted && canUnblacklist"
          class="btn btn-xs !border-emerald-400/50 !text-emerald-700 dark:!text-emerald-300"
          :disabled="blacklisting"
          @click="quickUnblacklistCustomer"
        >
          <ShieldCheck class="h-3 w-3" />
          {{ blacklisting ? '处理中…' : '移出黑名单' }}
        </button>
        <button v-else-if="!blacklisted" class="btn btn-danger btn-xs" :disabled="blacklisting" @click="quickBlacklistCustomer">
          <Ban class="h-3 w-3" />
          {{ blacklisting ? '拉黑中…' : '拉黑防重' }}
        </button>
      </div>
    </div>
    <div class="flex flex-wrap items-center gap-1.5 border-t border-[var(--line-subtle)]/70 pt-1.5">
      <span class="inline-flex items-center gap-1 text-[11px] font-medium text-[var(--muted)]">
        <Clock class="h-3 w-3" />
        回访提醒
      </span>
      <button type="button" class="btn btn-xs" :disabled="isNoteSaving" @click="applyQuickFollowUp('2h')">
        +2 小时
      </button>
      <button type="button" class="btn btn-xs" :disabled="isNoteSaving" @click="applyQuickFollowUp('tomorrow10')">
        明早 10:00
      </button>
      <button type="button" class="btn btn-xs" :disabled="isNoteSaving" @click="applyQuickFollowUp('24h')">
        24 小时后
      </button>
      <input
        v-model="crmFollowUpDraft"
        type="datetime-local"
        class="input !w-auto !bg-[var(--surface)] !py-0.5 !text-[11.5px]"
      />
      <button
        type="button"
        class="btn btn-xs"
        :disabled="isNoteSaving || !crmFollowUpDraft"
        @click="saveDialogFollowUp(crmFollowUpDraft)"
      >
        设提醒
      </button>
      <button
        v-if="dialogNote?.follow_up_at"
        type="button"
        class="btn btn-ghost btn-xs text-rose-600 dark:text-rose-400"
        :disabled="isNoteSaving"
        @click="applyQuickFollowUp('clear')"
      >
        清除提醒
      </button>
    </div>
  </div>
</template>
