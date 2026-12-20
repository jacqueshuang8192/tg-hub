<script setup lang="ts">
/**
 * 私聊关键词自动回复工作台视图。
 *
 * 上半部分左栏管理自动回复规则库（支持优先级排序、包含/正则/兜底欢迎语模式、排除词、Spintax 话术、
 * 配图复用、单用户冷却时间与命中推送告警），右栏启动多账号后台私聊自动回复监听任务；
 * 下半部分实时展示运行中与历史自动回复任务。
 */
import { computed, onMounted, ref } from 'vue'
import {
  Bell,
  BookOpen,
  Bot,
  Download,
  FileUp,
  ImagePlus,
  MessageSquare,
  Pencil,
  Play,
  Plus,
  Power,
  RotateCcw,
  Search,
  Sparkles,
  Square,
  Tag,
  Trash2,
  Upload,
  UserCheck,
  X,
} from 'lucide-vue-next'
import {
  accountLabel,
  api,
  statusBadgeClass,
  type AutoReplyRule,
  type BroadcastTarget,
  type InboxAgentInfo,
  type KnowledgeBaseEntry,
} from '../api/client'
import AppSelect from '../components/AppSelect.vue'
import MessageTemplateBar from '../components/MessageTemplateBar.vue'
import TargetPickerModal from '../components/TargetPickerModal.vue'
import AccountTagQuickSelect from '../components/accounts/AccountTagQuickSelect.vue'
import { askConfirm, refreshAutoReplyRules, store, toast } from '../stores/app'

const activeTab = ref<'rules' | 'kb'>('rules')

// 规则编辑器状态
const editingId = ref<string | null>(null)
const ruleName = ref('')
const rulePriority = ref(10)
const ruleMatchMode = ref<'contains' | 'regex' | 'any'>('contains')
const ruleKeywordsText = ref('')
const ruleExcludeText = ref('')
const ruleReplyText = ref('')
const ruleParseMode = ref<'plain' | 'markdown' | 'html'>('plain')
const ruleImagePath = ref<string | null>(null)
const ruleImagePreview = ref<string>('')
const ruleFilePath = ref<string | null>(null)
const ruleFileName = ref<string>('')
const ruleNoWebpage = ref(false)
const ruleCooldown = ref(60)
const ruleNotifyOnHit = ref(false)
const ruleAiEnabled = ref(false)
const ruleAiPrompt = ref('')
const ruleAutoLeadTag = ref('')
const ruleAutoLeadStatus = ref<'' | 'contacted' | 'replied' | 'converted'>('')
const ruleAutoAssignTo = ref('')
const ruleEnabled = ref(true)
const inboxAgents = ref<InboxAgentInfo[]>([])
const uploadingImg = ref(false)
const uploadingMedia = ref(false)
const savingRule = ref(false)

const agentAssignOptions = computed(() => [
  { value: '', label: '不自动派单' },
  { value: '__round_robin__', label: '均衡轮询派单 (Round-Robin)' },
  ...inboxAgents.value.map((a) => ({
    value: a.username,
    label: `指定坐席 · @${a.username} (${a.role_label})`,
  })),
])

// AI 企业知识库 (FAQ) 状态
const kbEntries = ref<KnowledgeBaseEntry[]>([])
const kbLoading = ref(false)
const kbEditingId = ref<string | null>(null)
const kbTitle = ref('')
const kbCategory = ref('产品与定价')
const kbPriority = ref(10)
const kbKeywordsText = ref('')
const kbContent = ref('')
const kbAlwaysInclude = ref(false)
const kbEnabled = ref(true)
const kbSaving = ref(false)

// 规则列表排序与命中统计清零
const ruleSortMode = ref<'priority' | 'hits'>('priority')
const resettingRuleStats = ref(false)
const totalRuleHits = computed(() =>
  store.autoReplyRules.reduce((sum, r) => sum + (r.hit_count || 0), 0),
)
const sortedAutoReplyRules = computed(() => {
  const list = [...store.autoReplyRules]
  if (ruleSortMode.value === 'hits') {
    return list.sort((a, b) => (b.hit_count || 0) - (a.hit_count || 0) || a.priority - b.priority)
  }
  return list.sort((a, b) => a.priority - b.priority)
})

async function resetRuleHitStats(rule?: AutoReplyRule) {
  const ok = await askConfirm({
    title: rule ? `清零规则「${rule.name}」命中统计` : '清零全部规则命中统计',
    message: rule
      ? `确定将规则「${rule.name}」的历史命中次数清零？不会影响规则本身。`
      : '确定清零所有自动回复规则的累计命中统计，重新开始新周期效果对比？',
    confirmText: '确认清零',
  })
  if (!ok) return
  resettingRuleStats.value = true
  try {
    await api.resetAutoReplyRuleStats(rule?.id)
    await refreshAutoReplyRules()
    toast(rule ? `已清零规则「${rule.name}」命中统计` : '已清零全部规则命中统计', 'success')
  } catch (e: any) {
    toast(e.message || '清零统计失败', 'error')
  } finally {
    resettingRuleStats.value = false
  }
}

// 规则在线命中试测器状态
const ruleTestText = ref('')
const ruleTestScene = ref<'dm' | 'group'>('dm')
const ruleTesting = ref(false)
const ruleTestResult = ref<{
  matched: boolean
  scene: 'dm' | 'group'
  checked_rules: number
  skipped_any_in_group: boolean
  rule: AutoReplyRule | null
  matched_keyword: string
  rendered_preview: string
  kb_titles: string[]
  crm_actions: string[]
} | null>(null)

// 知识库批量导入弹窗状态
const showKbImportModal = ref(false)
const kbImportText = ref('')
const kbImportCategory = ref('产品与定价')
const kbImporting = ref(false)

async function runRuleTest() {
  if (!ruleTestText.value.trim() || ruleTesting.value) return
  ruleTesting.value = true
  try {
    ruleTestResult.value = await api.testAutoReplyRules({
      text: ruleTestText.value.trim(),
      scene: ruleTestScene.value,
      rule_ids: Array.from(selectedRuleIds.value),
    })
  } catch (e: any) {
    toast(e.message || '规则命中试测失败', 'error')
  } finally {
    ruleTesting.value = false
  }
}

async function submitKbBulkImport() {
  if (!kbImportText.value.trim() || kbImporting.value) return
  kbImporting.value = true
  try {
    const res = await api.importKb({
      raw_text: kbImportText.value,
      default_category: kbImportCategory.value.trim(),
    })
    toast(`已批量导入 ${res.imported} 条企业知识库条目`, 'success')
    kbImportText.value = ''
    showKbImportModal.value = false
    await loadKbEntries(true)
  } catch (e: any) {
    toast(e.message || '批量导入知识库失败', 'error')
  } finally {
    kbImporting.value = false
  }
}

function exportKbJson() {
  if (kbEntries.value.length === 0) return toast('当前没有可导出的知识库条目', 'info')
  const payload = kbEntries.value.map((k) => ({
    title: k.title,
    category: k.category,
    keywords: k.keywords,
    content: k.content,
    always_include: k.always_include,
    enabled: k.enabled,
    priority: k.priority,
  }))
  const blob = new Blob([JSON.stringify(payload, null, 2)], { type: 'application/json;charset=utf-8' })
  const url = URL.createObjectURL(blob)
  const a = document.createElement('a')
  a.href = url
  a.download = `tg-hub-kb-${new Date().toISOString().slice(0, 10).replace(/-/g, '')}.json`
  document.body.appendChild(a)
  a.click()
  a.remove()
  URL.revokeObjectURL(url)
  toast(`已导出 ${payload.length} 条知识库 JSON`, 'success')
}

// 知识库在线匹配模拟器状态
const kbTestQuery = ref('')
const kbTestWithAi = ref(false)
const kbTestPrompt = ref('')
const kbTesting = ref(false)
const kbTestResult = ref<{
  matched: KnowledgeBaseEntry[]
  context: string
  ai_reply: string | null
} | null>(null)

const enabledKbCount = computed(() => kbEntries.value.filter((k) => k.enabled).length)

// 启动自动回复监听任务表单
const taskName = ref('')
const selectedAccountIds = ref<Set<string>>(new Set())
const selectedRuleIds = ref<Set<string>>(new Set())
const pollInterval = ref(10)
const replyDelayMin = ref(2)
const replyDelayMax = ref<number | string>(6)
const skipBots = ref(true)
const autoSaveLead = ref(true)
const autoLeadTag = ref('主动咨询')
const dutyStart = ref('')
const dutyEnd = ref('')
const simulateTyping = ref(true)
const standbyTag = ref('')
const groupTargets = ref<BroadcastTarget[]>([])
const showGroupPicker = ref(false)
const startingTask = ref(false)

function removeGroupTarget(accountId: string, groupId: number) {
  groupTargets.value = groupTargets.value.filter(
    (g) => !(g.account_id === accountId && g.group_id === groupId),
  )
}

function onConfirmGroupTargets(targets: BroadcastTarget[]) {
  groupTargets.value = targets
  // 自动同步勾选群聊所属账号，便于直观感知监听账号数
  const next = new Set(selectedAccountIds.value)
  for (const t of targets) {
    if (t.account_id) next.add(t.account_id)
  }
  selectedAccountIds.value = next
  showGroupPicker.value = false
}

const standbyTagOptions = computed(() => {
  const counts = new Map<string, number>()
  for (const a of store.accounts) {
    if (a.status !== '可用') continue
    for (const tg of a.tags || []) {
      const clean = tg.trim()
      if (clean) counts.set(clean, (counts.get(clean) || 0) + 1)
    }
  }
  return [
    { value: '', label: '不启用热备接管' },
    ...Array.from(counts.entries())
      .sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]))
      .map(([tg, cnt]) => ({ value: tg, label: `热备池 #${tg} (${cnt} 可用号)` })),
  ]
})

const autoReplyTasks = computed(() => store.tasks.filter((t) => t.kind === 'auto_reply'))
const enabledRuleCount = computed(() => store.autoReplyRules.filter((r) => r.enabled).length)

onMounted(() => {
  refreshAutoReplyRules()
  loadKbEntries(true)
  api
    .listInboxAgents()
    .then((res) => {
      inboxAgents.value = Array.isArray(res?.agents) ? res.agents : []
    })
    .catch(() => {})
})

async function loadKbEntries(silent = false) {
  kbLoading.value = true
  try {
    kbEntries.value = await api.listKb()
  } catch (e: any) {
    if (!silent) toast(e.message || '加载知识库失败', 'error')
  } finally {
    kbLoading.value = false
  }
}

function resetKbForm() {
  kbEditingId.value = null
  kbTitle.value = ''
  kbCategory.value = '产品与定价'
  kbPriority.value = 10
  kbKeywordsText.value = ''
  kbContent.value = ''
  kbAlwaysInclude.value = false
  kbEnabled.value = true
}

function editKbEntry(entry: KnowledgeBaseEntry) {
  kbEditingId.value = entry.id
  kbTitle.value = entry.title
  kbCategory.value = entry.category || ''
  kbPriority.value = entry.priority
  kbKeywordsText.value = (entry.keywords || []).join('\n')
  kbContent.value = entry.content
  kbAlwaysInclude.value = !!entry.always_include
  kbEnabled.value = entry.enabled
}

async function submitKbEntry() {
  if (!kbTitle.value.trim()) return toast('请填写知识条目标题', 'error')
  if (!kbContent.value.trim()) return toast('请填写标准业务口径或 FAQ 答案内容', 'error')
  const keywords = kbKeywordsText.value
    .split(/[\n,，]+/)
    .map((s) => s.trim())
    .filter(Boolean)
  kbSaving.value = true
  try {
    await api.saveKb({
      id: kbEditingId.value || undefined,
      title: kbTitle.value.trim(),
      category: kbCategory.value.trim(),
      keywords,
      content: kbContent.value.trim(),
      always_include: kbAlwaysInclude.value,
      enabled: kbEnabled.value,
      priority: Number(kbPriority.value) || 10,
    })
    toast(kbEditingId.value ? '知识条目已更新（AI 自动回复与收件箱实时生效）' : '知识条目已添加', 'success')
    resetKbForm()
    await loadKbEntries(true)
  } catch (e: any) {
    toast(e.message || '保存知识条目失败', 'error')
  } finally {
    kbSaving.value = false
  }
}

async function toggleKbEntry(entry: KnowledgeBaseEntry) {
  try {
    await api.saveKb({
      id: entry.id,
      title: entry.title,
      category: entry.category,
      keywords: entry.keywords,
      content: entry.content,
      always_include: entry.always_include,
      enabled: !entry.enabled,
      priority: entry.priority,
    })
    await loadKbEntries(true)
    toast(`知识条目「${entry.title}」已${!entry.enabled ? '启用' : '停用'}`, 'info')
  } catch (e: any) {
    toast(e.message || '切换失败', 'error')
  }
}

async function removeKbEntry(entry: KnowledgeBaseEntry) {
  const ok = await askConfirm({
    title: `删除知识条目「${entry.title}」`,
    message: '删除后 AI 自动回复与统一收件箱 AI 草稿将不再引用该条知识。确认删除？',
    confirmText: '确认删除',
    danger: true,
  })
  if (!ok) return
  try {
    await api.deleteKb(entry.id)
    if (kbEditingId.value === entry.id) resetKbForm()
    await loadKbEntries(true)
    toast('知识条目已删除', 'success')
  } catch (e: any) {
    toast(e.message || '删除失败', 'error')
  }
}

async function runKbTest() {
  if (!kbTestQuery.value.trim()) return toast('请输入模拟客户提问内容', 'error')
  kbTesting.value = true
  try {
    kbTestResult.value = await api.testKb({
      query: kbTestQuery.value.trim(),
      with_ai: kbTestWithAi.value,
      rule_prompt: kbTestPrompt.value.trim() || undefined,
    })
  } catch (e: any) {
    toast(e.message || '模拟匹配失败', 'error')
  } finally {
    kbTesting.value = false
  }
}

function resetRuleForm() {
  editingId.value = null
  ruleName.value = ''
  rulePriority.value = 10
  ruleMatchMode.value = 'contains'
  ruleKeywordsText.value = ''
  ruleExcludeText.value = ''
  ruleReplyText.value = ''
  ruleParseMode.value = 'plain'
  ruleImagePath.value = null
  ruleImagePreview.value = ''
  ruleFilePath.value = null
  ruleFileName.value = ''
  ruleNoWebpage.value = false
  ruleCooldown.value = 60
  ruleNotifyOnHit.value = false
  ruleAiEnabled.value = false
  ruleAiPrompt.value = ''
  ruleAutoLeadTag.value = ''
  ruleAutoLeadStatus.value = ''
  ruleAutoAssignTo.value = ''
  ruleEnabled.value = true
}

function loadRuleForEdit(r: AutoReplyRule) {
  editingId.value = r.id
  ruleName.value = r.name
  rulePriority.value = r.priority
  ruleMatchMode.value = r.match_mode
  ruleKeywordsText.value = (r.keywords || []).join('\n')
  ruleExcludeText.value = (r.exclude_keywords || []).join('\n')
  ruleReplyText.value = r.reply_text
  ruleParseMode.value =
    r.parse_mode === 'markdown' || r.parse_mode === 'html' ? r.parse_mode : 'plain'
  ruleImagePath.value = r.image_path || null
  ruleImagePreview.value = ''
  ruleFilePath.value = r.file_path || null
  ruleFileName.value = r.file_path ? r.file_path.split('/').pop() || '已附文件' : ''
  ruleNoWebpage.value = !!r.no_webpage
  ruleCooldown.value = r.cooldown_minutes
  ruleNotifyOnHit.value = r.notify_on_hit
  ruleAiEnabled.value = !!r.ai_enabled
  ruleAiPrompt.value = r.ai_prompt || ''
  ruleAutoLeadTag.value = r.auto_lead_tag || ''
  ruleAutoLeadStatus.value =
    r.auto_lead_status === 'contacted' ||
    r.auto_lead_status === 'replied' ||
    r.auto_lead_status === 'converted'
      ? r.auto_lead_status
      : ''
  ruleAutoAssignTo.value = r.auto_assign_to || ''
  ruleEnabled.value = r.enabled
}

async function onUploadRuleMedia(e: Event) {
  const f = (e.target as HTMLInputElement).files?.[0]
  if (!f) return
  uploadingMedia.value = true
  try {
    const fd = new FormData()
    fd.append('file', f, f.name)
    const res = await api.uploadBroadcastMedia(fd)
    ruleFilePath.value = res.path
    ruleFileName.value = res.filename || f.name
    toast(`规则附件「${ruleFileName.value}」上传成功`, 'success')
  } catch (err: any) {
    toast(err.message || '附件上传失败', 'error')
  } finally {
    uploadingMedia.value = false
    ;(e.target as HTMLInputElement).value = ''
  }
}

async function onUploadRuleImage(e: Event) {
  const f = (e.target as HTMLInputElement).files?.[0]
  if (!f) return
  uploadingImg.value = true
  try {
    const fd = new FormData()
    fd.append('file', f, f.name)
    const res = await api.uploadBroadcastImage(fd)
    ruleImagePath.value = res.path
    ruleImagePreview.value = res.preview_data_url
    toast('规则配图上传成功', 'success')
  } catch (err: any) {
    toast(err.message || '图片上传失败', 'error')
  } finally {
    uploadingImg.value = false
    ;(e.target as HTMLInputElement).value = ''
  }
}

async function submitRule() {
  if (!ruleName.value.trim()) return toast('请填写规则名称', 'error')
  const keywords = ruleKeywordsText.value
    .split('\n')
    .map((s) => s.trim())
    .filter(Boolean)
  const exclude_keywords = ruleExcludeText.value
    .split('\n')
    .map((s) => s.trim())
    .filter(Boolean)
  if (ruleMatchMode.value !== 'any' && keywords.length === 0) {
    return toast('非兜底模式请至少填写一个触发关键词', 'error')
  }
  if (
    !ruleAiEnabled.value &&
    !ruleReplyText.value.trim() &&
    !ruleImagePath.value &&
    !ruleFilePath.value
  ) {
    return toast('请填写回复文案、上传配图或附件（或开启 AI 智能回复）', 'error')
  }
  savingRule.value = true
  try {
    await api.saveAutoReplyRule({
      id: editingId.value || undefined,
      name: ruleName.value.trim(),
      enabled: ruleEnabled.value,
      priority: Number(rulePriority.value) || 10,
      match_mode: ruleMatchMode.value,
      keywords,
      exclude_keywords,
      reply_text: ruleReplyText.value.trim(),
      parse_mode: ruleParseMode.value,
      image_path: ruleImagePath.value,
      file_path: ruleFilePath.value,
      no_webpage: ruleNoWebpage.value,
      notify_on_hit: ruleNotifyOnHit.value,
      cooldown_minutes: Math.max(0, Number(ruleCooldown.value) || 0),
      ai_enabled: ruleAiEnabled.value,
      ai_prompt: ruleAiPrompt.value.trim(),
      auto_lead_tag: ruleAutoLeadTag.value.trim(),
      auto_lead_status: ruleAutoLeadStatus.value,
      auto_assign_to: ruleAutoAssignTo.value,
    })
    toast(editingId.value ? '自动回复规则已更新（运行中任务自动热加载）' : '自动回复规则已创建', 'success')
    resetRuleForm()
    await refreshAutoReplyRules()
  } catch (e: any) {
    toast(e.message || '保存规则失败', 'error')
  } finally {
    savingRule.value = false
  }
}

async function toggleRule(r: AutoReplyRule) {
  try {
    await api.toggleAutoReplyRule(r.id, !r.enabled)
    await refreshAutoReplyRules()
    toast(`规则「${r.name}」已${!r.enabled ? '启用' : '停用'}`, 'info')
  } catch (e: any) {
    toast(e.message || '切换失败', 'error')
  }
}

async function removeRule(r: AutoReplyRule) {
  const ok = await askConfirm({
    title: `删除规则「${r.name}」`,
    message: '删除后运行中的自动回复任务将不再匹配此规则。确认删除？',
    confirmText: '确认删除',
    danger: true,
  })
  if (!ok) return
  try {
    await api.deleteAutoReplyRule(r.id)
    if (editingId.value === r.id) resetRuleForm()
    await refreshAutoReplyRules()
    toast('规则已删除', 'success')
  } catch (e: any) {
    toast(e.message || '删除失败', 'error')
  }
}

function toggleAccount(id: string) {
  const next = new Set(selectedAccountIds.value)
  if (next.has(id)) next.delete(id)
  else next.add(id)
  selectedAccountIds.value = next
}

function toggleRuleScope(id: string) {
  const next = new Set(selectedRuleIds.value)
  if (next.has(id)) next.delete(id)
  else next.add(id)
  selectedRuleIds.value = next
}

async function startWatcherTask() {
  const idSet = new Set(selectedAccountIds.value)
  for (const g of groupTargets.value) {
    if (g.account_id) idSet.add(g.account_id)
  }
  const ids = Array.from(idSet)
  if (ids.length === 0) return toast('请至少选择一个监听账号或附加答疑群组', 'error')
  if (enabledRuleCount.value === 0) return toast('请先创建并启用至少一条自动回复规则', 'error')
  const scopedRuleIds = Array.from(selectedRuleIds.value).filter((rid) =>
    store.autoReplyRules.some((r) => r.id === rid),
  )
  if (scopedRuleIds.length > 0) {
    const anyEnabled = store.autoReplyRules.some(
      (r) => scopedRuleIds.includes(r.id) && r.enabled,
    )
    if (!anyEnabled) {
      return toast('当前指定的规则均处于停用状态，请至少启用其中一条或清空指定范围', 'error')
    }
  }
  startingTask.value = true
  try {
    const task = await api.startAutoReplyTask({
      name: taskName.value.trim() || undefined,
      account_ids: ids,
      rule_ids: scopedRuleIds,
      poll_interval_secs: Number(pollInterval.value) || 10,
      reply_delay_secs: Number(replyDelayMin.value) || 2,
      reply_delay_max:
        replyDelayMax.value !== '' && Number(replyDelayMax.value) > 0
          ? Number(replyDelayMax.value)
          : null,
      skip_bots: skipBots.value,
      auto_save_lead: autoSaveLead.value,
      lead_tag: autoLeadTag.value.trim(),
      active_start: dutyStart.value.trim() || null,
      active_end: dutyEnd.value.trim() || null,
      simulate_typing: simulateTyping.value,
      standby_tag: standbyTag.value,
      group_targets: groupTargets.value,
    })
    toast(
      groupTargets.value.length > 0
        ? `已启动私聊 + ${groupTargets.value.length} 群自动答疑监听（${ids.length} 个账号）`
        : `已启动私聊自动回复监听（${ids.length} 个账号）`,
      'success',
    )
    taskName.value = ''
    store.detailTaskId = task.id
  } catch (e: any) {
    toast(e.message || '启动失败', 'error')
  } finally {
    startingTask.value = false
  }
}

async function stopAutoReplyTask(id: string) {
  try {
    await api.stopTask(id)
    toast('已发送停止指令', 'info')
  } catch (e: any) {
    toast(e.message || '停止任务失败', 'error')
  }
}

async function resumeAutoReplyTask(id: string) {
  try {
    await api.resumeTask(id)
    toast('已恢复自动回复监听任务', 'success')
  } catch (e: any) {
    toast(e.message || '恢复任务失败', 'error')
  }
}

async function deleteAutoReplyTask(id: string) {
  const ok = await askConfirm({
    title: '删除自动回复任务记录',
    message: '确定删除此自动回复任务记录？不影响已保存的自动回复规则。',
    confirmText: '确认删除',
    danger: true,
  })
  if (!ok) return
  try {
    await api.deleteTask(id)
    toast('任务记录已删除', 'success')
  } catch (e: any) {
    toast(e.message || '删除任务失败', 'error')
  }
}

function matchModeLabel(m: string): string {
  if (m === 'regex') return '正则匹配'
  if (m === 'any') return '任意兜底欢迎语'
  return '关键词包含'
}

function crmStatusLabel(st?: string): string {
  if (st === 'converted') return '已成交'
  if (st === 'replied') return '已回复'
  if (st === 'contacted') return '已触达'
  return ''
}
</script>

<template>
  <div class="space-y-3.5">
    <!-- 顶部分段切换：自动回复规则与监听 vs AI 企业知识库 (FAQ) -->
    <div class="card flex flex-wrap items-center justify-between gap-3 px-5 py-3.5">
      <div>
        <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">7×24 智能自动回复与 AI 企业知识库</h3>
        <p class="mt-0.5 text-xs text-[var(--muted)]">
          支持关键词 / 正则 / AI 拟人自动应答与视频/PDF 附件回复；右侧「AI 企业知识库」实时共享注入 7×24 自动回复与收件箱 AI 草稿。
        </p>
      </div>
      <div class="segmented">
        <button
          type="button"
          class="segmented-btn"
          :class="{ 'segmented-btn-active': activeTab === 'rules' }"
          @click="activeTab = 'rules'"
        >
          <Bot class="mr-1 inline h-3.5 w-3.5" />
          自动回复规则
          <span class="badge badge-blue ml-1.5 tabular-nums">{{ enabledRuleCount }}</span>
        </button>
        <button
          type="button"
          class="segmented-btn"
          :class="{ 'segmented-btn-active': activeTab === 'kb' }"
          @click="
            () => {
              activeTab = 'kb'
              loadKbEntries(true)
            }
          "
        >
          <BookOpen class="mr-1 inline h-3.5 w-3.5" />
          AI 企业知识库 (FAQ)
          <span class="badge badge-green ml-1.5 tabular-nums">{{ enabledKbCount }}</span>
        </button>
      </div>
    </div>

    <template v-if="activeTab === 'rules'">
    <div class="grid grid-cols-1 gap-3.5 xl:grid-cols-12">
      <!-- 左 7 列：自动回复规则编辑与列表 -->
      <div class="space-y-3.5 xl:col-span-7">
        <!-- 规则编辑表单 -->
        <div class="card space-y-3.5 p-5">
          <div class="flex items-center justify-between gap-2">
            <div class="flex items-center gap-2">
              <Bot class="h-4.5 w-4.5 text-[var(--accent)]" />
              <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">
                {{ editingId ? '编辑自动回复规则' : '新建私聊自动回复规则' }}
              </h3>
            </div>
            <button v-if="editingId" type="button" class="btn btn-xs" @click="resetRuleForm">
              取消编辑
            </button>
          </div>

          <div class="grid grid-cols-1 gap-3 sm:grid-cols-12">
            <div class="sm:col-span-5">
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">规则名称</label>
              <input v-model="ruleName" class="input" placeholder="例如：报价咨询自动回复" />
            </div>
            <div class="sm:col-span-4">
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">匹配方式</label>
              <AppSelect
                v-model="ruleMatchMode"
                :options="[
                  { value: 'contains', label: '关键词包含（不区分大小写）' },
                  { value: 'regex', label: '正则表达式（Regex）' },
                  { value: 'any', label: '任意私聊兜底欢迎语' },
                ]"
              />
            </div>
            <div class="sm:col-span-3">
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">优先级（小优先）</label>
              <input v-model.number="rulePriority" type="number" min="1" max="999" class="input tabular-nums" />
            </div>
          </div>

          <div v-if="ruleMatchMode !== 'any'" class="grid grid-cols-1 gap-3 sm:grid-cols-2">
            <div>
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
                触发关键词（每行一个）
              </label>
              <textarea
                v-model="ruleKeywordsText"
                rows="4"
                class="textarea mono text-xs"
                :placeholder="ruleMatchMode === 'regex' ? '多少钱|怎么(买|付|开户)' : '价格\n报价\n怎么买\n客服'"
              ></textarea>
            </div>
            <div>
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
                排除词（可选，每行一个）
              </label>
              <textarea
                v-model="ruleExcludeText"
                rows="4"
                class="textarea text-xs"
                placeholder="广告&#10;推广"
              ></textarea>
            </div>
          </div>

          <div class="rounded-[6px] border border-[var(--border)] bg-[var(--surface-alt)]/70 p-3 space-y-2">
            <div class="flex flex-wrap items-center justify-between gap-2">
              <label class="flex cursor-pointer items-center gap-2 text-xs font-medium text-[var(--ink)]">
                <input v-model="ruleAiEnabled" type="checkbox" />
                <Sparkles class="h-3.5 w-3.5 text-violet-500" />
                <span>启用 AI 拟人智能回复（读取最近 6 条对话上下文）</span>
              </label>
              <span class="text-[11px] text-[var(--muted)]">
                自动检索「AI 企业知识库」中匹配 FAQ 注入上下文；超时/故障自动降级为下方静态话术
              </span>
            </div>
            <div v-if="ruleAiEnabled">
              <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">
                AI 角色设定与业务知识库提示词（System Prompt，留空使用默认专业客服人设）
              </label>
              <textarea
                v-model="ruleAiPrompt"
                rows="3"
                class="textarea text-xs"
                placeholder="例如：你是 XX 品牌海外客服专员，语气友好简短（不超过 2 句话），使用客户相同的语言回复。套餐：基础版 29U/月，专业版 79U/月；如需人工开通请引导客户留下邮箱。"
              ></textarea>
            </div>
          </div>

          <div class="space-y-1.5">
            <div class="flex flex-wrap items-center justify-between gap-2">
              <label class="block text-xs font-medium text-[var(--ink-secondary)]">
                {{ ruleAiEnabled ? 'AI 故障兜底话术（强烈建议填写，支持 Spintax 与变量）' : '自动回复内容' }}（支持 <code>{你好|您好}</code> 与
                <code v-pre>{{name}}</code> / <code v-pre>{{username}}</code> / <code v-pre>{{keyword}}</code>）
              </label>
              <AppSelect
                v-model="ruleParseMode"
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
            <MessageTemplateBar v-model="ruleReplyText" category="direct" />
            <textarea
              v-model="ruleReplyText"
              rows="3"
              class="textarea"
              placeholder="{您好|你好} {{name}}，收到您的咨询！最新价格表与开通说明如下…"
            ></textarea>
          </div>

          <div class="rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/70 p-3 space-y-2.5">
            <div class="flex flex-wrap items-center justify-between gap-2">
              <span class="flex items-center gap-1.5 text-xs font-medium text-[var(--ink)]">
                <UserCheck class="h-3.5 w-3.5 text-emerald-600 dark:text-emerald-400" />
                <span>命中后 CRM 与坐席自动联动（选填）</span>
              </span>
              <span class="text-[11px] text-[var(--muted)]">
                高意向客户触发规则并回复成功后自动写入线索标签、推进阶段并派发给指定或负载最轻客服
              </span>
            </div>
            <div class="grid grid-cols-1 gap-2.5 sm:grid-cols-3">
              <div>
                <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">
                  自动 CRM 打标
                </label>
                <input
                  v-model="ruleAutoLeadTag"
                  class="input text-xs"
                  placeholder="例如：高意向 / 待报价"
                />
              </div>
              <div>
                <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">
                  推进线索阶段（不降级已成交）
                </label>
                <AppSelect
                  v-model="ruleAutoLeadStatus"
                  :options="[
                    { value: '', label: '保持不变' },
                    { value: 'contacted', label: '推进为：已触达' },
                    { value: 'replied', label: '推进为：已回复' },
                    { value: 'converted', label: '推进为：已成交' },
                  ]"
                  size="sm"
                />
              </div>
              <div>
                <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">
                  自动认领/指派坐席
                </label>
                <AppSelect
                  v-model="ruleAutoAssignTo"
                  :options="agentAssignOptions"
                  size="sm"
                />
              </div>
            </div>
          </div>

          <div class="flex flex-wrap items-center gap-3">
            <div v-if="ruleImagePath" class="flex items-center gap-2 rounded-[6px] bg-[var(--surface-alt)] px-2.5 py-1.5 text-xs">
              <img v-if="ruleImagePreview" :src="ruleImagePreview" alt="配图" class="h-8 w-8 rounded object-cover" />
              <span class="mono max-w-[180px] truncate text-[11px] text-[var(--ink)]">已附配图</span>
              <button
                type="button"
                class="text-rose-500 hover:text-rose-700"
                @click="
                  () => {
                    ruleImagePath = null
                    ruleImagePreview = ''
                  }
                "
              >
                <X class="h-3.5 w-3.5" />
              </button>
            </div>
            <label class="btn btn-xs cursor-pointer">
              <ImagePlus class="h-3.5 w-3.5" />
              {{ uploadingImg ? '上传中…' : ruleImagePath ? '更换配图' : '附加配图' }}
              <input type="file" accept="image/*" class="hidden" @change="onUploadRuleImage" />
            </label>

            <div v-if="ruleFilePath" class="flex items-center gap-1.5 rounded-[6px] bg-[var(--surface-alt)] px-2.5 py-1.5 text-xs">
              <FileUp class="h-3.5 w-3.5 text-[var(--accent)]" />
              <span class="mono max-w-[160px] truncate text-[11px] text-[var(--ink)]">{{ ruleFileName || '已附文件' }}</span>
              <button
                type="button"
                class="text-rose-500 hover:text-rose-700"
                @click="
                  () => {
                    ruleFilePath = null
                    ruleFileName = ''
                  }
                "
              >
                <X class="h-3.5 w-3.5" />
              </button>
            </div>
            <label class="btn btn-xs cursor-pointer" title="附加视频（内联播放）或 PDF/报价单等文档，上限 25MB">
              <FileUp class="h-3.5 w-3.5" />
              {{ uploadingMedia ? '上传中…' : ruleFilePath ? '更换视频/PDF' : '附加视频/PDF' }}
              <input
                type="file"
                accept="video/*,audio/*,.pdf,.zip,.doc,.docx,.xls,.xlsx,.ppt,.pptx,.txt"
                class="hidden"
                @change="onUploadRuleMedia"
              />
            </label>

            <div class="flex items-center gap-1.5 text-xs">
              <span class="text-[var(--muted)]">冷却(分)</span>
              <input
                v-model.number="ruleCooldown"
                type="number"
                min="0"
                max="10080"
                class="input !w-20 !py-1 tabular-nums text-xs"
                title="同一客户触发后冷却分钟数，防止循环回复"
              />
            </div>

            <label class="flex cursor-pointer items-center gap-1.5 text-xs text-[var(--ink-secondary)]">
              <input v-model="ruleNoWebpage" type="checkbox" />
              <span>关闭链接预览</span>
            </label>

            <label class="flex cursor-pointer items-center gap-1.5 text-xs text-[var(--ink-secondary)]">
              <input v-model="ruleNotifyOnHit" type="checkbox" />
              <Bell class="h-3.5 w-3.5 text-amber-500" />
              <span>命中推送告警</span>
            </label>

            <button
              type="button"
              class="btn btn-primary btn-sm ml-auto"
              :disabled="savingRule"
              @click="submitRule"
            >
              <Plus class="h-3.5 w-3.5" />
              {{ savingRule ? '保存中…' : editingId ? '保存修改' : '添加规则' }}
            </button>
          </div>
        </div>

        <!-- 已有规则列表 -->
        <div class="card space-y-3 p-5">
          <div class="flex flex-wrap items-center justify-between gap-2">
            <h3 class="text-[14px] font-semibold text-[var(--ink)]">
              规则列表
              <span class="tabular-nums text-xs font-normal text-[var(--muted)]">
                (启用 {{ enabledRuleCount }} / 共 {{ store.autoReplyRules.length }} 条 · 累计命中 {{ totalRuleHits }} 次)
              </span>
            </h3>
            <div v-if="store.autoReplyRules.length > 0" class="flex flex-wrap items-center gap-1.5">
              <div class="segmented">
                <button
                  type="button"
                  class="segmented-btn !px-2 !py-0.5 !text-[11px]"
                  :class="{ 'segmented-btn-active': ruleSortMode === 'priority' }"
                  @click="ruleSortMode = 'priority'"
                >
                  按优先级
                </button>
                <button
                  type="button"
                  class="segmented-btn !px-2 !py-0.5 !text-[11px]"
                  :class="{ 'segmented-btn-active': ruleSortMode === 'hits' }"
                  @click="ruleSortMode = 'hits'"
                >
                  按命中排行
                </button>
              </div>
              <button
                v-if="totalRuleHits > 0"
                type="button"
                class="btn btn-xs"
                :disabled="resettingRuleStats"
                title="清零全部自动回复规则的命中统计，开启新周期对比"
                @click="resetRuleHitStats()"
              >
                <RotateCcw class="h-3 w-3" />
                清零统计
              </button>
            </div>
          </div>

          <!-- 规则命中在线模拟器（验证正则/关键词优先级、排除词与群聊防刷屏护栏） -->
          <div class="space-y-2 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3 text-xs">
            <div class="flex flex-wrap items-center gap-2">
              <div class="segmented shrink-0">
                <button
                  type="button"
                  class="segmented-btn !px-2.5 !py-1 !text-[11px]"
                  :class="{ 'segmented-btn-active': ruleTestScene === 'dm' }"
                  @click="ruleTestScene = 'dm'"
                >
                  私聊模拟
                </button>
                <button
                  type="button"
                  class="segmented-btn !px-2.5 !py-1 !text-[11px]"
                  :class="{ 'segmented-btn-active': ruleTestScene === 'group' }"
                  @click="ruleTestScene = 'group'"
                >
                  群聊答疑模拟
                </button>
              </div>
              <input
                v-model="ruleTestText"
                class="input flex-1 !bg-[var(--surface)] !py-1 !text-xs"
                placeholder="输入模拟客户消息，即时验算哪条规则命中及 Spintax 渲染效果…"
                @keyup.enter="runRuleTest"
              />
              <button
                type="button"
                class="btn btn-primary btn-xs shrink-0"
                :disabled="ruleTesting || !ruleTestText.trim()"
                @click="runRuleTest"
              >
                <Search class="h-3 w-3" />
                {{ ruleTesting ? '验算中…' : '模拟匹配' }}
              </button>
            </div>
            <div
              v-if="ruleTestResult"
              class="rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface)] p-2.5 text-[11.5px]"
            >
              <template v-if="ruleTestResult.matched && ruleTestResult.rule">
                <div class="flex flex-wrap items-center gap-1.5">
                  <span class="badge badge-green">命中 P{{ ruleTestResult.rule.priority }}「{{ ruleTestResult.rule.name }}」</span>
                  <span v-if="ruleTestResult.matched_keyword" class="badge badge-blue mono">
                    词: {{ ruleTestResult.matched_keyword }}
                  </span>
                  <span v-if="ruleTestResult.rule.ai_enabled" class="badge bg-violet-100 text-violet-700 dark:bg-violet-950/60 dark:text-violet-300">
                    将调用 AI 生成回复
                  </span>
                  <span
                    v-for="act in ruleTestResult.crm_actions"
                    :key="act"
                    class="badge badge-amber"
                  >
                    {{ act }}
                  </span>
                </div>
                <div v-if="ruleTestResult.kb_titles.length > 0" class="mt-1.5 text-[11px] text-[var(--muted)]">
                  召回知识库：{{ ruleTestResult.kb_titles.join(' / ') }}
                </div>
                <div v-if="ruleTestResult.rendered_preview" class="mt-1.5 whitespace-pre-wrap rounded bg-[var(--surface-alt)] px-2.5 py-1.5 text-[var(--ink)]">
                  {{ ruleTestResult.rendered_preview }}
                </div>
              </template>
              <div v-else class="text-[var(--muted)]">
                未命中任何启用规则（已检查 {{ ruleTestResult.checked_rules }} 条{{
                  ruleTestResult.skipped_any_in_group
                    ? '；群聊模式已自动跳过兜底欢迎语规则防刷屏'
                    : ''
                }}）。
              </div>
            </div>
          </div>

          <div
            v-if="store.autoReplyRules.length === 0"
            class="rounded-[6px] bg-[var(--surface-alt)] p-6 text-center text-xs text-[var(--muted)]"
          >
            尚未创建自动回复规则，请在上方添加关键词回复或兜底欢迎语。
          </div>

          <div v-else class="space-y-2">
            <div
              v-for="r in sortedAutoReplyRules"
              :key="r.id"
              class="rounded-[6px] bg-[var(--surface-alt)] p-3.5 text-xs"
              :class="!r.enabled ? 'opacity-60' : ''"
            >
              <div class="flex flex-wrap items-center justify-between gap-2">
                <div class="flex flex-wrap items-center gap-1.5">
                  <span class="badge badge-gray mono">P{{ r.priority }}</span>
                  <span class="font-semibold text-[var(--ink)]">{{ r.name }}</span>
                  <span class="badge badge-blue">{{ matchModeLabel(r.match_mode) }}</span>
                  <span v-if="r.ai_enabled" class="badge bg-violet-100 text-violet-700 dark:bg-violet-950/60 dark:text-violet-300">
                    <Sparkles class="mr-0.5 inline h-3 w-3" />AI 智能
                  </span>
                  <span v-if="r.parse_mode && r.parse_mode !== 'plain'" class="badge badge-gray uppercase">
                    {{ r.parse_mode }}
                  </span>
                  <span v-if="r.file_path" class="badge badge-blue">视频/文件附件</span>
                  <span v-if="r.no_webpage" class="badge badge-gray">无链接预览</span>
                  <span v-if="r.notify_on_hit" class="badge badge-amber">命中告警</span>
                  <span v-if="r.auto_lead_tag" class="badge badge-green">
                    <Tag class="mr-0.5 inline h-2.5 w-2.5" />{{ r.auto_lead_tag }}
                  </span>
                  <span v-if="r.auto_lead_status" class="badge badge-blue">
                    阶段→{{ crmStatusLabel(r.auto_lead_status) }}
                  </span>
                  <span v-if="r.auto_assign_to" class="badge badge-amber">
                    <UserCheck class="mr-0.5 inline h-2.5 w-2.5" />{{
                      r.auto_assign_to === '__round_robin__' ? '轮询均衡派单' : `派单 @${r.auto_assign_to}`
                    }}
                  </span>
                  <span class="text-[11px] text-[var(--muted)]">冷却 {{ r.cooldown_minutes }} 分钟</span>
                  <span
                    class="badge tabular-nums"
                    :class="(r.hit_count || 0) > 0 ? 'badge-green' : 'badge-gray'"
                    :title="
                      r.last_hit_at
                        ? `累计命中 ${r.hit_count || 0} 次（AI ${r.ai_hit_count || 0} / 群聊 ${r.group_hit_count || 0}）· 最近：${r.last_hit_at}`
                        : '尚未命中过客户消息'
                    "
                  >
                    命中 {{ r.hit_count || 0 }} 次<template v-if="(r.ai_hit_count || 0) > 0"> · AI {{ r.ai_hit_count }}</template><template v-if="(r.group_hit_count || 0) > 0"> · 群 {{ r.group_hit_count }}</template>
                  </span>
                </div>
                <div class="flex items-center gap-1">
                  <button
                    type="button"
                    class="btn btn-xs"
                    :class="r.enabled ? '!bg-[#dcf2e7] !text-[#0a6b48]' : ''"
                    @click="toggleRule(r)"
                  >
                    <Power class="h-3 w-3" />
                    {{ r.enabled ? '已启用' : '已停用' }}
                  </button>
                  <button type="button" class="btn btn-xs" @click="loadRuleForEdit(r)">
                    <Pencil class="h-3 w-3" />
                  </button>
                  <button type="button" class="btn btn-danger btn-xs" @click="removeRule(r)">
                    <Trash2 class="h-3 w-3" />
                  </button>
                </div>
              </div>
              <div v-if="r.keywords.length > 0" class="mt-2 flex flex-wrap gap-1">
                <span
                  v-for="kw in r.keywords"
                  :key="kw"
                  class="mono rounded-[4px] bg-[var(--surface)] px-1.5 py-0.5 text-[11px] text-[var(--ink)]"
                >
                  {{ kw }}
                </span>
              </div>
              <p class="mt-2 line-clamp-2 text-[var(--ink-secondary)]">
                <template v-if="r.ai_enabled">
                  <span class="font-medium text-violet-600 dark:text-violet-300">[AI 提示词]</span>
                  {{ r.ai_prompt || '默认拟人客服人设' }}
                  <span v-if="r.reply_text" class="text-[var(--muted)]"> · 兜底：{{ r.reply_text }}</span>
                </template>
                <template v-else>
                  {{ r.reply_text || '（仅发送配图）' }}
                </template>
              </p>
            </div>
          </div>
        </div>
      </div>

      <!-- 右 5 列：启动私聊自动回复监听 -->
      <div class="card h-fit space-y-4 p-5 xl:col-span-5">
        <div>
          <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">启动多账号私聊自动回复</h3>
          <p class="mt-0.5 text-xs text-[var(--muted)]">
            启动后仅针对启动之后新收到的私聊消息生效（不回溯历史旧消息），支持热更新上方规则与随机模拟真人输入延迟。
          </p>
        </div>

        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">任务名称（选填）</label>
          <input v-model="taskName" class="input" placeholder="留空自动生成，如：白班客服自动回复" />
        </div>

        <div class="space-y-2">
          <div class="flex items-center justify-between gap-2">
            <label class="text-xs font-medium text-[var(--ink-secondary)]">
              监听账号（已选 {{ selectedAccountIds.size }} 个）
            </label>
            <button
              v-if="selectedAccountIds.size > 0"
              type="button"
              class="text-xs text-[var(--accent)] hover:underline"
              @click="selectedAccountIds = new Set()"
            >
              清空
            </button>
          </div>
          <AccountTagQuickSelect @select-ids="(ids) => (selectedAccountIds = new Set(ids))" />
          <div class="flex max-h-44 flex-wrap gap-1.5 overflow-y-auto rounded-[6px] bg-[var(--surface-alt)] p-2.5">
            <button
              v-for="a in store.accounts"
              :key="a.id"
              type="button"
              class="btn btn-xs"
              :class="
                selectedAccountIds.has(a.id)
                  ? '!bg-[var(--ink-field)] !text-[var(--ink-field-text)]'
                  : '!bg-[var(--surface)]'
              "
              @click="toggleAccount(a.id)"
            >
              {{ accountLabel(a) }}
            </button>
          </div>
        </div>

        <!-- 附加群聊关键词 / AI 知识库自动答疑（选填） -->
        <div v-if="store.role !== 'support'" class="space-y-2 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3">
          <div class="flex flex-wrap items-center justify-between gap-2">
            <label class="flex items-center gap-1.5 text-xs font-medium text-[var(--ink)]">
              <MessageSquare class="h-3.5 w-3.5 text-[var(--accent)]" />
              <span>附加群聊关键词 / AI 答疑</span>
              <span class="font-normal text-[var(--muted)]">（已选 {{ groupTargets.length }} 群）</span>
            </label>
            <div class="flex items-center gap-1.5">
              <button
                v-if="groupTargets.length > 0"
                type="button"
                class="text-[11px] text-[var(--muted)] hover:text-rose-600"
                @click="groupTargets = []"
              >
                清空
              </button>
              <button
                type="button"
                class="btn btn-xs !bg-[var(--surface)]"
                @click="showGroupPicker = true"
              >
                <Plus class="h-3 w-3" />
                选择答疑群组
              </button>
            </div>
          </div>
          <div v-if="groupTargets.length > 0" class="flex max-h-24 flex-wrap gap-1.5 overflow-y-auto">
            <span
              v-for="g in groupTargets"
              :key="`${g.account_id}:${g.group_id}`"
              class="inline-flex items-center gap-1 rounded-[4px] bg-[var(--surface)] px-2 py-0.5 text-[11px] text-[var(--ink)]"
            >
              <span class="max-w-[130px] truncate font-medium">{{ g.group_title }}</span>
              <span class="text-[10px] text-[var(--muted)]">({{ g.account_label }})</span>
              <button
                type="button"
                class="ml-0.5 text-[var(--muted)] hover:text-rose-600"
                @click="removeGroupTarget(g.account_id, g.group_id)"
              >
                <X class="h-3 w-3" />
              </button>
            </span>
          </div>
          <p class="text-[11px] leading-relaxed text-[var(--muted)]">
            选填：留空则仅监听私聊。群聊场景自动跳过「兜底欢迎语」规则以防刷屏，仅在群成员触发关键词/正则时引用回复，并共享企业知识库 AI 与单群独立冷却。
          </p>
        </div>

        <div class="space-y-2">
          <div class="flex items-center justify-between gap-2">
            <label class="text-xs font-medium text-[var(--ink-secondary)]">
              生效规则范围
              <span class="font-normal text-[var(--muted)]">
                （{{ selectedRuleIds.size === 0 ? '全部已启用规则' : `仅绑定 ${selectedRuleIds.size} 条` }}）
              </span>
            </label>
            <button
              v-if="selectedRuleIds.size > 0"
              type="button"
              class="text-xs text-[var(--accent)] hover:underline"
              @click="selectedRuleIds = new Set()"
            >
              重置为全部规则
            </button>
          </div>
          <div
            v-if="store.autoReplyRules.length > 0"
            class="flex max-h-28 flex-wrap gap-1.5 overflow-y-auto rounded-[6px] bg-[var(--surface-alt)] p-2.5"
          >
            <button
              v-for="r in store.autoReplyRules"
              :key="r.id"
              type="button"
              class="btn btn-xs"
              :class="[
                selectedRuleIds.has(r.id)
                  ? '!bg-[var(--ink-field)] !text-[var(--ink-field-text)]'
                  : '!bg-[var(--surface)]',
                !r.enabled ? 'opacity-55' : '',
              ]"
              :title="r.enabled ? '点击指定/取消仅对该任务生效' : '该规则当前已停用'"
              @click="toggleRuleScope(r.id)"
            >
              P{{ r.priority }} · {{ r.name }}
            </button>
          </div>
          <p class="text-[11px] text-[var(--muted)]">
            不勾选时默认匹配所有已启用规则；勾选指定规则可实现不同客服号按语种或产品线隔离回复，且冷却记录持久化跨重启生效。
          </p>
        </div>

        <div class="grid grid-cols-3 gap-2.5">
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">轮询周期(秒)</label>
            <input v-model.number="pollInterval" type="number" min="5" max="300" class="input tabular-nums" />
          </div>
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">回复延迟下限</label>
            <input v-model.number="replyDelayMin" type="number" min="0" max="60" class="input tabular-nums" />
          </div>
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">延迟上限(秒)</label>
            <input v-model="replyDelayMax" type="number" min="0" max="120" class="input tabular-nums" placeholder="选填" />
          </div>
        </div>

        <div class="grid grid-cols-2 gap-2.5">
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
              值守时段开始（留空 7×24）
            </label>
            <input v-model="dutyStart" type="time" class="input text-xs" title="例如 22:00 表示仅夜间自动值守" />
          </div>
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
              值守时段结束（支持跨午夜）
            </label>
            <input v-model="dutyEnd" type="time" class="input text-xs" title="例如 08:30" />
          </div>
        </div>

        <div class="space-y-1.5 rounded-[6px] bg-[var(--surface-alt)] p-3 text-xs">
          <label class="flex cursor-pointer items-center gap-2 text-[var(--ink-secondary)]">
            <input v-model="skipBots" type="checkbox" />
            <span>自动忽略机器人与 Telegram 777000 官方通知号</span>
          </label>
          <label class="flex cursor-pointer items-center gap-2 text-[var(--ink-secondary)]">
            <input v-model="simulateTyping" type="checkbox" />
            <span>回复前发送「正在输入」状态提升拟真度</span>
          </label>
          <div class="flex flex-wrap items-center justify-between gap-2 pt-0.5">
            <label class="flex cursor-pointer items-center gap-2 text-[var(--ink-secondary)]">
              <input v-model="autoSaveLead" type="checkbox" />
              <span>陌生客户主动私聊自动录入线索池</span>
            </label>
            <input
              v-if="autoSaveLead"
              v-model="autoLeadTag"
              class="input !h-7 !w-28 !bg-[var(--surface)] !text-xs"
              placeholder="主动咨询"
            />
          </div>
        </div>

        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
            7×24 异常掉号热备替补标签池（选填）
          </label>
          <AppSelect
            v-model="standbyTag"
            :options="standbyTagOptions"
            size="sm"
            title="监听号发生封号/受限/掉线隔离时，自动从该标签拉起未用健康号无缝接管并推送告警"
          />
        </div>

        <button
          type="button"
          class="btn btn-accent w-full justify-center"
          :disabled="startingTask || (selectedAccountIds.size === 0 && groupTargets.length === 0) || enabledRuleCount === 0"
          @click="startWatcherTask"
        >
          <Play class="h-3.5 w-3.5" />
          {{
            startingTask
              ? '正在启动…'
              : groupTargets.length > 0
                ? `启动私聊 + ${groupTargets.length} 群自动答疑 (${Math.max(selectedAccountIds.size, 1)} 号)`
                : `启动自动回复监听 (${selectedAccountIds.size} 号)`
          }}
        </button>
      </div>
    </div>

    <!-- 自动回复任务表 -->
    <div class="card overflow-hidden">
      <div class="flex items-center justify-between border-b border-[var(--line-subtle)] px-5 py-3.5">
        <h3 class="text-[14px] font-semibold text-[var(--ink)]">
          自动回复运行任务 <span class="tabular-nums text-xs font-normal text-[var(--muted)]">({{ autoReplyTasks.length }})</span>
        </h3>
      </div>
      <div class="table-wrap">
        <table class="data-table">
          <thead>
            <tr>
              <th>任务名称</th>
              <th>状态</th>
              <th>成功 / 失败</th>
              <th>摘要</th>
              <th class="w-56 text-right">操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-if="autoReplyTasks.length === 0">
              <td colspan="5" class="py-8 text-center text-xs text-[var(--muted)]">暂无自动回复任务</td>
            </tr>
            <tr v-for="t in autoReplyTasks" :key="t.id">
              <td class="font-medium text-[var(--ink)]">{{ t.name }}</td>
              <td><span class="badge" :class="statusBadgeClass(t.status)">{{ t.status }}</span></td>
              <td class="tabular-nums text-xs">
                <span class="font-semibold text-emerald-700">{{ t.succeeded }}</span> /
                <span class="font-semibold text-rose-600">{{ t.failed }}</span>
              </td>
              <td class="text-xs text-[var(--muted)]">{{ t.summary }}</td>
              <td class="text-right">
                <div class="inline-flex items-center gap-1.5">
                  <button class="btn btn-xs" @click="store.detailTaskId = t.id">明细</button>
                  <button
                    v-if="['执行中', '正在停止'].includes(t.status)"
                    class="btn btn-danger btn-xs"
                    @click="stopAutoReplyTask(t.id)"
                  >
                    <Square class="h-3 w-3" />
                    停止
                  </button>
                  <button v-else class="btn btn-primary btn-xs" @click="resumeAutoReplyTask(t.id)">
                    <RotateCcw class="h-3 w-3" />
                    恢复
                  </button>
                  <button
                    v-if="!['执行中', '正在停止'].includes(t.status)"
                    class="btn btn-ghost btn-xs"
                    @click="deleteAutoReplyTask(t.id)"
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
    </template>

    <!-- Tab 2: AI 企业知识库 (FAQ) -->
    <template v-else>
      <div class="grid grid-cols-1 gap-3.5 xl:grid-cols-12">
        <!-- 左 7 列：知识库条目管理 -->
        <div class="space-y-3.5 xl:col-span-7">
          <div class="card space-y-3.5 p-5">
            <div class="flex items-center justify-between gap-2">
              <div class="flex items-center gap-2">
                <BookOpen class="h-4.5 w-4.5 text-[var(--accent)]" />
                <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">
                  {{ kbEditingId ? '编辑企业知识条目' : '新增企业知识库 / FAQ 条目' }}
                </h3>
              </div>
              <button v-if="kbEditingId" type="button" class="btn btn-xs" @click="resetKbForm">
                取消编辑
              </button>
            </div>

            <div class="grid grid-cols-1 gap-3 sm:grid-cols-12">
              <div class="sm:col-span-5">
                <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">知识标题</label>
                <input v-model="kbTitle" class="input" placeholder="例如：2026 套餐价格与支付方式" />
              </div>
              <div class="sm:col-span-4">
                <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">分类标签</label>
                <input v-model="kbCategory" class="input" placeholder="如：产品与定价 / 售后 / 品牌口径" />
              </div>
              <div class="sm:col-span-3">
                <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">优先级（小优先）</label>
                <input v-model.number="kbPriority" type="number" min="1" max="999" class="input tabular-nums" />
              </div>
            </div>

            <div>
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
                命中检索关键词（每行或逗号分隔，客户消息含任一词即召回该知识）
              </label>
              <textarea
                v-model="kbKeywordsText"
                rows="2"
                class="textarea mono text-xs"
                placeholder="价格, 报价, 套餐, USDT, 多少钱, price, pricing"
              ></textarea>
            </div>

            <div>
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
                标准业务口径 / FAQ 知识正文（自动注入大模型 System Prompt，严防 AI 编造价格与政策）
              </label>
              <textarea
                v-model="kbContent"
                rows="4"
                class="textarea text-xs"
                placeholder="基础版 29U/月（最多 10 号），专业版 79U/月（不限账号 + AI 客服）；仅支持 USDT-TRC20 与支付宝，下单后 5 分钟内人工开通。"
              ></textarea>
            </div>

            <div class="flex flex-wrap items-center justify-between gap-3">
              <div class="flex flex-wrap items-center gap-4 text-xs">
                <label class="flex cursor-pointer items-center gap-1.5 text-[var(--ink)]">
                  <input v-model="kbAlwaysInclude" type="checkbox" />
                  <span>常驻核心背景（每次 AI 回复均强制携带）</span>
                </label>
                <label class="flex cursor-pointer items-center gap-1.5 text-[var(--ink-secondary)]">
                  <input v-model="kbEnabled" type="checkbox" />
                  <span>启用</span>
                </label>
              </div>
              <button type="button" class="btn btn-primary btn-sm" :disabled="kbSaving" @click="submitKbEntry">
                <Plus class="h-3.5 w-3.5" />
                {{ kbSaving ? '保存中…' : kbEditingId ? '保存知识条目' : '添加知识条目' }}
              </button>
            </div>
          </div>

          <div class="card space-y-3 p-5">
            <div class="flex flex-wrap items-center justify-between gap-2">
              <h3 class="text-[14px] font-semibold text-[var(--ink)]">
                已收录知识库条目
                <span class="tabular-nums text-xs font-normal text-[var(--muted)]">
                  （启用 {{ enabledKbCount }} / 共 {{ kbEntries.length }} 条）
                </span>
              </h3>
              <div class="flex items-center gap-1.5">
                <button
                  v-if="store.role !== 'support'"
                  type="button"
                  class="btn btn-xs"
                  @click="showKbImportModal = true"
                >
                  <Upload class="h-3 w-3" />
                  批量导入 (JSON/MD)
                </button>
                <button
                  type="button"
                  class="btn btn-xs"
                  :disabled="kbEntries.length === 0"
                  @click="exportKbJson"
                >
                  <Download class="h-3 w-3" />
                  导出 JSON
                </button>
              </div>
            </div>
            <div v-if="kbLoading" class="py-8 text-center text-xs text-[var(--muted)]">加载知识库中…</div>
            <div
              v-else-if="kbEntries.length === 0"
              class="rounded-[6px] bg-[var(--surface-alt)] p-6 text-center text-xs text-[var(--muted)]"
            >
              暂无企业知识库条目。建议添加产品报价、付款方式、售后政策与品牌人设，所有 AI 客服将共享准确口径。
            </div>
            <div v-else class="space-y-2">
              <div
                v-for="k in kbEntries"
                :key="k.id"
                class="rounded-[6px] bg-[var(--surface-alt)] p-3.5 text-xs"
                :class="!k.enabled ? 'opacity-60' : ''"
              >
                <div class="flex flex-wrap items-center justify-between gap-2">
                  <div class="flex flex-wrap items-center gap-1.5">
                    <span class="badge badge-gray mono">P{{ k.priority }}</span>
                    <span class="font-semibold text-[var(--ink)]">{{ k.title }}</span>
                    <span v-if="k.category" class="badge badge-blue">{{ k.category }}</span>
                    <span v-if="k.always_include" class="badge badge-amber">常驻必带</span>
                  </div>
                  <div class="flex items-center gap-1">
                    <button
                      type="button"
                      class="btn btn-xs"
                      :class="k.enabled ? '!bg-[#dcf2e7] !text-[#0a6b48]' : ''"
                      @click="toggleKbEntry(k)"
                    >
                      <Power class="h-3 w-3" />
                      {{ k.enabled ? '已启用' : '已停用' }}
                    </button>
                    <button type="button" class="btn btn-xs" @click="editKbEntry(k)">
                      <Pencil class="h-3 w-3" />
                    </button>
                    <button type="button" class="btn btn-danger btn-xs" @click="removeKbEntry(k)">
                      <Trash2 class="h-3 w-3" />
                    </button>
                  </div>
                </div>
                <div v-if="k.keywords.length > 0" class="mt-2 flex flex-wrap gap-1">
                  <span
                    v-for="kw in k.keywords"
                    :key="kw"
                    class="mono rounded-[4px] bg-[var(--surface)] px-1.5 py-0.5 text-[11px] text-[var(--ink)]"
                  >
                    {{ kw }}
                  </span>
                </div>
                <p class="mt-2 whitespace-pre-wrap text-[var(--ink-secondary)]">{{ k.content }}</p>
              </div>
            </div>
          </div>
        </div>

        <!-- 右 5 列：知识库检索与 AI 话术在线模拟器 -->
        <div class="card h-fit space-y-3.5 p-5 xl:col-span-5">
          <div>
            <h3 class="flex items-center gap-1.5 text-[14.5px] font-semibold text-[var(--ink)]">
              <Search class="h-4 w-4 text-[var(--accent)]" />
              知识库检索与 AI 回复在线模拟器
            </h3>
            <p class="mt-0.5 text-xs text-[var(--muted)]">
              输入客户典型提问，立即预览系统会命中哪些 FAQ 知识条目及拼装后的知识上下文，可选调用大模型模拟最终回复。
            </p>
          </div>

          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">模拟客户提问</label>
            <textarea
              v-model="kbTestQuery"
              rows="3"
              class="textarea text-xs"
              placeholder="例如：你们专业版套餐多少钱？支持 USDT 付款吗？"
            ></textarea>
          </div>

          <label class="flex cursor-pointer items-center gap-2 text-xs text-[var(--ink)]">
            <input v-model="kbTestWithAi" type="checkbox" />
            <Sparkles class="h-3.5 w-3.5 text-violet-500" />
            <span>同时调用大模型生成最终模拟回复（需先在系统设置配置 AI Key）</span>
          </label>

          <div v-if="kbTestWithAi">
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
              附加人设提示词（选填）
            </label>
            <input
              v-model="kbTestPrompt"
              class="input text-xs"
              placeholder="留空使用默认专业客服人设"
            />
          </div>

          <button
            type="button"
            class="btn btn-primary w-full justify-center"
            :disabled="kbTesting || !kbTestQuery.trim()"
            @click="runKbTest"
          >
            <Search class="h-3.5 w-3.5" />
            {{ kbTesting ? '检索模拟中…' : '执行知识库命中测试' }}
          </button>

          <div v-if="kbTestResult" class="space-y-3 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3.5 text-xs">
            <div class="flex items-center justify-between">
              <span class="font-semibold text-[var(--ink)]">
                命中知识条目（{{ kbTestResult.matched.length }} 条）
              </span>
              <span class="badge badge-blue">最多召回 4 条</span>
            </div>
            <div v-if="kbTestResult.matched.length === 0" class="text-[var(--muted)]">
              未命中任何启用中的知识条目（请检查关键词覆盖或勾选「常驻核心背景」）。
            </div>
            <div v-else class="flex flex-wrap gap-1.5">
              <span v-for="m in kbTestResult.matched" :key="m.id" class="badge badge-green">
                {{ m.title }}
              </span>
            </div>
            <div v-if="kbTestResult.context" class="space-y-1">
              <div class="text-[11px] font-medium text-[var(--muted)]">实际注入大模型的知识上下文：</div>
              <pre class="max-h-48 overflow-y-auto whitespace-pre-wrap rounded bg-[var(--surface)] p-2.5 text-[11px] text-[var(--ink-secondary)]">{{ kbTestResult.context }}</pre>
            </div>
            <div v-if="kbTestResult.ai_reply" class="space-y-1 border-t border-[var(--line-subtle)] pt-2.5">
              <div class="flex items-center gap-1 text-[11px] font-semibold text-violet-600 dark:text-violet-300">
                <Sparkles class="h-3 w-3" />
                AI 模拟最终回复：
              </div>
              <div class="whitespace-pre-wrap rounded bg-[var(--surface)] p-2.5 text-xs text-[var(--ink)]">
                {{ kbTestResult.ai_reply }}
              </div>
            </div>
          </div>
        </div>
      </div>
    </template>

    <TargetPickerModal
      :open="showGroupPicker"
      title="选择附加自动答疑的群组（仅限群聊，支持多号）"
      groups-only
      :initial-targets="groupTargets"
      @close="showGroupPicker = false"
      @confirm="onConfirmGroupTargets"
    />

    <!-- AI 知识库批量导入弹窗（支持 JSON 数组与 Markdown ## 分段 FAQ） -->
    <div
      v-if="showKbImportModal"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      @click.self="showKbImportModal = false"
    >
      <div class="modal-panel w-full max-w-xl space-y-4 p-6">
        <div>
          <h3 class="text-[15.5px] font-semibold text-[var(--ink)]">批量导入企业知识库 / FAQ</h3>
          <p class="mt-0.5 text-xs text-[var(--muted)]">
            支持粘贴本系统导出的 JSON 数组，或直接粘贴 Markdown FAQ 文档（用 <code>## 标题</code> 分段，可选首行写 <code>关键词：价格, USDT</code>）。
          </p>
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">默认分类标签（Markdown 或 JSON 未指定时使用）</label>
          <input v-model="kbImportCategory" class="input text-xs" placeholder="如：产品与定价" />
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">知识库内容（JSON 或 Markdown）</label>
          <textarea
            v-model="kbImportText"
            rows="9"
            class="textarea mono text-xs"
            placeholder="## 套餐价格&#10;关键词：价格, 报价, 多少钱, USDT&#10;基础版 29U/月，专业版 79U/月，支持 USDT-TRC20。&#10;&#10;## 售后与退款&#10;关键词：退款, 售后&#10;开通前支持随时全额退款，7×24 在线技术协助。"
          ></textarea>
        </div>
        <div class="flex justify-end gap-2">
          <button type="button" class="btn" @click="showKbImportModal = false">取消</button>
          <button
            type="button"
            class="btn btn-primary"
            :disabled="kbImporting || !kbImportText.trim()"
            @click="submitKbBulkImport"
          >
            <Upload class="h-3.5 w-3.5" />
            {{ kbImporting ? '导入中…' : '确认批量导入' }}
          </button>
        </div>
      </div>
    </div>
  </div>
</template>
