<script setup lang="ts">
/**
 * 客服团队一键换班交接弹窗。
 *
 * 支持将指定坐席名下所有进行中会话一键转交给另一坐席、释放回未认领池，
 * 或一键批量标记为已解决；自动根据本地协同备注台账实时预览受影响会话数。
 */
import { computed, onBeforeUnmount, ref, watch } from 'vue'
import { ArrowRightLeft, CheckCircle2, X } from 'lucide-vue-next'
import { api, type DialogNoteRecord, type InboxAgentInfo } from '../../api/client'
import { store, toast } from '../../stores/app'
import { useEscapeKey } from '../../composables/useEscapeKey'
import AppSelect from '../AppSelect.vue'

const props = defineProps<{
  open: boolean
  dialogNotesMap?: Record<string, DialogNoteRecord>
}>()

const emit = defineEmits<{
  (e: 'close'): void
  (e: 'notes-updated', notes: DialogNoteRecord[]): void
}>()

const agents = ref<InboxAgentInfo[]>([])
const loadingAgents = ref(false)
const submitting = ref(false)
const mode = ref<'transfer' | 'resolve'>('transfer')
const fromAssignee = ref('')
const toAssignee = ref('')
const includeResolved = ref(false)
let loadAgentsSeq = 0
let isUnmounted = false
onBeforeUnmount(() => {
  isUnmounted = true
  loadAgentsSeq += 1
})

watch(fromAssignee, (nextFrom) => {
  const fromLower = nextFrom.trim().toLowerCase()
  if (fromLower && toAssignee.value.trim().toLowerCase() === fromLower) {
    toAssignee.value = ''
  }
})

useEscapeKey(
  () => props.open && !submitting.value,
  () => emit('close'),
)

const isSupportOnly = computed(() => store.role === 'support')

const effectiveIncludeResolved = computed(
  () => mode.value === 'transfer' && includeResolved.value,
)

const activeCountsByAgent = computed(() => {
  const map: Record<string, number> = {}
  for (const dn of Object.values(props.dialogNotesMap || {})) {
    const a = (dn.assignee || '').trim().toLowerCase()
    if (!a) continue
    if (!effectiveIncludeResolved.value && dn.status === 'resolved') continue
    map[a] = (map[a] || 0) + 1
  }
  return map
})

function countForAgent(username: string): number {
  const k = (username || '').trim().toLowerCase()
  return k ? activeCountsByAgent.value[k] || 0 : 0
}

const fromOptions = computed(() => {
  if (isSupportOnly.value) {
    const me = store.username || ''
    return [{ value: me, label: `@${me}（我 · ${countForAgent(me)} 条）` }]
  }
  const canonicalByLower = new Map<string, string>()
  for (const ag of agents.value) {
    const u = (ag.username || '').trim()
    if (u) canonicalByLower.set(u.toLowerCase(), u)
  }
  if (store.username) {
    const me = store.username.trim()
    if (me && !canonicalByLower.has(me.toLowerCase())) {
      canonicalByLower.set(me.toLowerCase(), me)
    }
  }
  for (const dn of Object.values(props.dialogNotesMap || {})) {
    const a = (dn.assignee || '').trim()
    if (!a) continue
    if (!effectiveIncludeResolved.value && dn.status === 'resolved') continue
    const lower = a.toLowerCase()
    if (!canonicalByLower.has(lower)) canonicalByLower.set(lower, a)
  }
  return Array.from(canonicalByLower.values())
    .sort((a, b) => countForAgent(b) - countForAgent(a) || a.localeCompare(b))
    .map((u) => {
      const cnt = countForAgent(u)
      const uLower = u.toLowerCase()
      const info = agents.value.find((x) => x.username.trim().toLowerCase() === uLower)
      const roleTag = info?.role_label || ''
      const scopeHint = info?.allowed_tags?.length ? ` · #${info.allowed_tags.join(' #')}` : ''
      return {
        value: u,
        label: `@${u}${roleTag ? ` · ${roleTag}` : ''}${scopeHint}（${cnt} 条）`,
      }
    })
})

const toOptions = computed(() => {
  const base = [{ value: '', label: '释放回未认领公共池（清除跟进人）' }]
  const list = agents.value
    .filter((ag) => ag.username.trim().toLowerCase() !== fromAssignee.value.trim().toLowerCase())
    .map((ag) => {
      const cnt = countForAgent(ag.username)
      const scopeHint = ag.allowed_tags?.length ? ` · #${ag.allowed_tags.join(' #')}` : ''
      return {
        value: ag.username,
        label: `@${ag.username} · ${ag.role_label}${scopeHint}（跟进 ${cnt} 条）`,
      }
    })
  return [...base, ...list]
})

const estimatedCount = computed(() => {
  const from = fromAssignee.value.trim()
  if (!from) return 0
  return countForAgent(from)
})

async function loadAgents(seq: number): Promise<boolean> {
  loadingAgents.value = true
  try {
    const res = await api.listInboxAgents()
    if (seq !== loadAgentsSeq || !props.open) return false
    agents.value = res.agents || []
    return true
  } catch {
    if (seq === loadAgentsSeq) agents.value = []
    return seq === loadAgentsSeq && props.open
  } finally {
    if (seq === loadAgentsSeq) loadingAgents.value = false
  }
}

watch(
  () => props.open,
  async (val) => {
    const seq = ++loadAgentsSeq
    if (!val) {
      loadingAgents.value = false
      return
    }
    mode.value = 'transfer'
    includeResolved.value = false
    toAssignee.value = ''
    const current = await loadAgents(seq)
    if (!current || seq !== loadAgentsSeq || !props.open) return
    if (isSupportOnly.value) {
      fromAssignee.value = store.username || ''
    } else if (
      !fromAssignee.value ||
      !fromOptions.value.some((o) => o.value.toLowerCase() === fromAssignee.value.toLowerCase())
    ) {
      const firstBusy = fromOptions.value.find((o) => countForAgent(o.value) > 0)
      const meLower = (store.username || '').trim().toLowerCase()
      const meOption = meLower
        ? fromOptions.value.find((o) => o.value.toLowerCase() === meLower)
        : undefined
      fromAssignee.value = firstBusy?.value || meOption?.value || store.username || fromOptions.value[0]?.value || ''
    }
  },
)

async function submitHandover() {
  if (submitting.value || loadingAgents.value) return
  if (!fromAssignee.value.trim()) return toast('请选择交出会话的源坐席', 'error')
  submitting.value = true
  try {
    const res = await api.handoverInbox({
      from_assignee: fromAssignee.value.trim(),
      mode: mode.value,
      to_assignee: mode.value === 'transfer' ? toAssignee.value.trim() : '',
      include_resolved: effectiveIncludeResolved.value,
    })
    if (isUnmounted) return
    if (res.updated_notes?.length) {
      emit('notes-updated', res.updated_notes)
    }
    if (res.count === 0) {
      toast(`@${res.from_assignee} 当前没有符合条件的待交接会话`, 'info')
    } else if (res.mode === 'resolve') {
      toast(`已将 @${res.from_assignee} 名下 ${res.count} 条会话批量标为已解决`, 'success')
    } else if (!res.to_assignee) {
      toast(`已将 @${res.from_assignee} 名下 ${res.count} 条会话释放回未认领池`, 'success')
    } else {
      const skippedText =
        res.skipped_out_of_scope && res.skipped_out_of_scope > 0
          ? `，已跳过 ${res.skipped_out_of_scope} 条跨组无权会话`
          : ''
      toast(`换班交接完成：@${res.from_assignee} → @${res.to_assignee}（共 ${res.count} 条会话${skippedText}）`, 'success')
    }
    emit('close')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '换班交接失败', 'error')
  } finally {
    if (!isUnmounted) submitting.value = false
  }
}
</script>

<template>
  <div v-if="open" class="modal-backdrop" role="dialog" aria-modal="true" @click.self="!submitting && emit('close')">
    <div class="modal-panel w-full max-w-md space-y-4 p-5">
      <div class="flex items-start justify-between gap-3">
        <div>
          <h3 class="flex items-center gap-2 text-[15px] font-semibold text-[var(--ink)]">
            <ArrowRightLeft class="h-4 w-4 text-[var(--accent)]" />
            <span>客服一键换班交接</span>
          </h3>
          <p class="mt-0.5 text-xs text-[var(--muted)]">
            两班倒交接或坐席请假时，批量转移其名下跟进中会话（或一键结单）。
          </p>
        </div>
        <button type="button" class="btn btn-ghost btn-xs !px-1.5" :disabled="submitting" @click="emit('close')">
          <X class="h-4 w-4" />
        </button>
      </div>

      <!-- 模式切换 -->
      <div class="grid grid-cols-2 gap-1 rounded-[6px] bg-[var(--surface-alt)] p-1 text-xs">
        <button
          type="button"
          class="flex cursor-pointer items-center justify-center gap-1.5 rounded-[4px] py-1.5 font-medium transition-colors disabled:opacity-50"
          :class="
            mode === 'transfer'
              ? 'bg-[var(--ink-field)] text-[var(--ink-field-text)]'
              : 'text-[var(--muted)] hover:text-[var(--ink)]'
          "
          :disabled="submitting"
          @click="mode = 'transfer'"
        >
          <ArrowRightLeft class="h-3.5 w-3.5" />
          转交坐席 / 释放
        </button>
        <button
          type="button"
          class="flex cursor-pointer items-center justify-center gap-1.5 rounded-[4px] py-1.5 font-medium transition-colors disabled:opacity-50"
          :class="
            mode === 'resolve'
              ? 'bg-[var(--ink-field)] text-[var(--ink-field-text)]'
              : 'text-[var(--muted)] hover:text-[var(--ink)]'
          "
          :disabled="submitting"
          @click="mode = 'resolve'"
        >
          <CheckCircle2 class="h-3.5 w-3.5" />
          批量标为已解决
        </button>
      </div>

      <div class="space-y-3 text-xs">
        <div>
          <label class="mb-1.5 block font-medium text-[var(--ink-secondary)]">交出会话的源坐席</label>
          <AppSelect
            v-model="fromAssignee"
            :options="fromOptions.length ? fromOptions : [{ value: '', label: loadingAgents ? '加载坐席中…' : '暂无坐席' }]"
            :disabled="isSupportOnly || loadingAgents || submitting"
          />
          <p v-if="isSupportOnly" class="mt-1 text-[11px] text-[var(--muted)]">
            客服角色仅可交接本人名下的跟进会话。
          </p>
        </div>

        <div v-if="mode === 'transfer'">
          <label class="mb-1.5 block font-medium text-[var(--ink-secondary)]">接收会话的目标坐席</label>
          <AppSelect
            v-model="toAssignee"
            :options="toOptions"
            :disabled="loadingAgents || submitting"
          />
        </div>

        <label v-if="mode === 'transfer'" class="flex cursor-pointer items-center gap-2 text-[var(--ink-secondary)]">
          <input v-model="includeResolved" type="checkbox" :disabled="submitting" />
          <span>同时移交已标记「已解决」的历史归档会话</span>
        </label>

        <div class="rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3 py-2.5 text-[11.5px] text-[var(--ink-secondary)]">
          预计将处理
          <strong class="mx-0.5 tabular-nums text-[var(--ink)]">{{ estimatedCount }}</strong>
          条会话记录（以服务端当前最新权限范围与协同台账为准）。
        </div>
      </div>

      <div class="flex justify-end gap-2 pt-1">
        <button type="button" class="btn" :disabled="submitting" @click="emit('close')">取消</button>
        <button
          type="button"
          class="btn btn-primary"
          :disabled="submitting || loadingAgents || !fromAssignee"
          @click="submitHandover"
        >
          {{
            submitting
              ? '处理中…'
              : mode === 'resolve'
                ? '确认批量标已解决'
                : toAssignee
                  ? `确认转交给 @${toAssignee}`
                  : '确认释放回未认领池'
          }}
        </button>
      </div>
    </div>
  </div>
</template>
