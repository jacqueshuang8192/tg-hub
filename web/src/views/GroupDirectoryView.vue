<script setup lang="ts">
/**
 * 群组资产库（Group Directory）：跨账号聚合全部已加群缓存与历史发送成功率，
 * 支持查看多号同群重合覆盖、自定义群业务标签/备注、以及防撞车一键带入批量群发或线索采集。
 */
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import {
  ArrowRightLeft,
  BookmarkPlus,
  ChevronDown,
  Copy,
  Crosshair,
  Download,
  FolderKanban,
  ImagePlus,
  LogOut,
  Pencil,
  Plus,
  RefreshCw,
  Repeat,
  Scissors,
  Search,
  Send,
  Shield,
  Tag,
  Trash2,
  UserCheck,
  UserPlus,
  Users,
  X,
} from 'lucide-vue-next'
import {
  accountLabel,
  api,
  isAccountUnavailable,
  type AdminLogEventItem,
  type BroadcastTarget,
  type ForumTopicInfo,
  type GroupCoverageAccount,
  type GroupDirectoryEntry,
  type GroupFullTelemetry,
  type GroupNativeStats,
  type JoinRequestItem,
  type RelayPreset,
  type SupergroupMemberRow,
} from '../api/client'
import AppSelect from '../components/AppSelect.vue'
import EntityAvatar from '../components/EntityAvatar.vue'
import { useEscapeKey } from '../composables/useEscapeKey'
import { askConfirm, refreshPresets, store, toast } from '../stores/app'

const emit = defineEmits<{ (e: 'navigate', tab: string): void }>()

const moreActionsOpen = ref(false)
const moreActionsRef = ref<HTMLElement | null>(null)

useEscapeKey(
  () =>
    Boolean(
      moreActionsOpen.value ||
        showShareFolderModal.value ||
        showCreateGroupModal.value ||
        showTagManageModal.value ||
        showSavePresetModal.value ||
        inspectEntry.value ||
        editingEntry.value,
    ),
  () => {
    if (moreActionsOpen.value) moreActionsOpen.value = false
    else if (showShareFolderModal.value && !shareFolderBusy.value) showShareFolderModal.value = false
    else if (showCreateGroupModal.value && !creatingGroup.value) showCreateGroupModal.value = false
    else if (showTagManageModal.value && !manageTagBusy.value) showTagManageModal.value = false
    else if (showSavePresetModal.value && !savingPreset.value) showSavePresetModal.value = false
    else if (inspectEntry.value && !isInspectMutating.value) inspectEntry.value = null
    else if (editingEntry.value && !savingMeta.value) editingEntry.value = null
  },
)

function onDocumentPointerDown(ev: MouseEvent) {
  if (!moreActionsOpen.value) return
  const el = moreActionsRef.value
  if (el && ev.target instanceof Node && !el.contains(ev.target)) {
    moreActionsOpen.value = false
  }
}

onBeforeUnmount(() => {
  isUnmounted = true
  document.removeEventListener('mousedown', onDocumentPointerDown)
  loadDirSeq += 1
  inspectTelemetrySeq += 1
  inspectStatsSeq += 1
  similarChannelsSeq += 1
  memberListSeq += 1
  inspectTopicsSeq += 1
  inviteGenSeq += 1
  inspectInvitesSeq += 1
  joinReqsSeq += 1
  adminLogSeq += 1
  if (accountsReloadTimer) {
    clearTimeout(accountsReloadTimer)
    accountsReloadTimer = null
  }
})

let isUnmounted = false
const loading = ref(false)
let loadDirSeq = 0
let accountsReloadTimer: ReturnType<typeof setTimeout> | null = null
const refreshingAll = ref(false)
const entries = ref<GroupDirectoryEntry[]>([])
const summary = ref({
  total_groups: 0,
  postable_groups: 0,
  overlapping_groups: 0,
  low_health_groups: 0,
  tagged_groups: 0,
})

/** 将 SSE 实时推送的 store.accounts 存活与状态叠加到缓存条目上，避免已删/新冻结账号滞留。 */
const liveEntries = computed<GroupDirectoryEntry[]>(() => {
  const accList = store.accounts
  if (accList.length === 0 && !store.authenticated) return entries.value
  const accMap = new Map(accList.map((a) => [a.id, a]))
  const out: GroupDirectoryEntry[] = []
  for (const e of entries.value) {
    const cov: GroupCoverageAccount[] = []
    for (const c of e.covered_accounts) {
      const live = accMap.get(c.account_id)
      if (!live) continue
      cov.push(live.status === c.status ? c : { ...c, status: live.status })
    }
    if (cov.length === 0) continue
    const canPostAny = cov.some((c) => c.can_post && !isAccountUnavailable(c.status))
    out.push({ ...e, covered_accounts: cov, can_post_any: canPostAny })
  }
  return out
})

const liveInspectEntry = computed<GroupDirectoryEntry | null>(() => {
  if (!inspectEntry.value) return null
  return liveEntries.value.find((e) => e.group_id === inspectEntry.value?.group_id) || null
})

/** 与下方 filtered 筛选口径严格一致的实时汇总 KPI，避免 SSE 掉号/删号后卡片数字与列表行矛盾。 */
const liveSummary = computed(() => {
  const list = liveEntries.value
  let postable = 0
  let overlapping = 0
  let lowHealth = 0
  let tagged = 0
  let writeBlocked = 0
  for (const e of list) {
    if (e.can_post_any) postable += 1
    if (e.covered_accounts.length >= 2) overlapping += 1
    if (e.sent_ok + e.sent_fail >= 2 && (e.success_rate_pct ?? 100) < 60) lowHealth += 1
    if ((e.tags || []).length > 0) tagged += 1
    if (e.covered_accounts.some((c) => Boolean(c.write_blocked_reason))) writeBlocked += 1
  }
  return {
    total_groups: list.length,
    postable_groups: postable,
    overlapping_groups: overlapping,
    low_health_groups: lowHealth,
    tagged_groups: tagged,
    write_blocked_groups: writeBlocked,
  }
})

const search = ref('')
const scopeFilter = ref<
  | 'all'
  | 'postable'
  | 'overlap'
  | 'bound'
  | 'groups'
  | 'channels'
  | 'forum'
  | 'low_health'
  | 'write_blocked'
  | 'tagged'
  | 'untagged'
>('all')
const relayPresetsLocal = ref<RelayPreset[]>([])

function extractTgUsernameLower(raw?: string): string {
  let s = (raw || '').trim()
  if (!s) return ''
  s = s.replace(/^https?:\/\/(?:www\.)?(?:t\.me|telegram\.me)\/(?:s\/)?/i, '')
  s = s.replace(/^(?:t\.me|telegram\.me)\/(?:s\/)?/i, '')
  const first = s.replace(/^@+/, '').split(/[/?#\s]/)[0]?.trim() || ''
  if (!first || first.startsWith('+')) return ''
  return first.toLowerCase()
}

/** 跨模块业务在用关系表：`account_id:group_id` -> 绑定的角色/搬运/定时群发名称列表（防精简或退群误伤）。 */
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
  const unameToEntry = new Map<string, GroupDirectoryEntry>()
  for (const e of liveEntries.value) {
    const u = (e.username || '').trim().replace(/^@+/, '').toLowerCase()
    if (u) unameToEntry.set(u, e)
  }
  for (const r of store.accountRoles) {
    if (!r.enabled) continue
    const targetGids = new Set<number>()
    for (const t of r.target_groups || []) {
      push(t.account_id, t.group_id, `角色「${r.name}」目标群`)
      if (t.group_id) targetGids.add(t.group_id)
    }
    const invEntry = unameToEntry.get(extractTgUsernameLower(r.invite_group_link))
    const colEntries = (r.collector_tg_channels || [])
      .map((ch) => unameToEntry.get(extractTgUsernameLower(ch)))
      .filter((x): x is GroupDirectoryEntry => Boolean(x))
    for (const aid of r.account_ids || []) {
      for (const gid of targetGids) {
        push(aid, gid, `角色「${r.name}」执行号`)
      }
      if (invEntry && invEntry.covered_accounts.some((c) => c.account_id === aid)) {
        push(aid, invEntry.group_id, `角色「${r.name}」拉群目标`)
      }
      for (const ce of colEntries) {
        if (ce.covered_accounts.some((c) => c.account_id === aid)) {
          push(aid, ce.group_id, `角色「${r.name}」采集源`)
        }
      }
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

const groupProtectedReasonsMap = computed(() => {
  const byGroup = new Map<number, string[]>()
  for (const [key, reasons] of protectedPairReasonsMap.value.entries()) {
    const sep = key.lastIndexOf(':')
    if (sep <= 0) continue
    const gid = Number(key.slice(sep + 1))
    if (!Number.isFinite(gid) || gid === 0) continue
    const cur = byGroup.get(gid) || []
    for (const r of reasons) {
      if (!cur.includes(r) && cur.length < 6) cur.push(r)
    }
    byGroup.set(gid, cur)
  }
  return byGroup
})
const sortBy = ref<'coverage' | 'members' | 'sent' | 'rate'>('coverage')
const tagFilter = ref('')
const page = ref(1)
const pageSize = ref(20)
const selectedIds = ref<Set<number>>(new Set())

// 批量打标与退群治理
const batchTagsText = ref('')
const batchTagMode = ref<'add' | 'set' | 'remove'>('add')
const batchBusy = ref(false)
const leavingBusy = ref(false)
// 多群一键批量安全加固状态
const batchSecOpen = ref(false)
const batchSecSetting = ref<
  | 'noforwards'
  | 'participants_hidden'
  | 'antispam'
  | 'hidden_prehistory'
  | 'join_to_send'
  | 'join_request'
  | 'signatures'
  | 'slowmode'
>('noforwards')
const batchSecEnabled = ref(true)
const batchSecSlowmodeSecs = ref(30)
const batchSecBusy = ref(false)
const batchSecReport = ref<{
  label: string
  total: number
  succeeded: number
  failed: number
  results: { group_id: number; title: string; ok: boolean; message: string }[]
} | null>(null)

// 单群标注编辑弹窗
const editingEntry = ref<GroupDirectoryEntry | null>(null)
const editTagsDraft = ref('')
const editNoteDraft = ref('')
const savingMeta = ref(false)

// 新建群组/话题群/频道弹窗
const showCreateGroupModal = ref(false)
const createGroupAccountId = ref('')
const createGroupKind = ref<'supergroup' | 'forum' | 'channel'>('supergroup')
const createGroupTitle = ref('')
const createGroupAbout = ref('')
const createGroupUsername = ref('')
const creatingGroup = ref(false)

const healthyCreateAccounts = computed(() =>
  store.accounts.filter((a) => !isAccountUnavailable(a.status)),
)

function openCreateGroupModal() {
  if (healthyCreateAccounts.value.length === 0) {
    return toast('当前没有可用的健康账号，请先导入或检测账号状态', 'error')
  }
  if (
    !createGroupAccountId.value ||
    !healthyCreateAccounts.value.some((a) => a.id === createGroupAccountId.value)
  ) {
    createGroupAccountId.value = healthyCreateAccounts.value[0].id
  }
  createGroupKind.value = 'supergroup'
  createGroupTitle.value = ''
  createGroupAbout.value = ''
  createGroupUsername.value = ''
  showCreateGroupModal.value = true
}

async function submitCreateGroup() {
  if (creatingGroup.value) return
  if (!createGroupAccountId.value) return toast('请选择创建者账号', 'error')
  const title = createGroupTitle.value.trim()
  if (!title) return toast('请填写群组或频道名称', 'error')
  if (title.length > 128) return toast('群组/频道名称不能超过 128 个 UTF-16 字符单位', 'error')
  const about = createGroupAbout.value.trim()
  if (about.length > 255) return toast('群组/频道简介不能超过 255 个 UTF-16 字符单位', 'error')
  creatingGroup.value = true
  try {
    const res = await api.createTelegramGroup(createGroupAccountId.value, {
      kind: createGroupKind.value,
      title,
      about,
      username: createGroupUsername.value.trim().replace(/^@+/, ''),
    })
    if (isUnmounted) return
    showCreateGroupModal.value = false
    if (res.username_warning) {
      toast(res.username_warning, 'info')
    } else {
      const unamePart = res.group.username ? ` (@${res.group.username})` : ''
      toast(`已成功创建「${res.group.title}」${unamePart} 并写入群组资产库`, 'success')
    }
    await loadDirectory(true)
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '创建群组/频道失败', 'error')
  } finally {
    creatingGroup.value = false
  }
}

// 话题群内直接新建/开关子话题 & 原生修改群名称/简介/慢速模式
const newTopicTitle = ref('')
const creatingTopic = ref(false)
const togglingTopicId = ref<number | null>(null)

const showEditInfoBox = ref(false)
const editInfoTitle = ref('')
const editInfoAbout = ref('')
const editInfoUsername = ref('')
const editInfoSlowmode = ref<number | ''>('')
let editInfoHydrated = false
const savingGroupInfo = ref(false)
const togglingSecurityKey = ref('')
const updatingGroupPhoto = ref(false)
const groupPhotoInput = ref<HTMLInputElement | null>(null)
const discussionGroupChoice = ref<string>('')
const savingDiscussionGroup = ref(false)

const discussionSupergroupOptions = computed(() => {
  const entry = liveInspectEntry.value
  const out: { value: string; label: string }[] = [{ value: '', label: '不关联 / 解除评论讨论群' }]
  if (!entry || !entry.is_broadcast) return out
  const acc = pickBestAdminCoverageAccount(entry)
  if (!acc) return out
  for (const e of liveEntries.value) {
    if (e.is_broadcast || e.group_id === entry.group_id) continue
    if (e.peer_kind !== 'channel' && e.group_id > -1000000000000) continue
    if (!e.covered_accounts.some((c) => c.account_id === acc.account_id)) continue
    out.push({
      value: String(e.group_id),
      label: `${e.title}${e.username ? ` (@${e.username})` : ''}`,
    })
  }
  return out
})

async function saveChannelDiscussion(forceUnbind = false) {
  const entry = liveInspectEntry.value
  if (!entry || !entry.is_broadcast || savingDiscussionGroup.value) return
  const acc = pickBestAdminCoverageAccount(entry)
  if (!acc) return toast('该频道暂无可用覆盖账号', 'error')
  const chosenId = forceUnbind ? '' : discussionGroupChoice.value
  const targetEntry = chosenId ? liveEntries.value.find((e) => String(e.group_id) === chosenId) : undefined
  const targetCov = targetEntry?.covered_accounts.find((c) => c.account_id === acc.account_id)
  savingDiscussionGroup.value = true
  try {
    const res = await api.setChannelDiscussionGroup(acc.account_id, entry.group_id, {
      access_hash: acc.access_hash,
      discussion_group_id: targetEntry ? targetEntry.group_id : null,
      discussion_access_hash: targetCov?.access_hash ?? null,
    })
    if (isUnmounted) return
    toast(res.message || '频道讨论群已更新', 'success')
    if (liveInspectEntry.value?.group_id === entry.group_id) {
      await loadInspectFullInfo(true)
    }
  } catch (e: any) {
    if (!isUnmounted) {
      toast(e?.message || '设置频道评论讨论群失败（需该账号为频道与目标超级群的群主/管理员）', 'error')
    }
  } finally {
    savingDiscussionGroup.value = false
  }
}

async function flipGroupSecurityToggle(
  setting:
    | 'noforwards'
    | 'participants_hidden'
    | 'antispam'
    | 'hidden_prehistory'
    | 'forum'
    | 'signatures'
    | 'join_to_send'
    | 'join_request',
) {
  const entry = liveInspectEntry.value
  const tel = inspectTelemetry.value
  if (!entry || !tel || togglingSecurityKey.value) return
  const acc = pickBestAdminCoverageAccount(entry)
  if (!acc) return toast('该群暂无可用覆盖账号', 'error')
  const nextVal = !Boolean(tel[setting])
  togglingSecurityKey.value = setting
  try {
    const res = await api.toggleGroupSecurity(acc.account_id, entry.group_id, {
      access_hash: acc.access_hash,
      setting,
      enabled: nextVal,
    })
    if (isUnmounted) return
    if (inspectTelemetry.value && liveInspectEntry.value?.group_id === entry.group_id) {
      inspectTelemetry.value[setting] = nextVal
    }
    toast(`已同步 Telegram：${res.label}`, 'success')
  } catch (e: any) {
    if (!isUnmounted) {
      toast(e?.message || '修改群组保护开关失败（需群主或管理权限，部分开关需群成员达标）', 'error')
    }
  } finally {
    if (togglingSecurityKey.value === setting) togglingSecurityKey.value = ''
  }
}

async function handleUploadGroupPhoto(ev: Event) {
  const input = ev.target as HTMLInputElement
  const file = input.files?.[0]
  input.value = ''
  const entry = liveInspectEntry.value
  if (!file || !entry || updatingGroupPhoto.value) return
  if (file.size > 20 * 1024 * 1024) {
    return toast('群头像图片大小不能超过 20 MB', 'error')
  }
  const acc = pickBestAdminCoverageAccount(entry)
  if (!acc) return toast('该群暂无可用覆盖账号', 'error')
  updatingGroupPhoto.value = true
  try {
    const res = await api.updateGroupPhoto(acc.account_id, entry.group_id, file, {
      access_hash: acc.access_hash,
    })
    if (!isUnmounted) toast(`已成功${res.label}（已自动居中裁切为正方形）`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '更新群头像失败（需群主或管理权限）', 'error')
  } finally {
    if (!isUnmounted) updatingGroupPhoto.value = false
  }
}

async function clearTelegramGroupPhoto() {
  const entry = liveInspectEntry.value
  if (!entry || updatingGroupPhoto.value) return
  const acc = pickBestAdminCoverageAccount(entry)
  if (!acc) return toast('该群暂无可用覆盖账号', 'error')
  updatingGroupPhoto.value = true
  try {
    const ok = await askConfirm({
      title: '清除群组/频道头像',
      message: `确定移除「${entry.title}」当前的 Telegram 头像照片？`,
      confirmText: '确认清除',
      danger: true,
    })
    if (!ok || isUnmounted) return
    const res = await api.updateGroupPhoto(acc.account_id, entry.group_id, null, {
      access_hash: acc.access_hash,
      remove: true,
    })
    if (!isUnmounted) toast(`已${res.label}`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '清除群头像失败（需群主或管理权限）', 'error')
  } finally {
    if (!isUnmounted) updatingGroupPhoto.value = false
  }
}

async function toggleForumTopicClosed(tp: ForumTopicInfo) {
  const entry = liveInspectEntry.value
  if (!entry || togglingTopicId.value !== null) return
  const acc = pickBestAdminCoverageAccount(entry)
  if (!acc) return toast('该群暂无可用覆盖账号', 'error')
  const nextClosed = !tp.closed
  togglingTopicId.value = tp.id
  try {
    await api.editForumTopic(acc.account_id, entry.group_id, tp.id, {
      access_hash: acc.access_hash,
      closed: nextClosed,
    })
    if (isUnmounted) return
    tp.closed = nextClosed
    toast(nextClosed ? `已关闭子话题「${tp.title}」` : `已重新开放子话题「${tp.title}」`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '切换子话题状态失败（需群主或管理权限）', 'error')
  } finally {
    if (togglingTopicId.value === tp.id) togglingTopicId.value = null
  }
}

async function submitEditTelegramGroupInfo() {
  const entry = liveInspectEntry.value
  if (!entry || savingGroupInfo.value) return
  const acc = pickBestAdminCoverageAccount(entry)
  if (!acc) return toast('该群暂无可用覆盖账号', 'error')
  const payload: {
    access_hash?: string | null
    title?: string
    about?: string
    slowmode_seconds?: number
    username?: string
  } = { access_hash: acc.access_hash }
  const cleanTitle = editInfoTitle.value.trim()
  if (cleanTitle.length > 128) return toast('群名称不能超过 128 个 UTF-16 字符单位', 'error')
  if (cleanTitle && cleanTitle !== entry.title) payload.title = cleanTitle
  const nextAbout = editInfoAbout.value.trim()
  if (nextAbout.length > 255) return toast('群简介不能超过 255 个 UTF-16 字符单位', 'error')
  const prevAbout = (inspectTelemetry.value?.about || '').trim()
  if (nextAbout !== prevAbout) {
    payload.about = nextAbout
  }
  const cleanUname = editInfoUsername.value.trim().replace(/^@+/, '')
  if (cleanUname !== (entry.username || '')) {
    payload.username = cleanUname
  }
  if (editInfoSlowmode.value !== '') payload.slowmode_seconds = Number(editInfoSlowmode.value)
  if (
    payload.title === undefined &&
    payload.about === undefined &&
    payload.username === undefined &&
    payload.slowmode_seconds === undefined
  ) {
    return toast('请修改群名称、简介、公开用户名或慢速模式后再保存', 'info')
  }
  savingGroupInfo.value = true
  try {
    const res = await api.editTelegramGroupInfo(acc.account_id, entry.group_id, payload)
    if (isUnmounted) return
    toast(`已同步更新 Telegram 群资料：${(res.updated || []).join('、')}`, 'success')
    if (payload.title !== undefined || payload.username !== undefined) {
      await loadDirectory(true)
      if (payload.title !== undefined) {
        void refreshPresets()
      }
    }
    if (!isUnmounted && liveInspectEntry.value?.group_id === entry.group_id) {
      editInfoHydrated = false
      editInfoSlowmode.value = ''
      void loadInspectFullInfo(true)
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '修改 Telegram 群资料失败（需群主或管理权限）', 'error')
  } finally {
    savingGroupInfo.value = false
  }
}

async function submitCreateForumTopic() {
  const entry = liveInspectEntry.value
  if (!entry || creatingTopic.value) return
  const title = newTopicTitle.value.trim()
  if (!title) return toast('请输入新子话题名称', 'error')
  if (title.length > 128) return toast('子话题名称不能超过 128 个 UTF-16 字符单位', 'error')
  const acc = pickBestAdminCoverageAccount(entry)
  if (!acc) return toast('该群暂无可用账号', 'error')
  creatingTopic.value = true
  try {
    const res = await api.createForumTopic(acc.account_id, entry.group_id, {
      access_hash: acc.access_hash,
      title,
    })
    if (isUnmounted) return
    if (liveInspectEntry.value?.group_id === entry.group_id) {
      newTopicTitle.value = ''
      inspectTopicsLoaded.value = true
      inspectTopicsIsForum.value = true
      if (res.topic.id > 0) {
        inspectTopics.value = [res.topic, ...inspectTopics.value.filter((t) => t.id !== res.topic.id)]
      } else {
        await loadInspectForumTopics()
      }
    }
    toast(`已新建子话题「${res.topic.title}」${res.topic.id > 0 ? ` (#${res.topic.id})` : ''}`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '新建子话题失败（需群主或话题管理权限）', 'error')
  } finally {
    creatingTopic.value = false
  }
}

// 覆盖账号展开弹窗 & 话题群子话题探索 & 私有邀请链接生成 & 实时群组深度遥测
const inspectEntry = ref<GroupDirectoryEntry | null>(null)
const inspectTab = ref<'overview' | 'governance' | 'invites' | 'analytics' | 'topics_log'>('overview')
const inspectTelemetry = ref<GroupFullTelemetry | null>(null)
const inspectTelemetryLoading = ref(false)
const inspectTelemetryError = ref('')
let inspectTelemetrySeq = 0

// Telegram 官方频道 / 超级群周期数据分析 (stats.getBroadcastStats / stats.getMegagroupStats)
const inspectStats = ref<GroupNativeStats | null>(null)
const inspectStatsLoading = ref(false)
const inspectStatsError = ref('')
let inspectStatsSeq = 0

// Telegram 官方相似频道推荐裂变 (channels.getChannelRecommendations)
const similarChannels = ref<
  {
    id: number
    title: string
    username: string
    link: string
    entity_type: string
    participants_count: number | null
    already_joined: boolean
    verified: boolean
  }[]
>([])
const similarChannelsLoading = ref(false)
const similarChannelsError = ref('')
let similarChannelsSeq = 0

async function loadSimilarChannelsForInspect() {
  const entry = liveInspectEntry.value
  if (!entry || similarChannelsLoading.value) return
  const acc = pickBestAdminCoverageAccount(entry)
  if (!acc) return toast('该频道暂无可用覆盖账号', 'error')
  const seq = ++similarChannelsSeq
  similarChannelsLoading.value = true
  similarChannelsError.value = ''
  try {
    const res = await api.getChannelRecommendations(acc.account_id, {
      group_id: entry.group_id,
      access_hash: acc.access_hash,
    })
    if (seq !== similarChannelsSeq || liveInspectEntry.value?.group_id !== entry.group_id) return
    similarChannels.value = res.items || []
    if (similarChannels.value.length === 0) {
      similarChannelsError.value = 'Telegram 暂未返回该频道的相似推荐列表'
    }
  } catch (e: any) {
    if (seq === similarChannelsSeq) {
      similarChannelsError.value = e?.message || '拉取官方相似频道失败'
    }
  } finally {
    if (seq === similarChannelsSeq) similarChannelsLoading.value = false
  }
}

function sendSimilarChannelsToJoin() {
  const links = similarChannels.value
    .filter((c) => !c.already_joined && c.link)
    .map((c) => c.link)
  const finalLinks = links.length > 0 ? links : similarChannels.value.map((c) => c.link).filter(Boolean)
  if (finalLinks.length === 0) return toast('暂无可带入的相似频道链接', 'info')
  store.joinGroupsDraftLinks = Array.from(new Set(finalLinks)).join('\n')
  inspectEntry.value = null
  toast(`已将 ${finalLinks.length} 个相似频道链接一键带入「批量加群」`, 'success')
  emit('navigate', 'join')
}

async function loadInspectNativeStats() {
  const entry = liveInspectEntry.value
  if (!entry || inspectStatsLoading.value) return
  const acc = pickBestAdminCoverageAccount(entry)
  if (!acc) return toast('该群暂无可用覆盖账号', 'error')
  const seq = ++inspectStatsSeq
  inspectStatsLoading.value = true
  inspectStatsError.value = ''
  try {
    const res = await api.getGroupStats(acc.account_id, entry.group_id, {
      access_hash: acc.access_hash,
      is_broadcast: Boolean(entry.is_broadcast),
    })
    if (seq !== inspectStatsSeq || liveInspectEntry.value?.group_id !== entry.group_id) return
    inspectStats.value = res.stats
  } catch (e: any) {
    if (seq === inspectStatsSeq) {
      inspectStatsError.value =
        e?.message || '拉取 Telegram 官方统计失败（频道需 ≥50 订阅 / 超级群需 ≥500 成员且需管理员权限）'
    }
  } finally {
    if (seq === inspectStatsSeq) inspectStatsLoading.value = false
  }
}

// 超级群成员治理名单（管理员 / 永久封禁 / 禁言受限 + 一键解封/解禁）
const memberListKind = ref<'kicked' | 'banned' | 'admins'>('kicked')
const memberListRows = ref<SupergroupMemberRow[]>([])
const memberListTotal = ref(0)
const memberListLoading = ref(false)
const memberListLoaded = ref(false)
const memberListError = ref('')
const unbanningUserId = ref<number | null>(null)
const updatingGroupPerms = ref(false)
const promoteAdminUsername = ref('')
const promoteAdminRole = ref<'moderator' | 'poster' | 'full'>('moderator')
const promoteAdminRank = ref('')
const editingAdminBusy = ref(false)
const demotingAdminId = ref<number | null>(null)
let memberListSeq = 0

/** 可一键点选提拔为管理员的其他本系统健康账号（已设置 @username） */
const promotableMatrixUsernames = computed(() => {
  const entry = liveInspectEntry.value
  if (!entry) return []
  const best = pickBestAdminCoverageAccount(entry)
  return store.accounts
    .filter(
      (a) =>
        !isAccountUnavailable(a.status) &&
        a.username &&
        a.id !== best?.account_id,
    )
    .slice(0, 8)
    .map((a) => ({ label: accountLabel(a), username: a.username }))
})

async function submitPromoteAdmin() {
  const entry = liveInspectEntry.value
  if (!entry || editingAdminBusy.value) return
  const uname = promoteAdminUsername.value.trim().replace(/^@+/, '')
  if (!uname) return toast('请输入待提拔成员的 @用户名', 'error')
  const rank = promoteAdminRank.value.trim()
  if (rank.length > 16) return toast('管理员自定义头衔不能超过 16 个 UTF-16 字符单位', 'error')
  const acc = pickBestAdminCoverageAccount(entry)
  if (!acc) return toast('该群暂无可用覆盖账号', 'error')
  editingAdminBusy.value = true
  try {
    const res = await api.editGroupAdmin(acc.account_id, entry.group_id, {
      access_hash: acc.access_hash,
      username: uname,
      role: promoteAdminRole.value,
      rank,
    })
    if (isUnmounted) return
    if (liveInspectEntry.value?.group_id === entry.group_id) {
      promoteAdminUsername.value = ''
      promoteAdminRank.value = ''
      await loadInspectMembers('admins')
    }
    toast(`已将 @${uname} ${res.label}`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '提拔管理员失败（需群主或具备任免管理员权限）', 'error')
  } finally {
    editingAdminBusy.value = false
  }
}

async function demoteGroupAdminRow(row: SupergroupMemberRow) {
  const entry = liveInspectEntry.value
  if (!entry || demotingAdminId.value !== null) return
  const acc = pickBestAdminCoverageAccount(entry)
  if (!acc) return toast('该群暂无可用覆盖账号', 'error')
  demotingAdminId.value = row.user_id
  try {
    const ok = await askConfirm({
      title: '撤销管理员身份',
      message: `确定撤销「${row.name}${row.username ? ` (@${row.username})` : ''}」在「${entry.title}」的管理员权限？`,
      confirmText: '确认撤销',
      danger: true,
    })
    if (!ok || isUnmounted) return
    await api.editGroupAdmin(acc.account_id, entry.group_id, {
      access_hash: acc.access_hash,
      user_id: row.user_id,
      user_access_hash: row.access_hash,
      username: row.username || '',
      role: 'demote',
    })
    if (isUnmounted) return
    if (liveInspectEntry.value?.group_id === entry.group_id) {
      if (memberListKind.value === 'admins') {
        memberListRows.value = memberListRows.value.filter((m) => m.user_id !== row.user_id)
      }
      if (inspectTelemetry.value && (inspectTelemetry.value.admins_count || 0) > 1) {
        inspectTelemetry.value.admins_count = (inspectTelemetry.value.admins_count || 1) - 1
      }
    }
    toast(`已撤销「${row.name}」的管理员身份`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '撤销管理员失败', 'error')
  } finally {
    if (demotingAdminId.value === row.user_id) demotingAdminId.value = null
  }
}

async function applyGroupPermissionPreset(preset: 'lockdown' | 'text_only' | 'open') {
  const entry = liveInspectEntry.value
  if (!entry || updatingGroupPerms.value) return
  const acc = pickBestAdminCoverageAccount(entry)
  if (!acc) return toast('该群暂无可用覆盖账号', 'error')
  const titleMap: Record<typeof preset, string> = {
    lockdown: '一键全群禁言（应急锁定）',
    text_only: '切换为仅限纯文字发言',
    open: '恢复全群自由发言',
  }
  updatingGroupPerms.value = true
  try {
    const ok = await askConfirm({
      title: titleMap[preset],
      message: `确定将群「${entry.title}」的全员默认权限切换为「${titleMap[preset]}」？（仅影响普通成员，管理员不受限）`,
      confirmText: '确认切换',
      danger: preset === 'lockdown',
    })
    if (!ok || isUnmounted) return
    const res = await api.setGroupPermissions(acc.account_id, entry.group_id, {
      access_hash: acc.access_hash,
      preset,
    })
    if (!isUnmounted) toast(`已切换群权限：${res.label}`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '切换群权限失败（需群主或管理权限）', 'error')
  } finally {
    if (!isUnmounted) updatingGroupPerms.value = false
  }
}

async function loadInspectMembers(kind: 'kicked' | 'banned' | 'admins' = memberListKind.value) {
  const entry = liveInspectEntry.value
  if (!entry) return
  const acc = pickBestAdminCoverageAccount(entry)
  if (!acc) return toast('该群暂无可用覆盖账号', 'error')
  memberListKind.value = kind
  const seq = ++memberListSeq
  memberListLoading.value = true
  memberListError.value = ''
  try {
    const res = await api.listGroupMembers(acc.account_id, entry.group_id, {
      access_hash: acc.access_hash,
      kind,
      limit: 50,
    })
    if (seq !== memberListSeq || liveInspectEntry.value?.group_id !== entry.group_id) return
    memberListRows.value = res.members || []
    memberListTotal.value = res.total || memberListRows.value.length
    memberListLoaded.value = true
  } catch (e: any) {
    if (seq !== memberListSeq) return
    memberListError.value = e?.message || '读取群成员名单失败（需群主或管理权限）'
  } finally {
    if (seq === memberListSeq) memberListLoading.value = false
  }
}

async function unbanGroupMemberRow(row: SupergroupMemberRow) {
  const entry = liveInspectEntry.value
  if (!entry || unbanningUserId.value !== null) return
  const acc = pickBestAdminCoverageAccount(entry)
  if (!acc) return toast('该群暂无可用覆盖账号', 'error')
  unbanningUserId.value = row.user_id
  try {
    const ok = await askConfirm({
      title: row.role === 'kicked' ? '解除封禁' : '解除禁言限制',
      message: `确定在「${entry.title}」解除成员「${row.name}${row.username ? ` (@${row.username})` : ''}」的封禁/禁言限制？`,
      confirmText: '确认解除',
    })
    if (!ok || isUnmounted) return
    await api.moderateGroupMember(acc.account_id, entry.group_id, {
      access_hash: acc.access_hash,
      user_id: row.user_id,
      user_access_hash: row.access_hash,
      username: row.username || '',
      action: 'unban',
    })
    if (isUnmounted) return
    if (liveInspectEntry.value?.group_id === entry.group_id) {
      memberListRows.value = memberListRows.value.filter((m) => m.user_id !== row.user_id)
      memberListTotal.value = Math.max(0, memberListTotal.value - 1)
      if (inspectTelemetry.value) {
        if (row.role === 'kicked' && (inspectTelemetry.value.kicked_count || 0) > 0) {
          inspectTelemetry.value.kicked_count = (inspectTelemetry.value.kicked_count || 1) - 1
        } else if (row.role === 'banned' && (inspectTelemetry.value.banned_count || 0) > 0) {
          inspectTelemetry.value.banned_count = (inspectTelemetry.value.banned_count || 1) - 1
        }
      }
    }
    toast(`已解除「${row.name}」的群组限制`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '解除限制失败', 'error')
  } finally {
    if (unbanningUserId.value === row.user_id) unbanningUserId.value = null
  }
}
const inspectTopicsLoading = ref(false)
const inspectTopicsLoaded = ref(false)
const inspectTopicsIsForum = ref(false)
const inspectTopics = ref<ForumTopicInfo[]>([])
const inspectTopicsError = ref('')
let inspectTopicsSeq = 0

const inviteTitle = ref('')
const inviteExpireHours = ref<number>(0)
const inviteUsageLimit = ref<number>(0)
const inviteRequestNeeded = ref(false)
const inviteSubscriptionStars = ref<number>(0)
const inviteGenerating = ref(false)
const generatedInviteLink = ref('')
const inviteError = ref('')
let inviteGenSeq = 0
let inspectInvitesSeq = 0

interface ExportedInviteRow {
  link: string
  title: string
  expire_date: number | null
  usage_limit: number | null
  usage: number
  requested: number
  request_needed: boolean
  permanent: boolean
  revoked: boolean
  subscription_stars?: number | null
  subscription_period?: number | null
}
const existingInvites = ref<ExportedInviteRow[]>([])
const loadingInvites = ref(false)
const loadedInvites = ref(false)
const revokingInviteLink = ref('')
const resolvingJoinReqs = ref(false)

// 逐条待审批入群申请名单（查看申请者简介/风控标记并单条通过或拒绝）
const joinRequestsList = ref<JoinRequestItem[]>([])
const joinRequestsLoading = ref(false)
const joinRequestsLoaded = ref(false)
const joinRequestsError = ref('')
const resolvingOneJoinReqUid = ref<number | null>(null)
let joinReqsSeq = 0

// 近 48 小时 Telegram 原生管理审计日志（channels.getAdminLog）
const adminLogEvents = ref<AdminLogEventItem[]>([])
const adminLogQuery = ref('')
const adminLogLoading = ref(false)
const adminLogLoaded = ref(false)
const adminLogError = ref('')
let adminLogSeq = 0

/** 深度治理弹窗内任意线上 Telegram 写操作进行中时锁定关闭，防止误按 Esc / 点遮罩中断状态反馈。 */
const isInspectMutating = computed(
  () =>
    savingDiscussionGroup.value ||
    Boolean(togglingSecurityKey.value) ||
    updatingGroupPhoto.value ||
    togglingTopicId.value !== null ||
    savingGroupInfo.value ||
    creatingTopic.value ||
    editingAdminBusy.value ||
    demotingAdminId.value !== null ||
    updatingGroupPerms.value ||
    unbanningUserId.value !== null ||
    inviteGenerating.value ||
    Boolean(revokingInviteLink.value) ||
    resolvingJoinReqs.value ||
    resolvingOneJoinReqUid.value !== null,
)

async function loadInspectAdminLog() {
  const entry = liveInspectEntry.value
  if (!entry || adminLogLoading.value) return
  const acc = pickBestAdminCoverageAccount(entry)
  if (!acc) return toast('该群暂无可用覆盖账号', 'error')
  const seq = ++adminLogSeq
  adminLogLoading.value = true
  adminLogError.value = ''
  try {
    const res = await api.listGroupAdminLog(acc.account_id, entry.group_id, {
      access_hash: acc.access_hash,
      q: adminLogQuery.value.trim(),
      limit: 40,
    })
    if (seq !== adminLogSeq || liveInspectEntry.value?.group_id !== entry.group_id) return
    adminLogEvents.value = res.events || []
    adminLogLoaded.value = true
  } catch (e: any) {
    if (seq !== adminLogSeq) return
    adminLogError.value = e?.message || '读取管理审计日志失败（需群主或管理权限）'
  } finally {
    if (seq === adminLogSeq) adminLogLoading.value = false
  }
}

async function loadInspectJoinRequests() {
  const entry = liveInspectEntry.value
  if (!entry || joinRequestsLoading.value) return
  const acc = pickBestAdminCoverageAccount(entry)
  if (!acc) return toast('该群暂无可用覆盖账号', 'error')
  const seq = ++joinReqsSeq
  joinRequestsLoading.value = true
  joinRequestsError.value = ''
  try {
    const res = await api.listGroupJoinRequests(acc.account_id, entry.group_id, {
      access_hash: acc.access_hash,
      limit: 50,
    })
    if (seq !== joinReqsSeq || liveInspectEntry.value?.group_id !== entry.group_id) return
    joinRequestsList.value = res.requests || []
    joinRequestsLoaded.value = true
    if (inspectTelemetry.value) {
      inspectTelemetry.value.requests_pending = res.total
    }
    if (joinRequestsList.value.length === 0) {
      toast('当前没有待审批的入群申请', 'info')
    }
  } catch (e: any) {
    if (seq !== joinReqsSeq) return
    joinRequestsError.value = e?.message || '读取待审入群名单失败（需群主或管理权限）'
  } finally {
    if (seq === joinReqsSeq) joinRequestsLoading.value = false
  }
}

async function resolveSingleJoinReq(item: JoinRequestItem, approved: boolean) {
  const entry = liveInspectEntry.value
  if (!entry || resolvingOneJoinReqUid.value !== null) return
  const acc = pickBestAdminCoverageAccount(entry)
  if (!acc) return toast('该群暂无可用覆盖账号', 'error')
  resolvingOneJoinReqUid.value = item.user_id
  try {
    await api.resolveOneGroupJoinRequest(acc.account_id, entry.group_id, {
      access_hash: acc.access_hash,
      user_id: item.user_id,
      user_access_hash: item.access_hash,
      approved,
    })
    if (isUnmounted) return
    if (liveInspectEntry.value?.group_id === entry.group_id) {
      joinRequestsList.value = joinRequestsList.value.filter((x) => x.user_id !== item.user_id)
      if (inspectTelemetry.value && (inspectTelemetry.value.requests_pending || 0) > 0) {
        inspectTelemetry.value.requests_pending = (inspectTelemetry.value.requests_pending || 1) - 1
      }
    }
    toast(
      approved ? `已通过「${item.name}」的入群申请` : `已拒绝「${item.name}」的入群申请`,
      'success',
    )
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '单条审批失败', 'error')
  } finally {
    if (resolvingOneJoinReqUid.value === item.user_id) resolvingOneJoinReqUid.value = null
  }
}

function jumpToLinkedGroup(linkedId: number) {
  const hit = liveEntries.value.find((e) => e.group_id === linkedId)
  if (hit) {
    inspectEntry.value = hit
    toast(`已切换至关联群「${hit.title}」`, 'info')
  } else {
    navigator.clipboard?.writeText(String(linkedId)).catch(() => {})
    toast(`关联群 ID ${linkedId} 未在当前资产库缓存中（已复制 ID）`, 'info')
  }
}

async function loadInspectInviteLinks() {
  const entry = liveInspectEntry.value
  if (!entry) return
  const acc = pickBestAdminCoverageAccount(entry)
  if (!acc) return toast('该群暂无可用覆盖账号', 'error')
  const reqGid = entry.group_id
  const seq = ++inspectInvitesSeq
  loadingInvites.value = true
  inviteError.value = ''
  try {
    const res = await api.listGroupInviteLinks(acc.account_id, reqGid, {
      access_hash: acc.access_hash,
      limit: 30,
    })
    if (seq !== inspectInvitesSeq || liveInspectEntry.value?.group_id !== reqGid) return
    existingInvites.value = res.invites || []
    loadedInvites.value = true
    if (existingInvites.value.length === 0) {
      toast('当前账号在该群下暂无有效私有邀请链接', 'info')
    }
  } catch (e: any) {
    if (isUnmounted || seq !== inspectInvitesSeq || liveInspectEntry.value?.group_id !== reqGid) return
    inviteError.value = e?.message || '读取邀请链接列表失败（需群主或管理权限）'
    toast(inviteError.value, 'error')
  } finally {
    if (!isUnmounted && seq === inspectInvitesSeq) loadingInvites.value = false
  }
}

async function revokeOneInviteLink(link: string) {
  const entry = liveInspectEntry.value
  if (!entry || revokingInviteLink.value) return
  const acc = pickBestAdminCoverageAccount(entry)
  if (!acc) return toast('该群暂无可用覆盖账号', 'error')
  const reqGid = entry.group_id
  const seq = inspectInvitesSeq
  revokingInviteLink.value = link
  try {
    const ok = await askConfirm({
      title: '撤销作废私有邀请链接',
      message: `确定立即作废邀请链接 ${link}？作废后新用户将无法再通过该链接进群（已进群成员不受影响）。`,
      confirmText: '确认作废',
      danger: true,
    })
    if (!ok || isUnmounted) return
    if (seq !== inspectInvitesSeq || liveInspectEntry.value?.group_id !== reqGid) return
    await api.revokeGroupInviteLink(acc.account_id, reqGid, {
      access_hash: acc.access_hash,
      link,
    })
    if (isUnmounted) return
    if (seq === inspectInvitesSeq && liveInspectEntry.value?.group_id === reqGid) {
      existingInvites.value = existingInvites.value.filter((i) => i.link !== link)
      if (generatedInviteLink.value === link) generatedInviteLink.value = ''
    }
    toast('已撤销作废该私有邀请链接', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '撤销邀请链接失败', 'error')
  } finally {
    if (!isUnmounted && revokingInviteLink.value === link) revokingInviteLink.value = ''
  }
}

async function batchResolveJoinRequests(approved: boolean, scopedLink?: string) {
  const entry = liveInspectEntry.value
  if (!entry || resolvingJoinReqs.value) return
  const acc = pickBestAdminCoverageAccount(entry)
  if (!acc) return toast('该群暂无可用覆盖账号', 'error')
  const reqGid = entry.group_id
  const seq = inspectInvitesSeq
  const scopeLabel = scopedLink ? `该邀请链接下` : `群「${entry.title}」内全部`
  resolvingJoinReqs.value = true
  try {
    const ok = await askConfirm({
      title: approved ? '一键批量通过入群申请' : '一键批量拒绝入群申请',
      message: `确定${approved ? '批量通过' : '批量拒绝'}${scopeLabel}待审批入群申请？`,
      confirmText: approved ? '全部通过' : '全部拒绝',
      danger: !approved,
    })
    if (!ok || isUnmounted) return
    if (seq !== inspectInvitesSeq || liveInspectEntry.value?.group_id !== reqGid) return
    await api.resolveGroupJoinRequests(acc.account_id, reqGid, {
      access_hash: acc.access_hash,
      approved,
      link: scopedLink,
    })
    if (seq === inspectInvitesSeq && liveInspectEntry.value?.group_id === reqGid) {
      if (scopedLink) {
        const target = existingInvites.value.find((i) => i.link === scopedLink)
        if (target) target.requested = 0
      } else {
        for (const item of existingInvites.value) item.requested = 0
        joinRequestsList.value = []
        if (inspectTelemetry.value) {
          inspectTelemetry.value.requests_pending = 0
        }
      }
    }
    if (!isUnmounted) {
      toast(approved ? '已一键通过全部待审入群申请' : '已一键拒绝全部待审入群申请', 'success')
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '批量审批入群申请失败（需群主或管理权限）', 'error')
  } finally {
    resolvingJoinReqs.value = false
  }
}

async function copyAnyInviteLink(link: string) {
  try {
    await navigator.clipboard.writeText(link)
    toast('已复制邀请链接', 'success')
  } catch {
    toast('复制失败，请手动选中复制', 'error')
  }
}

async function loadInspectFullInfo(silent = false) {
  const entry = liveInspectEntry.value
  if (!entry) return
  const acc = pickBestAdminCoverageAccount(entry)
  if (!acc) return
  const seq = ++inspectTelemetrySeq
  inspectTelemetryLoading.value = true
  inspectTelemetryError.value = ''
  try {
    const res = await api.getGroupFullInfo(acc.account_id, entry.group_id, {
      access_hash: acc.access_hash,
    })
    if (seq !== inspectTelemetrySeq || liveInspectEntry.value?.group_id !== entry.group_id) return
    inspectTelemetry.value = res.telemetry
    if (res.telemetry.linked_chat_id) {
      const lid = res.telemetry.linked_chat_id
      const matched = entries.value.find(
        (e) => e.group_id === lid || String(e.group_id) === `-100${lid}`,
      )
      discussionGroupChoice.value = matched ? String(matched.group_id) : ''
    } else {
      discussionGroupChoice.value = ''
    }
    if (!editInfoHydrated) {
      if (!editInfoAbout.value) {
        editInfoAbout.value = res.telemetry.about || ''
      }
      if (editInfoSlowmode.value === '') {
        editInfoSlowmode.value =
          res.telemetry.slowmode_seconds !== null && res.telemetry.slowmode_seconds !== undefined
            ? res.telemetry.slowmode_seconds
            : ''
      }
      editInfoHydrated = true
    }
  } catch (e: any) {
    if (seq !== inspectTelemetrySeq) return
    inspectTelemetryError.value = e?.message || '读取 Telegram 实时详情失败'
    if (!silent) toast(inspectTelemetryError.value, 'error')
  } finally {
    if (seq === inspectTelemetrySeq) inspectTelemetryLoading.value = false
  }
}

watch(
  () => inspectEntry.value?.group_id ?? null,
  (gid) => {
    inspectTelemetrySeq++
    inspectTelemetry.value = null
    inspectTelemetryLoading.value = false
    inspectTelemetryError.value = ''
    inspectStatsSeq++
    inspectStats.value = null
    inspectStatsLoading.value = false
    inspectStatsError.value = ''
    similarChannelsSeq++
    similarChannels.value = []
    similarChannelsLoading.value = false
    similarChannelsError.value = ''
    memberListSeq++
    memberListKind.value = 'kicked'
    memberListRows.value = []
    memberListTotal.value = 0
    memberListLoading.value = false
    memberListLoaded.value = false
    memberListError.value = ''
    unbanningUserId.value = null
    promoteAdminUsername.value = ''
    promoteAdminRank.value = ''
    demotingAdminId.value = null
    inspectTopicsSeq++
    inspectTopicsLoading.value = false
    inspectTopicsLoaded.value = false
    inspectTopicsIsForum.value = false
    inspectTopics.value = []
    inspectTopicsError.value = ''
    newTopicTitle.value = ''
    togglingTopicId.value = null
    showEditInfoBox.value = true
    inspectTab.value = 'overview'
    editInfoHydrated = false
    editInfoTitle.value = inspectEntry.value?.title || ''
    editInfoAbout.value = ''
    editInfoUsername.value = inspectEntry.value?.username || ''
    editInfoSlowmode.value = ''
    togglingSecurityKey.value = ''
    inviteGenSeq++
    inspectInvitesSeq++
    inviteTitle.value = ''
    inviteExpireHours.value = 0
    inviteUsageLimit.value = 0
    inviteRequestNeeded.value = false
    inviteSubscriptionStars.value = 0
    inviteGenerating.value = false
    generatedInviteLink.value = ''
    inviteError.value = ''
    existingInvites.value = []
    loadingInvites.value = false
    loadedInvites.value = false
    revokingInviteLink.value = ''
    resolvingJoinReqs.value = false
    joinReqsSeq++
    joinRequestsList.value = []
    joinRequestsLoading.value = false
    joinRequestsLoaded.value = false
    joinRequestsError.value = ''
    resolvingOneJoinReqUid.value = null
    adminLogSeq++
    adminLogEvents.value = []
    adminLogQuery.value = ''
    adminLogLoading.value = false
    adminLogLoaded.value = false
    adminLogError.value = ''
    if (gid !== null) {
      void loadInspectFullInfo(true)
    }
  },
)

function pickBestAdminCoverageAccount(entry: GroupDirectoryEntry): GroupCoverageAccount | null {
  const candidates = entry.covered_accounts || []
  if (candidates.length === 0) return null
  return (
    candidates.find((c) => c.is_creator && !isAccountUnavailable(c.status)) ||
    candidates.find((c) => c.can_post && !isAccountUnavailable(c.status)) ||
    candidates.find((c) => !isAccountUnavailable(c.status)) ||
    candidates[0]
  )
}

async function generateInspectInviteLink() {
  const entry = liveInspectEntry.value
  if (!entry || inviteGenerating.value) return
  const acc = pickBestAdminCoverageAccount(entry)
  if (!acc) return toast('该群暂无可用覆盖账号', 'error')
  const seq = ++inviteGenSeq
  inviteGenerating.value = true
  inviteError.value = ''
  try {
    const subStars =
      entry.peer_kind === 'channel'
        ? Math.max(0, Math.min(10000, Math.floor(Number(inviteSubscriptionStars.value) || 0)))
        : 0
    const res = await api.exportGroupInviteLink(acc.account_id, entry.group_id, {
      access_hash: acc.access_hash,
      title: inviteTitle.value.trim(),
      expire_hours: Math.max(0, Math.floor(Number(inviteExpireHours.value) || 0)),
      usage_limit:
        inviteRequestNeeded.value || subStars > 0
          ? 0
          : Math.max(0, Math.floor(Number(inviteUsageLimit.value) || 0)),
      request_needed: subStars > 0 ? false : inviteRequestNeeded.value,
      subscription_stars: subStars > 0 ? subStars : undefined,
    })
    if (seq !== inviteGenSeq) return
    generatedInviteLink.value = res.invite.link
    if (loadedInvites.value) {
      existingInvites.value = [res.invite, ...existingInvites.value.filter((i) => i.link !== res.invite.link)]
    }
    toast(
      subStars > 0
        ? `已生成频道 Stars 包月付费邀请链接（⭐ ${subStars} Stars/月）`
        : '已生成新的 Telegram 私有邀请链接',
      'success',
    )
  } catch (e: any) {
    if (isUnmounted || seq !== inviteGenSeq) return
    inviteError.value = e?.message || '生成邀请链接失败（需要群主或管理员权限）'
    toast(inviteError.value, 'error')
  } finally {
    if (!isUnmounted && seq === inviteGenSeq) inviteGenerating.value = false
  }
}

async function copyGeneratedInviteLink() {
  if (!generatedInviteLink.value) return
  try {
    await navigator.clipboard.writeText(generatedInviteLink.value)
    toast('已复制私有邀请链接', 'success')
  } catch {
    toast('复制失败，请手动选中复制', 'error')
  }
}

function pickBestCoverageAccount(entry: GroupDirectoryEntry): GroupCoverageAccount | null {
  const candidates = entry.covered_accounts || []
  if (candidates.length === 0) return null
  return (
    candidates.find((c) => c.can_post && !isAccountUnavailable(c.status)) ||
    candidates.find((c) => !isAccountUnavailable(c.status)) ||
    candidates[0]
  )
}

async function loadInspectForumTopics() {
  const entry = liveInspectEntry.value
  if (!entry || inspectTopicsLoading.value) return
  const acc = pickBestCoverageAccount(entry)
  if (!acc) return toast('该群暂无可用覆盖账号，无法拉取子话题', 'error')
  const seq = ++inspectTopicsSeq
  inspectTopicsLoading.value = true
  inspectTopicsError.value = ''
  try {
    const res = await api.listForumTopics(acc.account_id, entry.group_id, {
      access_hash: acc.access_hash,
    })
    if (seq !== inspectTopicsSeq) return
    inspectTopicsLoaded.value = true
    inspectTopicsIsForum.value = Boolean(res.is_forum)
    inspectTopics.value = res.topics || []
    if (!res.is_forum) {
      toast('该群组尚未开启话题（Forum Topics）功能', 'info')
    } else if (inspectTopics.value.length === 0) {
      toast('该话题群暂无可见子话题', 'info')
    }
  } catch (e: any) {
    if (isUnmounted || seq !== inspectTopicsSeq) return
    inspectTopicsError.value = e?.message || '读取子话题失败'
    toast(inspectTopicsError.value, 'error')
  } finally {
    if (!isUnmounted && seq === inspectTopicsSeq) inspectTopicsLoading.value = false
  }
}

function sendTopicToBroadcast(entry: GroupDirectoryEntry, topic: ForumTopicInfo) {
  const acc = pickBestCoverageAccount(entry)
  if (!acc) return toast('该群暂无可发账号', 'error')
  const target: BroadcastTarget = {
    account_id: acc.account_id,
    account_label: acc.account_label,
    group_id: entry.group_id,
    group_title: entry.title,
    group_type: entry.group_type,
    access_hash: acc.access_hash,
    peer_kind: entry.peer_kind,
    topic_id: topic.id,
  }
  store.broadcastDraftTargets = [target]
  inspectEntry.value = null
  toast(`已带入「${entry.title} · 话题 #${topic.id} ${topic.title}」至批量群发`, 'success')
  emit('navigate', 'broadcast')
}

// 一键存为可复用群发目标预设弹窗
const showSavePresetModal = ref(false)
const presetNameDraft = ref('')
const savingPreset = ref(false)
const presetPreviewTargets = ref<BroadcastTarget[]>([])
const presetSkippedNoPost = ref(0)
const presetAccountCount = ref(0)
const presetMaxPerAccount = ref(0)

// 全库群组标签治理弹窗（改名 / 合并 / 移除）
const showTagManageModal = ref(false)
const manageFromTag = ref('')
const manageToTag = ref('')
const manageTagBusy = ref(false)
const tagMutationBusy = computed(
  () => batchBusy.value || savingMeta.value || manageTagBusy.value || refreshingAll.value,
)

const otherMergeGroupTags = computed(() => {
  const fromLower = manageFromTag.value.trim().replace(/^#+/, '').trim().toLowerCase()
  return allTagsWithCounts.value.filter((t) => t.tag.toLowerCase() !== fromLower)
})

function openGroupTagManager() {
  manageFromTag.value = tagFilter.value || allTagsWithCounts.value[0]?.tag || ''
  manageToTag.value = ''
  showTagManageModal.value = true
}

function selectGroupTagToRename(tag: string) {
  manageFromTag.value = tag
  manageToTag.value = tag
}

async function submitRenameGroupTag() {
  const from = manageFromTag.value.trim().replace(/^#+/, '').trim()
  const to = manageToTag.value.trim().replace(/^#+/, '').trim()
  if (!from) return toast('请先选择需要改名或合并的原群组标签', 'error')
  if (!to) return toast('请输入改名或合并后的目标群组标签', 'error')
  if (from === to) return toast('目标标签与原标签相同，无需修改', 'error')
  if (tagMutationBusy.value) return
  manageTagBusy.value = true
  try {
    const res = await api.manageGroupTag({ action: 'rename', from_tag: from, to_tag: to })
    if (isUnmounted) return
    if (tagFilter.value && tagFilter.value.toLowerCase() === res.from_tag.toLowerCase()) {
      tagFilter.value = res.to_tag
    }
    toast(
      `已将群标签 #${res.from_tag} 改名/合并为 #${res.to_tag}（更新 ${res.updated_groups} 个群组）`,
      'success',
    )
    manageFromTag.value = ''
    manageToTag.value = ''
    await loadDirectory(true)
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '群组标签改名/合并失败', 'error')
  } finally {
    if (!isUnmounted) manageTagBusy.value = false
  }
}

async function submitDeleteGroupTag(tag: string, count: number) {
  if (tagMutationBusy.value) return
  manageTagBusy.value = true
  try {
    const ok = await askConfirm({
      title: `全库移除群组标签 #${tag}`,
      message: `将从当前可见的 ${count} 个群组标注中移除标签 #${tag}（群备注与其他标签不受影响）。确认继续？`,
      confirmText: '确认全库移除',
      danger: true,
    })
    if (!ok || isUnmounted) return
    const res = await api.manageGroupTag({ action: 'delete', from_tag: tag })
    if (isUnmounted) return
    if (tagFilter.value && tagFilter.value.toLowerCase() === res.from_tag.toLowerCase()) {
      tagFilter.value = ''
    }
    toast(`已从 ${res.updated_groups} 个群组移除标签 #${res.from_tag}`, 'success')
    if (manageFromTag.value.toLowerCase() === tag.toLowerCase()) {
      manageFromTag.value = ''
      manageToTag.value = ''
    }
    await loadDirectory(true)
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '移除群组标签失败', 'error')
  } finally {
    if (!isUnmounted) manageTagBusy.value = false
  }
}

function buildAntiCollisionTargets(): {
  targets: BroadcastTarget[]
  skippedNoPost: number
  accountCount: number
  maxPerAccount: number
} {
  const src = selectedEntries.value.length > 0 ? selectedEntries.value : filtered.value
  const targets: BroadcastTarget[] = []
  const accLoad = new Map<string, number>()
  let skippedNoPost = 0
  // 优先分配仅 1 个健康可发言账号覆盖的独占群，再分配多号重合群，使各账号负载尽可能均匀防单号过载触发限流
  const eligibleCount = (e: GroupDirectoryEntry) =>
    e.covered_accounts.filter((c) => c.can_post && !isAccountUnavailable(c.status)).length
  const ordered = [...src].sort((a, b) => eligibleCount(a) - eligibleCount(b))
  for (const e of ordered) {
    const best = pickBalancedAccount(e, true, accLoad)
    if (!best) {
      skippedNoPost += 1
      continue
    }
    accLoad.set(best.account_id, (accLoad.get(best.account_id) || 0) + 1)
    targets.push({
      account_id: best.account_id,
      account_label: best.account_label,
      group_id: e.group_id,
      group_title: e.title,
      group_type: e.group_type,
      access_hash: best.access_hash,
      peer_kind: e.peer_kind,
    })
  }
  const loads = Array.from(accLoad.values())
  return {
    targets,
    skippedNoPost,
    accountCount: loads.length,
    maxPerAccount: loads.length > 0 ? Math.max(...loads) : 0,
  }
}

function openSavePresetModal() {
  if (refreshingAll.value) return toast('正在同步账号群缓存，请稍候完成后再保存预设', 'info')
  const { targets, skippedNoPost, accountCount, maxPerAccount } = buildAntiCollisionTargets()
  if (targets.length === 0) {
    return toast('所选群组均无具备发言权限的健康账号，无法保存为群发预设', 'info')
  }
  presetPreviewTargets.value = targets
  presetSkippedNoPost.value = skippedNoPost
  presetAccountCount.value = accountCount
  presetMaxPerAccount.value = maxPerAccount
  presetNameDraft.value = tagFilter.value
    ? `#${tagFilter.value} 防撞车群发组 (${targets.length} 群)`
    : `群资产防撞车预设 (${targets.length} 群)`
  showSavePresetModal.value = true
}

async function confirmSavePreset() {
  const name = presetNameDraft.value.trim()
  if (!name) return toast('请填写预设方案名称', 'error')
  if (presetPreviewTargets.value.length === 0 || savingPreset.value || refreshingAll.value) return
  savingPreset.value = true
  try {
    await api.savePreset({ name, targets: presetPreviewTargets.value })
    if (isUnmounted) return
    await refreshPresets()
    if (isUnmounted) return
    showSavePresetModal.value = false
    toast(`已保存群发目标预设「${name}」（${presetPreviewTargets.value.length} 个防撞车群目标）`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '保存群发预设失败', 'error')
  } finally {
    if (!isUnmounted) savingPreset.value = false
  }
}

async function loadDirectory(silent = false) {
  const seq = ++loadDirSeq
  loading.value = true
  try {
    const res = await api.listGroupDirectory()
    if (seq !== loadDirSeq) return
    entries.value = res.entries
    summary.value = res.summary
    const valid = new Set(res.entries.map((e) => e.group_id))
    selectedIds.value = new Set(Array.from(selectedIds.value).filter((id) => valid.has(id)))
    if (inspectEntry.value) {
      inspectEntry.value = res.entries.find((e) => e.group_id === inspectEntry.value?.group_id) || null
    }
    if (
      res.entries.length > 0 &&
      tagFilter.value &&
      !res.entries.some((e) => (e.tags || []).includes(tagFilter.value))
    ) {
      tagFilter.value = ''
    }
  } catch (e: any) {
    if (seq === loadDirSeq && !silent) toast(e?.message || '加载群组资产库失败', 'error')
  } finally {
    if (seq === loadDirSeq) loading.value = false
  }
}

function consumePresetFilter() {
  const preset = store.groupDirPresetFilter
  if (!preset) return
  store.groupDirPresetFilter = null
  search.value = preset.search ?? ''
  scopeFilter.value = preset.scope ?? 'all'
  tagFilter.value = preset.tag ?? ''
  page.value = 1
}

function resetFilters() {
  search.value = ''
  scopeFilter.value = 'all'
  tagFilter.value = ''
  sortBy.value = 'coverage'
  page.value = 1
}

function jumpToAccount(phone: string) {
  if (!phone) return
  inspectEntry.value = null
  store.accountsPresetFilter = { search: phone }
  emit('navigate', 'accounts')
}

onMounted(() => {
  document.addEventListener('mousedown', onDocumentPointerDown)
  consumePresetFilter()
  loadDirectory(true)
  if (store.role !== 'support') {
    api
      .listRelayPresets()
      .then((list) => {
        if (!isUnmounted) relayPresetsLocal.value = list || []
      })
      .catch(() => {})
  }
})

watch(
  () => store.groupDirPresetFilter,
  (val) => {
    if (val) consumePresetFilter()
  },
)

/** 监听账号集合变化（SSE 删除/新增账号），自动修剪预设弹窗目标并防抖静默刷新目录。 */
watch(
  () => store.accounts.map((a) => a.id).join(','),
  (nextIds, prevIds) => {
    if (prevIds === undefined || nextIds === prevIds) return
    const validIds = new Set(store.accounts.map((a) => a.id))
    if (presetPreviewTargets.value.length > 0) {
      const nextTargets = presetPreviewTargets.value.filter((t) => validIds.has(t.account_id))
      if (nextTargets.length !== presetPreviewTargets.value.length) {
        presetPreviewTargets.value = nextTargets
        if (nextTargets.length === 0) showSavePresetModal.value = false
      }
    }
    if (accountsReloadTimer) clearTimeout(accountsReloadTimer)
    accountsReloadTimer = setTimeout(() => {
      accountsReloadTimer = null
      void loadDirectory(true)
    }, 350)
  },
)

async function syncAllAccountCaches() {
  if (refreshingAll.value || tagMutationBusy.value || leavingBusy.value || savingPreset.value) return
  if (store.accounts.length === 0) return toast('请先导入 Telegram 账号', 'info')
  refreshingAll.value = true
  try {
    const res = await api.batchRefreshGroups([])
    if (isUnmounted) return
    const okCount = res.results.filter((r) => r.ok).length
    const skipHint =
      res.skipped_unavailable && res.skipped_unavailable > 0
        ? `（自动跳过 ${res.skipped_unavailable} 个失效/冻结号）`
        : ''
    toast(`已同步 ${okCount} / ${res.results.length} 个账号的已加群缓存${skipHint}`, 'success')
    await loadDirectory(true)
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '同步已加群缓存失败', 'error')
  } finally {
    refreshingAll.value = false
  }
}

const allTagsWithCounts = computed(() => {
  const m = new Map<string, number>()
  for (const e of liveEntries.value) {
    for (const t of e.tags || []) {
      m.set(t, (m.get(t) || 0) + 1)
    }
  }
  return Array.from(m.entries())
    .sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]))
    .map(([tag, count]) => ({ tag, count }))
})

const filtered = computed(() => {
  const q = search.value.trim().toLowerCase()
  const list = liveEntries.value.filter((e) => {
    if (scopeFilter.value === 'postable' && !e.can_post_any) return false
    if (scopeFilter.value === 'overlap' && e.covered_accounts.length < 2) return false
    if (scopeFilter.value === 'bound' && !groupProtectedReasonsMap.value.has(e.group_id)) {
      return false
    }
    if (scopeFilter.value === 'groups' && e.is_broadcast) return false
    if (scopeFilter.value === 'channels' && !e.is_broadcast) return false
    if (scopeFilter.value === 'forum' && !e.is_forum) return false
    if (
      scopeFilter.value === 'low_health' &&
      !(e.sent_ok + e.sent_fail >= 2 && (e.success_rate_pct ?? 100) < 60)
    ) {
      return false
    }
    if (
      scopeFilter.value === 'write_blocked' &&
      !e.covered_accounts.some((c) => Boolean(c.write_blocked_reason))
    ) {
      return false
    }
    if (scopeFilter.value === 'tagged' && (e.tags || []).length === 0) return false
    if (scopeFilter.value === 'untagged' && (e.tags || []).length > 0) return false
    if (tagFilter.value && !(e.tags || []).includes(tagFilter.value)) return false
    if (!q) return true
    return (
      e.title.toLowerCase().includes(q) ||
      e.username.toLowerCase().includes(q) ||
      String(e.group_id).includes(q) ||
      e.note.toLowerCase().includes(q) ||
      (e.tags || []).some((t) => t.toLowerCase().includes(q))
    )
  })
  return [...list].sort((a, b) => {
    if (sortBy.value === 'members') {
      return (b.participants_count || 0) - (a.participants_count || 0)
    }
    if (sortBy.value === 'sent') {
      return b.sent_ok + b.sent_fail - (a.sent_ok + a.sent_fail)
    }
    if (sortBy.value === 'rate') {
      return (b.success_rate_pct ?? -1) - (a.success_rate_pct ?? -1)
    }
    return b.covered_accounts.length - a.covered_accounts.length
  })
})

const totalPages = computed(() => Math.max(1, Math.ceil(filtered.value.length / pageSize.value)))
watch([search, scopeFilter, tagFilter, sortBy], () => {
  page.value = 1
})
watch(totalPages, (tp) => {
  if (page.value > tp) page.value = tp
})
const pageRows = computed(() => {
  const start = (page.value - 1) * pageSize.value
  return filtered.value.slice(start, start + pageSize.value)
})

const hasActiveFilters = computed(
  () => Boolean(search.value.trim() || scopeFilter.value !== 'all' || tagFilter.value || sortBy.value !== 'coverage'),
)

const selectedEntries = computed(() =>
  filtered.value.filter((e) => selectedIds.value.has(e.group_id)),
)

const overlapCandidates = computed(() => {
  const src = selectedEntries.value.length > 0 ? selectedEntries.value : filtered.value
  return src.filter((e) => e.covered_accounts.length >= 2)
})

function toggleRow(gid: number) {
  const next = new Set(selectedIds.value)
  if (next.has(gid)) next.delete(gid)
  else next.add(gid)
  selectedIds.value = next
}

const allPageSelected = computed(
  () => pageRows.value.length > 0 && pageRows.value.every((e) => selectedIds.value.has(e.group_id)),
)

function toggleCurrentPage() {
  const next = new Set(selectedIds.value)
  if (allPageSelected.value) {
    for (const e of pageRows.value) next.delete(e.group_id)
  } else {
    for (const e of pageRows.value) next.add(e.group_id)
  }
  selectedIds.value = next
}

function selectAllFiltered() {
  const next = new Set(selectedIds.value)
  for (const e of filtered.value) next.add(e.group_id)
  selectedIds.value = next
}

const clearingWriteBlockKey = ref('')
const batchClearingWriteBlocks = ref(false)

const selectedWriteBlockedEntries = computed(() =>
  selectedEntries.value.filter((e) => groupWriteBlockedAccounts(e).length > 0),
)

async function batchClearSelectedWriteBlocks() {
  const targets = selectedWriteBlockedEntries.value
  if (targets.length === 0 || batchClearingWriteBlocks.value || clearingWriteBlockKey.value) return
  const pairTotal = targets.reduce((acc, e) => acc + groupWriteBlockedAccounts(e).length, 0)
  const ok = await askConfirm({
    title: '批量解除所选群禁言跳过标记',
    message: `确定一次性解除 ${targets.length} 个已选群组共 ${pairTotal} 条近 7 日禁言/拒发跳过记录吗？解除后这些群组将重新恢复参与群发、角色与搬运调度。`,
    confirmText: `批量解除 (${pairTotal})`,
  })
  if (!ok || isUnmounted) return
  batchClearingWriteBlocks.value = true
  try {
    let totalCleared = 0
    let failedGroups = 0
    for (const e of targets) {
      if (isUnmounted) break
      try {
        const res = await api.clearGroupWriteBlocks(e.group_id)
        totalCleared += Number(res.cleared || 0)
      } catch {
        failedGroups += 1
      }
    }
    if (isUnmounted) return
    toast(
      failedGroups > 0
        ? `已解除 ${totalCleared} 条禁言跳过标记（${failedGroups} 个群清理失败）`
        : `已批量解除 ${targets.length} 个群共 ${totalCleared} 条禁言跳过标记`,
      failedGroups > 0 ? 'info' : 'success',
    )
    await loadDirectory(true)
  } finally {
    if (!isUnmounted) batchClearingWriteBlocks.value = false
  }
}

function groupWriteBlockedAccounts(e: GroupDirectoryEntry): GroupCoverageAccount[] {
  return (e.covered_accounts || []).filter((c) => Boolean(c.write_blocked_reason))
}

function groupWriteBlockTooltip(e: GroupDirectoryEntry): string {
  const blocked = groupWriteBlockedAccounts(e)
  if (blocked.length === 0) return ''
  const detail = blocked
    .slice(0, 4)
    .map((c) => `${c.account_label}: ${c.write_blocked_reason}`)
    .join('；')
  return `近 7 日在群发或活跃角色中被禁言/拒发，已自动避让：${detail}${blocked.length > 4 ? ` 等 ${blocked.length} 个号` : ''}（点击解除跳过）`
}

async function clearGroupWriteBlock(e: GroupDirectoryEntry, cov?: GroupCoverageAccount) {
  const key = `${e.group_id}:${cov?.account_id || '*'}`
  if (clearingWriteBlockKey.value) return
  const ok = await askConfirm({
    title: cov ? '解除单号禁言跳过标记' : '解除该群全部禁言跳过标记',
    message: cov
      ? `确定解除「${cov.account_label}」在群「${e.title}」的近 7 日禁言/拒发跳过记录吗？（原因：${cov.write_blocked_reason}）`
      : `确定解除群「${e.title}」下全部 ${groupWriteBlockedAccounts(e).length} 个受权账号的近 7 日禁言/拒发跳过记录吗？解除后将重新参与群发与角色活跃调度。`,
    confirmText: '确认解除',
    danger: false,
  })
  if (!ok) return
  clearingWriteBlockKey.value = key
  try {
    const res = await api.clearGroupWriteBlocks(e.group_id, cov?.account_id)
    if (isUnmounted) return
    toast(`已解除 ${res.cleared} 条禁言跳过标记`, 'success')
    await loadDirectory(true)
  } catch (err: any) {
    if (!isUnmounted) toast(err?.message || '解除禁言跳过标记失败', 'error')
  } finally {
    clearingWriteBlockKey.value = ''
  }
}

function parseTags(raw: string): string[] {
  return raw
    .split(/[\n,，;；\s]+/)
    .map((s) => s.trim().replace(/^#+/, '').replace(/[\u0000-\u001F\u007F]/g, '').trim())
    .filter(Boolean)
}

function openMetaEditor(e: GroupDirectoryEntry) {
  editingEntry.value = e
  editTagsDraft.value = (e.tags || []).join(', ')
  editNoteDraft.value = e.note || ''
}

async function saveMetaEditor() {
  const target = editingEntry.value
  if (!target || tagMutationBusy.value) return
  const tags = parseTags(editTagsDraft.value)
  if (editTagsDraft.value.trim() && tags.length === 0) {
    return toast('群组标签格式无效（请勿仅包含 #、分隔符或控制字符；如需清空标签请留空）', 'error')
  }
  savingMeta.value = true
  try {
    const ann = await api.saveGroupMeta(target.group_id, {
      tags,
      note: editNoteDraft.value.trim(),
    })
    if (isUnmounted) return
    target.tags = ann.tags
    target.note = ann.note
    if (editingEntry.value?.group_id === target.group_id) {
      editingEntry.value = null
    }
    await loadDirectory(true)
    if (!isUnmounted) toast('群组标签与备注已保存', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '保存群组标注失败', 'error')
  } finally {
    if (!isUnmounted) savingMeta.value = false
  }
}

async function applyBatchTags() {
  if (tagMutationBusy.value) return
  const ids = selectedEntries.value.map((e) => e.group_id)
  if (ids.length === 0) return toast('请先勾选需要打标的群组', 'error')
  const tags = parseTags(batchTagsText.value)
  if (batchTagsText.value.trim() && tags.length === 0) {
    return toast('群组标签格式无效（请勿仅包含 #、分隔符或控制字符；如需清空请留空后使用覆盖模式）', 'error')
  }
  if (batchTagMode.value !== 'set' && tags.length === 0) {
    return toast('请输入至少一个标签名称', 'error')
  }
  batchBusy.value = true
  try {
    if (batchTagMode.value === 'set' && tags.length === 0) {
      const ok = await askConfirm({
        title: '确认清空所选群组业务标签',
        message: `当前标签输入为空，使用「覆盖标签」模式将清空已勾选的 ${ids.length} 个群组的全部业务标签（群备注保留）。确认执行？`,
        confirmText: '确认清空标签',
        danger: true,
      })
      if (!ok || isUnmounted) return
    }
    const res = await api.batchUpdateGroupTags({
      group_ids: ids,
      mode: batchTagMode.value,
      tags,
    })
    if (isUnmounted) return
    toast(`已更新 ${res.updated} 个群组的标签`, 'success')
    batchTagsText.value = ''
    await loadDirectory(true)
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '批量更新群标签失败', 'error')
  } finally {
    if (!isUnmounted) batchBusy.value = false
  }
}

/** 挑选覆盖某群的最健康且当前已分配群数最少的账号（优先「可用」+ 可发言），防跨号撞车与单号过载。 */
function pickBalancedAccount(
  entry: GroupDirectoryEntry,
  requirePost: boolean,
  accLoad: Map<string, number>,
): GroupCoverageAccount | null {
  const candidates = requirePost
    ? entry.covered_accounts.filter((c) => c.can_post && !isAccountUnavailable(c.status))
    : entry.covered_accounts
  if (candidates.length === 0) return null
  const rank = (c: GroupCoverageAccount) =>
    c.status === '可用' ? 0 : !isAccountUnavailable(c.status) ? 1 : 2
  let best = candidates[0]
  let bestRank = rank(best)
  let bestLoad = accLoad.get(best.account_id) || 0
  for (let i = 1; i < candidates.length; i++) {
    const cur = candidates[i]
    const r = rank(cur)
    const l = accLoad.get(cur.account_id) || 0
    if (r < bestRank || (r === bestRank && l < bestLoad)) {
      best = cur
      bestRank = r
      bestLoad = l
    }
  }
  return best
}

function sendSelectedToBroadcast() {
  const { targets, skippedNoPost, accountCount, maxPerAccount } = buildAntiCollisionTargets()
  if (targets.length === 0) {
    return toast('所选群组均无具备发言权限的健康账号', 'info')
  }
  store.broadcastDraftTargets = targets
  toast(
    `已按「防撞车 + 均衡分摊」带入 ${targets.length} 个可发目标至批量群发（分摊至 ${accountCount} 个号，单号最多 ${maxPerAccount} 群${
      skippedNoPost > 0 ? `，跳过只读/禁言/无健康号群 ${skippedNoPost} 个` : ''
    }）`,
    'success',
  )
  emit('navigate', 'broadcast')
}

function sendSelectedToScrape() {
  const src = (selectedEntries.value.length > 0 ? selectedEntries.value : filtered.value).filter(
    (e) => !e.is_broadcast,
  )
  if (src.length === 0) {
    return toast('所选条目中没有可采集成员的群聊（频道不支持采集普通成员）', 'info')
  }
  // 统计覆盖最多所选群组的同一读取账号，便于多群合并去重采集
  const accCounts = new Map<string, number>()
  for (const e of src) {
    for (const c of e.covered_accounts) {
      if (isAccountUnavailable(c.status)) continue
      accCounts.set(c.account_id, (accCounts.get(c.account_id) || 0) + 1)
    }
  }
  const bestAccId = Array.from(accCounts.entries()).sort((a, b) => b[1] - a[1])[0]?.[0]
  if (!bestAccId) return toast('没有可用的读取账号覆盖这些群组', 'info')

  const picked: BroadcastTarget[] = []
  for (const e of src) {
    const cov = e.covered_accounts.find((c) => c.account_id === bestAccId)
    if (!cov) continue
    picked.push({
      account_id: cov.account_id,
      account_label: cov.account_label,
      group_id: e.group_id,
      group_title: e.title,
      group_type: e.group_type,
      access_hash: cov.access_hash,
      peer_kind: e.peer_kind,
    })
    if (picked.length >= 20) break
  }
  store.leadScrapeDraftGroups = picked
  toast(`已带入 ${picked.length} 个群聊至「线索 CRM」多群合并采集`, 'success')
  emit('navigate', 'leads')
}

const publicLinksInScope = computed(() => {
  const src = selectedEntries.value.length > 0 ? selectedEntries.value : filtered.value
  const links: string[] = []
  const seen = new Set<string>()
  for (const e of src) {
    const uname = (e.username || '').trim().replace(/^@/, '')
    if (!uname) continue
    const key = uname.toLowerCase()
    if (seen.has(key)) continue
    seen.add(key)
    links.push(`https://t.me/${uname}`)
  }
  return links
})

async function copyBoostLink(url: string) {
  if (!url) return
  try {
    await navigator.clipboard.writeText(url)
    toast('已复制官方助力直链（t.me/boost/...）', 'success')
  } catch {
    toast('复制失败，请检查剪贴板权限', 'error')
  }
}

async function copyPublicLinks() {
  const links = publicLinksInScope.value
  if (links.length === 0) {
    return toast('当前范围内没有带公开 @username 的群组或频道', 'info')
  }
  const text = links.join('\n')
  try {
    await navigator.clipboard.writeText(text)
    toast(`已复制 ${links.length} 条公开群/频道链接`, 'success')
  } catch {
    const ta = document.createElement('textarea')
    ta.value = text
    ta.style.position = 'fixed'
    ta.style.opacity = '0'
    document.body.appendChild(ta)
    ta.select()
    const ok = document.execCommand('copy')
    document.body.removeChild(ta)
    if (ok) toast(`已复制 ${links.length} 条公开群/频道链接`, 'success')
    else toast('复制失败，请检查浏览器剪贴板权限', 'error')
  }
}

function sendSelectedToJoinGroups() {
  const src = selectedEntries.value.length > 0 ? selectedEntries.value : filtered.value
  const links: string[] = []
  const seen = new Set<string>()
  let skippedPrivate = 0
  for (const e of src) {
    const uname = (e.username || '').trim().replace(/^@/, '')
    if (!uname) {
      skippedPrivate += 1
      continue
    }
    const key = uname.toLowerCase()
    if (seen.has(key)) continue
    seen.add(key)
    links.push(`https://t.me/${uname}`)
  }
  if (links.length === 0) {
    return toast('所选群组均无公开 @username（私有群无法生成直加链接，请在批量加群使用「从主号同步」或私有邀请链）', 'info')
  }
  store.joinGroupsDraftLinks = links.join('\n')
  toast(
    `已提取 ${links.length} 条公开群链接至「批量加群」${
      skippedPrivate > 0 ? `（跳过无 @username 私有群 ${skippedPrivate} 个）` : ''
    }`,
    'success',
  )
  emit('navigate', 'join')
}

function rateBadgeClass(e: GroupDirectoryEntry): string {
  if (e.success_rate_pct === null || e.success_rate_pct === undefined) return 'badge-gray'
  if (e.success_rate_pct >= 80) return 'badge-green'
  if (e.success_rate_pct >= 60) return 'badge-amber'
  return 'badge-red'
}

async function copySingleGroupLink(username: string) {
  const clean = username.trim().replace(/^@/, '')
  if (!clean) return
  const link = `https://t.me/${clean}`
  try {
    await navigator.clipboard.writeText(link)
    toast(`已复制公开群链接 ${link}`, 'success')
  } catch {
    toast('复制失败，请检查浏览器剪贴板权限', 'error')
  }
}

async function copyGroupId(groupId: number) {
  const txt = String(groupId)
  try {
    await navigator.clipboard.writeText(txt)
    toast(`已复制群组 ID：${txt}`, 'success')
  } catch {
    toast('复制失败，请检查浏览器剪贴板权限', 'error')
  }
}

/** 选择重合群精简时的最佳保留账号（优先群主与业务绑定账号保护，其次按健康度 + 当前保留群数最少均衡保留，防单号垄断）。 */
function pickKeeperAccount(
  entry: GroupDirectoryEntry,
  keeperLoad: Map<string, number>,
): GroupCoverageAccount | null {
  const list = entry.covered_accounts
  if (list.length === 0) return null
  const isProtected = (c: GroupCoverageAccount) =>
    protectedPairReasonsMap.value.has(`${c.account_id}:${entry.group_id}`)
  const tier = (c: GroupCoverageAccount) => {
    // 失效/冻结号（即便为群主）永远不能作为唯一保留号，否则会把唯一健康号退群导致永久失联
    if (isAccountUnavailable(c.status)) return 6
    if (c.is_creator) return 0
    if (isProtected(c)) return 1
    if (c.can_post && c.status === '可用') return 2
    if (c.status === '可用') return 3
    if (c.can_post) return 4
    return 5
  }
  let best = list[0]
  let bestTier = tier(best)
  let bestLoad = keeperLoad.get(best.account_id) || 0
  for (let i = 1; i < list.length; i++) {
    const cur = list[i]
    const t = tier(cur)
    const l = keeperLoad.get(cur.account_id) || 0
    if (t < bestTier || (t === bestTier && l < bestLoad)) {
      best = cur
      bestTier = t
      bestLoad = l
    }
  }
  return best
}

function toLeaveTarget(entry: GroupDirectoryEntry, cov: GroupCoverageAccount): BroadcastTarget {
  return {
    account_id: cov.account_id,
    account_label: cov.account_label,
    group_id: entry.group_id,
    group_title: entry.title,
    group_type: entry.group_type,
    access_hash: cov.access_hash,
    peer_kind: entry.peer_kind,
  }
}

/** 一键对当前勾选的多个群组批量应用统一安全加固策略（防转发/防挖粉隐成员/反垃圾/入群审批/慢速模式）。 */
async function submitBatchGroupSecurity() {
  if (batchSecBusy.value || selectedEntries.value.length === 0) return
  if (selectedEntries.value.length > 30) {
    return toast('单次批量群安全加固最多勾选 30 个群组，请分批执行', 'error')
  }
  const targets: { account_id: string; group_id: number; access_hash?: string | null; title: string }[] = []
  let skippedNoAcc = 0
  for (const e of selectedEntries.value) {
    const usable = e.covered_accounts.filter((c) => !isAccountUnavailable(c.status))
    const best =
      usable.find((c) => c.is_creator) ||
      usable.find((c) => c.can_post) ||
      usable[0]
    if (!best) {
      skippedNoAcc += 1
      continue
    }
    targets.push({
      account_id: best.account_id,
      group_id: e.group_id,
      access_hash: best.access_hash,
      title: e.title,
    })
  }
  if (targets.length === 0) {
    return toast('所选群组均暂无可用在线覆盖账号可执行安全加固', 'error')
  }
  const settingLabels: Record<string, string> = {
    noforwards: '禁止转发保存 (noforwards)',
    participants_hidden: '防挖粉隐藏成员 (participants_hidden)',
    antispam: '官方激进反垃圾 (antispam)',
    hidden_prehistory: '隐藏历史消息 (hidden_prehistory)',
    join_to_send: '须加群方可发言 (join_to_send)',
    join_request: '全群入群须审批 (join_request)',
    signatures: '频道帖尾署名 (signatures)',
    slowmode: `慢速模式 (${batchSecSlowmodeSecs.value}秒)`,
  }
  const desc =
    batchSecSetting.value === 'slowmode'
      ? settingLabels.slowmode
      : `${batchSecEnabled.value ? '开启' : '关闭'}「${settingLabels[batchSecSetting.value]}」`
  batchSecBusy.value = true
  try {
    const ok = await askConfirm({
      title: `批量群安全加固 (${targets.length} 个群)`,
      message: `即将对所选 ${targets.length} 个群组依次${desc}（优先使用群主/可用号，每群间隔 600ms 防限流${skippedNoAcc > 0 ? `，自动跳过 ${skippedNoAcc} 个无在线号的群` : ''}）。确定执行？`,
      confirmText: `立即加固 (${targets.length})`,
    })
    if (!ok || isUnmounted) return
    batchSecReport.value = null
    const res = await api.batchGroupSecurity({
      targets,
      setting: batchSecSetting.value,
      enabled: batchSecSetting.value === 'slowmode' ? undefined : batchSecEnabled.value,
      slowmode_seconds: batchSecSetting.value === 'slowmode' ? batchSecSlowmodeSecs.value : undefined,
    })
    if (isUnmounted) return
    batchSecReport.value = {
      label: res.label,
      total: res.total,
      succeeded: res.succeeded,
      failed: res.failed,
      results: res.results || [],
    }
    toast(
      `批量群安全加固完成（${res.label}）：成功 ${res.succeeded} / 失败 ${res.failed}`,
      res.succeeded > 0 ? 'success' : 'error',
    )
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '批量群安全加固失败', 'error')
  } finally {
    if (!isUnmounted) batchSecBusy.value = false
  }
}

/** 一键批量退出当前勾选群组的全部非群主、非业务绑定覆盖账号（自动保护群主与角色/搬运/定时在用关系）。 */
async function leaveSelectedGroups() {
  if (leavingBusy.value || refreshingAll.value || selectedEntries.value.length === 0) return
  const targets: BroadcastTarget[] = []
  let skippedCreators = 0
  let skippedProtected = 0
  let skippedInvalid = 0
  for (const e of selectedEntries.value) {
    for (const c of e.covered_accounts) {
      if (c.is_creator) {
        skippedCreators += 1
        continue
      }
      if (protectedPairReasonsMap.value.has(`${c.account_id}:${e.group_id}`)) {
        skippedProtected += 1
        continue
      }
      if (isAccountUnavailable(c.status)) {
        skippedInvalid += 1
        continue
      }
      targets.push(toLeaveTarget(e, c))
    }
  }
  if (targets.length === 0) {
    toast(
      skippedCreators > 0 || skippedProtected > 0
        ? `所选群组均受安全护栏自动保护（群主身份 ${skippedCreators} 条，角色/搬运/定时在用绑定 ${skippedProtected} 条），无可退目标`
        : '所选群组没有可执行的在线覆盖账号',
      'info',
    )
    return
  }
  const selectedGroupCount = selectedEntries.value.length
  leavingBusy.value = true
  try {
    const ok = await askConfirm({
      title: '确认批量退出所选群组',
      message: `将启动后台退群任务，退出已选 ${selectedGroupCount} 个群组下的 ${targets.length} 条账号成员关系（随机间隔 4–10 秒）。${
        skippedCreators > 0 ? `已自动保护跳过 ${skippedCreators} 条群主身份；` : ''
      }${skippedProtected > 0 ? `已自动保护跳过 ${skippedProtected} 条角色/搬运/定时在用绑定关系；` : ''}${
        skippedInvalid > 0 ? `跳过 ${skippedInvalid} 条失效号缓存。` : ''
      }确认继续？`,
      confirmText: '启动批量退群',
      danger: true,
    })
    if (!ok || isUnmounted) return
    const aliveIds = new Set(store.accounts.map((a) => a.id))
    const liveTargets = targets.filter((t) => aliveIds.has(t.account_id))
    if (liveTargets.length === 0) {
      toast('所选账号均已被移除，批量退群已取消', 'info')
      return
    }
    const task = await api.startLeaveTask({
      name: `群资产批量退群 (${selectedGroupCount} 群 / ${liveTargets.length} 条)`,
      targets: liveTargets,
      interval: 4,
      interval_max: 10,
    })
    if (isUnmounted) return
    store.detailTaskId = task.id
    toast(`已启动批量退群任务（共 ${liveTargets.length} 条成员关系）`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '启动批量退群失败', 'error')
  } finally {
    if (!isUnmounted) leavingBusy.value = false
  }
}

/** 多号重合群一键精简：每个重合群仅保留 1 个最佳健康号，其余冗余非群主账号自动退群。 */
async function dedupOverlappingGroups() {
  if (leavingBusy.value || refreshingAll.value) return
  const overlaps = overlapCandidates.value
  if (overlaps.length === 0) {
    toast('当前范围内没有 2 个及以上账号重合覆盖的群组', 'info')
    return
  }
  const targets: BroadcastTarget[] = []
  let keptCount = 0
  let skippedCreators = 0
  let skippedProtected = 0
  let skippedInvalid = 0
  let affectedGroups = 0
  const keeperLoad = new Map<string, number>()
  for (const e of overlaps) {
    const keeper = pickKeeperAccount(e, keeperLoad)
    if (!keeper) continue
    keeperLoad.set(keeper.account_id, (keeperLoad.get(keeper.account_id) || 0) + 1)
    keptCount += 1
    let groupAdded = 0
    for (const c of e.covered_accounts) {
      if (c.account_id === keeper.account_id) continue
      if (c.is_creator) {
        skippedCreators += 1
        continue
      }
      if (protectedPairReasonsMap.value.has(`${c.account_id}:${e.group_id}`)) {
        skippedProtected += 1
        continue
      }
      if (isAccountUnavailable(c.status)) {
        skippedInvalid += 1
        continue
      }
      targets.push(toLeaveTarget(e, c))
      groupAdded += 1
    }
    if (groupAdded > 0) affectedGroups += 1
  }
  if (targets.length === 0) {
    toast(
      skippedProtected > 0
        ? `当前重合群的多账号均被角色矩阵/搬运/定时任务在用保护（共保护 ${skippedProtected} 条在用关系），无需精简`
        : '当前重合群均已仅剩群主或失效号，无需精简',
      'info',
    )
    return
  }
  leavingBusy.value = true
  try {
    const ok = await askConfirm({
      title: '多号重合群精简（每群保留 1 健康号）',
      message: `共扫描 ${overlaps.length} 个重合群：将为每群保留 1 个最健康可发账号（共保留 ${keptCount} 个），并让 ${affectedGroups} 个群中多余的 ${targets.length} 条重复覆盖关系执行退群（间隔 4–10 秒）。${
        skippedCreators > 0 ? `已自动保护 ${skippedCreators} 条群主关系；` : ''
      }${skippedProtected > 0 ? `已自动保护 ${skippedProtected} 条角色/搬运/定时在用关系；` : ''}${
        skippedInvalid > 0 ? `跳过 ${skippedInvalid} 条失效号。` : ''
      }确认执行？`,
      confirmText: '启动重合群精简',
      danger: true,
    })
    if (!ok || isUnmounted) return
    const aliveIds = new Set(store.accounts.map((a) => a.id))
    const liveTargets = targets.filter((t) => aliveIds.has(t.account_id))
    if (liveTargets.length === 0) {
      toast('待精简账号均已被移除，重合群精简已取消', 'info')
      return
    }
    const task = await api.startLeaveTask({
      name: `重合群精简 (${affectedGroups} 群留 1 号，退 ${liveTargets.length} 冗余)`,
      targets: liveTargets,
      interval: 4,
      interval_max: 10,
    })
    if (isUnmounted) return
    store.detailTaskId = task.id
    toast(`已启动重合群精简任务，将自动退出 ${liveTargets.length} 条冗余覆盖`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '启动重合群精简失败', 'error')
  } finally {
    if (!isUnmounted) leavingBusy.value = false
  }
}

/** 将所选或筛选的群组/频道一键带入「频道搬运」作为监听源（含只读频道）或防撞车发布目标。 */
function sendSelectedToRelay(role: 'sources' | 'targets') {
  if (role === 'targets') {
    const { targets, skippedNoPost } = buildAntiCollisionTargets()
    if (targets.length === 0) {
      return toast('所选群组/频道均无具备发言权限的健康账号，无法设为搬运目标', 'info')
    }
    store.relayDraftTargets = targets
    const skipHint = skippedNoPost > 0 ? `（跳过只读 ${skippedNoPost} 个）` : ''
    toast(`已带入 ${targets.length} 个搬运目标至「频道搬运」${skipHint}`, 'success')
    emit('navigate', 'channel_relay')
    return
  }
  const src = selectedEntries.value.length > 0 ? selectedEntries.value : filtered.value
  const list: BroadcastTarget[] = []
  const accLoad = new Map<string, number>()
  for (const e of src) {
    const best = pickBalancedAccount(e, false, accLoad)
    if (!best) continue
    accLoad.set(best.account_id, (accLoad.get(best.account_id) || 0) + 1)
    list.push({
      account_id: best.account_id,
      account_label: best.account_label,
      group_id: e.group_id,
      group_title: e.title,
      group_type: e.group_type,
      access_hash: best.access_hash,
      peer_kind: e.peer_kind,
    })
  }
  if (list.length === 0) {
    return toast('所选群组/频道均无可用健康覆盖账号', 'info')
  }
  store.relayDraftSources = list
  toast(`已带入 ${list.length} 个监听源至「频道搬运」`, 'success')
  emit('navigate', 'channel_relay')
}

/** 将所选或当前筛选的群组及其健康群内账号一键带入「筛号与拉群 → 批量拉人进群」。 */
function sendSelectedToInviteGroup() {
  const scope = selectedEntries.value.length > 0 ? selectedEntries.value : filtered.value
  const groups = scope.filter((g) => g.group_type !== '频道')
  if (groups.length === 0) {
    return toast('所选条目均为纯广播频道，请勾选至少一个普通群或超级群', 'info')
  }
  const groupLines: string[] = []
  const seenGroup = new Set<string>()
  const accIds = new Set<string>()
  for (const g of groups.slice(0, 20)) {
    const token = g.username?.trim()
      ? `@${g.username.trim().replace(/^@+/, '')}`
      : String(g.group_id)
    const key = token.toLowerCase()
    if (!seenGroup.has(key)) {
      seenGroup.add(key)
      groupLines.push(token)
    }
    for (const c of g.covered_accounts || []) {
      if (!isAccountUnavailable(c.status)) accIds.add(c.account_id)
    }
  }
  store.inviteGroupDraftGroups = groupLines.join('\n')
  if (accIds.size > 0) {
    store.inviteGroupDraftAccountIds = Array.from(accIds)
  }
  store.phoneInviteOpenTab = 'invite'
  toast(
    `已带入 ${groupLines.length} 个目标群${accIds.size > 0 ? `及群内 ${accIds.size} 个健康操作号` : ''}至「批量拉人进群」`,
    'success',
  )
  emit('navigate', 'phone_invite')
}

/** 将所选或当前筛选的可发言群组以防撞车配号方式一键带入「账号角色矩阵」（拉群专员 / 气氛活跃员 / 每日信息收集员）。 */
function sendSelectedToAccountRoles(roleType: 'inviter' | 'engager' | 'collector') {
  const { targets, skippedNoPost } = buildAntiCollisionTargets()
  if (targets.length === 0) {
    return toast('所选群组均无具备发言权限的健康账号，无法设为角色目标群', 'info')
  }
  store.rolesDraftTargetGroups = { roleType, targets }
  const roleLabel =
    roleType === 'inviter' ? '拉群专员' : roleType === 'engager' ? '气氛活跃员' : '每日信息收集员'
  const skipHint = skippedNoPost > 0 ? `（跳过只读 ${skippedNoPost} 个）` : ''
  toast(`已防撞车带入 ${targets.length} 个目标群至「账号角色 · ${roleLabel}」${skipHint}`, 'success')
  emit('navigate', 'roles')
}

// 打包生成官方共享文件夹（t.me/addlist/...）弹窗
const showShareFolderModal = ref(false)
const shareFolderAccountId = ref('')
const shareFolderTitle = ref('')
const shareFolderBusy = ref(false)
const shareFolderResultUrl = ref('')
const shareFolderResultCount = ref(0)

const shareFolderScopeEntries = computed(() =>
  selectedEntries.value.length > 0 ? selectedEntries.value : filtered.value,
)

const shareFolderAccountOptions = computed(() => {
  const counts = new Map<string, { label: string; count: number }>()
  for (const e of shareFolderScopeEntries.value) {
    for (const c of e.covered_accounts || []) {
      if (isAccountUnavailable(c.status)) continue
      const prev = counts.get(c.account_id)
      if (prev) prev.count += 1
      else counts.set(c.account_id, { label: c.account_label, count: 1 })
    }
  }
  return Array.from(counts.entries())
    .sort((a, b) => b[1].count - a[1].count)
    .map(([id, info]) => ({
      value: id,
      label: `${info.label}（覆盖所选 ${info.count} 群）`,
      count: info.count,
    }))
})

const shareFolderMatchedGroups = computed(() => {
  if (!shareFolderAccountId.value) return []
  const out: { group_id: number; access_hash: string | null; title: string }[] = []
  for (const e of shareFolderScopeEntries.value) {
    const cov = (e.covered_accounts || []).find((c) => c.account_id === shareFolderAccountId.value)
    if (cov) {
      out.push({ group_id: e.group_id, access_hash: cov.access_hash, title: e.title })
    }
  }
  return out.slice(0, 100)
})

function sliceUtf16Safe(raw: string, maxUnits: number): string {
  if (raw.length <= maxUnits) return raw
  let end = maxUnits
  const code = raw.charCodeAt(end - 1)
  // 避免在 UTF-16 高代理码元处截断 Emoji 导致乱码
  if (code >= 0xd800 && code <= 0xdbff) end -= 1
  return raw.slice(0, Math.max(0, end))
}

function openShareFolderModal() {
  if (shareFolderScopeEntries.value.length === 0) {
    return toast('请先勾选或筛选需要打包的群组/频道', 'info')
  }
  const opts = shareFolderAccountOptions.value
  if (opts.length === 0) {
    return toast('所选群组/频道没有可用的健康覆盖账号', 'error')
  }
  shareFolderAccountId.value = opts[0].value
  shareFolderTitle.value = tagFilter.value ? sliceUtf16Safe(tagFilter.value, 12) || '精选矩阵' : '精选矩阵'
  shareFolderResultUrl.value = ''
  shareFolderResultCount.value = 0
  showShareFolderModal.value = true
}

async function submitExportShareFolder() {
  if (shareFolderBusy.value) return
  const title = shareFolderTitle.value.trim()
  if (!title) return toast('请填写共享文件夹名称（1–12 字符）', 'error')
  if (title.length > 12) return toast('Telegram 共享文件夹名称最长 12 个字符', 'error')
  const matched = shareFolderMatchedGroups.value
  if (matched.length === 0) return toast('所选账号未覆盖任何待打包群组', 'error')
  shareFolderBusy.value = true
  try {
    const res = await api.exportShareFolder(shareFolderAccountId.value, {
      title,
      groups: matched.map((g) => ({ group_id: g.group_id, access_hash: g.access_hash })),
    })
    if (isUnmounted) return
    shareFolderResultUrl.value = res.folder.url
    shareFolderResultCount.value = res.folder.peer_count
    toast(`已生成官方共享文件夹链接（包含 ${res.folder.peer_count} 个群/频道）`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '生成共享文件夹失败（注：部分私密群或未满条件账号可能被 Telegram 限制）', 'error')
  } finally {
    if (!isUnmounted) shareFolderBusy.value = false
  }
}

async function copyShareFolderUrl() {
  if (!shareFolderResultUrl.value) return
  try {
    await navigator.clipboard.writeText(shareFolderResultUrl.value)
    toast('已复制共享文件夹链接（t.me/addlist/...）', 'success')
  } catch {
    toast('复制失败，请手动选中复制', 'error')
  }
}

function bringShareFolderToJoinGroups() {
  if (!shareFolderResultUrl.value) return
  store.joinGroupsDraftLinks = shareFolderResultUrl.value
  store.joinOpenTab = 'join'
  showShareFolderModal.value = false
  toast('已带入共享文件夹链接至「批量加群」，可让其他新号一键全加', 'success')
  emit('navigate', 'join')
}

// 导出当前筛选（或勾选）的群组资产为 UTF-8 BOM CSV（内置 Excel 公式注入防护）。
function exportDirectoryCsv() {
  const src = selectedEntries.value.length > 0 ? selectedEntries.value : filtered.value
  if (src.length === 0) return toast('当前没有可导出的群组资产', 'info')
  const safeCell = (val: unknown): string => {
    const raw = val == null ? '' : String(val)
    const trimmed = raw.replace(/^[ \u00a0]+/, '')
    const needsGuard =
      /^[=@\t\r\n]/.test(trimmed) || (/^[+-]/.test(trimmed) && !/^[+-]\d*$/.test(trimmed))
    const s = needsGuard ? `'${raw}` : raw
    return `"${s.replace(/"/g, '""')}"`
  }
  const header = [
    '群ID',
    '群名称',
    '类型',
    '用户名',
    '链接',
    '成员数',
    '覆盖号数',
    '覆盖账号明细',
    '允许发言',
    '历史成功',
    '历史失败',
    '成功率(%)',
    '业务标签',
    '备注',
  ]
  const rows = src.map((e) => [
    e.group_id,
    e.title,
    e.group_type,
    e.username ? `@${e.username}` : '',
    e.link,
    e.participants_count ?? '',
    e.covered_accounts.length,
    e.covered_accounts
      .map(
        (c) =>
          `${c.account_label}(${c.status}${c.is_creator ? ',群主' : ''}${c.write_blocked_reason ? ',近7日禁言' : c.can_post ? ',可发' : ',只读'})`,
      )
      .join(' | '),
    e.can_post_any ? '是' : '否',
    e.sent_ok,
    e.sent_fail,
    e.success_rate_pct ?? '',
    (e.tags || []).join(','),
    e.note || '',
  ])
  const csv =
    '\uFEFF' + [header.map(safeCell).join(','), ...rows.map((r) => r.map(safeCell).join(','))].join('\r\n')
  const blob = new Blob([csv], { type: 'text/csv;charset=utf-8;' })
  const url = URL.createObjectURL(blob)
  const a = document.createElement('a')
  const stamp = new Date().toISOString().slice(0, 10).replace(/-/g, '')
  a.href = url
  a.download = `group-directory-${stamp}.csv`
  document.body.appendChild(a)
  a.click()
  document.body.removeChild(a)
  setTimeout(() => URL.revokeObjectURL(url), 1000)
  toast(`已导出 ${src.length} 条群组资产 CSV`, 'success')
}
</script>

<template>
  <div class="space-y-3.5">
    <!-- 顶部 KPI 概览卡 -->
    <div class="grid grid-cols-2 gap-2.5 sm:grid-cols-3 lg:grid-cols-6">
      <button
        type="button"
        class="card cursor-pointer p-3.5 text-left transition hover:border-[var(--accent)]"
        :class="scopeFilter === 'all' ? 'ring-1 ring-[var(--accent)]' : ''"
        @click="scopeFilter = 'all'"
      >
        <div class="text-[11.5px] text-[var(--muted)]">去重群资产总数</div>
        <div class="mt-1 tabular-nums text-xl font-bold text-[var(--ink)]">{{ liveSummary.total_groups }}</div>
      </button>
      <button
        type="button"
        class="card cursor-pointer p-3.5 text-left transition hover:border-[var(--accent)]"
        :class="scopeFilter === 'postable' ? 'ring-1 ring-[var(--accent)]' : ''"
        @click="scopeFilter = 'postable'"
      >
        <div class="text-[11.5px] text-[var(--muted)]">允许发言 (Can Post)</div>
        <div class="mt-1 tabular-nums text-xl font-bold text-emerald-700 dark:text-emerald-400">
          {{ liveSummary.postable_groups }}
        </div>
      </button>
      <button
        type="button"
        class="card cursor-pointer p-3.5 text-left transition hover:border-[var(--accent)]"
        :class="scopeFilter === 'overlap' ? 'ring-1 ring-[var(--accent)]' : ''"
        @click="scopeFilter = 'overlap'"
      >
        <div class="text-[11.5px] text-[var(--muted)]">多号重合群 (≥2 号)</div>
        <div class="mt-1 tabular-nums text-xl font-bold text-[var(--accent)]">{{ liveSummary.overlapping_groups }}</div>
      </button>
      <button
        type="button"
        class="card cursor-pointer p-3.5 text-left transition hover:border-[var(--accent)]"
        :class="scopeFilter === 'low_health' ? 'ring-1 ring-[var(--accent)]' : ''"
        @click="scopeFilter = 'low_health'"
      >
        <div class="text-[11.5px] text-[var(--muted)]">低成功率预警 (&lt;60%)</div>
        <div class="mt-1 tabular-nums text-xl font-bold text-rose-600 dark:text-rose-400">
          {{ liveSummary.low_health_groups }}
        </div>
      </button>
      <button
        type="button"
        class="card cursor-pointer p-3.5 text-left transition hover:border-[var(--accent)]"
        :class="scopeFilter === 'write_blocked' ? 'ring-1 ring-rose-500' : ''"
        title="近 7 日在批量群发或活跃角色中被 Telegram 拒绝发言的群组（系统已自动降级避让，点击可筛查并一键解除）"
        @click="scopeFilter = scopeFilter === 'write_blocked' ? 'all' : 'write_blocked'"
      >
        <div class="text-[11.5px] text-[var(--muted)]">近7日禁言拒发</div>
        <div
          class="mt-1 tabular-nums text-xl font-bold"
          :class="liveSummary.write_blocked_groups > 0 ? 'text-rose-600 dark:text-rose-400' : 'text-[var(--ink)]'"
        >
          {{ liveSummary.write_blocked_groups }}
        </div>
      </button>
      <button
        type="button"
        class="card cursor-pointer p-3.5 text-left transition hover:border-[var(--accent)]"
        :class="scopeFilter === 'tagged' ? 'ring-1 ring-[var(--accent)]' : ''"
        @click="scopeFilter = scopeFilter === 'tagged' ? 'all' : 'tagged'"
      >
        <div class="text-[11.5px] text-[var(--muted)]">已打业务标签</div>
        <div class="mt-1 tabular-nums text-xl font-bold text-[var(--ink)]">{{ liveSummary.tagged_groups }}</div>
      </button>
    </div>

    <!-- 主工具栏 + 表格 -->
    <div class="card overflow-hidden">
      <div class="space-y-3 border-b border-[var(--line-subtle)] px-5 py-4">
        <div class="flex flex-wrap items-center justify-between gap-2.5">
          <div class="flex items-center gap-2">
            <FolderKanban class="h-4 w-4 text-[var(--accent)]" />
            <div>
              <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">跨账号群组资产库</h3>
              <p class="text-xs text-[var(--muted)]">
                基于全部受权账号的已加群缓存与历史群发日志聚合，自动识别多号重合群与低成功率死群，支持按群标签防撞车一键建群发。
              </p>
            </div>
          </div>
          <div class="flex flex-wrap items-center gap-2">
            <button
              class="btn btn-xs"
              :disabled="creatingGroup || healthyCreateAccounts.length === 0"
              title="使用指定账号原生创建一个新的超级群组、话题群（Forum）或广播频道"
              @click="openCreateGroupModal"
            >
              <Plus class="h-3 w-3 text-[var(--accent)]" />
              新建群 / 频道
            </button>
            <button
              class="btn btn-xs"
              :disabled="refreshingAll || tagMutationBusy || leavingBusy || savingPreset || store.accounts.length === 0"
              title="并发刷新全部账号的已加群缓存并重新聚合群组资产库"
              @click="syncAllAccountCaches"
            >
              <RefreshCw class="h-3 w-3" :class="{ 'animate-spin': refreshingAll }" />
              {{ refreshingAll ? '同步中…' : '全号同步群缓存' }}
            </button>
            <button
              class="btn btn-primary btn-xs"
              :disabled="filtered.length === 0"
              title="为每个所选群组自动分配 1 个最健康可发账号带入「批量群发」，并自动开启跨号同群防撞车"
              @click="sendSelectedToBroadcast"
            >
              <Send class="h-3 w-3" />
              {{
                selectedEntries.length > 0
                  ? `防撞车带入群发 (${selectedEntries.length})`
                  : `防撞车带入群发 (${filtered.length})`
              }}
            </button>
            <div ref="moreActionsRef" class="relative">
              <button
                type="button"
                class="btn btn-xs"
                :aria-expanded="moreActionsOpen"
                @click="moreActionsOpen = !moreActionsOpen"
              >
                <span>更多操作</span>
                <ChevronDown
                  class="h-3 w-3 opacity-70 transition-transform"
                  :class="moreActionsOpen ? 'rotate-180' : ''"
                />
              </button>
              <div
                v-if="moreActionsOpen"
                class="absolute right-0 top-full z-30 mt-1.5 w-52 rounded-[8px] border border-[var(--line)] bg-[var(--surface)] p-1 shadow-lg"
              >
                <button
                  type="button"
                  class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-xs text-[var(--ink)] transition hover:bg-[var(--surface-hover)] disabled:cursor-not-allowed disabled:opacity-45"
                  :disabled="filtered.length === 0"
                  title="提取所选或当前筛选公开群的 t.me 链接一键带入「批量加群」，快速让新号镜像同步老号群矩阵"
                  @click="moreActionsOpen = false; sendSelectedToJoinGroups()"
                >
                  <UserPlus class="h-3.5 w-3.5 text-[var(--accent)]" />
                  <span>{{ selectedEntries.length > 0 ? `新号同步加群 (${selectedEntries.length})` : '带入批量加群' }}</span>
                </button>
                <button
                  type="button"
                  class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-xs text-[var(--ink)] transition hover:bg-[var(--surface-hover)] disabled:cursor-not-allowed disabled:opacity-45"
                  :disabled="filtered.length === 0"
                  @click="moreActionsOpen = false; sendSelectedToScrape()"
                >
                  <Crosshair class="h-3.5 w-3.5 text-[var(--muted)]" />
                  <span>{{ selectedEntries.length > 0 ? `带入线索采集 (${selectedEntries.length})` : '带入线索采集' }}</span>
                </button>
                  <button
                    type="button"
                    class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-xs text-[var(--ink)] transition hover:bg-[var(--surface-hover)] disabled:cursor-not-allowed disabled:opacity-45"
                    :disabled="filtered.length === 0"
                    title="将所选群组与群内健康操作号一键带入「筛号与拉群 → 批量拉人进群」工作台"
                    @click="moreActionsOpen = false; sendSelectedToInviteGroup()"
                  >
                    <UserPlus class="h-3.5 w-3.5 text-sky-600 dark:text-sky-400" />
                    <span>{{ selectedEntries.length > 0 ? `带入批量拉人进群 (${selectedEntries.length})` : '带入批量拉人进群' }}</span>
                  </button>
                  <button
                    type="button"
                    class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-xs text-[var(--ink)] transition hover:bg-[var(--surface-hover)] disabled:cursor-not-allowed disabled:opacity-45"
                    :disabled="filtered.length === 0"
                    title="按负载均衡防撞车配号，将所选群一键带入「账号角色 · 拉群专员」作为定时拉人群"
                    @click="moreActionsOpen = false; sendSelectedToAccountRoles('inviter')"
                  >
                    <UserCheck class="h-3.5 w-3.5 text-sky-600 dark:text-sky-400" />
                    <span>{{ selectedEntries.length > 0 ? `设为拉群专员目标 (${selectedEntries.length})` : '带入角色：拉群目标群' }}</span>
                  </button>
                  <button
                    type="button"
                    class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-xs text-[var(--ink)] transition hover:bg-[var(--surface-hover)] disabled:cursor-not-allowed disabled:opacity-45"
                    :disabled="filtered.length === 0"
                    title="按负载均衡防撞车配号，将所选可发言群一键带入「账号角色 · 气氛活跃员」负责暖群互动"
                    @click="moreActionsOpen = false; sendSelectedToAccountRoles('engager')"
                  >
                    <UserCheck class="h-3.5 w-3.5 text-emerald-600 dark:text-emerald-400" />
                    <span>{{ selectedEntries.length > 0 ? `设为暖群活跃目标 (${selectedEntries.length})` : '带入角色：气氛活跃群' }}</span>
                  </button>
                  <button
                    type="button"
                    class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-xs text-[var(--ink)] transition hover:bg-[var(--surface-hover)] disabled:cursor-not-allowed disabled:opacity-45"
                    :disabled="filtered.length === 0"
                    title="按负载均衡防撞车配号，将所选可发言群/频道一键带入「账号角色 · 每日信息收集员」作为日报发布群"
                    @click="moreActionsOpen = false; sendSelectedToAccountRoles('collector')"
                  >
                    <UserCheck class="h-3.5 w-3.5 text-[var(--accent)]" />
                    <span>{{ selectedEntries.length > 0 ? `设为每日早报发布群 (${selectedEntries.length})` : '带入角色：早报发布群' }}</span>
                  </button>
                  <button
                    type="button"
                    class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-xs text-[var(--ink)] transition hover:bg-[var(--surface-hover)] disabled:cursor-not-allowed disabled:opacity-45"
                    :disabled="filtered.length === 0"
                    title="将所选群组/频道（含只读频道）一键带入「频道搬运」作为监听源"
                    @click="moreActionsOpen = false; sendSelectedToRelay('sources')"
                  >
                    <Repeat class="h-3.5 w-3.5 text-[var(--accent)]" />
                    <span>{{ selectedEntries.length > 0 ? `设为搬运源 (${selectedEntries.length})` : '带入频道搬运源' }}</span>
                  </button>
                  <button
                    type="button"
                    class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-xs text-[var(--ink)] transition hover:bg-[var(--surface-hover)] disabled:cursor-not-allowed disabled:opacity-45"
                    :disabled="filtered.length === 0"
                    title="将所选可发言群组/频道按防撞车分配一键带入「频道搬运」作为发布目标"
                    @click="moreActionsOpen = false; sendSelectedToRelay('targets')"
                  >
                    <Repeat class="h-3.5 w-3.5 text-emerald-600 dark:text-emerald-400" />
                    <span>{{ selectedEntries.length > 0 ? `设为搬运目标 (${selectedEntries.length})` : '带入频道搬运目标' }}</span>
                  </button>
                  <button
                    type="button"
                    class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-xs text-[var(--ink)] transition hover:bg-[var(--surface-hover)] disabled:cursor-not-allowed disabled:opacity-45"
                    :disabled="filtered.length === 0"
                    title="将所选群组/频道一键打包为官方 Telegram 共享文件夹链接（t.me/addlist/...），对外分发或新号一键批量全加"
                    @click="moreActionsOpen = false; openShareFolderModal()"
                  >
                    <FolderKanban class="h-3.5 w-3.5 text-[var(--accent)]" />
                    <span>打包共享文件夹 (addlist)</span>
                  </button>
                  <button
                    type="button"
                    class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-xs text-[var(--ink)] transition hover:bg-[var(--surface-hover)] disabled:cursor-not-allowed disabled:opacity-45"
                    :disabled="filtered.length === 0 || refreshingAll"
                    title="按「每群 1 健康可发号防撞车」保存为可复用群发目标预设，供批量群发或定时群发一键调用"
                    @click="moreActionsOpen = false; openSavePresetModal()"
                  >
                    <BookmarkPlus class="h-3.5 w-3.5 text-[var(--muted)]" />
                    <span>存为群发目标预设</span>
                  </button>
                  <div class="my-1 border-t border-[var(--line-subtle)]" />
                  <button
                    type="button"
                    class="flex w-full cursor-pointer items-center justify-between gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-xs text-[var(--ink)] transition hover:bg-[var(--surface-hover)] disabled:cursor-not-allowed disabled:opacity-45"
                    :disabled="leavingBusy || refreshingAll || overlapCandidates.length === 0"
                  title="对多号重合群仅保留 1 个最健康可发账号，其余冗余非群主账号自动退群防撞车"
                  @click="moreActionsOpen = false; dedupOverlappingGroups()"
                >
                  <span class="flex items-center gap-2">
                    <Scissors class="h-3.5 w-3.5 text-amber-500" />
                    <span>重合群精简</span>
                  </span>
                  <span class="tabular-nums text-[11px] text-[var(--muted)]">{{ overlapCandidates.length }}</span>
                </button>
                <button
                  type="button"
                  class="flex w-full cursor-pointer items-center justify-between gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-xs text-[var(--ink)] transition hover:bg-[var(--surface-hover)] disabled:cursor-not-allowed disabled:opacity-45"
                  :disabled="publicLinksInScope.length === 0"
                  title="复制所选或当前筛选公开群/频道的去重 t.me 链接到剪贴板"
                  @click="moreActionsOpen = false; copyPublicLinks()"
                >
                  <span class="flex items-center gap-2">
                    <Copy class="h-3.5 w-3.5 text-[var(--muted)]" />
                    <span>复制公开链接</span>
                  </span>
                  <span class="tabular-nums text-[11px] text-[var(--muted)]">{{ publicLinksInScope.length }}</span>
                </button>
                <button
                  type="button"
                  class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-xs text-[var(--ink)] transition hover:bg-[var(--surface-hover)] disabled:cursor-not-allowed disabled:opacity-45"
                  :disabled="filtered.length === 0"
                  title="导出当前筛选或勾选的群组资产为 Excel 友好 CSV"
                  @click="moreActionsOpen = false; exportDirectoryCsv()"
                >
                  <Download class="h-3.5 w-3.5 text-[var(--muted)]" />
                  <span>{{ selectedEntries.length > 0 ? `导出选中 CSV (${selectedEntries.length})` : '导出全部筛选 CSV' }}</span>
                </button>
              </div>
            </div>
          </div>
        </div>

        <div class="flex flex-wrap items-center justify-between gap-2">
          <div class="flex flex-wrap items-center gap-2">
            <div class="relative">
              <Search class="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
              <input
                v-model="search"
                class="input !w-56 !py-1 !pl-8 !pr-7 !text-xs"
                placeholder="搜群名称 / @用户名 / ID / 备注…"
              />
              <button
                v-if="search"
                type="button"
                class="absolute right-2 top-1/2 -translate-y-1/2 rounded p-0.5 text-[var(--muted)] hover:text-[var(--ink)]"
                title="清除搜索词"
                @click="search = ''"
              >
                <X class="h-3.5 w-3.5" />
              </button>
            </div>
            <AppSelect
              v-model="scopeFilter"
              :options="[
                { value: 'all', label: '全部群组/频道' },
                { value: 'postable', label: '仅可发言' },
                { value: 'overlap', label: '多号重合 (≥2号)' },
                { value: 'bound', label: `业务在用 (${groupProtectedReasonsMap.size})` },
                { value: 'groups', label: '仅群聊' },
                { value: 'channels', label: '仅频道' },
                { value: 'forum', label: '仅话题群 (Forum)' },
                { value: 'low_health', label: '低成功率 (<60%)' },
                { value: 'write_blocked', label: `近7日禁言拒发 (${liveSummary.write_blocked_groups})` },
                { value: 'tagged', label: '已打业务标签' },
                { value: 'untagged', label: '尚未打标' },
              ]"
              size="xs"
              fit
            />
            <AppSelect
              v-model="sortBy"
              :options="[
                { value: 'coverage', label: '按覆盖号数排序' },
                { value: 'members', label: '按成员人数排序' },
                { value: 'sent', label: '按历史发送量排序' },
                { value: 'rate', label: '按发送成功率排序' },
              ]"
              size="xs"
              fit
            />
            <button class="btn btn-xs" :disabled="loading" @click="loadDirectory(false)">
              <RefreshCw class="h-3 w-3" :class="{ 'animate-spin': loading }" />
              刷新
            </button>
            <button v-if="hasActiveFilters" class="btn btn-ghost btn-xs" @click="resetFilters">
              重置筛选
            </button>
          </div>
          <div class="flex items-center gap-2 text-xs text-[var(--muted)]">
            <button
              v-if="filtered.length > pageRows.length && selectedEntries.length < filtered.length"
              type="button"
              class="cursor-pointer font-medium text-[var(--accent)] hover:underline"
              @click="selectAllFiltered"
            >
              全选筛选结果 ({{ filtered.length }})
            </button>
            <span class="tabular-nums">
              展示 {{ filtered.length }} / {{ liveEntries.length }} 个群资产
            </span>
          </div>
        </div>

        <!-- 群业务标签快捷芯片 -->
        <div
          v-if="allTagsWithCounts.length > 0"
          class="flex flex-wrap items-center gap-1.5 border-t border-[var(--line-subtle)] pt-2.5 text-xs"
        >
          <span class="text-[11.5px] font-medium text-[var(--muted)]">群标签：</span>
          <button
            type="button"
            class="cursor-pointer rounded-[4px] px-2 py-0.5 text-[11.5px] font-medium transition-colors"
            :class="
              tagFilter === ''
                ? 'bg-[var(--ink-field)] text-[var(--ink-field-text)]'
                : 'bg-[var(--surface-alt)] text-[var(--ink-secondary)] hover:bg-[var(--surface-hover)]'
            "
            @click="tagFilter = ''"
          >
            全部
          </button>
          <button
            v-for="t in allTagsWithCounts"
            :key="t.tag"
            type="button"
            class="cursor-pointer rounded-[4px] px-2 py-0.5 text-[11.5px] font-medium transition-colors"
            :class="
              tagFilter === t.tag
                ? 'bg-[var(--accent)] text-[var(--accent-ink)]'
                : 'bg-[var(--surface-alt)] text-[var(--ink-secondary)] hover:bg-[var(--surface-hover)]'
            "
            @click="tagFilter = tagFilter === t.tag ? '' : t.tag"
          >
            #{{ t.tag }} <span class="tabular-nums opacity-75">({{ t.count }})</span>
          </button>
          <button
            type="button"
            class="ml-auto inline-flex cursor-pointer items-center gap-1 rounded-[4px] border border-[var(--line-subtle)] bg-[var(--surface)] px-2 py-0.5 text-[11px] font-medium text-[var(--muted)] transition hover:border-[var(--accent)] hover:text-[var(--accent)]"
            title="跨页重命名、合并重复群标签或全库移除过期群标签"
            @click="openGroupTagManager"
          >
            <Tag class="h-3 w-3" />
            管理标签
          </button>
        </div>

        <!-- 多选批量打标栏 -->
        <div
          v-if="selectedEntries.length > 0"
          class="flex flex-wrap items-center gap-2 rounded-[6px] bg-[var(--accent-soft)] px-3 py-2 text-xs"
        >
          <span class="font-semibold text-[var(--accent)] tabular-nums">
            已选 {{ selectedEntries.length }} 个群<template v-if="selectedIds.size > selectedEntries.length">（另有 {{ selectedIds.size - selectedEntries.length }} 个在筛选外）</template>：
          </span>
          <AppSelect
            v-model="batchTagMode"
            :options="[
              { value: 'add', label: '追加标签' },
              { value: 'set', label: '覆盖标签' },
              { value: 'remove', label: '移除标签' },
            ]"
            size="xs"
            surface="card"
            fit
          />
          <input
            v-model="batchTagsText"
            class="input !w-48 !bg-[var(--surface)] !py-1 !text-xs"
            placeholder="输入标签，逗号分隔（如：币圈高活）"
            @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); applyBatchTags() } }"
          />
          <button class="btn btn-primary btn-xs" :disabled="tagMutationBusy" @click="applyBatchTags">
            <Tag class="h-3 w-3" />
            {{ batchBusy ? '更新中…' : '应用群标签' }}
          </button>
          <button
            class="btn btn-xs"
            :class="batchSecOpen ? 'border-[var(--accent)] text-[var(--accent)]' : ''"
            :disabled="batchSecBusy"
            title="一键对勾选的多个群组批量开启/关闭防转发、隐藏成员、官方反垃圾、入群审批或慢速模式"
            @click="batchSecOpen = !batchSecOpen"
          >
            <Shield class="h-3 w-3 text-emerald-600" />
            批量群安全策略
          </button>
          <button
            v-if="selectedWriteBlockedEntries.length > 0"
            class="btn btn-xs text-rose-600 dark:text-rose-400"
            :disabled="batchClearingWriteBlocks || Boolean(clearingWriteBlockKey)"
            title="一次性解除所选群组的近 7 日禁言/拒发跳过标记"
            @click="batchClearSelectedWriteBlocks"
          >
            {{ batchClearingWriteBlocks ? '解除中…' : `解除禁言跳过 (${selectedWriteBlockedEntries.length}群)` }}
          </button>
          <button
            class="btn btn-danger btn-xs"
            :disabled="leavingBusy || refreshingAll"
            title="批量退出所选群组的全部非群主覆盖账号（群主身份自动跳过保护）"
            @click="leaveSelectedGroups"
          >
            <LogOut class="h-3 w-3" />
            {{ leavingBusy ? '启动中…' : '一键退选定群' }}
          </button>
          <button class="btn btn-ghost btn-xs ml-auto" @click="selectedIds = new Set(); batchSecOpen = false">取消勾选</button>
        </div>

        <!-- 多群一键批量安全加固配置抽屉 -->
        <div
          v-if="selectedEntries.length > 0 && batchSecOpen"
          class="space-y-2.5 rounded-[8px] border border-emerald-300/60 bg-emerald-50/50 p-3 text-xs dark:border-emerald-500/30 dark:bg-emerald-500/10"
        >
          <div class="flex flex-wrap items-center justify-between gap-2">
            <span class="font-semibold text-[var(--ink)]">
              多群一键安全策略加固（已选 {{ selectedEntries.length }} 个群，单批上限 30，自动优先用群主号）
            </span>
            <button type="button" class="btn btn-ghost btn-xs" @click="batchSecOpen = false">
              <X class="h-3 w-3" />
            </button>
          </div>
          <div class="flex flex-wrap items-center gap-2">
            <AppSelect
              v-model="batchSecSetting"
              :options="[
                { value: 'noforwards', label: '禁止转发与保存内容 (noforwards)' },
                { value: 'participants_hidden', label: '防挖粉隐藏成员列表 (participants_hidden)' },
                { value: 'antispam', label: '官方激进反垃圾 (antispam)' },
                { value: 'join_to_send', label: '须加群方可发言 (join_to_send)' },
                { value: 'join_request', label: '全群入群须审批 (join_request)' },
                { value: 'hidden_prehistory', label: '隐藏新成员入群前历史 (hidden_prehistory)' },
                { value: 'signatures', label: '广播频道管理员署名 (signatures)' },
                { value: 'slowmode', label: '超级群慢速模式 (SlowMode)' },
              ]"
              size="xs"
              surface="card"
              fit
            />
            <AppSelect
              v-if="batchSecSetting === 'slowmode'"
              v-model="batchSecSlowmodeSecs"
              :options="[
                { value: 0, label: '关闭慢速 (0s)' },
                { value: 10, label: '10 秒 / 条' },
                { value: 30, label: '30 秒 / 条' },
                { value: 60, label: '1 分钟 / 条' },
                { value: 300, label: '5 分钟 / 条' },
                { value: 900, label: '15 分钟 / 条' },
                { value: 3600, label: '1 小时 / 条' },
              ]"
              size="xs"
              surface="card"
              fit
            />
            <AppSelect
              v-else
              v-model="batchSecEnabled"
              :options="[
                { value: true, label: '统一开启' },
                { value: false, label: '统一关闭' },
              ]"
              size="xs"
              surface="card"
              fit
            />
            <button
              type="button"
              class="btn btn-primary btn-xs"
              :disabled="batchSecBusy"
              @click="submitBatchGroupSecurity"
            >
              <Shield class="h-3 w-3" />
              {{ batchSecBusy ? '正在串行加固中…' : `立即应用至 ${selectedEntries.length} 个群` }}
            </button>
          </div>
          <div
            v-if="batchSecReport"
            class="space-y-1 rounded border border-[var(--line-subtle)] bg-[var(--surface)] p-2.5 text-[11px]"
          >
            <div class="font-medium text-[var(--ink)]">
              执行报告（{{ batchSecReport.label }}）：成功 {{ batchSecReport.succeeded }} / 失败 {{ batchSecReport.failed }}
            </div>
            <div class="max-h-32 space-y-0.5 overflow-y-auto">
              <div
                v-for="r in batchSecReport.results"
                :key="r.group_id"
                class="flex items-center justify-between gap-2"
                :class="r.ok ? 'text-emerald-700 dark:text-emerald-300' : 'text-rose-600 dark:text-rose-400'"
              >
                <span class="truncate">{{ r.title }} ({{ r.group_id }})</span>
                <span class="shrink-0">{{ r.ok ? `✓ ${r.message}` : `✗ ${r.message}` }}</span>
              </div>
            </div>
          </div>
        </div>
      </div>

      <div class="table-wrap max-h-[560px] overflow-y-auto">
        <div v-if="loading && entries.length === 0" class="py-12 text-center text-xs text-[var(--muted)]">
          正在聚合全站群组资产…
        </div>
        <table v-else class="data-table">
          <thead>
            <tr>
              <th class="w-9">
                <input
                  type="checkbox"
                  :checked="allPageSelected"
                  title="全选/取消当前页"
                  @change="toggleCurrentPage"
                />
              </th>
              <th>群组 / 频道</th>
              <th>规模与权限</th>
              <th>覆盖账号</th>
              <th>历史群发健康度</th>
              <th>业务标签与备注</th>
              <th class="w-24 text-right">操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-if="filtered.length === 0">
              <td colspan="7" class="py-14 text-center text-xs text-[var(--muted)]">
                <div class="flex flex-col items-center justify-center gap-2">
                  <span>
                    {{
                      liveEntries.length === 0
                        ? '暂无已缓存的群组资产，请先在账号管理或点击右上角「全号同步群缓存」拉取各账号已加群列表。'
                        : '当前筛选条件下没有匹配的群组资产。'
                    }}
                  </span>
                  <button
                    v-if="liveEntries.length > 0 && hasActiveFilters"
                    type="button"
                    class="btn btn-xs"
                    @click="resetFilters"
                  >
                    重置筛选
                  </button>
                </div>
              </td>
            </tr>
            <tr v-for="e in pageRows" :key="e.group_id">
              <td>
                <input
                  type="checkbox"
                  :checked="selectedIds.has(e.group_id)"
                  @change="toggleRow(e.group_id)"
                />
              </td>
              <td>
                <div class="flex items-start gap-2.5">
                  <EntityAvatar
                    :kind="e.is_broadcast ? 'channel' : 'group'"
                    :seed="e.group_id"
                    :alt="e.title"
                    size="sm"
                    class="mt-0.5"
                  />
                  <div class="min-w-0 flex-1">
                    <div class="flex flex-wrap items-center gap-1.5">
                      <span class="text-xs font-semibold text-[var(--ink)]">{{ e.title }}</span>
                      <span class="badge badge-gray !text-[10.5px]">{{ e.group_type }}</span>
                      <span v-if="e.is_forum" class="badge badge-blue !text-[10px]">话题群</span>
                      <span
                        v-if="groupProtectedReasonsMap.get(e.group_id)?.length"
                        class="rounded bg-violet-500/15 px-1.5 py-0.5 text-[10px] font-semibold text-violet-700 dark:text-violet-300"
                        :title="`该群已被在用业务绑定保护：${groupProtectedReasonsMap.get(e.group_id)?.join('、')}`"
                      >
                        业务绑定
                      </span>
                    </div>
                    <div class="mono mt-0.5 flex flex-wrap items-center gap-1 text-[11px] text-[var(--muted)]">
                  <template v-if="e.username">
                    <span class="text-[var(--accent)]">@{{ e.username }}</span>
                    <button
                      type="button"
                      class="inline-flex h-4 w-4 items-center justify-center rounded text-[var(--muted)] transition hover:bg-[var(--surface-hover)] hover:text-[var(--accent)]"
                      :title="`复制公开链接 https://t.me/${e.username}`"
                      @click="copySingleGroupLink(e.username)"
                    >
                      <Copy class="h-2.5 w-2.5" />
                    </button>
                    <span>·</span>
                  </template>
                  <button
                    type="button"
                    class="cursor-pointer rounded px-0.5 transition hover:bg-[var(--surface-hover)] hover:text-[var(--accent)]"
                    :title="`点击复制群组 ID：${e.group_id}`"
                    @click="copyGroupId(e.group_id)"
                  >
                    ID {{ e.group_id }}
                  </button>
                    </div>
                  </div>
                </div>
              </td>
              <td>
                <div class="tabular-nums text-xs font-medium text-[var(--ink)]">
                  {{ e.participants_count != null ? `${e.participants_count.toLocaleString()} 人` : '人数未知' }}
                </div>
                <div class="mt-0.5 flex flex-wrap items-center gap-1">
                  <span
                    class="badge !text-[10.5px]"
                    :class="e.can_post_any ? 'badge-green' : 'badge-gray'"
                  >
                    {{ e.can_post_any ? '允许发言' : '只读/禁言' }}
                  </span>
                  <button
                    v-if="groupWriteBlockedAccounts(e).length > 0"
                    type="button"
                    class="cursor-pointer rounded bg-rose-500/15 px-1.5 py-0.5 text-[10px] font-semibold text-rose-700 transition hover:bg-rose-500/25 disabled:opacity-50 dark:text-rose-300"
                    :disabled="clearingWriteBlockKey === `${e.group_id}:*`"
                    :title="groupWriteBlockTooltip(e)"
                    @click="clearGroupWriteBlock(e)"
                  >
                    禁言跳过 {{ groupWriteBlockedAccounts(e).length }} 号
                  </button>
                </div>
              </td>
              <td>
                <button
                  type="button"
                  class="badge cursor-pointer tabular-nums transition hover:opacity-80"
                  :class="e.covered_accounts.length >= 2 ? 'badge-blue' : 'badge-gray'"
                  title="点击查看覆盖该群的全部账号明细"
                  @click="inspectEntry = e"
                >
                  <Users class="mr-1 inline h-3 w-3" />
                  {{ e.covered_accounts.length }} 个号
                </button>
              </td>
              <td class="tabular-nums text-xs">
                <template v-if="e.sent_ok + e.sent_fail > 0">
                  <div class="flex items-center gap-1.5">
                    <span class="badge" :class="rateBadgeClass(e)">
                      {{ e.success_rate_pct }}%
                    </span>
                    <span class="text-[11px] text-[var(--muted)]">
                      {{ e.sent_ok }}成 / {{ e.sent_fail }}败
                    </span>
                  </div>
                </template>
                <span v-else class="text-[11.5px] text-[var(--muted)]">暂无发送记录</span>
              </td>
              <td class="max-w-[240px]">
                <div class="flex flex-wrap items-center gap-1">
                  <button
                    v-for="tg in (e.tags || [])"
                    :key="tg"
                    type="button"
                    class="badge badge-amber cursor-pointer !text-[10.5px] transition hover:opacity-80"
                    :title="`点击按群标签 #${tg} 筛选`"
                    @click="tagFilter = tagFilter === tg ? '' : tg"
                  >
                    #{{ tg }}
                  </button>
                  <span v-if="e.note" class="truncate text-xs text-[var(--ink-secondary)]" :title="e.note">
                    {{ e.note }}
                  </span>
                  <span v-if="(e.tags?.length ?? 0) === 0 && !e.note" class="text-xs text-[var(--muted)]">—</span>
                </div>
              </td>
              <td class="text-right">
                <div class="inline-flex items-center justify-end gap-1 whitespace-nowrap">
                  <button class="btn btn-xs" title="打开群组深度详情、安全开关、权限、邀请链接与审计日志" @click="inspectEntry = e">
                    <Shield class="h-3 w-3 text-[var(--accent)]" />
                    治理
                  </button>
                  <button class="btn btn-xs" title="编辑群业务标签与备注" @click="openMetaEditor(e)">
                    <Pencil class="h-3 w-3" />
                    标注
                  </button>
                </div>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
      <div
        v-if="filtered.length > 0"
        class="flex flex-wrap items-center justify-between gap-2 border-t border-[var(--line-subtle)] bg-[var(--surface-alt)] px-5 py-3 text-xs text-[var(--muted)]"
      >
        <div class="flex items-center gap-2.5">
          <span class="tabular-nums">第 {{ page }} / {{ totalPages }} 页 · 共 {{ filtered.length }} 项</span>
          <AppSelect
            v-model="pageSize"
            :options="[
              { value: 20, label: '20 条/页' },
              { value: 50, label: '50 条/页' },
              { value: 100, label: '100 条/页' },
            ]"
            size="xs"
            fit
            align="right"
            tabular
            @change="page = 1"
          />
        </div>
        <div class="flex gap-2">
          <button class="btn btn-xs" :disabled="page <= 1" @click="page--">上一页</button>
          <button class="btn btn-xs" :disabled="page >= totalPages" @click="page++">下一页</button>
        </div>
      </div>
    </div>

    <!-- 单群标签与备注编辑弹窗 -->
    <div
      v-if="editingEntry"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      @click.self="!savingMeta && (editingEntry = null)"
    >
      <div class="modal-panel w-full max-w-md space-y-3.5 p-6">
        <div class="flex items-start justify-between gap-2">
          <div>
            <h3 class="text-[15px] font-semibold text-[var(--ink)]">编辑群组资产标注</h3>
            <p class="mt-0.5 text-xs text-[var(--muted)]">{{ editingEntry.title }} (ID {{ editingEntry.group_id }})</p>
          </div>
          <button class="btn btn-ghost btn-xs" :disabled="savingMeta" @click="editingEntry = null">
            <X class="h-4 w-4" />
          </button>
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">业务标签（逗号或空格分隔）</label>
          <input
            v-model="editTagsDraft"
            class="input text-xs"
            placeholder="例如：币圈高活, 欧美大群, 严格限流"
          />
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">群规则 / 投放备注</label>
          <textarea
            v-model="editNoteDraft"
            rows="3"
            class="textarea text-xs"
            placeholder="例如：禁发外链，每天早晚各发一次即可…"
          ></textarea>
        </div>
        <div class="flex justify-end gap-2 pt-1">
          <button class="btn btn-sm" :disabled="savingMeta" @click="editingEntry = null">取消</button>
          <button class="btn btn-primary btn-sm" :disabled="tagMutationBusy" @click="saveMetaEditor">
            {{ savingMeta ? '保存中…' : '保存标注' }}
          </button>
        </div>
      </div>
    </div>

    <!-- 群组深度治理与覆盖账号弹窗（5 分页签清晰分组，告别千行纵向长窗） -->
    <div
      v-if="liveInspectEntry"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      @click.self="!isInspectMutating && (inspectEntry = null)"
    >
      <div class="modal-panel flex max-h-[88vh] w-full max-w-3xl flex-col overflow-hidden">
        <div class="flex items-start justify-between gap-3 border-b border-[var(--line-subtle)] px-5 py-4">
          <div class="min-w-0">
            <div class="flex flex-wrap items-center gap-2">
              <h3 class="truncate text-[15px] font-semibold text-[var(--ink)]">
                {{ liveInspectEntry.title }}
              </h3>
              <span class="badge badge-blue tabular-nums !text-[10.5px]">
                {{ liveInspectEntry.covered_accounts.length }} 个覆盖号
              </span>
              <span v-if="liveInspectEntry.is_forum" class="badge badge-blue !text-[10.5px]">话题群</span>
              <span class="badge !text-[10.5px]" :class="liveInspectEntry.can_post_any ? 'badge-green' : 'badge-gray'">
                {{ liveInspectEntry.can_post_any ? '可发言' : '只读' }}
              </span>
            </div>
            <p class="mt-0.5 text-xs text-[var(--muted)]">
              ID {{ liveInspectEntry.group_id }}
              <template v-if="liveInspectEntry.username"> · @{{ liveInspectEntry.username }}</template>
              · 按上方分页签快速切换实时遥测、群管权限、邀请审批、官方数据与话题审计
            </p>
          </div>
          <button
            class="btn btn-ghost btn-xs shrink-0"
            :disabled="isInspectMutating"
            @click="inspectEntry = null"
          >
            <X class="h-4 w-4" />
          </button>
        </div>

        <!-- 5 分页签导航 -->
        <div class="flex items-center gap-1 overflow-x-auto border-b border-[var(--line-subtle)] bg-[var(--surface-alt)] px-5">
          <button
            type="button"
            class="shrink-0 cursor-pointer border-b-2 px-3 py-2 text-xs font-medium transition"
            :class="inspectTab === 'overview' ? 'border-[var(--accent)] text-[var(--accent)]' : 'border-transparent text-[var(--muted)] hover:text-[var(--ink)]'"
            @click="inspectTab = 'overview'"
          >
            概览与防护
          </button>
          <button
            type="button"
            class="shrink-0 cursor-pointer border-b-2 px-3 py-2 text-xs font-medium transition"
            :class="inspectTab === 'governance' ? 'border-[var(--accent)] text-[var(--accent)]' : 'border-transparent text-[var(--muted)] hover:text-[var(--ink)]'"
            @click="inspectTab = 'governance'"
          >
            资料与成员群管
          </button>
          <button
            type="button"
            class="shrink-0 cursor-pointer border-b-2 px-3 py-2 text-xs font-medium transition"
            :class="inspectTab === 'invites' ? 'border-[var(--accent)] text-[var(--accent)]' : 'border-transparent text-[var(--muted)] hover:text-[var(--ink)]'"
            @click="inspectTab = 'invites'"
          >
            邀请链接与审批
          </button>
          <button
            type="button"
            class="shrink-0 cursor-pointer border-b-2 px-3 py-2 text-xs font-medium transition"
            :class="inspectTab === 'analytics' ? 'border-[var(--accent)] text-[var(--accent)]' : 'border-transparent text-[var(--muted)] hover:text-[var(--ink)]'"
            @click="inspectTab = 'analytics'"
          >
            数据与相似频道
          </button>
          <button
            type="button"
            class="shrink-0 cursor-pointer border-b-2 px-3 py-2 text-xs font-medium transition"
            :class="inspectTab === 'topics_log' ? 'border-[var(--accent)] text-[var(--accent)]' : 'border-transparent text-[var(--muted)] hover:text-[var(--ink)]'"
            @click="inspectTab = 'topics_log'"
          >
            话题与审计日志
          </button>
        </div>

        <div class="flex-1 space-y-4 overflow-y-auto px-5 py-4">
        <!-- Telegram 服务端实时深度遥测（在线人数 / 慢速模式 / 待审入群 / 隐藏成员 / 付费发言 / 简介） -->
        <div v-if="inspectTab === 'overview'" class="rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3.5 py-3 text-xs">
          <div class="flex items-center justify-between gap-2">
            <span class="font-semibold text-[var(--ink)]">Telegram 服务端实时详情</span>
            <button
              type="button"
              class="btn btn-ghost btn-xs"
              :disabled="inspectTelemetryLoading"
              @click="loadInspectFullInfo(false)"
            >
              <RefreshCw class="h-3 w-3" :class="{ 'animate-spin': inspectTelemetryLoading }" />
              {{ inspectTelemetryLoading ? '读取中…' : '刷新' }}
            </button>
          </div>
          <div v-if="inspectTelemetryError" class="mt-1 text-[11.5px] text-rose-600 dark:text-rose-400">
            {{ inspectTelemetryError }}
          </div>
          <template v-else-if="inspectTelemetry">
            <div class="mt-1.5 flex flex-wrap items-center gap-1.5">
              <span v-if="inspectTelemetry.participants_count !== null" class="badge badge-blue tabular-nums">
                总成员 {{ inspectTelemetry.participants_count }}
              </span>
              <span v-if="inspectTelemetry.online_count !== null" class="badge badge-green tabular-nums">
                当前在线 {{ inspectTelemetry.online_count }}
              </span>
              <span v-if="inspectTelemetry.admins_count !== null" class="badge badge-gray tabular-nums">
                管理员 {{ inspectTelemetry.admins_count }}
              </span>
              <span v-if="(inspectTelemetry.slowmode_seconds || 0) > 0" class="badge badge-amber tabular-nums">
                慢速 {{ inspectTelemetry.slowmode_seconds }}s
              </span>
              <span v-if="(inspectTelemetry.requests_pending || 0) > 0" class="badge badge-amber tabular-nums">
                待审入群 {{ inspectTelemetry.requests_pending }}
              </span>
              <span v-if="inspectTelemetry.participants_hidden" class="badge badge-amber" title="该群隐藏了公开成员列表，采集时建议使用「活跃发言者」模式">
                成员列表已隐藏
              </span>
              <span v-if="inspectTelemetry.antispam" class="badge badge-gray">
                已开官方反垃圾
              </span>
              <span v-if="(inspectTelemetry.send_paid_messages_stars || 0) > 0" class="badge badge-red tabular-nums">
                付费发言 {{ inspectTelemetry.send_paid_messages_stars }} Stars
              </span>
              <span
                v-if="inspectTelemetry.boost_level !== undefined && inspectTelemetry.boost_level !== null"
                class="badge badge-blue tabular-nums"
                title="频道/超级群当前 Boost 助力等级与升级进度（premium.getBoostsStatus）"
              >
                ⚡ 助力 Lv.{{ inspectTelemetry.boost_level }}
                <template v-if="inspectTelemetry.boosts_total !== undefined && inspectTelemetry.boosts_total !== null">
                  ({{ inspectTelemetry.boosts_total }}<template v-if="inspectTelemetry.next_level_boosts">/{{ inspectTelemetry.next_level_boosts }}</template>)
                </template>
              </span>
              <span
                v-else-if="(inspectTelemetry.boosts_applied || 0) > 0"
                class="badge badge-blue tabular-nums"
              >
                助力 {{ inspectTelemetry.boosts_applied }}
              </span>
              <span
                v-if="inspectTelemetry.premium_audience_pct !== undefined && inspectTelemetry.premium_audience_pct !== null"
                class="badge badge-amber tabular-nums"
                title="群组/频道内 Telegram Premium 付费会员观众占比（衡量高净值受众质量）"
              >
                👑 Premium 观众 {{ inspectTelemetry.premium_audience_pct }}%
              </span>
              <button
                v-if="inspectTelemetry.boost_url"
                type="button"
                class="badge badge-gray cursor-pointer hover:ring-1 hover:ring-[var(--accent)]"
                :title="`点击复制官方助力推广直链：${inspectTelemetry.boost_url}`"
                @click="copyBoostLink(inspectTelemetry.boost_url)"
              >
                复制助力直链
              </button>
              <button
                v-if="inspectTelemetry.linked_chat_id"
                type="button"
                class="badge badge-gray mono cursor-pointer hover:ring-1 hover:ring-[var(--accent)]"
                title="点击定位或复制关联讨论群/主频道 ID"
                @click="jumpToLinkedGroup(inspectTelemetry.linked_chat_id)"
              >
                关联群 {{ inspectTelemetry.linked_chat_id }}
              </button>
            </div>
            <p
              v-if="inspectTelemetry.about"
              class="mt-1.5 whitespace-pre-wrap break-words text-[11.5px] leading-relaxed text-[var(--ink-secondary)]"
            >
              {{ inspectTelemetry.about }}
            </p>
            <!-- 原生 Telegram 群组/频道内容保护与防挖粉实时开关 -->
            <div class="mt-2 flex flex-wrap items-center gap-1.5 border-t border-[var(--line-subtle)] pt-2">
              <span class="text-[11px] text-[var(--muted)]">内容保护开关：</span>
              <button
                type="button"
                class="btn btn-xs !py-0.5 !text-[11px]"
                :class="inspectTelemetry.noforwards ? '!bg-[var(--accent-soft)] !text-[var(--accent)]' : ''"
                :disabled="Boolean(togglingSecurityKey)"
                title="开启后禁止成员转发、保存或截屏本群/频道内容（messages.toggleNoForwards）"
                @click="flipGroupSecurityToggle('noforwards')"
              >
                防转发保存: {{ inspectTelemetry.noforwards ? '开' : '关' }}
              </button>
              <template v-if="!liveInspectEntry.is_broadcast && (liveInspectEntry.peer_kind === 'channel' || liveInspectEntry.group_id <= -1000000000000)">
                <button
                  type="button"
                  class="btn btn-xs !py-0.5 !text-[11px]"
                  :class="inspectTelemetry.participants_hidden ? '!bg-amber-100 !text-amber-800 dark:!bg-amber-500/20 dark:!text-amber-200' : ''"
                  :disabled="Boolean(togglingSecurityKey)"
                  title="隐藏普通成员列表，防止同行竞品采集群成员挖粉（需 ≥100 人大群）"
                  @click="flipGroupSecurityToggle('participants_hidden')"
                >
                  防挖粉隐成员: {{ inspectTelemetry.participants_hidden ? '开' : '关' }}
                </button>
                <button
                  type="button"
                  class="btn btn-xs !py-0.5 !text-[11px]"
                  :class="inspectTelemetry.antispam ? '!bg-emerald-100 !text-emerald-800 dark:!bg-emerald-500/20 dark:!text-emerald-200' : ''"
                  :disabled="Boolean(togglingSecurityKey)"
                  title="开启 Telegram 官方激进反垃圾过滤器（需 ≥200 人超级群）"
                  @click="flipGroupSecurityToggle('antispam')"
                >
                  官方反垃圾: {{ inspectTelemetry.antispam ? '开' : '关' }}
                </button>
                <button
                  type="button"
                  class="btn btn-xs !py-0.5 !text-[11px]"
                  :class="inspectTelemetry.hidden_prehistory ? '!bg-[var(--ink-field)] !text-[var(--ink-field-text)]' : ''"
                  :disabled="Boolean(togglingSecurityKey)"
                  title="控制新入群成员是否能看到入群前的历史聊天记录"
                  @click="flipGroupSecurityToggle('hidden_prehistory')"
                >
                  新成员历史: {{ inspectTelemetry.hidden_prehistory ? '隐藏' : '可见' }}
                </button>
                <button
                  type="button"
                  class="btn btn-xs !py-0.5 !text-[11px]"
                  :class="inspectTelemetry.forum ? '!bg-[var(--accent-soft)] !text-[var(--accent)]' : ''"
                  :disabled="Boolean(togglingSecurityKey)"
                  title="一键将超级群升级为多话题论坛群（Forum）或还原为普通超级群（channels.toggleForum）"
                  @click="flipGroupSecurityToggle('forum')"
                >
                  话题论坛(Forum): {{ inspectTelemetry.forum ? '开' : '关' }}
                </button>
                <button
                  type="button"
                  class="btn btn-xs !py-0.5 !text-[11px]"
                  :class="inspectTelemetry.join_to_send ? '!bg-emerald-100 !text-emerald-800 dark:!bg-emerald-500/20 dark:!text-emerald-200' : ''"
                  :disabled="Boolean(togglingSecurityKey)"
                  title="强制非成员必须先加入该讨论群才可评论或发言，阻断外部广告号刷评论区（channels.toggleJoinToSend）"
                  @click="flipGroupSecurityToggle('join_to_send')"
                >
                  须加群才可发言: {{ inspectTelemetry.join_to_send ? '开' : '关' }}
                </button>
                <button
                  type="button"
                  class="btn btn-xs !py-0.5 !text-[11px]"
                  :class="inspectTelemetry.join_request ? '!bg-amber-100 !text-amber-800 dark:!bg-amber-500/20 dark:!text-amber-200' : ''"
                  :disabled="Boolean(togglingSecurityKey)"
                  title="开启后所有新成员加入前均须管理员审批（channels.toggleJoinRequest），可与托管 Bot 自动审批私聊漏斗联动"
                  @click="flipGroupSecurityToggle('join_request')"
                >
                  入群需审批: {{ inspectTelemetry.join_request ? '开' : '关' }}
                </button>
              </template>
              <button
                v-if="liveInspectEntry.is_broadcast"
                type="button"
                class="btn btn-xs !py-0.5 !text-[11px]"
                :class="inspectTelemetry.signatures ? '!bg-[var(--accent-soft)] !text-[var(--accent)]' : ''"
                :disabled="Boolean(togglingSecurityKey)"
                title="控制频道发帖末尾是否显示发布管理员署名（channels.toggleSignatures）"
                @click="flipGroupSecurityToggle('signatures')"
              >
                帖尾管理员署名: {{ inspectTelemetry.signatures ? '开' : '关' }}
              </button>
            </div>
            <!-- 广播频道评论讨论群（Comments）快捷绑定 / 解绑 -->
            <div
              v-if="liveInspectEntry.is_broadcast"
              class="mt-2 flex flex-wrap items-center gap-1.5 border-t border-[var(--line-subtle)] pt-2"
            >
              <span class="text-[11px] text-[var(--muted)]">评论讨论群：</span>
              <div class="w-56">
                <AppSelect
                  v-model="discussionGroupChoice"
                  :options="discussionSupergroupOptions"
                  size="sm"
                />
              </div>
              <button
                type="button"
                class="btn btn-xs"
                :disabled="savingDiscussionGroup"
                title="绑定该账号管理的超级群作为本频道帖子评论区（channels.setDiscussionGroup）"
                @click="saveChannelDiscussion(false)"
              >
                {{ savingDiscussionGroup ? '保存中…' : '保存绑定' }}
              </button>
              <button
                v-if="inspectTelemetry.linked_chat_id"
                type="button"
                class="btn btn-xs text-rose-600 dark:text-rose-400"
                :disabled="savingDiscussionGroup"
                @click="saveChannelDiscussion(true)"
              >
                解绑
              </button>
            </div>
          </template>
          <div v-else-if="inspectTelemetryLoading" class="mt-1 text-[11px] text-[var(--muted)]">
            正在拉取实时在线人数、慢速限制与群简介…
          </div>
        </div>

        <!-- Telegram 官方频道 / 超级群周期数据分析 (stats.getBroadcastStats / stats.getMegagroupStats) -->
        <div
          v-if="inspectTab === 'analytics' && liveInspectEntry"
          class="rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3.5 text-xs"
        >
          <div class="flex flex-wrap items-center justify-between gap-2">
            <div>
              <span class="font-semibold text-[var(--ink)]">
                Telegram 官方{{ liveInspectEntry.is_broadcast ? '频道' : '超级群' }}数据分析
              </span>
              <span v-if="inspectStats" class="ml-2 text-[11px] text-[var(--muted)]">
                周期 {{ inspectStats.period_start }} ~ {{ inspectStats.period_end }}
                <template v-if="inspectStats.enabled_notifications_pct !== null">
                  · 开启通知占比 {{ inspectStats.enabled_notifications_pct }}%
                </template>
              </span>
            </div>
            <button
              type="button"
              class="btn btn-xs"
              :disabled="inspectStatsLoading"
              @click="loadInspectNativeStats"
            >
              <RefreshCw class="h-3 w-3" :class="{ 'animate-spin': inspectStatsLoading }" />
              {{ inspectStats ? '刷新统计' : '拉取官方统计' }}
            </button>
          </div>
          <div v-if="inspectStatsError" class="mt-1.5 text-[11px] text-rose-600 dark:text-rose-400">
            {{ inspectStatsError }}
          </div>
          <template v-else-if="inspectStats">
            <div class="mt-2.5 grid grid-cols-2 gap-2 sm:grid-cols-4">
              <div
                v-for="m in inspectStats.metrics"
                :key="m.key"
                class="rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface)] px-2.5 py-2"
              >
                <div class="text-[10.5px] text-[var(--muted)]">{{ m.label }}</div>
                <div class="mt-0.5 text-[15px] font-semibold tabular-nums text-[var(--ink)]">
                  {{ m.current }}
                </div>
                <div
                  class="text-[10.5px] tabular-nums"
                  :class="
                    m.delta > 0
                      ? 'text-emerald-600 dark:text-emerald-400'
                      : m.delta < 0
                        ? 'text-rose-600 dark:text-rose-400'
                        : 'text-[var(--muted)]'
                  "
                >
                  {{ m.delta >= 0 ? '+' : '' }}{{ m.delta }}
                  <template v-if="m.delta_pct !== null">
                    ({{ m.delta_pct >= 0 ? '+' : '' }}{{ m.delta_pct }}%)
                  </template>
                </div>
              </div>
            </div>
            <div v-if="inspectStats.recent_posts.length > 0" class="mt-2.5">
              <div class="mb-1 text-[11px] font-medium text-[var(--ink-secondary)]">
                近期帖子互动表现（Top {{ inspectStats.recent_posts.length }}）
              </div>
              <div class="max-h-36 overflow-y-auto rounded border border-[var(--line-subtle)] bg-[var(--surface)]">
                <table class="w-full text-left text-[11px]">
                  <thead class="bg-[var(--surface-alt)] text-[var(--muted)]">
                    <tr>
                      <th class="px-2.5 py-1">帖子 ID</th>
                      <th class="px-2.5 py-1">浏览量</th>
                      <th class="px-2.5 py-1">转发数</th>
                      <th class="px-2.5 py-1">表态互动</th>
                    </tr>
                  </thead>
                  <tbody class="divide-y divide-[var(--line-subtle)]">
                    <tr v-for="p in inspectStats.recent_posts" :key="p.msg_id">
                      <td class="mono px-2.5 py-1">#{{ p.msg_id }}</td>
                      <td class="px-2.5 py-1 tabular-nums">{{ p.views }}</td>
                      <td class="px-2.5 py-1 tabular-nums">{{ p.forwards }}</td>
                      <td class="px-2.5 py-1 tabular-nums">{{ p.reactions }}</td>
                    </tr>
                  </tbody>
                </table>
              </div>
            </div>
            <div v-if="inspectStats.top_posters.length > 0" class="mt-2.5">
              <div class="mb-1 text-[11px] font-medium text-[var(--ink-secondary)]">
                周期活跃发言榜（Top {{ inspectStats.top_posters.length }}）
              </div>
              <div class="max-h-36 overflow-y-auto rounded border border-[var(--line-subtle)] bg-[var(--surface)]">
                <table class="w-full text-left text-[11px]">
                  <thead class="bg-[var(--surface-alt)] text-[var(--muted)]">
                    <tr>
                      <th class="px-2.5 py-1">成员</th>
                      <th class="px-2.5 py-1">发言数</th>
                      <th class="px-2.5 py-1">平均字数</th>
                    </tr>
                  </thead>
                  <tbody class="divide-y divide-[var(--line-subtle)]">
                    <tr v-for="u in inspectStats.top_posters" :key="u.user_id">
                      <td class="px-2.5 py-1">
                        {{ u.name }}
                        <span v-if="u.username" class="mono text-[10px] text-[var(--accent)]">@{{ u.username }}</span>
                      </td>
                      <td class="px-2.5 py-1 tabular-nums font-medium">{{ u.messages }}</td>
                      <td class="px-2.5 py-1 tabular-nums text-[var(--muted)]">{{ u.avg_chars }}</td>
                    </tr>
                  </tbody>
                </table>
              </div>
            </div>
          </template>
        </div>

        <!-- Telegram 官方相似频道裂变拓源 (channels.getChannelRecommendations) -->
        <div
          v-if="inspectTab === 'analytics' && liveInspectEntry && liveInspectEntry.is_broadcast"
          class="rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3.5 text-xs"
        >
          <div class="flex flex-wrap items-center justify-between gap-2">
            <div>
              <span class="font-semibold text-[var(--ink)]">官方相似频道裂变拓源</span>
              <span v-if="similarChannels.length > 0" class="ml-2 text-[11px] text-[var(--muted)]">
                发现 {{ similarChannels.length }} 个同类受众频道
              </span>
            </div>
            <div class="flex items-center gap-1.5">
              <button
                v-if="similarChannels.length > 0"
                type="button"
                class="btn btn-primary btn-xs"
                @click="sendSimilarChannelsToJoin"
              >
                一键带入批量加群
              </button>
              <button
                type="button"
                class="btn btn-xs"
                :disabled="similarChannelsLoading"
                @click="loadSimilarChannelsForInspect"
              >
                <RefreshCw class="h-3 w-3" :class="{ 'animate-spin': similarChannelsLoading }" />
                {{ similarChannels.length > 0 ? '重新拉取' : '发现相似频道' }}
              </button>
            </div>
          </div>
          <div v-if="similarChannelsError" class="mt-1.5 text-[11px] text-[var(--muted)]">
            {{ similarChannelsError }}
          </div>
          <div v-else-if="similarChannels.length > 0" class="mt-2 max-h-40 space-y-1 overflow-y-auto">
            <div
              v-for="ch in similarChannels"
              :key="ch.link"
              class="flex items-center justify-between gap-2 rounded-[5px] border border-[var(--line-subtle)] bg-[var(--surface)] px-2.5 py-1.5"
            >
              <div class="min-w-0">
                <div class="flex items-center gap-1.5">
                  <span class="truncate font-medium text-[var(--ink)]">{{ ch.title }}</span>
                  <span v-if="ch.verified" class="badge badge-blue !py-0 !text-[10px]">官方认证</span>
                  <span v-if="ch.already_joined" class="badge badge-green !py-0 !text-[10px]">已加入</span>
                </div>
                <div class="mono text-[10.5px] text-[var(--accent)]">@{{ ch.username }}</div>
              </div>
              <span v-if="ch.participants_count" class="shrink-0 tabular-nums text-[11px] text-[var(--muted)]">
                {{ ch.participants_count.toLocaleString() }} 订阅
              </span>
            </div>
          </div>
        </div>

        <div v-if="inspectTab === 'overview'" class="space-y-2">
          <div class="flex items-center justify-between text-xs">
            <span class="font-semibold text-[var(--ink)]">覆盖该群的矩阵账号 ({{ liveInspectEntry.covered_accounts.length }})</span>
            <span class="text-[11px] text-[var(--muted)]">多号同群群发建议开启「跨号防撞车」</span>
          </div>
          <div class="max-h-72 space-y-1.5 overflow-y-auto">
          <div
            v-for="c in liveInspectEntry.covered_accounts"
            :key="c.account_id"
            class="flex items-center justify-between rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3 py-2 text-xs"
          >
            <div>
              <span class="font-medium text-[var(--ink)]">{{ c.account_label }}</span>
              <button
                v-if="c.phone"
                type="button"
                class="mono ml-2 cursor-pointer text-[11px] text-[var(--muted)] transition hover:text-[var(--accent)] hover:underline"
                title="点击前往账号管理定位该账号"
                @click="jumpToAccount(c.phone)"
              >
                {{ c.phone }}
              </button>
            </div>
            <div class="flex items-center gap-1.5">
              <span class="badge" :class="c.status === '可用' ? 'badge-green' : 'badge-gray'">
                {{ c.status }}
              </span>
              <template v-if="c.write_blocked_reason">
                <span
                  class="rounded bg-rose-500/15 px-1.5 py-0.5 text-[10.5px] font-semibold text-rose-700 dark:text-rose-300"
                  :title="`近 7 日禁言/拒发跳过原因：${c.write_blocked_reason}`"
                >
                  近7日禁言拒发
                </span>
                <button
                  type="button"
                  class="btn btn-ghost btn-xs !px-1.5 !py-0.5 !text-[10.5px] text-rose-600 hover:text-rose-700 dark:text-rose-300"
                  :disabled="clearingWriteBlockKey === `${liveInspectEntry.group_id}:${c.account_id}`"
                  title="手动解除该账号在本群的 7 日禁言跳过标记"
                  @click="clearGroupWriteBlock(liveInspectEntry, c)"
                >
                  解除跳过
                </button>
              </template>
              <span v-else class="badge" :class="c.can_post ? 'badge-blue' : 'badge-gray'">
                {{ c.can_post ? '可发言' : '只读' }}
              </span>
              <span v-if="c.is_creator" class="badge badge-amber">群主</span>
            </div>
          </div>
        </div>
        </div>

        <!-- 原生修改 Telegram 群名 / 简介 / 慢速模式（需群主或管理权限） -->
        <div v-if="inspectTab === 'governance'" class="space-y-2">
          <div class="flex items-center justify-between gap-2">
            <span class="text-xs font-semibold text-[var(--ink)]">修改 Telegram 群名称 / 简介 / 慢速模式</span>
            <button
              type="button"
              class="btn btn-ghost btn-xs"
              @click="showEditInfoBox = !showEditInfoBox"
            >
              {{ showEditInfoBox ? '收起' : '展开编辑' }}
            </button>
          </div>
          <div v-if="showEditInfoBox" class="space-y-2 rounded-[6px] bg-[var(--surface-alt)] p-3 text-xs">
            <div>
              <label class="mb-1 block text-[11px] text-[var(--muted)]">群组/频道名称（修改时生效）</label>
              <input v-model="editInfoTitle" maxlength="128" class="input !bg-[var(--surface)] !py-1.5 text-xs" />
            </div>
            <div>
              <label class="mb-1 block text-[11px] text-[var(--muted)]">新群简介（留空表示不修改简介）</label>
              <input
                v-model="editInfoAbout"
                maxlength="255"
                class="input !bg-[var(--surface)] !py-1.5 text-xs"
                placeholder="输入新的 Telegram 群组/频道简介…"
              />
            </div>
            <div v-if="liveInspectEntry.peer_kind === 'channel' || liveInspectEntry.group_id <= -1000000000000">
              <label class="mb-1 block text-[11px] text-[var(--muted)]">公开用户名 @username（留空并保存可转为私有群/频道）</label>
              <input
                v-model="editInfoUsername"
                maxlength="33"
                class="input mono !bg-[var(--surface)] !py-1.5 text-xs"
                placeholder="例如：my_public_channel（留空=私有）"
              />
            </div>
            <div class="flex flex-wrap items-center justify-between gap-2">
              <div v-if="!liveInspectEntry.is_broadcast" class="flex items-center gap-1.5">
                <span class="text-[11px] text-[var(--muted)]">慢速模式：</span>
                <AppSelect
                  v-model="editInfoSlowmode"
                  :options="[
                    { value: '', label: '保持不变' },
                    { value: 0, label: '关闭慢速' },
                    { value: 10, label: '10 秒' },
                    { value: 30, label: '30 秒' },
                    { value: 60, label: '1 分钟' },
                    { value: 300, label: '5 分钟' },
                    { value: 900, label: '15 分钟' },
                    { value: 3600, label: '1 小时' },
                  ]"
                  size="xs"
                  surface="card"
                  fit
                />
              </div>
            </div>
            <div class="flex flex-wrap items-center justify-between gap-2 border-t border-[var(--line-subtle)] pt-2">
              <div class="flex flex-wrap items-center gap-1.5">
                <button
                  type="button"
                  class="btn btn-xs"
                  :disabled="updatingGroupPhoto"
                  title="上传本地 PNG/JPG/WebP 图片，自动居中裁切为正方形并更新群/频道头像"
                  @click="groupPhotoInput?.click()"
                >
                  <ImagePlus class="h-3 w-3" />
                  {{ updatingGroupPhoto ? '上传中…' : '更换群头像' }}
                </button>
                <button
                  type="button"
                  class="btn btn-ghost btn-xs text-rose-600 dark:text-rose-400"
                  :disabled="updatingGroupPhoto"
                  @click="clearTelegramGroupPhoto"
                >
                  清除头像
                </button>
                <input
                  ref="groupPhotoInput"
                  type="file"
                  accept="image/png,image/jpeg,image/webp"
                  class="hidden"
                  @change="handleUploadGroupPhoto"
                />
              </div>
              <button
                type="button"
                class="btn btn-primary btn-xs ml-auto"
                :disabled="savingGroupInfo"
                @click="submitEditTelegramGroupInfo"
              >
                <Pencil class="h-3 w-3" />
                {{ savingGroupInfo ? '保存中…' : '同步到 Telegram' }}
              </button>
            </div>
          </div>
        </div>

        <!-- 全员发言权限应急切换（全群禁言 / 仅限纯文字 / 恢复自由发言） -->
        <div
          v-if="inspectTab === 'governance' && !liveInspectEntry.is_broadcast"
          class="flex flex-wrap items-center justify-between gap-2 border-t border-[var(--line-subtle)] pt-3"
        >
          <span class="text-xs font-semibold text-[var(--ink)]">群全员发言权限（防刷屏应急开关）</span>
          <div class="flex flex-wrap items-center gap-1.5">
            <button
              type="button"
              class="btn btn-danger btn-xs"
              :disabled="updatingGroupPerms"
              title="禁止全部普通成员发言、发图与外链（应急止损防刷屏）"
              @click="applyGroupPermissionPreset('lockdown')"
            >
              全群禁言
            </button>
            <button
              type="button"
              class="btn btn-xs text-amber-700 dark:text-amber-300"
              :disabled="updatingGroupPerms"
              title="仅允许普通成员发送纯文字，禁止图片/视频/文件/贴纸/外链预览"
              @click="applyGroupPermissionPreset('text_only')"
            >
              仅限纯文字
            </button>
            <button
              type="button"
              class="btn btn-xs text-emerald-700 dark:text-emerald-300"
              :disabled="updatingGroupPerms"
              title="恢复普通成员正常发送消息与媒体权限"
              @click="applyGroupPermissionPreset('open')"
            >
              恢复自由发言
            </button>
          </div>
        </div>

        <!-- 超级群成员治理（封禁名单 / 禁言受限 / 管理员列表 + 一键解封） -->
        <div
          v-if="inspectTab === 'governance' && (liveInspectEntry.peer_kind === 'channel' || liveInspectEntry.group_id <= -1000000000000)"
          class="space-y-2 border-t border-[var(--line-subtle)] pt-3"
        >
          <div class="flex flex-wrap items-center justify-between gap-2">
            <span class="text-xs font-semibold text-[var(--ink)]">成员治理名单（封禁 / 禁言 / 管理员）</span>
            <div class="flex flex-wrap items-center gap-1">
              <button
                type="button"
                class="btn btn-xs"
                :class="memberListLoaded && memberListKind === 'kicked' ? 'btn-primary' : ''"
                :disabled="memberListLoading"
                @click="loadInspectMembers('kicked')"
              >
                封禁名单{{ (inspectTelemetry?.kicked_count || 0) > 0 ? ` (${inspectTelemetry?.kicked_count})` : '' }}
              </button>
              <button
                type="button"
                class="btn btn-xs"
                :class="memberListLoaded && memberListKind === 'banned' ? 'btn-primary' : ''"
                :disabled="memberListLoading"
                @click="loadInspectMembers('banned')"
              >
                禁言受限{{ (inspectTelemetry?.banned_count || 0) > 0 ? ` (${inspectTelemetry?.banned_count})` : '' }}
              </button>
              <button
                type="button"
                class="btn btn-xs"
                :class="memberListLoaded && memberListKind === 'admins' ? 'btn-primary' : ''"
                :disabled="memberListLoading"
                @click="loadInspectMembers('admins')"
              >
                管理员{{ (inspectTelemetry?.admins_count || 0) > 0 ? ` (${inspectTelemetry?.admins_count})` : '' }}
              </button>
            </div>
          </div>
          <div v-if="memberListError" class="text-[11.5px] text-rose-600 dark:text-rose-400">
            {{ memberListError }}
          </div>
          <div v-else-if="memberListLoading" class="text-[11.5px] text-[var(--muted)]">
            正在拉取 Telegram 成员名单…
          </div>
          <div
            v-else-if="memberListLoaded && memberListRows.length === 0"
            class="text-[11.5px] text-[var(--muted)]"
          >
            当前分类名单为空。
          </div>
          <div
            v-else-if="memberListRows.length > 0"
            class="max-h-44 space-y-1.5 overflow-y-auto pr-0.5"
          >
            <div
              v-for="m in memberListRows"
              :key="`${m.role}-${m.user_id}`"
              class="flex items-center justify-between gap-2 rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-2.5 py-1.5 text-xs"
            >
              <div class="min-w-0 flex-1">
                <div class="flex flex-wrap items-center gap-1.5">
                  <span class="truncate font-medium text-[var(--ink)]">{{ m.name }}</span>
                  <span v-if="m.username" class="mono text-[11px] text-[var(--accent)]">@{{ m.username }}</span>
                  <span
                    class="badge !py-0 !text-[10px]"
                    :class="
                      m.role === 'creator'
                        ? 'badge-amber'
                        : m.role === 'admin'
                          ? 'badge-blue'
                          : m.role === 'kicked'
                            ? 'badge-red'
                            : 'badge-gray'
                    "
                  >
                    {{
                      m.role === 'creator'
                        ? '群主'
                        : m.role === 'admin'
                          ? m.rank || '管理员'
                          : m.role === 'kicked'
                            ? '已封禁'
                            : `禁言 · ${m.until_label}`
                    }}
                  </span>
                  <span v-if="m.is_bot" class="badge badge-gray !py-0 !text-[10px]">Bot</span>
                </div>
                <div class="mono text-[10.5px] text-[var(--muted)]">ID {{ m.user_id }}</div>
              </div>
              <button
                v-if="m.role === 'kicked' || m.role === 'banned'"
                type="button"
                class="btn btn-xs shrink-0 text-emerald-700 dark:text-emerald-300"
                :disabled="unbanningUserId !== null"
                @click="unbanGroupMemberRow(m)"
              >
                {{ unbanningUserId === m.user_id ? '处理中…' : '解除限制' }}
              </button>
              <button
                v-else-if="m.role === 'admin'"
                type="button"
                class="btn btn-ghost btn-xs shrink-0 text-rose-600 dark:text-rose-400"
                :disabled="demotingAdminId !== null"
                title="撤销此成员的管理员权限"
                @click="demoteGroupAdminRow(m)"
              >
                {{ demotingAdminId === m.user_id ? '处理中…' : '撤销管理' }}
              </button>
            </div>
          </div>
          <!-- 在管理员分类下支持一键提拔其他矩阵账号或指定 @username 为管理员 -->
          <div
            v-if="memberListLoaded && memberListKind === 'admins'"
            class="space-y-1.5 rounded-[6px] bg-[var(--surface-alt)] p-2.5 text-xs"
          >
            <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-12">
              <input
                v-model="promoteAdminUsername"
                class="input mono !bg-[var(--surface)] !py-1 text-xs sm:col-span-4"
                placeholder="目标 @username"
              />
              <div class="sm:col-span-3">
                <AppSelect
                  v-model="promoteAdminRole"
                  :options="[
                    { value: 'moderator', label: '群管专员' },
                    { value: 'poster', label: '发帖专员' },
                    { value: 'full', label: '全权管理' },
                  ]"
                  size="xs"
                  surface="card"
                />
              </div>
              <input
                v-model="promoteAdminRank"
                maxlength="16"
                class="input !bg-[var(--surface)] !py-1 text-xs sm:col-span-3"
                placeholder="头衔（选填）"
              />
              <button
                type="button"
                class="btn btn-primary btn-xs sm:col-span-2"
                :disabled="editingAdminBusy || !promoteAdminUsername.trim()"
                @click="submitPromoteAdmin"
              >
                {{ editingAdminBusy ? '…' : '提拔' }}
              </button>
            </div>
            <div v-if="promotableMatrixUsernames.length > 0" class="flex flex-wrap items-center gap-1 text-[11px] text-[var(--muted)]">
              <span>快速选本系统账号：</span>
              <button
                v-for="cand in promotableMatrixUsernames"
                :key="cand.username"
                type="button"
                class="mono cursor-pointer rounded bg-[var(--surface)] px-1.5 py-0.5 text-[10.5px] text-[var(--ink-secondary)] hover:bg-[var(--accent-soft)] hover:text-[var(--accent)]"
                @click="promoteAdminUsername = `@${cand.username}`"
              >
                @{{ cand.username }}
              </button>
            </div>
          </div>
        </div>

        <!-- 私有邀请链接生成、渠道归因统计与入群审批（需群主或管理权限） -->
        <div v-if="inspectTab === 'invites'" class="space-y-2.5">
          <div class="flex flex-wrap items-center justify-between gap-2">
            <span class="text-xs font-semibold text-[var(--ink)]">私有邀请链接与入群申请审批</span>
            <div class="flex flex-wrap items-center gap-1.5">
              <button
                type="button"
                class="btn btn-xs"
                :disabled="loadingInvites"
                title="拉取该群已有私有邀请链接的进群人数（usage）与待审数（requested）归因统计"
                @click="loadInspectInviteLinks"
              >
                <RefreshCw class="h-3 w-3" :class="{ 'animate-spin': loadingInvites }" />
                {{ loadingInvites ? '拉取中…' : loadedInvites ? '刷新链接统计' : '查看已有链接' }}
              </button>
              <button
                type="button"
                class="btn btn-xs"
                :disabled="joinRequestsLoading"
                title="查看逐条待审入群申请者详情（含简介/会员/风控标记）并逐条审批"
                @click="loadInspectJoinRequests"
              >
                {{
                  joinRequestsLoading
                    ? '拉取中…'
                    : `待审名单${(inspectTelemetry?.requests_pending || 0) > 0 ? ` (${inspectTelemetry?.requests_pending})` : ''}`
                }}
              </button>
              <button
                type="button"
                class="btn btn-xs text-emerald-700 dark:text-emerald-300"
                :disabled="resolvingJoinReqs"
                title="一键批量通过当前群组/频道的全部待审批入群申请"
                @click="batchResolveJoinRequests(true)"
              >
                全部通过入群{{
                  (inspectTelemetry?.requests_pending || 0) > 0
                    ? ` (${inspectTelemetry?.requests_pending})`
                    : ''
                }}
              </button>
              <button
                type="button"
                class="btn btn-ghost btn-xs text-rose-600 dark:text-rose-400"
                :disabled="resolvingJoinReqs"
                title="一键批量拒绝当前群组/频道的全部待审批入群申请"
                @click="batchResolveJoinRequests(false)"
              >
                全部拒绝
              </button>
            </div>
          </div>
          <div class="grid grid-cols-1 gap-2 sm:grid-cols-3">
            <input
              v-model="inviteTitle"
              maxlength="32"
              class="input !py-1.5 text-xs"
              placeholder="链接备注名（选填）"
            />
            <AppSelect
              v-model="inviteExpireHours"
              :options="[
                { value: 0, label: '永不过期' },
                { value: 24, label: '24 小时有效' },
                { value: 168, label: '7 天有效' },
                { value: 720, label: '30 天有效' },
              ]"
              size="xs"
            />
            <input
              v-model.number="inviteUsageLimit"
              type="number"
              min="0"
              max="99999"
              :disabled="inviteRequestNeeded || (liveInspectEntry.peer_kind === 'channel' && inviteSubscriptionStars > 0)"
              class="input !py-1.5 text-xs tabular-nums"
              placeholder="人数上限（0=不限）"
            />
          </div>
          <div
            v-if="liveInspectEntry.peer_kind === 'channel'"
            class="flex flex-wrap items-center gap-2 rounded-[6px] border border-amber-300/60 bg-amber-50/40 px-2.5 py-1.5 text-xs dark:border-amber-500/30 dark:bg-amber-500/10"
          >
            <span class="font-medium text-amber-800 dark:text-amber-300">⭐ 频道 Stars 包月订阅收费</span>
            <input
              v-model.number="inviteSubscriptionStars"
              type="number"
              min="0"
              max="10000"
              class="input !w-28 !py-1 text-xs tabular-nums"
              placeholder="0 = 免费"
            />
            <span class="text-[11px] text-[var(--muted)]">
              Stars/月（1–10000 启用包月付费进频，自动禁用入群审批与人数上限）
            </span>
          </div>
          <div class="flex flex-wrap items-center justify-between gap-2 text-xs">
            <label class="flex cursor-pointer items-center gap-1.5 text-[var(--ink-secondary)]">
              <input
                v-model="inviteRequestNeeded"
                type="checkbox"
                :disabled="liveInspectEntry.peer_kind === 'channel' && inviteSubscriptionStars > 0"
              />
              <span>需管理员审批入群（开启时不限人数）</span>
            </label>
            <button
              type="button"
              class="btn btn-primary btn-xs"
              :disabled="inviteGenerating"
              @click="generateInspectInviteLink"
            >
              <UserPlus class="h-3 w-3" />
              {{ inviteGenerating ? '生成中…' : '生成邀请链接' }}
            </button>
          </div>
          <div v-if="inviteError" class="text-[11.5px] text-rose-600 dark:text-rose-400">
            {{ inviteError }}
          </div>
          <div
            v-if="generatedInviteLink"
            class="flex items-center justify-between gap-2 rounded-[6px] border border-emerald-300/70 bg-emerald-50/70 px-3 py-2 text-xs dark:border-emerald-500/35 dark:bg-emerald-500/10"
          >
            <span class="mono truncate font-medium text-emerald-900 dark:text-emerald-200">{{ generatedInviteLink }}</span>
            <button type="button" class="btn btn-xs shrink-0" @click="copyGeneratedInviteLink">
              <Copy class="h-3 w-3" />
              复制链接
            </button>
          </div>
          <div v-if="joinRequestsError" class="text-[11.5px] text-rose-600 dark:text-rose-400">
            {{ joinRequestsError }}
          </div>
          <!-- 逐条待审批入群申请列表 -->
          <div v-if="joinRequestsList.length > 0" class="max-h-44 space-y-1.5 overflow-y-auto pt-1 pr-0.5">
            <div
              v-for="jr in joinRequestsList"
              :key="jr.user_id"
              class="flex items-center justify-between gap-2 rounded-[6px] border border-amber-300/60 bg-amber-50/50 px-2.5 py-1.5 text-xs dark:border-amber-500/30 dark:bg-amber-500/10"
            >
              <div class="min-w-0 flex-1">
                <div class="flex flex-wrap items-center gap-1.5">
                  <span class="truncate font-medium text-[var(--ink)]">{{ jr.name }}</span>
                  <span v-if="jr.username" class="mono text-[11px] text-[var(--accent)]">@{{ jr.username }}</span>
                  <span v-if="jr.is_premium" class="badge badge-blue !py-0 !text-[10px]">Premium</span>
                  <span v-if="jr.is_scam || jr.is_fake" class="badge badge-red !py-0 !text-[10px]">风控预警</span>
                  <span class="tabular-nums text-[10.5px] text-[var(--muted)]">{{ jr.requested_at }}</span>
                </div>
                <div v-if="jr.about" class="mt-0.5 truncate text-[11px] text-[var(--ink-secondary)]">
                  {{ jr.about }}
                </div>
              </div>
              <div class="flex shrink-0 items-center gap-1">
                <button
                  type="button"
                  class="btn btn-xs text-emerald-700 dark:text-emerald-300"
                  :disabled="resolvingOneJoinReqUid !== null"
                  @click="resolveSingleJoinReq(jr, true)"
                >
                  通过
                </button>
                <button
                  type="button"
                  class="btn btn-ghost btn-xs text-rose-600 dark:text-rose-400"
                  :disabled="resolvingOneJoinReqUid !== null"
                  @click="resolveSingleJoinReq(jr, false)"
                >
                  拒绝
                </button>
              </div>
            </div>
          </div>
          <!-- 已有邀请链接渠道归因统计列表 -->
          <div v-if="existingInvites.length > 0" class="max-h-44 space-y-1.5 overflow-y-auto pt-1 pr-0.5">
            <div
              v-for="inv in existingInvites"
              :key="inv.link"
              class="flex items-center justify-between gap-2 rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-2.5 py-1.5 text-xs"
            >
              <div class="min-w-0 flex-1">
                <div class="flex flex-wrap items-center gap-1.5">
                  <span v-if="inv.title" class="font-medium text-[var(--ink)]">{{ inv.title }}</span>
                  <span v-if="inv.permanent" class="badge badge-blue !py-0 !text-[10px]">永久主链</span>
                  <span v-if="inv.subscription_stars" class="badge badge-amber !py-0 !text-[10px] tabular-nums">
                    ⭐ {{ inv.subscription_stars }} Stars/月
                  </span>
                  <span v-if="inv.request_needed" class="badge badge-amber !py-0 !text-[10px]">需审批</span>
                  <span class="badge badge-green !py-0 !text-[10px] tabular-nums">
                    已进 {{ inv.usage }}{{ inv.usage_limit ? `/${inv.usage_limit}` : '' }} 人
                  </span>
                  <span v-if="inv.requested > 0" class="badge badge-amber !py-0 !text-[10px] tabular-nums">
                    待审 {{ inv.requested }}
                  </span>
                </div>
                <div class="mono mt-0.5 truncate text-[11px] text-[var(--muted)]">{{ inv.link }}</div>
              </div>
              <div class="flex shrink-0 items-center gap-1">
                <button
                  type="button"
                  class="btn btn-ghost btn-xs"
                  title="复制该邀请链接"
                  @click="copyAnyInviteLink(inv.link)"
                >
                  <Copy class="h-3 w-3" />
                </button>
                <button
                  v-if="inv.requested > 0"
                  type="button"
                  class="btn btn-xs text-emerald-700 dark:text-emerald-300"
                  :disabled="resolvingJoinReqs"
                  title="通过此链接下全部待审批入群申请"
                  @click="batchResolveJoinRequests(true, inv.link)"
                >
                  通审
                </button>
                <button
                  v-if="!inv.permanent"
                  type="button"
                  class="btn btn-danger btn-xs"
                  :disabled="revokingInviteLink === inv.link"
                  title="立即撤销作废此邀请链接"
                  @click="revokeOneInviteLink(inv.link)"
                >
                  {{ revokingInviteLink === inv.link ? '…' : '作废' }}
                </button>
              </div>
            </div>
          </div>
        </div>

        <!-- 近 48 小时 Telegram 原生管理审计日志（Recent Actions，含被删消息原文与权责追溯） -->
        <div
          v-if="inspectTab === 'topics_log' && (liveInspectEntry.peer_kind === 'channel' || liveInspectEntry.group_id <= -1000000000000)"
          class="space-y-2"
        >
          <div class="flex flex-wrap items-center justify-between gap-2">
            <span class="text-xs font-semibold text-[var(--ink)]">近 48h 管理审计日志（Recent Actions）</span>
            <div class="flex items-center gap-1.5">
              <input
                v-model="adminLogQuery"
                class="input !w-36 !py-1 !text-xs"
                placeholder="关键词过滤（选填）"
                @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); loadInspectAdminLog() } }"
              />
              <button
                type="button"
                class="btn btn-xs"
                :disabled="adminLogLoading"
                @click="loadInspectAdminLog"
              >
                <RefreshCw class="h-3 w-3" :class="{ 'animate-spin': adminLogLoading }" />
                {{ adminLogLoading ? '读取中…' : adminLogLoaded ? '刷新日志' : '读取日志' }}
              </button>
            </div>
          </div>
          <div v-if="adminLogError" class="text-[11.5px] text-rose-600 dark:text-rose-400">
            {{ adminLogError }}
          </div>
          <div
            v-else-if="adminLogLoaded && adminLogEvents.length === 0"
            class="text-[11.5px] text-[var(--muted)]"
          >
            最近 48 小时内暂无匹配的管理操作日志。
          </div>
          <div
            v-else-if="adminLogEvents.length > 0"
            class="max-h-52 space-y-1.5 overflow-y-auto pr-0.5"
          >
            <div
              v-for="ev in adminLogEvents"
              :key="ev.id"
              class="rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-2.5 py-1.5 text-xs"
            >
              <div class="flex flex-wrap items-center justify-between gap-1.5">
                <div class="flex min-w-0 flex-wrap items-center gap-1.5">
                  <span class="badge badge-gray !py-0 !text-[10px]">{{ ev.action_kind }}</span>
                  <span class="font-medium text-[var(--ink)]">{{ ev.actor_name }}</span>
                  <span v-if="ev.actor_username" class="mono text-[10.5px] text-[var(--accent)]">@{{ ev.actor_username }}</span>
                </div>
                <span class="tabular-nums text-[10.5px] text-[var(--muted)]">{{ ev.date }}</span>
              </div>
              <p class="mt-0.5 whitespace-pre-wrap break-words text-[11.5px] text-[var(--ink-secondary)]">
                {{ ev.summary }}
              </p>
            </div>
          </div>
        </div>

        <!-- 话题超级群（Forum Topics）直达探索 -->
        <div
          v-if="inspectTab === 'topics_log' && !liveInspectEntry.is_broadcast"
          class="space-y-2 border-t border-[var(--line-subtle)] pt-3"
        >
          <div class="flex items-center justify-between gap-2">
            <div class="flex items-center gap-1.5 text-xs font-semibold text-[var(--ink)]">
              <span>子话题列表（Forum Topics）</span>
              <span v-if="liveInspectEntry.is_forum" class="badge badge-blue !text-[10px]">已识别话题群</span>
            </div>
            <button
              type="button"
              class="btn btn-xs"
              :disabled="inspectTopicsLoading"
              @click="loadInspectForumTopics"
            >
              <RefreshCw class="h-3 w-3" :class="{ 'animate-spin': inspectTopicsLoading }" />
              {{ inspectTopicsLoading ? '拉取中…' : inspectTopicsLoaded ? '重新拉取' : '读取子话题' }}
            </button>
          </div>
          <div v-if="inspectTopicsError" class="text-[11.5px] text-rose-600 dark:text-rose-400">
            {{ inspectTopicsError }}
          </div>
          <div
            v-else-if="inspectTopicsLoaded && !inspectTopicsIsForum"
            class="text-[11.5px] text-[var(--muted)]"
          >
            该群组未开启 Telegram 话题分区功能（普通超级群/群聊）。
          </div>
          <div
            v-else-if="inspectTopicsLoaded && inspectTopics.length === 0"
            class="text-[11.5px] text-[var(--muted)]"
          >
            未拉取到可见子话题。
          </div>
          <div
            v-else-if="inspectTopics.length > 0"
            class="max-h-48 space-y-1.5 overflow-y-auto pr-0.5"
          >
            <div
              v-for="tp in inspectTopics"
              :key="tp.id"
              class="flex items-center justify-between gap-2 rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-2.5 py-1.5 text-xs"
            >
              <div class="min-w-0 flex items-center gap-1.5">
                <span class="mono text-[11px] font-semibold text-[var(--accent)]">#{{ tp.id }}</span>
                <span class="truncate font-medium text-[var(--ink)]">{{ tp.title }}</span>
                <span v-if="tp.pinned" class="badge badge-blue !text-[10px]">置顶</span>
                <span v-if="tp.closed" class="badge badge-gray !text-[10px]">已关闭</span>
              </div>
              <div class="flex shrink-0 items-center gap-1">
                <button
                  type="button"
                  class="btn btn-ghost btn-xs"
                  :disabled="togglingTopicId === tp.id"
                  :title="tp.closed ? '重新开放此子话题（需管理权限）' : '关闭锁定此子话题（需管理权限）'"
                  @click="toggleForumTopicClosed(tp)"
                >
                  {{ togglingTopicId === tp.id ? '处理中…' : tp.closed ? '重开' : '关闭' }}
                </button>
                <button
                  type="button"
                  class="btn btn-xs"
                  :disabled="tp.closed"
                  :title="tp.closed ? '已关闭的子话题无法发送消息' : '带入该群与子话题 ID 到批量群发'"
                  @click="sendTopicToBroadcast(liveInspectEntry, tp)"
                >
                  <Send class="h-3 w-3" />
                  群发到此话题
                </button>
              </div>
            </div>
          </div>
          <!-- 在已识别的话题群内直接新建子话题 -->
          <div
            v-if="liveInspectEntry.is_forum || inspectTopicsIsForum"
            class="flex items-center gap-1.5 pt-1"
          >
            <input
              v-model="newTopicTitle"
              maxlength="128"
              class="input flex-1 !py-1 text-xs"
              placeholder="新建子话题名称（如：官方公告 / VIP报价）…"
              @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); submitCreateForumTopic() } }"
            />
            <button
              type="button"
              class="btn btn-primary btn-xs shrink-0"
              :disabled="creatingTopic || !newTopicTitle.trim()"
              @click="submitCreateForumTopic"
            >
              <Plus class="h-3 w-3" />
              {{ creatingTopic ? '创建中…' : '新建话题' }}
            </button>
          </div>
        </div>
        </div>
      </div>
    </div>

    <!-- 打包为 Telegram 官方共享文件夹（t.me/addlist/...）弹窗 -->
    <div
      v-if="showShareFolderModal"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      @click.self="!shareFolderBusy && (showShareFolderModal = false)"
    >
      <div class="modal-panel w-full max-w-md space-y-3.5 p-6">
        <div class="flex items-start justify-between gap-2">
          <div>
            <h3 class="text-[15.5px] font-semibold text-[var(--ink)]">打包为共享文件夹（t.me/addlist）</h3>
            <p class="mt-0.5 text-xs text-[var(--muted)]">
              一键将所选群组/频道打包为官方 Telegram 共享文件夹邀请链接，对外推广或供新号一键批量全加。
            </p>
          </div>
          <button
            type="button"
            class="btn btn-ghost btn-xs"
            :disabled="shareFolderBusy"
            @click="showShareFolderModal = false"
          >
            <X class="h-4 w-4" />
          </button>
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">生成载体账号（需已加入待打包的群/频道）</label>
          <AppSelect
            v-model="shareFolderAccountId"
            :options="shareFolderAccountOptions"
            size="sm"
          />
          <p class="mt-1 text-[11px] text-[var(--muted)]">
            当前账号将打包 <strong class="tabular-nums text-[var(--ink)]">{{ shareFolderMatchedGroups.length }}</strong> 个群组/频道（Telegram 单文件夹最多支持 100 个公开或有邀人权限的群/频道）。
          </p>
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">文件夹名称（必填，1–12 字符）</label>
          <input
            v-model="shareFolderTitle"
            maxlength="12"
            class="input"
            placeholder="例如：精选频道"
            @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); submitExportShareFolder() } }"
          />
        </div>
        <div
          v-if="shareFolderResultUrl"
          class="space-y-2 rounded-[6px] border border-emerald-300/70 bg-emerald-50/70 p-3 text-xs dark:border-emerald-500/35 dark:bg-emerald-500/10"
        >
          <div class="font-semibold text-emerald-900 dark:text-emerald-200">
            共享文件夹链接已生成（共 {{ shareFolderResultCount }} 个群/频道）：
          </div>
          <div class="mono break-all font-medium text-emerald-800 dark:text-emerald-100">
            {{ shareFolderResultUrl }}
          </div>
          <div class="flex flex-wrap items-center gap-2 pt-1">
            <button type="button" class="btn btn-xs" @click="copyShareFolderUrl">
              <Copy class="h-3 w-3" />
              复制链接
            </button>
            <button type="button" class="btn btn-primary btn-xs" @click="bringShareFolderToJoinGroups">
              <UserPlus class="h-3 w-3" />
              带入批量加群（新号一键全加）
            </button>
          </div>
        </div>
        <div class="flex justify-end gap-2 pt-1">
          <button type="button" class="btn btn-sm" :disabled="shareFolderBusy" @click="showShareFolderModal = false">
            关闭
          </button>
          <button
            type="button"
            class="btn btn-primary btn-sm"
            :disabled="shareFolderBusy || !shareFolderTitle.trim() || shareFolderMatchedGroups.length === 0"
            @click="submitExportShareFolder"
          >
            <FolderKanban class="h-3.5 w-3.5" />
            {{ shareFolderBusy ? '生成中…' : '立即生成共享链接' }}
          </button>
        </div>
      </div>
    </div>

    <!-- 原生新建群组 / 话题群 / 频道弹窗 -->
    <div
      v-if="showCreateGroupModal"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      @click.self="!creatingGroup && (showCreateGroupModal = false)"
    >
      <div class="modal-panel w-full max-w-md space-y-3.5 p-6">
        <div class="flex items-start justify-between gap-2">
          <div>
            <h3 class="text-[15.5px] font-semibold text-[var(--ink)]">新建 Telegram 群组 / 频道</h3>
            <p class="mt-0.5 text-xs text-[var(--muted)]">
              直接调用 Telegram 原生建群接口，创建成功后自动写入资产库缓存，立即可用于群发或频道搬运。
            </p>
          </div>
          <button
            type="button"
            class="btn btn-ghost btn-xs"
            :disabled="creatingGroup"
            @click="showCreateGroupModal = false"
          >
            <X class="h-4 w-4" />
          </button>
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">创建者账号（将成为群主）</label>
          <AppSelect
            v-model="createGroupAccountId"
            :options="healthyCreateAccounts.map((a) => ({ value: a.id, label: accountLabel(a) }))"
            size="sm"
          />
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">创建类型</label>
          <div class="segmented w-full">
            <button
              v-for="opt in [
                { k: 'supergroup', l: '超级群组' },
                { k: 'forum', l: '话题群 (Forum)' },
                { k: 'channel', l: '广播频道' },
              ]"
              :key="opt.k"
              type="button"
              class="segmented-btn flex-1 !py-1 !text-xs"
              :class="createGroupKind === opt.k ? 'segmented-btn-active' : ''"
              @click="createGroupKind = opt.k as any"
            >
              {{ opt.l }}
            </button>
          </div>
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">名称（必填，1–128 字）</label>
          <input
            v-model="createGroupTitle"
            maxlength="128"
            class="input"
            placeholder="例如：北美 Web3 核心交流群"
          />
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">简介说明（选填，最多 255 字）</label>
          <textarea
            v-model="createGroupAbout"
            rows="2"
            maxlength="255"
            class="textarea text-xs"
            placeholder="群规或频道简介…"
          ></textarea>
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
            公开用户名 @username（选填，留空则创建为私有群/频道）
          </label>
          <input
            v-model="createGroupUsername"
            maxlength="33"
            class="input mono text-xs"
            placeholder="例如：my_brand_hub（5–32位字母/数字/下划线）"
          />
        </div>
        <div class="flex justify-end gap-2 pt-1">
          <button type="button" class="btn btn-sm" :disabled="creatingGroup" @click="showCreateGroupModal = false">
            取消
          </button>
          <button
            type="button"
            class="btn btn-primary btn-sm"
            :disabled="creatingGroup || !createGroupTitle.trim()"
            @click="submitCreateGroup"
          >
            <Plus class="h-3.5 w-3.5" />
            {{ creatingGroup ? '创建中…' : '立即创建' }}
          </button>
        </div>
      </div>
    </div>

    <!-- 存为防撞车群发预设弹窗 -->
    <div
      v-if="showSavePresetModal"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      @click.self="!savingPreset && (showSavePresetModal = false)"
    >
      <div class="modal-panel w-full max-w-md space-y-4 p-6">
        <div>
          <h3 class="text-[15.5px] font-semibold text-[var(--ink)]">保存为可复用群发目标预设</h3>
          <p class="mt-1 text-xs text-[var(--muted)]">
            已按「每群分配 1 个最健康可发账号 + 均衡分摊防过载」生成
            <strong class="tabular-nums text-[var(--ink)]">{{ presetPreviewTargets.length }}</strong> 个目标（分摊给
            <strong class="tabular-nums text-[var(--ink)]">{{ presetAccountCount }}</strong> 个号，单号最多
            <strong class="tabular-nums text-[var(--ink)]">{{ presetMaxPerAccount }}</strong> 群{{
              presetSkippedNoPost > 0 ? `，自动跳过只读/禁言群 ${presetSkippedNoPost} 个` : ''
            }}），保存后可在「批量群发 → 目标预设」随时一键载入。
          </p>
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">预设方案名称</label>
          <input
            v-model="presetNameDraft"
            class="input"
            placeholder="例如：北美币圈高活群组"
            @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); confirmSavePreset() } }"
          />
        </div>
        <div class="flex justify-end gap-2">
          <button type="button" class="btn btn-sm" :disabled="savingPreset" @click="showSavePresetModal = false">取消</button>
          <button
            type="button"
            class="btn btn-primary btn-sm"
            :disabled="savingPreset || !presetNameDraft.trim()"
            @click="confirmSavePreset"
          >
            <BookmarkPlus class="h-3.5 w-3.5" />
            {{ savingPreset ? '保存中…' : '确认保存预设' }}
          </button>
        </div>
      </div>
    </div>

    <!-- 群组资产标签全局治理弹窗（改名 / 合并 / 移除） -->
    <div
      v-if="showTagManageModal"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      @click.self="!manageTagBusy && (showTagManageModal = false)"
    >
      <div class="modal-panel w-full max-w-lg space-y-4 p-6">
        <div class="flex items-start justify-between gap-2">
          <div>
            <h3 class="text-[15.5px] font-semibold text-[var(--ink)]">群组标签治理（改名 / 合并 / 移除）</h3>
            <p class="mt-1 text-xs text-[var(--muted)]">
              跨页一键重命名、合并重复群标签或移除过期活动标签，保留各群备注及其他既有标签。
            </p>
          </div>
          <button type="button" class="btn btn-ghost btn-xs" :disabled="manageTagBusy" @click="showTagManageModal = false">
            <X class="h-4 w-4" />
          </button>
        </div>

        <div
          v-if="allTagsWithCounts.length === 0"
          class="rounded-[6px] bg-[var(--surface-alt)] px-4 py-6 text-center text-xs text-[var(--muted)]"
        >
          当前暂无已使用的群组业务标签。
        </div>

        <template v-else>
          <div class="max-h-56 divide-y divide-[var(--line-subtle)] overflow-y-auto rounded-[6px] border border-[var(--line-subtle)]">
            <div
              v-for="item in allTagsWithCounts"
              :key="item.tag"
              class="flex items-center justify-between gap-2 px-3 py-2 text-xs transition-colors"
              :class="
                manageFromTag === item.tag ? 'bg-[var(--accent-soft)]' : 'hover:bg-[var(--surface-hover)]'
              "
            >
              <div class="flex min-w-0 items-center gap-2">
                <span class="truncate font-medium text-[var(--ink)]">#{{ item.tag }}</span>
                <span class="badge badge-gray shrink-0 tabular-nums">{{ item.count }} 群</span>
              </div>
              <div class="flex shrink-0 items-center gap-1.5">
                <button
                  type="button"
                  class="btn btn-xs"
                  :disabled="tagMutationBusy"
                  @click="selectGroupTagToRename(item.tag)"
                >
                  <Pencil class="h-3 w-3" />
                  改名 / 合并
                </button>
                <button
                  type="button"
                  class="btn btn-ghost btn-xs text-rose-700 hover:bg-rose-500/10 dark:text-rose-300"
                  :disabled="tagMutationBusy"
                  title="从当前可见全部群组中移除此标签"
                  @click="submitDeleteGroupTag(item.tag, item.count)"
                >
                  <Trash2 class="h-3 w-3" />
                  移除
                </button>
              </div>
            </div>
          </div>

          <div
            v-if="manageFromTag"
            class="space-y-3 rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3.5"
          >
            <div class="flex items-center justify-between gap-2 text-xs">
              <span class="inline-flex items-center gap-1.5 font-semibold text-[var(--ink)]">
                <ArrowRightLeft class="h-3.5 w-3.5 text-[var(--accent)]" />
                重命名或合并群标签：<code>#{{ manageFromTag }}</code>
              </span>
              <button
                type="button"
                class="text-[11px] text-[var(--muted)] hover:text-[var(--ink)]"
                @click="manageFromTag = ''; manageToTag = ''"
              >
                取消选中
              </button>
            </div>
            <div>
              <label class="mb-1 block text-[11.5px] font-medium text-[var(--ink-secondary)]">
                目标群标签名（输入已有群标签名将自动合并去重）
              </label>
              <input
                v-model="manageToTag"
                class="input"
                maxlength="24"
                placeholder="例如：北美币圈高活"
                @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); submitRenameGroupTag() } }"
              />
            </div>
            <div v-if="otherMergeGroupTags.length > 0" class="space-y-1">
              <div class="text-[11px] text-[var(--muted)]">快速合并到已有群标签：</div>
              <div class="flex flex-wrap gap-1.5">
                <button
                  v-for="item in otherMergeGroupTags.slice(0, 12)"
                  :key="`gmerge-${item.tag}`"
                  type="button"
                  class="cursor-pointer rounded-[4px] bg-[var(--surface)] px-2 py-0.5 text-[11px] font-medium text-[var(--ink-secondary)] hover:bg-[var(--accent-soft)] hover:text-[var(--accent)]"
                  @click="manageToTag = item.tag"
                >
                  → #{{ item.tag }}
                </button>
              </div>
            </div>
            <div class="flex justify-end gap-2">
              <button
                type="button"
                class="btn btn-sm"
                :disabled="manageTagBusy"
                @click="manageFromTag = ''; manageToTag = ''"
              >
                重置
              </button>
              <button
                type="button"
                class="btn btn-primary btn-sm"
                :disabled="
                  tagMutationBusy ||
                  !manageToTag.trim().replace(/^#+/, '').trim() ||
                  manageToTag.trim().replace(/^#+/, '').trim() === manageFromTag
                "
                @click="submitRenameGroupTag"
              >
                {{ manageTagBusy ? '处理中…' : '确认改名 / 合并' }}
              </button>
            </div>
          </div>
        </template>

        <div class="flex justify-end">
          <button type="button" class="btn btn-sm" :disabled="manageTagBusy" @click="showTagManageModal = false">关闭</button>
        </div>
      </div>
    </div>
  </div>
</template>
