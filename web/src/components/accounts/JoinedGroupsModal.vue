<script setup lang="ts">
/**
 * 单账号已加入群组 / 频道查看与一键静音归档弹窗。
 *
 * - 支持实时刷新缓存、按群名/ID/链接搜索、一键复制公开链接；
 * - 静音归档严格对齐 RBAC：所有操作角色均可执行「仅本次执行」，仅超级管理员可执行「保存为全局默认并执行」。
 */
import { computed, onBeforeUnmount, ref, watch } from 'vue'
import { Copy, Download, Search, X } from 'lucide-vue-next'
import { accountLabel, api, type AccountRecord, type JoinedGroupInfo } from '../../api/client'
import { store, toast } from '../../stores/app'
import { useEscapeKey } from '../../composables/useEscapeKey'

const props = defineProps<{
  account: AccountRecord | null
}>()

const emit = defineEmits<{ (e: 'close'): void }>()
useEscapeKey(
  () => Boolean(props.account),
  () => {
    if (showExclEditor.value) {
      if (!runningArchive.value) showExclEditor.value = false
      return
    }
    if (!runningArchive.value) emit('close')
  },
)

const joinedMeta = ref<{
  fetched_at: string
  complete: boolean
  note: string
  groups: JoinedGroupInfo[]
  write_blocks?: Record<string, string>
} | null>(null)
const cacheLoading = ref(false)
const joinedLoading = ref(false)
const clearingBlockGid = ref<number | null>(null)
const joinedSearch = ref('')
const onlyPostable = ref(false)
const hideArchived = ref(false)
const onlyForum = ref(false)
const onlyWriteBlocked = ref(false)
const showExclEditor = ref(false)
const exclText = ref('')
const runningArchive = ref(false)
let loadSeq = 0
let isUnmounted = false

const isAdmin = computed(() => store.role === 'admin')

watch(
  () => props.account?.id ?? null,
  async (accId) => {
    const seq = ++loadSeq
    joinedMeta.value = null
    joinedSearch.value = ''
    onlyPostable.value = false
    hideArchived.value = false
    onlyForum.value = false
    onlyWriteBlocked.value = false
    clearingBlockGid.value = null
    showExclEditor.value = false
    joinedLoading.value = false
    runningArchive.value = false
    exclText.value = (store.settings?.archive_exclusions || []).join('\n')
    if (!accId) {
      cacheLoading.value = false
      return
    }
    const targetId = accId
    cacheLoading.value = true
    try {
      const res = await api.getJoinedGroups(targetId)
      if (isUnmounted || seq !== loadSeq || props.account?.id !== targetId) return
      joinedMeta.value = res
    } catch (e: any) {
      if (!isUnmounted && seq === loadSeq && props.account?.id === targetId) {
        toast(e?.message || '加载已加群缓存失败', 'error')
      }
    } finally {
      if (!isUnmounted && seq === loadSeq) cacheLoading.value = false
    }
  },
  { immediate: true },
)

onBeforeUnmount(() => {
  isUnmounted = true
  loadSeq += 1
})

async function refreshJoined() {
  const targetId = props.account?.id
  if (!targetId || joinedLoading.value) return
  const seq = ++loadSeq
  joinedLoading.value = true
  try {
    const res = await api.refreshJoinedGroups(targetId)
    if (isUnmounted || seq !== loadSeq || props.account?.id !== targetId) return
    joinedMeta.value = res
    toast(`已刷新，共 ${res.groups.length} 个群组/频道`, 'success')
  } catch (e: any) {
    if (!isUnmounted && seq === loadSeq && props.account?.id === targetId) {
      toast(e?.message || '刷新已加群失败', 'error')
    }
  } finally {
    if (!isUnmounted && seq === loadSeq) {
      joinedLoading.value = false
    }
  }
}

function writeBlockReasonFor(gid: number): string {
  return joinedMeta.value?.write_blocks?.[String(gid)] || ''
}

const writeBlockedCount = computed(() => {
  const list = joinedMeta.value?.groups || []
  return list.filter((g) => Boolean(writeBlockReasonFor(g.id))).length
})

async function unblockGroupForAccount(g: JoinedGroupInfo) {
  const accId = props.account?.id
  if (!accId || clearingBlockGid.value !== null) return
  clearingBlockGid.value = g.id
  try {
    await api.clearGroupWriteBlocks(g.id, accId)
    if (isUnmounted || props.account?.id !== accId) return
    if (joinedMeta.value?.write_blocks) {
      const next = { ...joinedMeta.value.write_blocks }
      delete next[String(g.id)]
      joinedMeta.value = { ...joinedMeta.value, write_blocks: next }
    }
    toast(`已解除「${g.title}」的近 7 日禁言跳过标记`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '解除禁言跳过标记失败', 'error')
  } finally {
    if (!isUnmounted) clearingBlockGid.value = null
  }
}

const filteredJoined = computed(() => {
  const list = joinedMeta.value?.groups || []
  const q = joinedSearch.value.trim().toLowerCase()
  return list.filter((g) => {
    const wb = Boolean(writeBlockReasonFor(g.id))
    if (onlyPostable.value && (!g.can_post || wb)) return false
    if (hideArchived.value && g.archived) return false
    if (onlyForum.value && !g.is_forum) return false
    if (onlyWriteBlocked.value && !wb) return false
    if (!q) return true
    return (
      g.title.toLowerCase().includes(q) ||
      String(g.id).includes(q) ||
      g.link.toLowerCase().includes(q)
    )
  })
})

const hasJoinedFilter = computed(
  () =>
    Boolean(joinedSearch.value.trim()) ||
    onlyPostable.value ||
    hideArchived.value ||
    onlyForum.value ||
    onlyWriteBlocked.value,
)

function resetJoinedFilters() {
  joinedSearch.value = ''
  onlyPostable.value = false
  hideArchived.value = false
  onlyForum.value = false
  onlyWriteBlocked.value = false
}

function exportJoinedGroupsCsv() {
  const rows = filteredJoined.value
  if (rows.length === 0) return toast('当前筛选下没有可导出的群组/频道', 'info')
  const esc = (raw: unknown) => {
    let s = String(raw ?? '')
    const ts = s.trimStart()
    if (ts && ['=', '+', '-', '@', '\t', '\r'].includes(ts[0])) s = `'${s}`
    return `"${s.replace(/"/g, '""')}"`
  }
  const lines = [
    ['group_id', 'title', 'type', 'role', 'is_forum', 'can_post', 'write_blocked_reason', 'archived', 'members', 'username', 'link'].join(','),
    ...rows.map((g) =>
      [
        g.id,
        g.title,
        g.group_type,
        g.role,
        g.is_forum ? 'yes' : 'no',
        g.can_post ? 'yes' : 'no',
        writeBlockReasonFor(g.id),
        g.archived ? 'yes' : 'no',
        g.participants_count ?? '',
        g.username ? `@${g.username}` : '',
        g.link || '',
      ]
        .map(esc)
        .join(','),
    ),
  ]
  const blob = new Blob(['\uFEFF' + lines.join('\r\n')], { type: 'text/csv;charset=utf-8' })
  const url = URL.createObjectURL(blob)
  const a = document.createElement('a')
  a.href = url
  a.download = `tg-joined-groups-${props.account?.phone || 'account'}-${rows.length}.csv`
  document.body.appendChild(a)
  a.click()
  document.body.removeChild(a)
  setTimeout(() => URL.revokeObjectURL(url), 1000)
  toast(`已导出 ${rows.length} 个已加群/频道 CSV`, 'success')
}

async function copyGroupValue(value: string, label: string) {
  if (!value) return
  try {
    await navigator.clipboard.writeText(value)
    toast(`已复制${label}：${value}`, 'success')
  } catch {
    toast('复制失败，请手动选中复制', 'error')
  }
}

const publicLinks = computed(() =>
  Array.from(
    new Set(
      filteredJoined.value
        .map((g) => g.link.trim())
        .filter((l) => l.length > 0),
    ),
  ),
)

async function copyPublicLinks() {
  if (publicLinks.value.length === 0) return toast('当前筛选范围内没有公开群链接可复制', 'info')
  try {
    await navigator.clipboard.writeText(publicLinks.value.join('\n'))
    toast(`已复制 ${publicLinks.value.length} 条公开群/频道链接`, 'success')
  } catch {
    toast('复制失败，请检查浏览器剪贴板权限', 'error')
  }
}

async function runMuteArchive(saveExcl: boolean) {
  const targetId = props.account?.id
  if (!targetId || runningArchive.value) return
  const exclusions = exclText.value
    .split('\n')
    .map((s) => s.trim())
    .filter(Boolean)
  runningArchive.value = true
  try {
    const task = await api.startMuteArchive(targetId, exclusions, saveExcl)
    if (isUnmounted) return
    if (saveExcl && store.settings) {
      store.settings.archive_exclusions = exclusions
    }
    toast('已创建静音并归档任务', 'success')
    if (props.account?.id === targetId) {
      showExclEditor.value = false
      emit('close')
    }
    store.detailTaskId = task.id
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '启动静音归档失败', 'error')
  } finally {
    if (!isUnmounted && (!props.account || props.account.id === targetId)) {
      runningArchive.value = false
    }
  }
}
</script>

<template>
  <div
    v-if="account"
    class="modal-backdrop"
    role="dialog"
    aria-modal="true"
    @click.self="!runningArchive && emit('close')"
  >
    <div class="modal-panel flex max-h-[88dvh] w-full max-w-5xl flex-col overflow-hidden">
      <div class="flex flex-wrap items-center justify-between gap-3 border-b border-[var(--line-subtle)] px-6 py-4">
        <div>
          <h3 class="text-[15px] font-semibold text-[var(--ink)]">
            已加入群组 / 频道 · {{ accountLabel(account) }}
          </h3>
          <p class="mt-0.5 text-xs text-[var(--muted)]">
            {{ joinedMeta?.note || '尚未读取' }}
            <span v-if="joinedMeta?.fetched_at" class="tabular-nums"> · 更新于 {{ joinedMeta.fetched_at }}</span>
          </p>
        </div>
        <div class="flex flex-wrap gap-2">
          <button class="btn btn-primary btn-sm" :disabled="joinedLoading || runningArchive" @click="refreshJoined">
            {{ joinedLoading ? '读取中…' : '刷新群组 / 频道' }}
          </button>
          <button class="btn btn-sm" :disabled="runningArchive" @click="showExclEditor = !showExclEditor">全部静音并归档</button>
          <button class="btn btn-ghost btn-sm" :disabled="runningArchive" @click="emit('close')">关闭</button>
        </div>
      </div>

      <div v-if="showExclEditor" class="border-b border-[var(--line-subtle)] bg-[var(--accent-soft)] px-6 py-3.5">
        <div class="text-xs font-semibold text-[var(--ink)]">
          全部静音并归档 · 不归档排除链接（仍会静音，不移动归档位置；每行一个，不支持文件夹链接）
        </div>
        <textarea
          v-model="exclText"
          rows="3"
          class="textarea mono mt-2 text-xs"
          placeholder="@群组用户名 或 https://t.me/用户名 或私有邀请链接"
        ></textarea>
        <div class="mt-2.5 flex flex-wrap justify-end gap-2">
          <button class="btn btn-xs" :disabled="runningArchive" @click="showExclEditor = false">收起</button>
          <button
            class="btn btn-xs"
            :class="{ 'btn-primary': !isAdmin }"
            :disabled="runningArchive"
            title="使用上方排除列表立即对当前账号执行静音归档，不修改全局默认设置"
            @click="runMuteArchive(false)"
          >
            {{ runningArchive ? '启动中…' : '仅本次执行' }}
          </button>
          <button
            v-if="isAdmin"
            class="btn btn-primary btn-xs"
            :disabled="runningArchive"
            title="保存为全局默认排除列表并立即执行（仅超级管理员）"
            @click="runMuteArchive(true)"
          >
            {{ runningArchive ? '启动中…' : '保存为全局默认并执行' }}
          </button>
        </div>
      </div>

      <div class="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--line-subtle)] px-6 py-2.5">
        <div class="flex flex-wrap items-center gap-3">
          <div class="relative">
            <Search class="pointer-events-none absolute left-3 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
            <input v-model="joinedSearch" class="input !w-64 !pl-8 !pr-7" placeholder="搜索群名 / 群 ID / 公开链接…" />
            <button
              v-if="joinedSearch"
              type="button"
              class="absolute right-2 top-1/2 -translate-y-1/2 rounded p-0.5 text-[var(--muted)] hover:text-[var(--ink)]"
              title="清除搜索词"
              @click="joinedSearch = ''"
            >
              <X class="h-3.5 w-3.5" />
            </button>
          </div>
          <label class="flex cursor-pointer items-center gap-1.5 text-xs text-[var(--ink-secondary)]">
            <input type="checkbox" v-model="onlyPostable" />
            <span>仅可发言</span>
          </label>
          <label class="flex cursor-pointer items-center gap-1.5 text-xs text-[var(--ink-secondary)]">
            <input type="checkbox" v-model="hideArchived" />
            <span>排除已归档</span>
          </label>
          <label class="flex cursor-pointer items-center gap-1.5 text-xs text-[var(--ink-secondary)]">
            <input type="checkbox" v-model="onlyForum" />
            <span>仅话题群</span>
          </label>
          <label
            v-if="writeBlockedCount > 0"
            class="flex cursor-pointer items-center gap-1.5 text-xs font-medium text-rose-600 dark:text-rose-400"
          >
            <input type="checkbox" v-model="onlyWriteBlocked" />
            <span>近7日禁言 ({{ writeBlockedCount }})</span>
          </label>
          <button v-if="hasJoinedFilter" type="button" class="btn btn-ghost btn-xs" @click="resetJoinedFilters">
            重置
          </button>
        </div>
        <div class="flex items-center gap-2">
          <button
            v-if="filteredJoined.length > 0"
            type="button"
            class="btn btn-xs"
            title="导出当前筛选范围内的已加群/频道 CSV"
            @click="exportJoinedGroupsCsv"
          >
            <Download class="h-3 w-3" />
            导出 CSV
          </button>
          <button
            v-if="publicLinks.length > 0"
            type="button"
            class="btn btn-xs"
            title="复制当前筛选范围内的全部公开群/频道链接"
            @click="copyPublicLinks"
          >
            <Copy class="h-3 w-3" />
            复制公开链接 ({{ publicLinks.length }})
          </button>
          <span class="tabular-nums text-xs text-[var(--muted)]">共 {{ filteredJoined.length }} 个群组 / 频道</span>
        </div>
      </div>

      <div class="table-wrap flex-1 overflow-y-auto px-2 pb-2">
        <table class="data-table">
          <thead>
            <tr>
              <th>名称</th>
              <th>类型</th>
              <th>身份</th>
              <th>人数</th>
              <th>归档</th>
              <th>链接 / ID</th>
            </tr>
          </thead>
          <tbody>
            <tr v-if="cacheLoading && !joinedMeta">
              <td colspan="6" class="py-10 text-center text-xs text-[var(--muted)]">正在加载已缓存群组列表…</td>
            </tr>
            <tr v-else-if="filteredJoined.length === 0">
              <td colspan="6" class="py-10 text-center text-xs text-[var(--muted)]">暂无数据，请点击“刷新群组 / 频道”</td>
            </tr>
            <tr v-for="g in filteredJoined" :key="g.id">
              <td class="font-medium text-[var(--ink)]">
                <div class="flex flex-wrap items-center gap-1.5">
                  <span>{{ g.title }}</span>
                  <span v-if="g.is_forum" class="badge badge-blue">话题群</span>
                  <span v-if="!g.can_post" class="badge badge-amber">只读</span>
                  <span
                    v-if="writeBlockReasonFor(g.id)"
                    class="badge badge-red"
                    :title="`近7日禁言/拒发：${writeBlockReasonFor(g.id)}`"
                  >
                    近7日禁言
                  </span>
                  <button
                    v-if="writeBlockReasonFor(g.id) && store.role !== 'support'"
                    type="button"
                    class="btn btn-ghost btn-xs !px-1.5 !py-0 !text-[10.5px] text-rose-600 dark:text-rose-400"
                    :disabled="clearingBlockGid === g.id"
                    title="若已在该群解禁，点击手动清除近 7 日禁言跳过标记"
                    @click="unblockGroupForAccount(g)"
                  >
                    {{ clearingBlockGid === g.id ? '解除中…' : '解除跳过' }}
                  </button>
                </div>
              </td>
              <td><span class="badge" :class="g.is_broadcast ? 'badge-blue' : 'badge-gray'">{{ g.group_type }}</span></td>
              <td>{{ g.role }}</td>
              <td class="tabular-nums">{{ g.participants_count ?? '—' }}</td>
              <td>{{ g.archived ? '是' : '否' }}</td>
              <td class="text-xs text-[var(--muted)]">
                <button
                  v-if="g.link"
                  type="button"
                  class="block cursor-pointer text-left hover:text-[var(--accent)] hover:underline"
                  title="点击复制群组链接"
                  @click="copyGroupValue(g.link, '群组链接')"
                >
                  {{ g.link }}
                </button>
                <div v-else>私有（无公开链接）</div>
                <button
                  type="button"
                  class="mono cursor-pointer text-[11px] opacity-75 hover:text-[var(--accent)] hover:opacity-100"
                  title="点击复制群 ID"
                  @click="copyGroupValue(String(g.id), '群 ID')"
                >
                  {{ g.id }}
                </button>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
    </div>
  </div>
</template>
