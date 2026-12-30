<script setup lang="ts">
/**
 * 私信触达统一视图（批量单发 / 发言者检测私发 / 关键词触发私发）：支持多发送号轮询池、防重账本检索/黑名单与按模式独立草稿暂存。
 */
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import {
  AlertTriangle,
  ChevronDown,
  Clock,
  Copy,
  Database,
  Eye,
  FileUp,
  FolderOpen,
  ImagePlus,
  RotateCcw,
  Search,
  Send,
  ShieldCheck,
  Sparkles,
  Trash2,
  TrendingUp,
  Upload,
  Users,
  X,
} from 'lucide-vue-next'
import {
  accountLabel,
  api,
  buildStandbyTagOptions,
  canResumeTask,
  canRetryFailedTask,
  checkTelegramHtmlTagBalance,
  countStandbyReserveAccounts,
  isAccountUnavailable,
  isTaskRunning,
  matchesAccountQuery,
  statusBadgeClass,
  type BroadcastTarget,
  type DirectListPrecheckResult,
  type TaskKind,
} from '../api/client'
import AppSelect from '../components/AppSelect.vue'
import MessageTemplateBar from '../components/MessageTemplateBar.vue'
import TargetPickerModal from '../components/TargetPickerModal.vue'
import AccountTagQuickSelect from '../components/accounts/AccountTagQuickSelect.vue'
import DedupLedgerModal from '../components/direct/DedupLedgerModal.vue'
import {
  createDraftController,
  readSessionDraft,
  removeSessionDraft,
  writeSessionDraft,
} from '../composables/useSessionDraft'
import { useEscapeKey } from '../composables/useEscapeKey'
import { askConfirm, refreshDashboard, store, toast } from '../stores/app'

type DirectMode = 'batch' | 'watch' | 'keyword' | 'list'

const props = defineProps<{
  mode: DirectMode
}>()

const emit = defineEmits<{
  (e: 'navigate', tab: string): void
}>()

function openLeadInCrmFromDedup(query: string) {
  showDedupModal.value = false
  store.leadsPresetFilter = {
    tab: 'pool',
    status: 'all',
    search: query,
  }
  emit('navigate', 'leads')
}

function draftKey(m: DirectMode): string {
  return `tg_panel_draft_direct_${m}`
}

const draftCtrl = createDraftController()
const initDraft = readSessionDraft(draftKey(props.mode))

const pickerOpen = ref(false)
const pickedGroups = ref<BroadcastTarget[]>(
  Array.isArray(initDraft.pickedGroups) ? initDraft.pickedGroups : [],
)
const senderPoolIds = ref<string[]>(
  Array.isArray(initDraft.senderPoolIds) ? initDraft.senderPoolIds : [],
)
const senderPoolSearch = ref('')
const showSenderPool = ref(false)
const showAltTextsPool = ref(false)
const filteredSenderPoolAccounts = computed(() =>
  store.accounts.filter((a) => matchesAccountQuery(a, senderPoolSearch.value)),
)
const dailyLimitPerAccount = ref<number>(
  typeof initDraft.dailyLimitPerAccount === 'number' ? initDraft.dailyLimitPerAccount : 0,
)
const standbyTag = ref<string>(typeof initDraft.standbyTag === 'string' ? initDraft.standbyTag : '')
const standbyTagOptions = computed(() =>
  buildStandbyTagOptions(store.accounts, store.role, store.allowedTags, '不启用热备池'),
)
const directStandbyReserve = computed(() => {
  const activeIds = [
    ...senderPoolIds.value,
    ...(props.mode === 'list'
      ? listReaderAccountId.value
        ? [listReaderAccountId.value]
        : []
      : pickedGroups.value.map((g) => g.account_id)),
  ]
  return countStandbyReserveAccounts(store.accounts, standbyTag.value, activeIds)
})
watch(
  standbyTagOptions,
  (opts) => {
    if (store.accounts.length === 0 && !store.dashboard) return
    if (standbyTag.value && !opts.some((o) => o.value === standbyTag.value)) {
      standbyTag.value = ''
    }
  },
  { immediate: true },
)
const taskName = ref<string>(typeof initDraft.taskName === 'string' ? initDraft.taskName : '')
const contentMode = ref<'text' | 'photo' | 'document' | 'forward'>(
  initDraft.contentMode === 'photo' ||
    initDraft.contentMode === 'document' ||
    initDraft.contentMode === 'forward'
    ? initDraft.contentMode
    : 'text',
)
const parseMode = ref<'plain' | 'markdown' | 'html'>(
  initDraft.parseMode === 'markdown' || initDraft.parseMode === 'html'
    ? initDraft.parseMode
    : 'plain',
)
const dropAuthor = ref<boolean>(Boolean(initDraft.dropAuthor))
const noWebpage = ref<boolean>(Boolean(initDraft.noWebpage))
const silent = ref<boolean>(Boolean(initDraft.silent))
const sendAsAlbum = ref<boolean>(Boolean(initDraft.sendAsAlbum))
const mediaSpoiler = ref<boolean>(Boolean(initDraft.mediaSpoiler))
const text = ref<string>(typeof initDraft.text === 'string' ? initDraft.text : '')
const link = ref<string>(typeof initDraft.link === 'string' ? initDraft.link : '')
const uploadedImages = ref<{ path: string; preview: string }[]>([])
const uploadingImg = ref(false)
const uploadedMedia = ref<{ path: string; filename: string; size: number; is_video: boolean } | null>(
  null,
)
const uploadingMedia = ref(false)
const interval = ref<number>(typeof initDraft.interval === 'number' ? initDraft.interval : 15)
const intervalMax = ref<number | string>(
  initDraft.intervalMax !== undefined ? initDraft.intervalMax : '',
)
const activeStart = ref<string>(
  typeof initDraft.activeStart === 'string' ? initDraft.activeStart : '',
)
const activeEnd = ref<string>(typeof initDraft.activeEnd === 'string' ? initDraft.activeEnd : '')
const historyScope = ref<'recent1000' | 'new_only' | 'all'>(
  initDraft.historyScope === 'new_only' || initDraft.historyScope === 'all'
    ? initDraft.historyScope
    : 'recent1000',
)
const keywordsText = ref<string>(
  typeof initDraft.keywordsText === 'string' ? initDraft.keywordsText : '',
)
const excludeKeywordsText = ref<string>(
  typeof initDraft.excludeKeywordsText === 'string' ? initDraft.excludeKeywordsText : '',
)
const matchMode = ref<'contains' | 'regex'>(
  initDraft.matchMode === 'regex' ? 'regex' : 'contains',
)
function pickPreferredReaderAccount(accs: typeof store.accounts): string {
  return (
    accs.find((a) => a.status === '可用')?.id ||
    accs.find((a) => !isAccountUnavailable(a.status))?.id ||
    accs[0]?.id ||
    ''
  )
}

const listReaderAccountId = ref<string>(
  typeof initDraft.listReaderAccountId === 'string' && initDraft.listReaderAccountId
    ? initDraft.listReaderAccountId
    : pickPreferredReaderAccount(store.accounts),
)
const customTargetsText = ref<string>(
  typeof initDraft.customTargetsText === 'string' ? initDraft.customTargetsText : '',
)
const followupMode = ref<boolean>(
  props.mode === 'list' ? Boolean(initDraft.followupMode) : false,
)
const followupIncludeReplied = ref<boolean>(
  props.mode === 'list' && Boolean(initDraft.followupMode) ? Boolean(initDraft.followupIncludeReplied) : false,
)
watch(followupMode, (on) => {
  if (!on) followupIncludeReplied.value = false
})
const consent = ref(false)
const useDedupLedger = ref<boolean>(
  typeof initDraft.useDedupLedger === 'boolean' ? initDraft.useDedupLedger : true,
)
const altTextsRaw = ref<string>(
  typeof initDraft.altTextsRaw === 'string' ? initDraft.altTextsRaw : '',
)
const saveToLeadPool = ref<boolean>(
  typeof initDraft.saveToLeadPool === 'boolean'
    ? initDraft.saveToLeadPool
    : props.mode === 'keyword' || props.mode === 'watch',
)
const leadTag = ref<string>(typeof initDraft.leadTag === 'string' ? initDraft.leadTag : '')
const captureOnly = ref<boolean>(
  (props.mode === 'keyword' || props.mode === 'watch') && Boolean(initDraft.captureOnly),
)
const simulateTyping = ref<boolean>(
  typeof initDraft.simulateTyping === 'boolean' ? initDraft.simulateTyping : true,
)
// 防连点提交锁，避免连续点击创建重复私信/监听任务
const submitting = ref(false)
const aiGeneratingVariants = ref(false)
const loadingTargetsFile = ref(false)
const showCrmPullBar = ref(false)
const crmPullMinScore = ref<number>(45)
const crmPullStage = ref<'new' | 'contacted' | 'all_active'>('new')
const crmPullTag = ref('')
const crmPullRequireUsername = ref(false)
const pullingCrmLeads = ref(false)

async function pullDirectTargetsFromCrm() {
  if (pullingCrmLeads.value || submitting.value) return
  pullingCrmLeads.value = true
  try {
    const res = await api.listLeadPool({
      status: crmPullStage.value === 'all_active' ? undefined : crmPullStage.value,
      tag: crmPullTag.value.trim().replace(/^#+/, '') || undefined,
      require_username: crmPullRequireUsername.value || undefined,
      limit: 1000,
    })
    if (isUnmounted) return
    const minScore = Math.max(0, Number(crmPullMinScore.value) || 0)
    const existingSet = new Set(parsedCustomTargets.value.map((t) => t.trim().toLowerCase()))
    const added: string[] = []
    for (const lead of res.entries || []) {
      if (lead.status === 'ignored' || lead.status === 'converted' || lead.status === 'replied') {
        continue
      }
      if ((lead.intent_score ?? 0) < minScore) continue
      const cleanUname = (lead.username || '').trim().replace(/^@+/, '')
      const token = cleanUname
        ? `@${cleanUname}`
        : !crmPullRequireUsername.value && lead.user_id > 0
          ? String(lead.user_id)
          : ''
      if (!token) continue
      const key = token.toLowerCase()
      if (!existingSet.has(key)) {
        existingSet.add(key)
        added.push(token)
      }
    }
    if (added.length === 0) {
      toast('未从 CRM 线索池找到符合条件的新增未成交线索', 'info')
    } else {
      const cur = customTargetsText.value.trim()
      customTargetsText.value = cur ? `${cur}\n${added.join('\n')}` : added.join('\n')
      if (crmPullStage.value === 'contacted' && !followupMode.value) {
        followupMode.value = true
      }
      showCrmPullBar.value = false
      toast(
        crmPullStage.value === 'contacted'
          ? `已从 CRM 提取并去重填入 ${added.length} 位沉默待追单客户，并已自动开启「受控二次追单模式」`
          : `已从 CRM 线索池提取并去重填入 ${added.length} 位目标客户`,
        'success',
      )
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '从 CRM 线索池提取失败', 'error')
  } finally {
    if (!isUnmounted) pullingCrmLeads.value = false
  }
}
let isUnmounted = false
let composerGen = 0
let kwTestSeq = 0
let activeTargetsReader: FileReader | null = null

const isComposerBusy = computed(
  () => submitting.value || uploadingImg.value || uploadingMedia.value || aiGeneratingVariants.value,
)

onBeforeUnmount(() => {
  isUnmounted = true
  if (activeTargetsReader) {
    try {
      activeTargetsReader.abort()
    } catch {
      // ignore
    }
    activeTargetsReader = null
  }
})

// 收藏夹试投预览弹窗状态
const showTestSend = ref(false)
const testSendAccountId = ref('')
const testSending = ref(false)
const healthyAccounts = computed(() => store.accounts.filter((a) => !isAccountUnavailable(a.status)))
const canClearDedup = computed(() => store.role === 'admin' || store.allowedTags.length === 0)

watch(healthyAccounts, (list) => {
  if (testSendAccountId.value && !list.some((a) => a.id === testSendAccountId.value)) {
    testSendAccountId.value = list[0]?.id || ''
  }
})

useEscapeKey(
  () => showTestSend.value,
  () => {
    if (!testSending.value) showTestSend.value = false
  },
)

function validateDirectContent(context: 'preview' | 'submit'): string | null {
  if (uploadingImg.value || uploadingMedia.value) {
    return '配图或附件正在上传中，请稍候完成后再操作'
  }
  const suffix = context === 'preview' ? '再试投预览' : '后再提交任务'
  if (contentMode.value === 'text' && !text.value.trim()) {
    return `请先输入私信文案${suffix}`
  }
  if (contentMode.value === 'photo' && uploadedImages.value.length === 0) {
    return `图片模式下请先上传至少一张图片${suffix}`
  }
  if (contentMode.value === 'document' && !uploadedMedia.value) {
    return `附件模式下请先上传视频、音频或文档附件${suffix}`
  }
  if (contentMode.value === 'forward' && !link.value.trim()) {
    return `转发模式下请先填写来源频道/群组消息链接${suffix}`
  }
  if (contentMode.value !== 'forward') {
    const maxLen = contentMode.value === 'photo' || contentMode.value === 'document' ? 1024 : 4096
    if (text.value.length > maxLen) {
      return `${contentMode.value === 'text' ? '私信正文' : '媒体配文'}长度 (${text.value.length}) 超过 Telegram 上限（${maxLen} UTF-16 字符单位），请精简后再操作`
    }
    if (parseMode.value === 'html' && text.value.trim()) {
      const htmlIssue = checkTelegramHtmlTagBalance(text.value)
      if (htmlIssue) {
        return `主文案 HTML 标签语法异常：${htmlIssue}`
      }
    }
    if (context === 'submit' && overLimitAltCount.value > 0) {
      return `多${contentMode.value === 'text' ? '文案' : '配文'}轮播池中有 ${overLimitAltCount.value} 条备选话术超过 ${maxLen} 字符单位上限，请精简后再提交`
    }
    if (context === 'submit' && parseMode.value === 'html') {
      for (let i = 0; i < parsedAltTexts.value.length; i++) {
        const altIssue = checkTelegramHtmlTagBalance(parsedAltTexts.value[i])
        if (altIssue) {
          return `多文案轮播池第 ${i + 1} 条 HTML 标签语法异常：${altIssue}`
        }
      }
    }
  }
  return null
}

function openTestSendModal() {
  if (isComposerBusy.value) {
    return toast('当前正在上传附件、扩写文案或提交任务，请稍候完成后再预览', 'info')
  }
  const err = validateDirectContent('preview')
  if (err) return toast(err, 'error')
  if (!testSendAccountId.value || !healthyAccounts.value.some((a) => a.id === testSendAccountId.value)) {
    const healthySet = new Set(healthyAccounts.value.map((a) => a.id))
    const candidates = [
      ...senderPoolIds.value,
      props.mode === 'list' ? listReaderAccountId.value : pickedGroups.value[0]?.account_id || '',
    ]
    testSendAccountId.value =
      candidates.find((id) => id && healthySet.has(id)) || healthyAccounts.value[0]?.id || ''
  }
  showTestSend.value = true
}

async function submitTestSend() {
  if (testSending.value) return
  const err = validateDirectContent('preview')
  if (err) return toast(err, 'error')
  if (!testSendAccountId.value) return toast('请先选择用于接收预览的账号', 'error')
  testSending.value = true
  try {
    const res = await api.testSendBroadcast({
      account_id: testSendAccountId.value,
      content: {
        kind: contentMode.value,
        text: text.value,
        image_path: contentMode.value === 'photo' ? uploadedImages.value[0]?.path || null : null,
        image_paths: contentMode.value === 'photo' ? uploadedImages.value.map((x) => x.path) : [],
        file_path: contentMode.value === 'document' ? uploadedMedia.value?.path || null : null,
        file_name: contentMode.value === 'document' ? uploadedMedia.value?.filename || '' : '',
        link: link.value.trim(),
        parse_mode: parseMode.value,
        drop_author: dropAuthor.value,
        no_webpage: noWebpage.value,
        silent: silent.value,
        send_as_album: contentMode.value === 'photo' && sendAsAlbum.value && uploadedImages.value.length >= 2,
        spoiler: (contentMode.value === 'photo' || contentMode.value === 'document') && mediaSpoiler.value,
      },
      sample_group_title: pickedGroups.value[0]?.group_title || '示例群组',
      sample_name: '测试客户',
      sample_username: 'demo_client',
    })
    if (isUnmounted) return
    showTestSend.value = false
    toast(res.message || '预览消息已发往收藏夹', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '收藏夹预览发送失败', 'error')
  } finally {
    if (!isUnmounted) testSending.value = false
  }
}

async function generateAiAltVariants() {
  if (isComposerBusy.value) return
  if (!text.value.trim()) return toast('请先填写私信主文案，再点击 AI 扩写变体', 'error')
  const gen = composerGen
  aiGeneratingVariants.value = true
  try {
    const res = await api.generateAiVariants(text.value, 3, 'direct')
    if (isUnmounted || gen !== composerGen) return
    const existing = altTextsRaw.value.trim()
    const appended = res.variants.join('\n---\n')
    altTextsRaw.value = existing ? `${existing}\n---\n${appended}` : appended
    toast(`AI 已生成 ${res.count} 套私信防重变体并填入轮播池`, 'success')
  } catch (e: any) {
    if (!isUnmounted && gen === composerGen) {
      toast(e?.message || 'AI 扩写失败', 'error')
    }
  } finally {
    if (!isUnmounted) aiGeneratingVariants.value = false
  }
}

const parsedCustomTargets = computed(() => {
  const seen = new Set<string>()
  const out: string[] = []
  for (const segment of customTargetsText.value.split(/[\n,，;；]+/)) {
    // 容错清洗常见文档/表格复制自带的前置序号、列表符号与外层标点
    const lineStripped = segment
      .trim()
      .replace(/^(?:[-*•·▪▫►▶]+|\d{1,4}\s*[.、)\]}）])\s*/, '')
    for (const raw of lineStripped.split(/\s+/)) {
      const cleaned = raw
        .replace(/^["'`(（<\[【]+|["'`)）>\]】.!！?？]+$/g, '')
        .trim()
      if (!cleaned) continue
      const key = cleaned.toLowerCase()
      if (!seen.has(key)) {
        seen.add(key)
        out.push(cleaned)
      }
    }
  }
  return out
})

const parsedAltTexts = computed(() =>
  altTextsRaw.value
    .split(/^\s*---\s*$/m)
    .map((s) => s.trim())
    .filter(Boolean),
)

/** Telegram 文本/配文按 UTF-16 码元计长（JS 字符串 `.length` 即 UTF-16 码元数）：纯文本上限 4096，图片/附件配文上限 1024。 */
const textUtf16Limit = computed(() => (contentMode.value === 'text' ? 4096 : 1024))
const textUtf16Len = computed(() => text.value.length)
const textOverLimit = computed(() => contentMode.value !== 'forward' && textUtf16Len.value > textUtf16Limit.value)
const textCounterClass = computed(() => {
  if (textUtf16Len.value > textUtf16Limit.value) return 'font-semibold text-rose-600 dark:text-rose-400'
  if (textUtf16Len.value > textUtf16Limit.value * 0.88) return 'font-medium text-amber-600 dark:text-amber-400'
  return 'text-[var(--muted)]'
})
const overLimitAltCount = computed(() => {
  if (contentMode.value === 'forward') return 0
  return parsedAltTexts.value.filter((t) => t.length > textUtf16Limit.value).length
})

/** 指定名单模式下的发送耗时与号池配额预估（直观提示操作者是否需要加号或放宽单号上限）。 */
const directListEstimateLabel = computed(() => {
  if (props.mode !== 'list' || captureOnly.value) return ''
  const targetCount = parsedCustomTargets.value.length
  if (targetCount === 0) return ''
  const sendersCount = Math.max(
    1,
    senderPoolIds.value.length > 0 ? senderPoolIds.value.length : listReaderAccountId.value ? 1 : 0,
  )
  const ivMin = Math.max(1, Number(interval.value) || 1)
  const rawMax =
    intervalMax.value === '' || intervalMax.value === null ? ivMin : Number(intervalMax.value)
  const ivAvg = Number.isFinite(rawMax) && rawMax > ivMin ? (ivMin + rawMax) / 2 : ivMin
  const typingSecs = simulateTyping.value ? 1.5 : 0
  const totalSecs = Math.round(targetCount * (ivAvg + typingSecs))
  const dur =
    totalSecs < 60
      ? `约 ${totalSecs} 秒`
      : totalSecs < 3600
        ? `约 ${Math.ceil(totalSecs / 60)} 分钟`
        : `约 ${(totalSecs / 3600).toFixed(1)} 小时`
  const dailyLim = Math.min(10000, Math.max(0, Math.floor(Number(dailyLimitPerAccount.value) || 0)))
  const dailyCap = dailyLim > 0 ? dailyLim * sendersCount : 0
  const capHint =
    dailyCap > 0 && targetCount > dailyCap
      ? ` · 今日额度上限 ${dailyCap} 条`
      : ''
  return `预计向 ${targetCount} 人发送 · ${sendersCount} 号轮询 · ${dur}${capHint}`
})

function consumeDirectListDraft() {
  if (props.mode !== 'list') return
  const hasTargets = Boolean(store.directListDraftTargets)
  const hasText = Boolean(store.directListDraftText)
  const hasFollowup = Boolean(store.directListDraftFollowup)
  const draftAccIds = store.directListDraftAccountIds || []
  if (!hasTargets && !hasText && !hasFollowup && draftAccIds.length === 0) return
  if (hasTargets) {
    customTargetsText.value = store.directListDraftTargets
    followupMode.value = hasFollowup
  } else if (hasFollowup) {
    followupMode.value = true
  }
  if (draftAccIds.length > 0) {
    const valid = new Set(store.accounts.map((a) => a.id))
    const picked = draftAccIds.filter((id) => valid.has(id))
    if (picked.length > 0) {
      senderPoolIds.value = new Set(picked)
      listReaderAccountId.value = picked[0]
    }
  }
  if (hasText) {
    contentMode.value = 'text'
    text.value = store.directListDraftText
  }
  store.directListDraftTargets = ''
  store.directListDraftAccountIds = []
  store.directListDraftText = ''
  store.directListDraftFollowup = false
}

function hydrateDraftForMode(m: DirectMode) {
  composerGen += 1
  kwTestSeq += 1
  kwTesting.value = false
  if (activeTargetsReader) {
    try {
      activeTargetsReader.abort()
    } catch {
      // ignore
    }
    activeTargetsReader = null
    loadingTargetsFile.value = false
  }
  draftCtrl.runSilently(() => {
    const d = readSessionDraft(draftKey(m))
    const groups = Array.isArray(d.pickedGroups) ? (d.pickedGroups as BroadcastTarget[]) : []
    pickedGroups.value = m === 'batch' ? groups.slice(0, 1) : groups
    senderPoolIds.value = Array.isArray(d.senderPoolIds) ? d.senderPoolIds : []
    dailyLimitPerAccount.value = typeof d.dailyLimitPerAccount === 'number' ? d.dailyLimitPerAccount : 0
    standbyTag.value = typeof d.standbyTag === 'string' ? d.standbyTag : ''
    taskName.value = typeof d.taskName === 'string' ? d.taskName : ''
    contentMode.value =
      d.contentMode === 'photo' || d.contentMode === 'document' || d.contentMode === 'forward'
        ? d.contentMode
        : 'text'
    parseMode.value = d.parseMode === 'markdown' || d.parseMode === 'html' ? d.parseMode : 'plain'
    dropAuthor.value = Boolean(d.dropAuthor)
    noWebpage.value = Boolean(d.noWebpage)
    silent.value = Boolean(d.silent)
    sendAsAlbum.value = Boolean(d.sendAsAlbum)
    mediaSpoiler.value = Boolean(d.mediaSpoiler)
    text.value = typeof d.text === 'string' ? d.text : ''
    link.value = typeof d.link === 'string' ? d.link : ''
    interval.value = typeof d.interval === 'number' ? d.interval : 15
    intervalMax.value = d.intervalMax !== undefined ? d.intervalMax : ''
    activeStart.value = typeof d.activeStart === 'string' ? d.activeStart : ''
    activeEnd.value = typeof d.activeEnd === 'string' ? d.activeEnd : ''
    historyScope.value =
      d.historyScope === 'new_only' || d.historyScope === 'all' ? d.historyScope : 'recent1000'
    keywordsText.value = typeof d.keywordsText === 'string' ? d.keywordsText : ''
    excludeKeywordsText.value =
      typeof d.excludeKeywordsText === 'string' ? d.excludeKeywordsText : ''
    matchMode.value = d.matchMode === 'regex' ? 'regex' : 'contains'
    listReaderAccountId.value =
      typeof d.listReaderAccountId === 'string' && d.listReaderAccountId
        ? d.listReaderAccountId
        : pickPreferredReaderAccount(store.accounts)
    customTargetsText.value = typeof d.customTargetsText === 'string' ? d.customTargetsText : ''
    followupMode.value = m === 'list' ? Boolean(d.followupMode) : false
    followupIncludeReplied.value =
      m === 'list' && Boolean(d.followupMode) ? Boolean(d.followupIncludeReplied) : false
    // 切换不同私信模式时同步重置已上传配图/附件、同意勾选与旧规则试测结果，防止跨模式串图或串状态
    uploadedImages.value = []
    uploadedMedia.value = null
    consent.value = false
    kwTestResult.value = null
    useDedupLedger.value = typeof d.useDedupLedger === 'boolean' ? d.useDedupLedger : true
    altTextsRaw.value = typeof d.altTextsRaw === 'string' ? d.altTextsRaw : ''
    saveToLeadPool.value =
      typeof d.saveToLeadPool === 'boolean' ? d.saveToLeadPool : m === 'keyword' || m === 'watch'
    leadTag.value = typeof d.leadTag === 'string' ? d.leadTag : ''
    captureOnly.value = (m === 'keyword' || m === 'watch') && Boolean(d.captureOnly)
    simulateTyping.value = typeof d.simulateTyping === 'boolean' ? d.simulateTyping : true
  })
  // 在 runSilently 之外消费外部从 CRM 带入的名单与追单标记，确保触发草稿持久化写入 sessionStorage
  if (m === 'list') {
    consumeDirectListDraft()
  }
  consumePreselectedDirectAccounts(m)
}

watch(
  [
    pickedGroups,
    senderPoolIds,
    dailyLimitPerAccount,
    standbyTag,
    taskName,
    contentMode,
    parseMode,
    dropAuthor,
    noWebpage,
    silent,
    sendAsAlbum,
    mediaSpoiler,
    text,
    link,
    interval,
    intervalMax,
    activeStart,
    activeEnd,
    historyScope,
    keywordsText,
    excludeKeywordsText,
    matchMode,
    listReaderAccountId,
    customTargetsText,
    followupMode,
    followupIncludeReplied,
    useDedupLedger,
    altTextsRaw,
    saveToLeadPool,
    leadTag,
    captureOnly,
    simulateTyping,
  ],
  () => {
    if (draftCtrl.isSuppressed()) return
    writeSessionDraft(draftKey(props.mode), {
      pickedGroups: pickedGroups.value.slice(0, 100),
      senderPoolIds: senderPoolIds.value,
      dailyLimitPerAccount: dailyLimitPerAccount.value,
      standbyTag: standbyTag.value,
      taskName: taskName.value,
      contentMode: contentMode.value,
      parseMode: parseMode.value,
      dropAuthor: dropAuthor.value,
      noWebpage: noWebpage.value,
      silent: silent.value,
      sendAsAlbum: sendAsAlbum.value,
      mediaSpoiler: mediaSpoiler.value,
      text: text.value,
      link: link.value,
      interval: interval.value,
      intervalMax: intervalMax.value,
      activeStart: activeStart.value,
      activeEnd: activeEnd.value,
      historyScope: historyScope.value,
      keywordsText: keywordsText.value,
      excludeKeywordsText: excludeKeywordsText.value,
      matchMode: matchMode.value,
      listReaderAccountId: listReaderAccountId.value,
      customTargetsText: customTargetsText.value,
      followupMode: followupMode.value,
      followupIncludeReplied: followupMode.value && followupIncludeReplied.value,
      useDedupLedger: useDedupLedger.value,
      altTextsRaw: altTextsRaw.value,
      saveToLeadPool: saveToLeadPool.value,
      leadTag: leadTag.value,
      captureOnly: captureOnly.value,
      simulateTyping: simulateTyping.value,
    })
  },
  { deep: true },
)

// Dedup Ledger Viewer Modal
const showDedupModal = ref(false)

// 指定名单私发（list 模式）起跑前防重/黑名单/CRM 阶段/配额预检
const precheckingList = ref(false)
const listPrecheckResult = ref<DirectListPrecheckResult | null>(null)
const showListPrecheckIssues = ref(false)

watch(
  () => [
    customTargetsText.value,
    followupMode.value,
    followupIncludeReplied.value,
    useDedupLedger.value,
    dailyLimitPerAccount.value,
  ],
  () => {
    listPrecheckResult.value = null
    showListPrecheckIssues.value = false
  },
)

async function runDirectListPrecheck() {
  if (precheckingList.value) return
  const rawLines = customTargetsText.value
    .split(/[\n,，;；]+/)
    .map((s) => s.trim())
    .filter(Boolean)
  if (rawLines.length === 0) {
    return toast('请先粘贴或载入至少 1 条目标 @用户名或用户 ID', 'error')
  }
  const activeSenders =
    senderPoolIds.value.length > 0
      ? senderPoolIds.value
      : listReaderAccountId.value
        ? [listReaderAccountId.value]
        : []
  precheckingList.value = true
  try {
    const res = await api.precheckDirectListTargets({
      targets: rawLines,
      sender_account_ids: activeSenders,
      use_dedup_ledger: useDedupLedger.value,
      followup_mode: followupMode.value,
      followup_include_replied: followupMode.value && followupIncludeReplied.value,
      daily_limit_per_account: Math.max(0, Math.floor(Number(dailyLimitPerAccount.value) || 0)),
    })
    if (isUnmounted) return
    listPrecheckResult.value = res
    showListPrecheckIssues.value = (res.issues?.length || 0) > 0 && res.clean_count < res.total_lines
    if (res.clean_count === res.total_lines) {
      toast(`预检通过：全部 ${res.clean_count} 个目标语法合规且未撞防重/黑名单`, 'success')
    } else {
      toast(
        `预检完成：净可发 ${res.clean_count} / ${res.total_lines} 人，可一键净化名单`,
        'info',
      )
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '名单防重预检失败', 'error')
  } finally {
    if (!isUnmounted) precheckingList.value = false
  }
}

function applyCleanDirectTargets() {
  const res = listPrecheckResult.value
  if (!res) return
  const removed = res.total_lines - res.clean_targets.length
  customTargetsText.value = res.clean_targets.join('\n')
  listPrecheckResult.value = null
  showListPrecheckIssues.value = false
  toast(`已净化为 ${res.clean_targets.length} 个净可发目标（已剔除 ${removed} 条重复/黑名单/已发项）`, 'success')
}

// 历史 A/B 高转化胜出私信话术智能推荐（基于运营驾驶舱 variant_roi 统计，并从历史任务配置反查真实文案正文，绝不误把归因标签当作发送文案）
function resolveWinningVariantBody(variantLabel: string): string | null {
  const raw = variantLabel.trim()
  if (!raw) return null
  const sepIdx = raw.lastIndexOf(' · ')
  const prefix = sepIdx >= 0 ? raw.slice(0, sepIdx).trim() : ''
  const slot = sepIdx >= 0 ? raw.slice(sepIdx + 3).trim() : raw
  const isMain = slot === '主文案'
  const altMatch = slot.match(/^变体\s*#(\d+)$/)
  const stepMatch = slot.match(/^第(\d+)次追单$/)
  if (!isMain && !altMatch && !stepMatch) {
    return null
  }
  const directTasks = store.tasks.filter((t) =>
    t.kind === 'direct_batch' ||
    t.kind === 'direct_watch' ||
    t.kind === 'direct_keyword' ||
    t.kind === 'direct_list',
  )
  for (const t of directTasks) {
    const tPrefix = Array.from((t.name || '').trim()).slice(0, 24).join('')
    if (prefix && tPrefix !== prefix) continue
    const cfg = (t.config || {}) as Record<string, any>
    const mainText = typeof cfg.content?.text === 'string' ? cfg.content.text.trim() : ''
    const altList: string[] = Array.isArray(cfg.alt_texts)
      ? cfg.alt_texts.map((s: any) => String(s ?? '').trim()).filter(Boolean)
      : []
    const stepList: string[] = Array.isArray(cfg.followup_step_texts)
      ? cfg.followup_step_texts.map((s: any) => String(s ?? '').trim())
      : []
    const pool = mainText ? [mainText, ...altList] : [...altList]
    if (isMain && pool[0]) return pool[0]
    if (altMatch) {
      const idx = Number(altMatch[1]) - 1
      if (idx >= 0 && pool[idx]) return pool[idx]
    }
    if (stepMatch) {
      const idx = Number(stepMatch[1]) - 1
      if (idx >= 0 && stepList[idx]) return stepList[idx]
      if (mainText) return mainText
    }
  }
  return null
}

const topWinningVariants = computed(() =>
  (store.dashboard?.variant_roi || [])
    .filter((v) => Boolean(v.variant?.trim()) && v.contacted >= 1 && (v.replied > 0 || v.converted > 0))
    .slice()
    .sort(
      (a, b) =>
        b.conversion_rate_pct - a.conversion_rate_pct ||
        b.reply_rate_pct - a.reply_rate_pct ||
        b.replied - a.replied,
    )
    .map((v) => ({ ...v, resolvedBody: resolveWinningVariantBody(v.variant) }))
    .filter((v): v is typeof v & { resolvedBody: string } => Boolean(v.resolvedBody))
    .slice(0, 3),
)

function applyWinningVariantAsMain(bodyText: string) {
  text.value = bodyText
  toast('已载入历史高转化胜出话术正文作为主文案', 'success')
}

function appendWinningVariantToPool(bodyText: string) {
  const cur = altTextsRaw.value.trim()
  const parts = cur
    ? cur
        .split(/\n-{3,}\n/)
        .map((s) => s.trim())
        .filter(Boolean)
    : []
  if (parts.includes(bodyText.trim())) {
    return toast('该话术已在备选轮播池中', 'info')
  }
  altTextsRaw.value = cur ? `${cur}\n---\n${bodyText.trim()}` : bodyText.trim()
  showAltTextsPool.value = true
  toast('已将高转化话术正文加入 A/B 轮播候选池', 'success')
}
// 关键词/正则监控规则在线命中试测器状态（直连后端 Rust KeywordMatcher，100% 还原正则与排除词判定）
const kwTestSample = ref('')
const kwTesting = ref(false)
const kwTestResult = ref<{
  valid: boolean
  error: string | null
  matched: boolean
  matched_keyword: string
  blocked_by_exclude: string
} | null>(null)

async function runKeywordTest() {
  if (kwTesting.value) return
  const keywords =
    props.mode === 'keyword'
      ? keywordsText.value
          .split('\n')
          .map((s) => s.trim())
          .filter(Boolean)
      : []
  const exclude_keywords = excludeKeywordsText.value
    .split('\n')
    .map((s) => s.trim())
    .filter(Boolean)
  const reqSeq = ++kwTestSeq
  kwTesting.value = true
  try {
    const res = await api.testDirectKeywords({
      sample_text: kwTestSample.value,
      keywords,
      exclude_keywords,
      match_mode: props.mode === 'keyword' ? matchMode.value : 'contains',
    })
    if (!isUnmounted && reqSeq === kwTestSeq) {
      kwTestResult.value = res
    }
  } catch (e: any) {
    if (!isUnmounted && reqSeq === kwTestSeq) {
      toast(e?.message || '规则试测失败', 'error')
    }
  } finally {
    if (!isUnmounted && reqSeq === kwTestSeq) {
      kwTesting.value = false
    }
  }
}

watch([keywordsText, excludeKeywordsText, matchMode, kwTestSample], () => {
  kwTestSeq += 1
  kwTesting.value = false
  kwTestResult.value = null
})

watch(
  () => [store.directListDraftTargets, store.directListDraftText, store.directListDraftFollowup] as const,
  () => {
    consumeDirectListDraft()
  },
)

function consumeDirectTaskEditLoad() {
  const loaded = store.taskEditLoad
  if (!loaded || loaded.kind !== `direct_${props.mode}`) return
  store.taskEditLoad = null
  const c = loaded.config || {}
  const validAccIds = new Set(store.accounts.map((a) => a.id))
  taskName.value = loaded.name ? `${loaded.name} (修订)` : ''
  const rawSenders: string[] = Array.isArray(c.sender_account_ids) ? c.sender_account_ids : []
  senderPoolIds.value =
    validAccIds.size > 0 || store.authenticated
      ? rawSenders.filter((id) => validAccIds.has(id))
      : [...rawSenders]
  if (props.mode === 'list') {
    const rid = typeof c.reader_account_id === 'string' ? c.reader_account_id : ''
    if (rid && validAccIds.has(rid)) listReaderAccountId.value = rid
    customTargetsText.value = Array.isArray(c.custom_targets) ? c.custom_targets.join('\n') : ''
    followupMode.value = Boolean(c.followup_mode)
    followupIncludeReplied.value = Boolean(c.followup_mode && c.followup_include_replied)
  } else if (typeof c.reader_account_id === 'string' && validAccIds.has(c.reader_account_id)) {
    const readerAcc = store.accounts.find((a) => a.id === c.reader_account_id)
    const readerLabel = readerAcc ? accountLabel(readerAcc) : c.reader_account_id
    const list: BroadcastTarget[] = []
    if (c.group_id && Number.isFinite(Number(c.group_id))) {
      list.push({
        account_id: c.reader_account_id,
        account_label: readerLabel,
        group_id: Number(c.group_id),
        group_title: String(c.group_title || c.group_id),
        group_type: 'group',
        access_hash: null,
        peer_kind: 'channel',
      })
    }
    if (Array.isArray(c.extra_groups)) {
      for (const eg of c.extra_groups) {
        // 兼容 Rust 后端 DirectTaskConfig 序列化的二元组 [group_id, group_title] 及对象 { group_id, group_title }
        const rawGid = Array.isArray(eg) ? eg[0] : eg?.group_id
        const rawTitle = Array.isArray(eg) ? eg[1] : eg?.group_title
        const numGid = Number(rawGid)
        if (rawGid != null && Number.isFinite(numGid) && numGid !== 0) {
          list.push({
            account_id: c.reader_account_id,
            account_label: readerLabel,
            group_id: numGid,
            group_title: String(rawTitle || numGid),
            group_type: 'group',
            access_hash: null,
            peer_kind: 'channel',
          })
        }
      }
    }
    pickedGroups.value = props.mode === 'batch' ? list.slice(0, 1) : list
  }
  const content = c.content || {}
  contentMode.value =
    content.kind === 'photo' || content.kind === 'document' || content.kind === 'forward'
      ? content.kind
      : 'text'
  parseMode.value =
    content.parse_mode === 'markdown' || content.parse_mode === 'html' ? content.parse_mode : 'plain'
  text.value = typeof content.text === 'string' ? content.text : ''
  link.value = typeof content.link === 'string' ? content.link : ''
  dropAuthor.value = Boolean(content.drop_author)
  noWebpage.value = Boolean(content.no_webpage)
  silent.value = Boolean(content.silent)
  sendAsAlbum.value = Boolean(content.send_as_album)
  mediaSpoiler.value = Boolean(content.spoiler)
  uploadedImages.value = []
  uploadedMedia.value = null
  interval.value = typeof c.interval === 'number' ? c.interval : 15
  intervalMax.value = c.interval_max != null ? Number(c.interval_max) : ''
  dailyLimitPerAccount.value = typeof c.daily_limit_per_account === 'number' ? c.daily_limit_per_account : 0
  activeStart.value = typeof c.active_start === 'string' ? c.active_start : ''
  activeEnd.value = typeof c.active_end === 'string' ? c.active_end : ''
  altTextsRaw.value = Array.isArray(c.alt_texts) ? c.alt_texts.join('\n---\n') : ''
  useDedupLedger.value = c.use_dedup_ledger !== false
  saveToLeadPool.value = Boolean(c.save_to_lead_pool)
  leadTag.value = typeof c.lead_tag === 'string' ? c.lead_tag : ''
  captureOnly.value = (props.mode === 'watch' || props.mode === 'keyword') && Boolean(c.capture_only)
  simulateTyping.value = c.simulate_typing !== false
  standbyTag.value = typeof c.standby_tag === 'string' ? c.standby_tag : ''
  if (c.watch_options && typeof c.watch_options === 'object') {
    const wo = c.watch_options
    if ('history_limit' in wo) {
      if (wo.history_limit === 0) historyScope.value = 'new_only'
      else if (wo.history_limit === null) historyScope.value = 'all'
      else if (typeof wo.history_limit === 'number' && wo.history_limit > 0) {
        historyScope.value = 'recent1000'
      }
    } else if (wo.history_scope === 'new_only' || wo.history_scope === 'all' || wo.history_scope === 'recent1000') {
      historyScope.value = wo.history_scope
    }
    if (Array.isArray(wo.keywords)) keywordsText.value = wo.keywords.join('\n')
    if (Array.isArray(wo.exclude_keywords)) excludeKeywordsText.value = wo.exclude_keywords.join('\n')
    if (wo.match_mode === 'regex' || wo.match_mode === 'contains') matchMode.value = wo.match_mode
  }
  const mediaHint =
    contentMode.value === 'photo' || contentMode.value === 'document'
      ? '（图片/附件需重新选择本地文件上传）'
      : ''
  toast(`已载入任务「${loaded.name}」的全部参数，确认同意勾选后即可启动${mediaHint}`, 'info')
  window.scrollTo({ top: 0, behavior: 'smooth' })
}

function consumePreselectedDirectAccounts(mode: DirectMode = props.mode) {
  const pre = store.preselectedAccounts
  if (!pre) return
  const expectedTarget = mode === 'list' ? 'direct_list' : mode === 'batch' ? 'direct_batch' : ''
  if (!expectedTarget || pre.target !== expectedTarget) return
  store.preselectedAccounts = null
  const validSet = new Set(store.accounts.map((a) => a.id))
  const cleanIds = Array.from(new Set(pre.ids.filter((id) => validSet.has(id))))
  if (cleanIds.length === 0) return
  senderPoolIds.value = cleanIds
  showSenderPool.value = true
  if (mode === 'list') {
    const firstHealthy =
      cleanIds.find((id) => {
        const acc = store.accounts.find((a) => a.id === id)
        return acc && !isAccountUnavailable(acc.status)
      }) || cleanIds[0]
    if (firstHealthy) listReaderAccountId.value = firstHealthy
  }
  toast(`已从账号管理带入 ${cleanIds.length} 个发送账号进入轮询号池`, 'success')
}

onMounted(() => {
  consumeDirectListDraft()
  consumePreselectedDirectAccounts()
  consumeDirectTaskEditLoad()
})

watch(
  () => store.preselectedAccounts,
  (val) => {
    if (val && (val.target === 'direct_list' || val.target === 'direct_batch')) {
      consumePreselectedDirectAccounts()
    }
  },
)

watch(
  () => store.taskEditLoad,
  (val) => {
    if (val?.kind === `direct_${props.mode}`) consumeDirectTaskEditLoad()
  },
)

watch(
  () => props.mode,
  (nextMode) => {
    hydrateDraftForMode(nextMode)
    consumeDirectTaskEditLoad()
  },
)

/** 若账号被删除或从会话草稿恢复时已不存在，自动清理读取群组、发送号池与名单解析号中的幽灵账号。 */
watch(
  () => store.accounts,
  (accs) => {
    if (accs.length === 0 && !store.dashboard) return
    const valid = new Set(accs.map((a) => a.id))
    if (pickedGroups.value.length > 0) {
      const nextGroups = pickedGroups.value.filter((g) => valid.has(g.account_id))
      if (nextGroups.length !== pickedGroups.value.length) pickedGroups.value = nextGroups
    }
    if (senderPoolIds.value.length > 0) {
      const nextPool = senderPoolIds.value.filter((id) => valid.has(id))
      if (nextPool.length !== senderPoolIds.value.length) senderPoolIds.value = nextPool
    }
    if (
      (!listReaderAccountId.value && accs.length > 0) ||
      (listReaderAccountId.value && !valid.has(listReaderAccountId.value))
    ) {
      listReaderAccountId.value = pickPreferredReaderAccount(accs)
    }
  },
  { immediate: true },
)

const modeMeta = computed(() => {
  if (props.mode === 'batch') {
    return {
      title: '批量单发（读取可见群成员）',
      desc: '按批次读取群内当前账号可见的成员（不绕过隐藏设置），默认接入全局防重账本与黑名单，支持图片+配文、多发送号轮询池、限流切号接力与持久化每日发送上限。',
      kind: 'direct_batch' as TaskKind,
      button: '创建批量单发任务',
    }
  }
  if (props.mode === 'watch') {
    return {
      title: '检测私发（多群发言者采集并持续监控）',
      desc: '支持同读取号下同时监控多个群组，支持排除词过滤与多发送账号轮询故障切换，已触达用户通过 SQLite / MySQL 永久防重账本去重。',
      kind: 'direct_watch' as TaskKind,
      button: '创建检测私发任务',
    }
  }
  if (props.mode === 'list') {
    return {
      title: '指定名单私发（@用户名 / 用户 ID 定向触达）',
      desc: '粘贴 @username、t.me/username 或数字用户 ID 名单，或从「线索采集」一键带入；支持多发送号轮询池、每日上限与全局永久防重账本。',
      kind: 'direct_list' as TaskKind,
      button: '创建名单私发任务',
    }
  }
  return {
    title: '关键词检测（多群实时关键词 / 正则触发私发）',
    desc: '支持包含或正则表达式匹配、负面排除词过滤、多发送号轮询与关键词命中实时推送告警，共享全局去重账本。',
    kind: 'direct_keyword' as TaskKind,
    button: '创建关键词检测任务',
  }
})

const modeTasks = computed(() => store.tasks.filter((t) => t.kind === modeMeta.value.kind))

function onPickGroups(list: BroadcastTarget[]) {
  if (list.length === 0) {
    pickedGroups.value = []
    return
  }
  const primaryAcc = list[0].account_id
  const sameAcc = list.filter((g) => g.account_id === primaryAcc)
  if (sameAcc.length < list.length) {
    toast('监控多群时需使用同一个读取账号，已自动保留首账号下的所选群组', 'info')
  }
  pickedGroups.value = props.mode === 'batch' ? sameAcc.slice(0, 1) : sameAcc
}

function toggleSenderPool(aid: string) {
  const idx = senderPoolIds.value.indexOf(aid)
  if (idx >= 0) senderPoolIds.value.splice(idx, 1)
  else senderPoolIds.value.push(aid)
}

async function onUploadPhotos(e: Event) {
  const input = e.target as HTMLInputElement
  const files = Array.from(input.files || [])
  if (files.length === 0 || uploadingImg.value || submitting.value) {
    input.value = ''
    return
  }
  const remaining = Math.max(0, 12 - uploadedImages.value.length)
  if (remaining === 0) {
    input.value = ''
    return toast('私信配图池最多支持 12 张图片，请先移除旧图再上传', 'info')
  }
  const oversized = files.find((f) => f.size > 20 * 1024 * 1024)
  if (oversized) {
    input.value = ''
    return toast(`图片「${oversized.name}」超过 20MB 限制`, 'error')
  }
  const batch = files.slice(0, remaining)
  const gen = composerGen
  uploadingImg.value = true
  try {
    let added = 0
    for (const f of batch) {
      const fd = new FormData()
      fd.append('file', f, f.name)
      const res = await api.uploadBroadcastImage(fd)
      if (isUnmounted || gen !== composerGen) return
      uploadedImages.value.push({ path: res.path, preview: res.preview_data_url })
      added += 1
    }
    const clipped =
      files.length > batch.length
        ? `（已达 12 张上限，忽略其余 ${files.length - batch.length} 张）`
        : ''
    toast(`已上传 ${added} 张私信配图${clipped}`, 'success')
  } catch (e: any) {
    if (!isUnmounted && gen === composerGen) toast(e?.message || '上传配图失败', 'error')
  } finally {
    if (!isUnmounted) uploadingImg.value = false
    input.value = ''
  }
}

async function onUploadMedia(e: Event) {
  const input = e.target as HTMLInputElement
  const f = input.files?.[0]
  if (!f || uploadingMedia.value || submitting.value) {
    input.value = ''
    return
  }
  if (f.size > 25 * 1024 * 1024) {
    input.value = ''
    return toast('视频或文档附件大小不能超过 25MB', 'error')
  }
  const gen = composerGen
  uploadingMedia.value = true
  try {
    const fd = new FormData()
    fd.append('file', f, f.name)
    const res = await api.uploadBroadcastMedia(fd)
    if (isUnmounted || gen !== composerGen) return
    uploadedMedia.value = res
    toast(`已上传私信${res.is_video ? '视频' : '文档'}「${res.filename}」`, 'success')
  } catch (err: any) {
    if (!isUnmounted && gen === composerGen) toast(err?.message || '附件上传失败', 'error')
  } finally {
    if (!isUnmounted) uploadingMedia.value = false
    input.value = ''
  }
}

async function submit() {
  if (submitting.value) return
  if (uploadingImg.value || uploadingMedia.value || aiGeneratingVariants.value) {
    return toast('配图、附件上传或 AI 扩写尚未完成，请稍候再提交任务', 'info')
  }
  if (!taskName.value.trim()) return toast('请填写任务名称', 'error')
  if (props.mode === 'list') {
    if (!listReaderAccountId.value && senderPoolIds.value.length === 0) {
      return toast('请先选择解析账号，或在发送账号轮询池中至少勾选一个账号', 'error')
    }
    if (parsedCustomTargets.value.length === 0) {
      return toast('请至少粘贴一个目标 @用户名 或数字用户 ID', 'error')
    }
    if (parsedCustomTargets.value.length > 10000) {
      return toast(`单次指定名单上限为 10000 人（当前 ${parsedCustomTargets.value.length} 人），请分批导入`, 'error')
    }
  } else if (pickedGroups.value.length === 0) {
    return toast('请先选择读取账号与目标群组', 'error')
  }
  const rawDaily = String(dailyLimitPerAccount.value ?? '').trim()
  const parsedDaily = rawDaily === '' ? 0 : Number(rawDaily)
  if (!Number.isFinite(parsedDaily) || parsedDaily < 0 || parsedDaily > 10000) {
    return toast('单发送号每日私信上限需在 0–10000 之间（0 表示不限）', 'error')
  }
  const dailyLimitClean = Math.floor(parsedDaily)
  const isCaptureMode = (props.mode === 'watch' || props.mode === 'keyword') && captureOnly.value
  if (!isCaptureMode && !consent.value) {
    return toast('请勾选确认接收成员已同意接收此次私信', 'error')
  }
  if (!isCaptureMode) {
    const contentErr = validateDirectContent('submit')
    if (contentErr) return toast(contentErr, 'error')
  }
  let winStart = ''
  let winEnd = ''
  let baseIv = 15
  let ivMaxVal: number | null = null
  if (!isCaptureMode) {
    winStart = activeStart.value.trim()
    winEnd = activeEnd.value.trim()
    if ((winStart && !winEnd) || (!winStart && winEnd)) {
      return toast('活跃发送时段需同时填写开始和结束时间，或全部留空表示全天运行', 'error')
    }
    const baseIvRaw = String(interval.value ?? '').trim()
    baseIv = baseIvRaw === '' ? NaN : Number(baseIvRaw)
    if (!Number.isFinite(baseIv) || baseIv < 1 || baseIv > 86400) {
      return toast('基础发送间隔需在 1–86400 秒之间', 'error')
    }
    ivMaxVal =
      intervalMax.value === '' || intervalMax.value === null ? null : Number(intervalMax.value)
    if (ivMaxVal !== null) {
      if (!Number.isFinite(ivMaxVal) || ivMaxVal < 0 || ivMaxVal > 86400) {
        return toast('私信间隔随机上限需在 0–86400 秒之间（留空表示固定间隔）', 'error')
      }
      if (ivMaxVal > 0 && Math.floor(ivMaxVal) < Math.floor(baseIv)) {
        return toast('私信间隔随机上限不能小于基础发送间隔', 'error')
      }
    }
  }

  const keywords = keywordsText.value
    .split('\n')
    .map((s) => s.trim())
    .filter(Boolean)
  if (props.mode === 'keyword') {
    if (keywords.length === 0) return toast('请至少填写一个触发关键词', 'error')
    if (keywords.length > 200) return toast(`触发关键词最多支持 200 条（当前 ${keywords.length} 条）`, 'error')
  }
  const excludeKeywords = excludeKeywordsText.value
    .split('\n')
    .map((s) => s.trim())
    .filter(Boolean)
  if (excludeKeywords.length > 200) {
    return toast(`排除关键词最多支持 200 条（当前 ${excludeKeywords.length} 条）`, 'error')
  }

  const readerAccountId =
    props.mode === 'list'
      ? listReaderAccountId.value || senderPoolIds.value[0] || ''
      : pickedGroups.value[0].account_id
  const primaryGroupId = props.mode === 'list' ? 0 : pickedGroups.value[0].group_id
  const extraGroups =
    props.mode === 'list'
      ? []
      : pickedGroups.value.slice(1).map((g) => ({
          group_id: g.group_id,
          group_title: g.group_title,
        }))
  const groupTitle =
    props.mode === 'list'
      ? `指定名单 (${parsedCustomTargets.value.length}人)`
      : extraGroups.length > 0
        ? `${pickedGroups.value[0].group_title} 等 ${pickedGroups.value.length} 群`
        : pickedGroups.value[0].group_title
  const senders = senderPoolIds.value.length > 0 ? [...senderPoolIds.value] : [readerAccountId]
  if (senders.length > 500) {
    return toast(`发送账号轮询池最多支持 500 个账号（当前 ${senders.length} 个）`, 'error')
  }

  const altTexts = altTextsRaw.value
    .split(/^\s*---\s*$/m)
    .map((s) => s.trim())
    .filter(Boolean)
  if (!isCaptureMode && contentMode.value !== 'forward' && altTexts.length > 50) {
    return toast(`多文案轮播候选池最多支持 50 条（当前 ${altTexts.length} 条）`, 'error')
  }
  const rawLeadTag = leadTag.value.trim()
  const cleanLeadTag = rawLeadTag.replace(/^#+/, '').replace(/[\u0000-\u001F\u007F]/g, '').trim()
  if (rawLeadTag && !cleanLeadTag) {
    return toast('线索分组标签无效（请勿仅包含 # 或控制字符；不指定标签请留空）', 'error')
  }

  if (activeTargetsReader) {
    try {
      activeTargetsReader.abort()
    } catch {
      // ignore
    }
    activeTargetsReader = null
    loadingTargetsFile.value = false
  }
  const submitMode = props.mode
  const submitGen = composerGen
  submitting.value = true
  try {
    const task = await api.createDirectTask({
      mode: submitMode,
      name: taskName.value.trim(),
      reader_account_id: readerAccountId,
      sender_account_id: senders[0],
      sender_account_ids: senders,
      daily_limit_per_account: dailyLimitClean,
      group_id: primaryGroupId,
      group_title: groupTitle,
      extra_groups: extraGroups,
      custom_targets: submitMode === 'list' ? parsedCustomTargets.value : undefined,
      content: {
        kind: contentMode.value,
        text: text.value,
        image_path: contentMode.value === 'photo' ? uploadedImages.value[0]?.path || null : null,
        image_paths: contentMode.value === 'photo' ? uploadedImages.value.map((x) => x.path) : [],
        file_path: contentMode.value === 'document' ? uploadedMedia.value?.path || null : null,
        file_name: contentMode.value === 'document' ? uploadedMedia.value?.filename || '' : '',
        link: link.value.trim(),
        parse_mode: parseMode.value,
        drop_author: dropAuthor.value,
        no_webpage: noWebpage.value,
        silent: silent.value,
        send_as_album: contentMode.value === 'photo' && sendAsAlbum.value && uploadedImages.value.length >= 2,
        spoiler: (contentMode.value === 'photo' || contentMode.value === 'document') && mediaSpoiler.value,
      },
      interval: isCaptureMode ? 15 : Math.max(1, Math.min(86400, Math.floor(baseIv))),
      interval_max:
        !isCaptureMode && ivMaxVal !== null && ivMaxVal > 0
          ? Math.max(1, Math.min(86400, Math.floor(ivMaxVal)))
          : null,
      history_scope: submitMode === 'watch' ? historyScope.value : undefined,
      keywords: submitMode === 'keyword' ? keywords : undefined,
      exclude_keywords: excludeKeywords,
      match_mode: matchMode.value,
      consent_confirmed: isCaptureMode ? true : consent.value,
      use_dedup_ledger: useDedupLedger.value,
      active_start: isCaptureMode ? null : winStart || null,
      active_end: isCaptureMode ? null : winEnd || null,
      alt_texts: isCaptureMode || contentMode.value === 'forward' ? [] : altTexts,
      save_to_lead_pool: saveToLeadPool.value || isCaptureMode,
      lead_tag: cleanLeadTag,
      capture_only: isCaptureMode,
      simulate_typing: simulateTyping.value,
      followup_mode: submitMode === 'list' && followupMode.value,
      followup_include_replied:
        submitMode === 'list' && followupMode.value && followupIncludeReplied.value,
      standby_tag: standbyTag.value,
    })
    removeSessionDraft(draftKey(submitMode))
    if (isUnmounted) return
    if (props.mode === submitMode && composerGen === submitGen) {
      composerGen += 1
      draftCtrl.runSilently(() => {
        taskName.value = ''
        if (submitMode === 'list') {
          customTargetsText.value = ''
          followupMode.value = false
          followupIncludeReplied.value = false
        }
      })
    }
    toast('单发 / 监控任务已启动', 'success')
    store.detailTaskId = task.id
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '创建私信/监控任务失败', 'error')
  } finally {
    if (!isUnmounted) submitting.value = false
  }
}

function onLoadCustomTargetsFile(e: Event) {
  const input = e.target as HTMLInputElement
  const f = input.files?.[0]
  input.value = ''
  if (!f || loadingTargetsFile.value || submitting.value) return
  if (f.size > 2 * 1024 * 1024) {
    return toast('名单文件不能超过 2 MB', 'error')
  }
  const gen = composerGen
  const reader = new FileReader()
  activeTargetsReader = reader
  loadingTargetsFile.value = true
  reader.onload = () => {
    if (activeTargetsReader === reader) {
      activeTargetsReader = null
      loadingTargetsFile.value = false
    }
    if (isUnmounted || gen !== composerGen || props.mode !== 'list') return
    const content = typeof reader.result === 'string' ? reader.result : ''
    customTargetsText.value = customTargetsText.value.trim()
      ? `${customTargetsText.value.trim()}\n${content}`
      : content
    toast(`已载入名单文件 ${f.name}（共识别 ${parsedCustomTargets.value.length} 人）`, 'info')
  }
  reader.onerror = () => {
    if (activeTargetsReader === reader) {
      activeTargetsReader = null
      loadingTargetsFile.value = false
    }
    if (!isUnmounted && gen === composerGen) {
      toast(`读取名单文件「${f.name}」失败，请确认文件可读且为 UTF-8 文本`, 'error')
    }
  }
  reader.onabort = () => {
    if (activeTargetsReader === reader) {
      activeTargetsReader = null
      loadingTargetsFile.value = false
    }
  }
  reader.readAsText(f)
}

function openDedupLedger() {
  if (clearingDedup.value) return
  showDedupModal.value = true
}

const clearingDedup = ref(false)
async function clearDedup() {
  if (clearingDedup.value) return
  clearingDedup.value = true
  try {
    const ok = await askConfirm({
      title: '清空本地私信去重账本',
      message: `当前去重账本共记录 ${store.dedup.total} 个用户 ID（其中已发送 ${store.dedup.sent} 人）。\n清空后，历史已发送过的人员在后续任务中可能会再次收到私信。`,
      confirmText: '确认清空账本',
      danger: true,
    })
    if (!ok || isUnmounted) return
    const res = await api.dedupClear()
    await refreshDashboard()
    if (!isUnmounted) toast(`已清空 ${res.cleared} 条去重记录`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '清空去重库失败', 'error')
  } finally {
    if (!isUnmounted) clearingDedup.value = false
  }
}

const taskActionBusy = ref(false)
async function stop(id: string) {
  if (taskActionBusy.value) return
  taskActionBusy.value = true
  try {
    await api.stopTask(id)
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '停止任务失败', 'error')
  } finally {
    if (!isUnmounted) taskActionBusy.value = false
  }
}
async function resume(id: string) {
  if (taskActionBusy.value) return
  taskActionBusy.value = true
  try {
    await api.resumeTask(id)
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '恢复任务失败', 'error')
  } finally {
    if (!isUnmounted) taskActionBusy.value = false
  }
}
async function cloneTask(id: string) {
  if (taskActionBusy.value) return
  taskActionBusy.value = true
  try {
    const t = await api.cloneTask(id)
    if (isUnmounted) return
    toast('已复刻该任务并启动', 'success')
    store.detailTaskId = t.id
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '复刻任务失败', 'error')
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
    toast('已启动仅重试失败项', 'success')
    store.detailTaskId = t.id
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '重试失败项失败', 'error')
  } finally {
    if (!isUnmounted) taskActionBusy.value = false
  }
}
async function del(id: string) {
  if (taskActionBusy.value) return
  taskActionBusy.value = true
  try {
    const ok = await askConfirm({
      title: '删除任务记录',
      message: '确定删除此任务记录？已发送消息不会撤回，本地去重账本仍会保留。',
      confirmText: '确认删除',
      danger: true,
    })
    if (!ok || isUnmounted) return
    await api.deleteTask(id)
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '删除任务失败', 'error')
  } finally {
    if (!isUnmounted) taskActionBusy.value = false
  }
}
</script>

<template>
  <div class="space-y-3.5">
    <!-- Composer -->
    <div class="card space-y-4 p-5">
      <div class="flex flex-wrap items-start justify-between gap-3">
        <div>
          <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">{{ modeMeta.title }}</h3>
          <p class="mt-0.5 text-xs text-[var(--muted)]">{{ modeMeta.desc }}</p>
        </div>
        <div class="flex flex-wrap items-center gap-2">
          <span class="badge badge-green tabular-nums">
            <ShieldCheck class="h-3.5 w-3.5" />
            <template v-if="canClearDedup">
              去重库 {{ store.dedup.total }} 条（已发 {{ store.dedup.sent }}）
            </template>
            <template v-else>
              全局防重与黑名单保护已启用
            </template>
          </span>
          <button class="btn btn-xs" :disabled="clearingDedup" @click="openDedupLedger">
            <Database class="h-3 w-3" />
            {{ canClearDedup ? '检索 / 导出 / 黑名单' : '批量加入黑名单' }}
          </button>
          <button v-if="canClearDedup" class="btn btn-xs" :disabled="clearingDedup" @click="clearDedup">
            <Trash2 class="h-3 w-3" />
            {{ clearingDedup ? '清空中…' : '清空去重库' }}
          </button>
        </div>
      </div>

      <div class="grid grid-cols-1 gap-3 md:grid-cols-3">
        <div>
          <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">任务名称（必填）</label>
          <input v-model="taskName" maxlength="80" class="input" placeholder="例如：A群新成员通知" />
        </div>
        <div v-if="mode === 'list'">
          <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">
            解析账号（用于解析 @用户名 或数字 ID）
          </label>
          <AppSelect
            v-model="listReaderAccountId"
            :options="store.accounts.map((a) => ({ value: a.id, label: `${accountLabel(a)} (${a.status})` }))"
            placeholder="请选择解析账号…"
            empty-text="暂无可用账号"
          />
        </div>
        <div v-else>
          <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">
            {{ mode === 'batch' ? '读取账号与目标群组' : '读取账号与监控群组（支持多群同监）' }}
          </label>
          <button class="btn w-full justify-between" @click="pickerOpen = true">
            <span class="flex min-w-0 items-center gap-1.5 truncate">
              <FolderOpen class="h-3.5 w-3.5 shrink-0 text-[var(--muted)]" />
              <span class="truncate" :class="pickedGroups.length ? 'text-[var(--ink)]' : 'text-[var(--muted)]'">
                {{
                  pickedGroups.length === 0
                    ? '点击选择账号与群组…'
                    : pickedGroups.length === 1
                      ? `${pickedGroups[0].account_label} · ${pickedGroups[0].group_title}`
                      : `${pickedGroups[0].account_label} · 已选 ${pickedGroups.length} 个监控群`
                }}
              </span>
            </span>
            <span class="shrink-0 text-xs font-medium text-[var(--accent)]">选择</span>
          </button>
        </div>
        <div>
          <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">
            单发送号每日私信上限（0 = 不限）
          </label>
          <input
            v-model.number="dailyLimitPerAccount"
            type="number"
            min="0"
            max="10000"
            class="input tabular-nums"
            placeholder="例如 20（监控达上限自动跨日恢复）"
            title="独立持久化计数不受日志清空影响；7×24 监控/关键词模式达今日上限后自动休眠至次日 00:00 重置恢复"
          />
        </div>
      </div>

      <!-- Multi-Sender Pool Selector（默认折叠为紧凑概览条，按需展开多号轮询池） -->
      <div class="surface-muted rounded-[8px]">
        <button
          type="button"
          class="flex w-full cursor-pointer flex-wrap items-center justify-between gap-2 px-3.5 py-2.5 text-left text-xs"
          @click="showSenderPool = !showSenderPool"
        >
          <div class="flex flex-wrap items-center gap-2">
            <span class="font-semibold text-[var(--ink)]">发送账号轮询池（选填）</span>
            <span
              class="badge !py-0 !text-[10.5px]"
              :class="senderPoolIds.length > 0 ? 'badge-blue' : 'badge-gray'"
            >
              {{ senderPoolIds.length > 0 ? `已选 ${senderPoolIds.length} 号轮询` : '默认与读取号相同' }}
            </span>
          </div>
          <div class="flex items-center gap-2">
            <span
              v-if="senderPoolIds.length > 0"
              class="text-xs text-[var(--accent)] hover:underline"
              @click.stop="senderPoolIds = []"
            >
              重置
            </span>
            <ChevronDown
              class="h-3.5 w-3.5 text-[var(--muted)] transition-transform"
              :class="showSenderPool || senderPoolIds.length > 0 ? '' : '-rotate-90'"
            />
          </div>
        </button>
        <div
          v-if="showSenderPool || senderPoolIds.length > 0"
          class="space-y-2 border-t border-[var(--line-subtle)] px-3.5 py-3"
        >
        <AccountTagQuickSelect
          v-model:search="senderPoolSearch"
          show-search
          @select-ids="(ids) => (senderPoolIds = [...ids])"
        />
        <div class="flex max-h-40 flex-wrap gap-1.5 overflow-y-auto">
          <span v-if="filteredSenderPoolAccounts.length === 0 && store.accounts.length > 0" class="text-xs text-[var(--muted)]">
            未找到匹配「{{ senderPoolSearch }}」的账号
          </span>
          <button
            v-for="a in filteredSenderPoolAccounts"
            :key="a.id"
            type="button"
            class="btn btn-xs"
            :class="[
              senderPoolIds.includes(a.id)
                ? '!bg-[var(--ink-field)] !text-[var(--ink-field-text)]'
                : '!bg-[var(--surface)]',
              isAccountUnavailable(a.status) ? 'opacity-50' : '',
            ]"
            :title="isAccountUnavailable(a.status) ? `状态：${a.status}` : undefined"
            @click="toggleSenderPool(a.id)"
          >
            {{ accountLabel(a) }}
          </button>
        </div>
        <div class="flex flex-wrap items-center justify-between gap-2 border-t border-[var(--line-subtle)]/70 pt-2">
          <div class="flex flex-wrap items-center gap-1.5">
            <span class="text-[11.5px] text-[var(--muted)]">
              掉号热备替补池（当发送号永久受限/掉线时自动从指定标签拉起健康号顶替入池）
            </span>
            <span
              v-if="directStandbyReserve.tag"
              class="badge !px-1.5 !py-0 !text-[10px] tabular-nums"
              :class="directStandbyReserve.depleted ? 'badge-red' : 'badge-green'"
            >
              {{
                directStandbyReserve.depleted
                  ? '0 可替补（已枯竭）'
                  : `余 ${directStandbyReserve.unassignedHealthy} 号可替补`
              }}
            </span>
          </div>
          <AppSelect
            v-model="standbyTag"
            :options="standbyTagOptions"
            size="xs"
            fit
            align="right"
            :menu-min-width="190"
          />
        </div>
        </div>
      </div>

      <!-- Mode specific config -->
      <div v-if="mode === 'list'" class="space-y-2">
        <div class="flex flex-wrap items-center justify-between gap-2">
          <label class="text-xs font-medium text-[var(--ink-secondary)]">
            目标用户名 / ID 名单（每行一个，支持 @username、https://t.me/username 或数字用户 ID，自动去重）
          </label>
          <div class="flex flex-wrap items-center gap-1.5">
            <button
              type="button"
              class="btn btn-xs"
              :class="showCrmPullBar ? 'border-[var(--accent)] bg-[var(--accent-soft)] text-[var(--accent)]' : ''"
              :disabled="pullingCrmLeads || submitting"
              title="按意向分、跟进阶段与标签直接从本地 CRM 线索池提取目标用户名/ID"
              @click="showCrmPullBar = !showCrmPullBar"
            >
              <Users class="h-3 w-3 text-[var(--accent)]" />
              从 CRM 提取
            </button>
            <label
              class="btn btn-xs cursor-pointer"
              :class="{ 'pointer-events-none opacity-50': loadingTargetsFile || submitting }"
              title="从本地 TXT 或 CSV 文件载入目标用户名/ID 名单"
            >
              <Upload class="h-3 w-3" />
              {{ loadingTargetsFile ? '读取中…' : '载入 TXT/CSV' }}
              <input
                type="file"
                accept=".txt,.csv,text/plain,text/csv"
                class="hidden"
                :disabled="loadingTargetsFile || submitting"
                @change="onLoadCustomTargetsFile"
              />
            </label>
            <button
              type="button"
              class="btn btn-xs"
              :disabled="precheckingList || submitting || !customTargetsText.trim()"
              title="秒级比对全局防重账本、私信黑名单、CRM 跟进阶段与发送池今日剩余配额"
              @click="runDirectListPrecheck"
            >
              <ShieldCheck class="h-3 w-3 text-emerald-600 dark:text-emerald-400" />
              {{ precheckingList ? '预检中…' : '防重与配额预检' }}
            </button>
            <span class="badge badge-blue tabular-nums">已识别 {{ parsedCustomTargets.length }} 人</span>
          </div>
        </div>

        <div
          v-if="showCrmPullBar"
          class="flex flex-wrap items-center justify-between gap-2 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-2.5 text-xs"
        >
          <div class="flex flex-wrap items-center gap-2">
            <span class="font-medium text-[var(--ink)]">从 CRM 提取：</span>
            <AppSelect
              v-model="crmPullStage"
              :options="[
                { value: 'new', label: '仅新线索 (待首次触达)' },
                { value: 'contacted', label: '已触达未回 (二次沉默追单)' },
                { value: 'all_active', label: '全部未回复活跃线索' },
              ]"
              size="xs"
              surface="card"
              fit
            />
            <label class="flex items-center gap-1 text-[11.5px] text-[var(--ink-secondary)]">
              <span>意向分 ≥</span>
              <input
                v-model.number="crmPullMinScore"
                type="number"
                min="0"
                max="100"
                class="input !h-7 !w-16 !bg-[var(--surface)] !py-0.5 text-xs tabular-nums"
              />
            </label>
            <input
              v-model="crmPullTag"
              maxlength="40"
              class="input !h-7 !w-32 !bg-[var(--surface)] !py-0.5 text-xs"
              placeholder="按 #标签筛选(选填)"
              @keydown.enter.prevent="pullDirectTargetsFromCrm"
            />
            <label class="flex cursor-pointer items-center gap-1 text-[11.5px] text-[var(--ink-secondary)]">
              <input v-model="crmPullRequireUsername" type="checkbox" class="rounded" />
              <span>仅含 @用户名</span>
            </label>
          </div>
          <div class="flex items-center gap-1.5">
            <button
              type="button"
              class="btn btn-primary btn-xs"
              :disabled="pullingCrmLeads"
              @click="pullDirectTargetsFromCrm"
            >
              {{ pullingCrmLeads ? '提取中…' : '去重填入名单' }}
            </button>
            <button
              type="button"
              class="btn btn-ghost btn-xs"
              :disabled="pullingCrmLeads"
              @click="showCrmPullBar = false"
            >
              收起
            </button>
          </div>
        </div>

        <div
          v-if="listPrecheckResult"
          class="space-y-2 rounded-[8px] border p-3 text-xs"
          :class="
            listPrecheckResult.clean_count === 0
              ? 'border-rose-300/70 bg-rose-50/75 dark:border-rose-500/35 dark:bg-rose-500/10'
              : listPrecheckResult.clean_count < listPrecheckResult.total_lines
                ? 'border-amber-300/70 bg-amber-50/75 dark:border-amber-500/35 dark:bg-amber-500/10'
                : 'border-emerald-300/70 bg-emerald-50/75 dark:border-emerald-500/35 dark:bg-emerald-500/10'
          "
        >
          <div class="flex flex-wrap items-center justify-between gap-2">
            <div class="flex flex-wrap items-center gap-1.5">
              <ShieldCheck
                v-if="listPrecheckResult.clean_count > 0"
                class="h-3.5 w-3.5 text-emerald-600 dark:text-emerald-400"
              />
              <AlertTriangle v-else class="h-3.5 w-3.5 text-rose-600 dark:text-rose-400" />
              <span class="font-semibold text-[var(--ink)]">
                净可发 {{ listPrecheckResult.clean_count }} / {{ listPrecheckResult.total_lines }} 人
              </span>
              <span v-if="listPrecheckResult.blacklisted_count > 0" class="badge badge-red tabular-nums">
                黑名单 {{ listPrecheckResult.blacklisted_count }}
              </span>
              <span v-if="listPrecheckResult.already_sent_count > 0" class="badge badge-amber tabular-nums">
                已触达 {{ listPrecheckResult.already_sent_count }}
              </span>
              <span v-if="listPrecheckResult.crm_completed_count > 0" class="badge badge-blue tabular-nums">
                CRM已回/已成交 {{ listPrecheckResult.crm_completed_count }}
              </span>
              <span
                v-if="(listPrecheckResult.active_claimed_count || 0) > 0"
                class="rounded bg-indigo-500/15 px-1.5 py-0.5 text-[11px] font-semibold tabular-nums text-indigo-700 dark:text-indigo-300"
                title="这些客户正在聚合收件箱由客服人工跟进中，已自动排除防止撞单"
              >
                客服跟进中 {{ listPrecheckResult.active_claimed_count }}
              </span>
              <span
                v-if="(listPrecheckResult.own_account_count || 0) > 0"
                class="rounded bg-violet-500/15 px-1.5 py-0.5 text-[11px] font-semibold tabular-nums text-violet-700 dark:text-violet-300"
                title="名单中包含当前面板自有账号 @用户名，已自动剔除防自发私信"
              >
                自有号 {{ listPrecheckResult.own_account_count }}
              </span>
              <span
                v-if="listPrecheckResult.invalid_count + listPrecheckResult.duplicate_count > 0"
                class="badge badge-gray tabular-nums"
              >
                格式无效/重复 {{ listPrecheckResult.invalid_count + listPrecheckResult.duplicate_count }}
              </span>
              <span class="text-[11px] text-[var(--muted)] tabular-nums">
                · 发送池今日余量：{{
                  listPrecheckResult.sender_healthy_count === 0
                    ? '0（无健康发送号）'
                    : listPrecheckResult.sender_unlimited
                      ? '不限'
                      : `${listPrecheckResult.sender_remaining_quota ?? 0} 条`
                }}
                <span
                  v-if="(listPrecheckResult.sender_restricted_count || 0) > 0"
                  class="ml-1 font-medium text-amber-700 dark:text-amber-300"
                  title="所选发送号中存在 SpamBot 双向/永久受限账号，陌生人冷私信易触发 PEER_FLOOD"
                >
                  (含受限号 {{ listPrecheckResult.sender_restricted_count }})
                </span>
              </span>
              <button
                v-if="listPrecheckResult.issues.length > 0"
                type="button"
                class="text-[11px] font-medium text-[var(--accent)] underline underline-offset-2"
                @click="showListPrecheckIssues = !showListPrecheckIssues"
              >
                {{ showListPrecheckIssues ? '收起拦截明细' : `查看明细 (${listPrecheckResult.issues.length})` }}
              </button>
            </div>
            <button
              v-if="listPrecheckResult.clean_count < listPrecheckResult.total_lines"
              type="button"
              class="btn btn-primary btn-xs"
              @click="applyCleanDirectTargets"
            >
              一键净化为净可发名单 ({{ listPrecheckResult.clean_count }})
            </button>
          </div>
          <div
            v-if="showListPrecheckIssues && listPrecheckResult.issues.length > 0"
            class="max-h-36 divide-y divide-[var(--line-subtle)]/60 overflow-y-auto rounded bg-[var(--surface)] px-2.5 py-1 text-[11px]"
          >
            <div
              v-for="(iss, ii) in listPrecheckResult.issues"
              :key="`${iss.raw}_${iss.code}_${ii}`"
              class="flex flex-wrap items-center justify-between gap-2 py-1"
            >
              <span class="mono font-medium text-[var(--ink)]">{{ iss.raw }}</span>
              <span class="text-[var(--muted)]">{{ iss.reason }}</span>
            </div>
          </div>
        </div>
        <textarea
          v-model="customTargetsText"
          rows="4"
          class="textarea mono text-xs"
          placeholder="@alice&#10;https://t.me/bob_trader&#10;+8613800138000&#10;123456789&#10;uid:123456789:ah:-99887766"
        ></textarea>
        <div
          class="rounded-[8px] border px-3.5 py-2.5 text-xs transition"
          :class="
            followupMode
              ? 'border-amber-300/70 bg-amber-50/75 text-amber-900 dark:border-amber-500/35 dark:bg-amber-500/10 dark:text-amber-100'
              : 'border-[var(--line-subtle)] bg-[var(--surface-alt)] text-[var(--ink-secondary)]'
          "
        >
          <label class="flex cursor-pointer items-center gap-2 font-semibold">
            <input v-model="followupMode" type="checkbox" />
            <span>开启受控二次追单模式（Follow-up）</span>
            <span v-if="followupMode" class="badge badge-amber">已启用追单放行</span>
          </label>
          <label
            v-if="followupMode"
            class="mt-1.5 flex cursor-pointer items-center gap-2 text-[11.5px] font-medium"
          >
            <input v-model="followupIncludeReplied" type="checkbox" />
            <span>同时放行 CRM「已回复」但沉默未成交客户（仍严格拦截黑名单 / 已成交 / 已忽略）</span>
          </label>
          <p class="mt-1 text-[11.5px] opacity-85">
            {{
              followupMode
                ? followupIncludeReplied
                  ? '将放行历史已私信（sent）及 CRM 已回复（replied）的沉默客户并自动累计追单次数；系统仍强制拦截「黑名单」与已成交 / 已忽略客户。'
                  : '将放行防重账本中历史已私信（sent）的沉默客户并自动累计 CRM 追单次数；但系统仍强制拦截「黑名单」与 CRM 中已回复 / 已转化 / 无效客户，绝不重复打扰已成交或拒收用户。'
                : '默认跳过所有历史已私信用户。若需对 CRM 线索池中沉默超过 24h–72h 未回复的客户发起二次唤醒话术，可勾选此项。'
            }}
          </p>
        </div>
      </div>

      <div v-if="mode === 'watch'" class="grid grid-cols-1 gap-3 md:grid-cols-2">
        <div class="space-y-1.5">
          <label class="block text-xs font-medium text-[var(--ink-secondary)]">检测范围</label>
          <div class="segmented flex-wrap">
            <button
              type="button"
              class="segmented-btn"
              :class="{ 'segmented-btn-active': historyScope === 'recent1000' }"
              @click="historyScope = 'recent1000'"
            >
              最近 1000 条 + 持续
            </button>
            <button
              type="button"
              class="segmented-btn"
              :class="{ 'segmented-btn-active': historyScope === 'new_only' }"
              @click="historyScope = 'new_only'"
            >
              仅监控新消息
            </button>
            <button
              type="button"
              class="segmented-btn"
              :class="{ 'segmented-btn-active': historyScope === 'all' }"
              @click="historyScope = 'all'"
            >
              全部历史 + 持续
            </button>
          </div>
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">排除词（选填，每行一个，命中广告/同行词跳过）</label>
          <textarea
            v-model="excludeKeywordsText"
            rows="2"
            class="textarea text-xs"
            placeholder="例如：&#10;招聘&#10;代发广告"
          ></textarea>
        </div>
      </div>

      <div v-if="mode === 'keyword'" class="grid grid-cols-1 gap-3 md:grid-cols-2">
        <div class="flex flex-col gap-1.5">
          <div class="flex min-h-[28px] items-center justify-between gap-2">
            <label class="text-xs font-medium text-[var(--ink-secondary)]">触发关键词（每行一个）</label>
            <AppSelect
              v-model="matchMode"
              :options="[
                { value: 'contains', label: '包含匹配（不区分大小写）' },
                { value: 'regex', label: '正则表达式（Regex）' },
              ]"
              size="xs"
              fit
              align="right"
              :menu-min-width="210"
            />
          </div>
          <textarea
            v-model="keywordsText"
            rows="3"
            class="textarea mono mt-auto text-xs"
            :placeholder="matchMode === 'regex' ? '例如：\\b(USDT|开户)\\b\n怎么(买|充值)' : '例如：\n咨询\n价格\n合作'"
          ></textarea>
        </div>
        <div class="flex flex-col gap-1.5">
          <div class="flex min-h-[28px] items-center">
            <label class="block text-xs font-medium text-[var(--ink-secondary)]">
              负面排除词（选填，每行一个；含排除词的消息不触发）
            </label>
          </div>
          <textarea
            v-model="excludeKeywordsText"
            rows="3"
            class="textarea mt-auto text-xs"
            placeholder="例如：&#10;广告&#10;同行&#10;骗子"
          ></textarea>
        </div>
        <!-- 在线试测器（直连后端 Rust KeywordMatcher，零网络验证正则与排除词） -->
        <div class="rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3 text-xs md:col-span-2">
          <div class="flex flex-wrap items-center gap-2">
            <div class="relative flex-1 min-w-[220px]">
              <Search class="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
              <input
                v-model="kwTestSample"
                :disabled="kwTesting"
                class="input !bg-[var(--surface)] !pl-8 !text-xs"
                placeholder="输入一条模拟群消息（如：请问 USDT 怎么开户？），点击试测验证上方关键词/正则与排除词…"
                @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); runKeywordTest() } }"
              />
            </div>
            <button type="button" class="btn btn-xs" :disabled="kwTesting" @click="runKeywordTest">
              {{ kwTesting ? '试测中…' : '试测规则命中' }}
            </button>
          </div>
          <div v-if="kwTestResult" class="mt-2 flex flex-wrap items-center gap-2 text-[11.5px]">
            <span v-if="!kwTestResult.valid" class="badge badge-red">表达式无效</span>
            <span v-else-if="kwTestResult.blocked_by_exclude" class="badge badge-amber">
              已被排除词拦截：{{ kwTestResult.blocked_by_exclude }}
            </span>
            <span v-else-if="kwTestResult.matched" class="badge badge-green">
              命中触发{{ kwTestResult.matched_keyword ? ` · 匹配片段「${kwTestResult.matched_keyword}」` : '' }}
            </span>
            <span v-else class="badge badge-gray">未命中（不触发私信）</span>
            <span v-if="kwTestResult.error" class="text-rose-600 dark:text-rose-300">
              {{ kwTestResult.error }}
            </span>
          </div>
        </div>
      </div>

      <!-- 线索沉淀 & 仅采集不冷发模式（仅监控/关键词模式支持只采集不冷发） -->
      <div class="surface-muted space-y-2.5 rounded-[6px] p-3.5 text-xs">
        <div class="flex flex-wrap items-center justify-between gap-3">
          <div class="flex flex-wrap items-center gap-4">
            <label class="flex cursor-pointer items-center gap-2 font-medium text-[var(--ink)]">
              <input v-model="saveToLeadPool" type="checkbox" :disabled="captureOnly" />
              <span>命中/采集用户自动沉淀至本地线索池</span>
            </label>
            <label
              v-if="mode === 'watch' || mode === 'keyword'"
              class="flex cursor-pointer items-center gap-2 font-medium text-[var(--accent)]"
              title="开启后仅实时捕获目标并写入线索池 + 触发告警，不发送冷私信，零 PEER_FLOOD 风险"
            >
              <input v-model="captureOnly" type="checkbox" />
              <span>仅采集入库 + 告警（不自动冷发私信）</span>
            </label>
            <label
              v-if="!captureOnly"
              class="flex cursor-pointer items-center gap-2 text-[var(--ink)]"
              title="发私信前发送「正在输入」状态并停顿 1–2 秒，提升真人拟真度"
            >
              <input v-model="simulateTyping" type="checkbox" />
              <span>发前模拟正在输入</span>
            </label>
          </div>
          <div v-if="saveToLeadPool || captureOnly" class="flex items-center gap-1.5">
            <span class="text-[var(--muted)]">入池标签：</span>
            <input
              v-model="leadTag"
              maxlength="40"
              class="input !h-7 !w-36 !bg-[var(--surface)] !text-xs"
              placeholder="留空按命中词打标"
            />
          </div>
        </div>
        <p v-if="captureOnly" class="rounded bg-emerald-500/10 px-2.5 py-1.5 text-[11.5px] text-emerald-800 dark:text-emerald-200">
          当前已开启「仅采集不冷发」：监控命中后仅写入线索池并通过 Webhook / Bot 推送告警，绝不消耗私信配额或触发冷私信限流，适合高客单价精准线索交由主号/客服人工跟进。
        </p>
      </div>

      <template v-if="!captureOnly">
      <div class="flex flex-wrap items-end gap-4">
        <div>
          <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">发送内容模式</label>
          <div class="segmented">
            <button
              type="button"
              :disabled="uploadingImg || uploadingMedia || submitting"
              class="segmented-btn disabled:opacity-50"
              :class="{ 'segmented-btn-active': contentMode === 'text' }"
              @click="contentMode = 'text'"
            >
              文字 / 富文本
            </button>
            <button
              type="button"
              :disabled="uploadingImg || uploadingMedia || submitting"
              class="segmented-btn disabled:opacity-50"
              :class="{ 'segmented-btn-active': contentMode === 'photo' }"
              @click="contentMode = 'photo'"
            >
              图片 + 配文
            </button>
            <button
              type="button"
              :disabled="uploadingImg || uploadingMedia || submitting"
              class="segmented-btn disabled:opacity-50"
              :class="{ 'segmented-btn-active': contentMode === 'document' }"
              @click="contentMode = 'document'"
            >
              视频 / 文件
            </button>
            <button
              type="button"
              :disabled="uploadingImg || uploadingMedia || submitting"
              class="segmented-btn disabled:opacity-50"
              :class="{ 'segmented-btn-active': contentMode === 'forward' }"
              @click="contentMode = 'forward'"
            >
              转发频道消息
            </button>
          </div>
        </div>
        <div class="w-40">
          <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">单条间隔（秒）</label>
          <input v-model.number="interval" type="number" min="1" max="86400" class="input tabular-nums" />
        </div>
        <div class="w-40">
          <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">随机上限（留空固定）</label>
          <input
            v-model="intervalMax"
            type="number"
            min="1"
            max="86400"
            class="input tabular-nums"
            placeholder="例如 30"
          />
        </div>
        <div>
          <label
            class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]"
            title="留空表示 24 小时发送；设置后处于非活跃静默时段将自动休眠等待至窗口开启再发送"
          >
            活跃时段（留空全天）
          </label>
          <div class="flex items-center gap-1">
            <input v-model="activeStart" type="time" class="input !w-28 !px-1.5 !text-xs" title="开始发送时间" />
            <span class="text-xs text-[var(--muted)]">~</span>
            <input v-model="activeEnd" type="time" class="input !w-28 !px-1.5 !text-xs" title="停止休眠时间" />
          </div>
        </div>
      </div>

      <div v-if="contentMode === 'text'" class="space-y-2">
        <div class="flex flex-wrap items-center justify-between gap-2">
          <label class="text-xs font-medium text-[var(--ink-secondary)]">
            私信文字（支持 Spintax 与
            <code v-pre>{{name}}</code> / <code v-pre>{{first_name}}</code> / <code v-pre>{{username}}</code> /
            <code v-pre>{{group_title}}</code> / <code v-pre>{{keyword}}</code>）
          </label>
          <AppSelect
            v-model="parseMode"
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
        <div
          v-if="topWinningVariants.length > 0"
          class="flex flex-wrap items-center gap-1.5 rounded-[7px] border border-emerald-400/35 bg-emerald-500/[0.06] px-2.5 py-1.5 text-[11px]"
        >
          <span class="inline-flex items-center gap-1 font-semibold text-emerald-800 dark:text-emerald-300">
            <TrendingUp class="h-3 w-3" />
            历史高转化胜出话术：
          </span>
          <div
            v-for="(wv, wi) in topWinningVariants"
            :key="`${wi}_${wv.variant}`"
            class="inline-flex max-w-full items-center overflow-hidden rounded-[5px] border border-emerald-400/40 bg-[var(--surface)]"
          >
            <button
              type="button"
              class="max-w-[210px] cursor-pointer truncate px-2 py-0.5 text-left font-medium text-[var(--ink)] hover:bg-[var(--surface-hover)]"
              :title="`点击设为当前主文案（${wv.variant}）\n触达 ${wv.contacted} · 回复率 ${wv.reply_rate_pct}% · 转化率 ${wv.conversion_rate_pct}%\n\n${wv.resolvedBody}`"
              @click="applyWinningVariantAsMain(wv.resolvedBody)"
            >
              {{ wv.variant }}
            </button>
            <span class="shrink-0 bg-emerald-500/15 px-1.5 py-0.5 tabular-nums text-[10px] font-semibold text-emerald-800 dark:text-emerald-300">
              回 {{ wv.reply_rate_pct }}%
            </span>
            <button
              type="button"
              class="shrink-0 cursor-pointer border-l border-[var(--line-subtle)] px-1.5 py-0.5 text-[10px] font-medium text-[var(--accent)] hover:bg-[var(--accent-soft)]"
              title="追加该胜出话术正文到多文案 A/B 轮播候选池"
              @click="appendWinningVariantToPool(wv.resolvedBody)"
            >
              +轮播
            </button>
          </div>
        </div>
        <MessageTemplateBar v-model="text" category="direct" :parse-mode="parseMode" />
        <textarea v-model="text" rows="3" class="textarea" placeholder="请输入要发送的私信内容，支持 {词A|词B} 随机化与 {{name}} 变量…"></textarea>
        <div class="flex flex-wrap items-center justify-between gap-2 text-[11px] tabular-nums">
          <span v-if="overLimitAltCount > 0" class="font-medium text-rose-600 dark:text-rose-400">
            轮播池中有 {{ overLimitAltCount }} 条备选话术超过 {{ textUtf16Limit }} 字符单位上限
          </span>
          <span v-else class="text-[var(--muted)]">
            Telegram 纯文本上限 4096 UTF-16 单位{{ parsedAltTexts.length > 0 ? ` · 已配置 ${parsedAltTexts.length} 条备选话术` : '' }}
          </span>
          <span :class="textCounterClass">{{ textUtf16Len }} / {{ textUtf16Limit }}</span>
        </div>
      </div>
      <div v-else-if="contentMode === 'photo'" class="space-y-2.5">
        <div class="flex flex-wrap items-center gap-3">
          <div
            v-for="(img, idx) in uploadedImages"
            :key="img.path"
            class="relative h-18 w-18 shrink-0 overflow-hidden rounded-[6px] bg-[var(--surface-alt)]"
          >
            <img :src="img.preview" alt="私信配图" class="h-full w-full object-cover" />
            <button
              type="button"
              :disabled="uploadingImg || submitting"
              class="absolute right-1 top-1 inline-flex h-5 w-5 items-center justify-center rounded bg-black/65 text-white hover:bg-black disabled:opacity-45"
              @click="uploadedImages.splice(idx, 1)"
            >
              <X class="h-3 w-3" />
            </button>
          </div>
          <label class="dropzone flex min-w-[220px] flex-1 cursor-pointer flex-col justify-center px-4 py-3.5">
            <span class="flex items-center gap-1.5 text-xs font-medium text-[var(--ink)]">
              <ImagePlus class="h-4 w-4 text-[var(--muted)]" />
              {{ uploadingImg ? '图片上传中…' : '选择单张或多张私信配图（支持轮换或合并为相册组）' }}
            </span>
            <input type="file" multiple accept="image/*" class="hidden" :disabled="uploadingImg" @change="onUploadPhotos" />
          </label>
        </div>
        <div
          v-if="uploadedImages.length >= 2"
          class="flex flex-wrap items-center justify-between gap-2 rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3 py-2 text-xs"
        >
          <span class="text-[var(--ink-secondary)]">多图投递方式：</span>
          <div class="segmented">
            <button
              type="button"
              class="segmented-btn"
              :class="{ 'segmented-btn-active': !sendAsAlbum }"
              @click="sendAsAlbum = false"
            >
              单图轮播防重
            </button>
            <button
              type="button"
              class="segmented-btn"
              :class="{ 'segmented-btn-active': sendAsAlbum }"
              @click="sendAsAlbum = true"
            >
              合并为相册组（最多 10 张）
            </button>
          </div>
        </div>
        <div
          v-if="topWinningVariants.length > 0"
          class="flex flex-wrap items-center gap-1.5 rounded-[7px] border border-emerald-400/35 bg-emerald-500/[0.06] px-2.5 py-1.5 text-[11px]"
        >
          <span class="inline-flex items-center gap-1 font-semibold text-emerald-800 dark:text-emerald-300">
            <TrendingUp class="h-3 w-3" />
            历史高转化胜出话术：
          </span>
          <div
            v-for="(wv, wi) in topWinningVariants"
            :key="`${wi}_${wv.variant}`"
            class="inline-flex max-w-full items-center overflow-hidden rounded-[5px] border border-emerald-400/40 bg-[var(--surface)]"
          >
            <button
              type="button"
              class="max-w-[210px] cursor-pointer truncate px-2 py-0.5 text-left font-medium text-[var(--ink)] hover:bg-[var(--surface-hover)]"
              :title="`点击设为当前主文案（${wv.variant}）\n触达 ${wv.contacted} · 回复率 ${wv.reply_rate_pct}% · 转化率 ${wv.conversion_rate_pct}%\n\n${wv.resolvedBody}`"
              @click="applyWinningVariantAsMain(wv.resolvedBody)"
            >
              {{ wv.variant }}
            </button>
            <span class="shrink-0 bg-emerald-500/15 px-1.5 py-0.5 tabular-nums text-[10px] font-semibold text-emerald-800 dark:text-emerald-300">
              回 {{ wv.reply_rate_pct }}%
            </span>
            <button
              type="button"
              class="shrink-0 cursor-pointer border-l border-[var(--line-subtle)] px-1.5 py-0.5 text-[10px] font-medium text-[var(--accent)] hover:bg-[var(--accent-soft)]"
              title="追加该胜出话术正文到多文案 A/B 轮播候选池"
              @click="appendWinningVariantToPool(wv.resolvedBody)"
            >
              +轮播
            </button>
          </div>
        </div>
        <div class="flex flex-wrap items-center justify-between gap-2">
          <MessageTemplateBar v-model="text" category="direct" :parse-mode="parseMode" />
          <AppSelect
            v-model="parseMode"
            :options="[
              { value: 'plain', label: '纯文本配文' },
              { value: 'markdown', label: 'Markdown 配文' },
              { value: 'html', label: 'HTML 配文' },
            ]"
            size="xs"
            fit
            align="right"
          />
        </div>
        <textarea v-model="text" rows="2" class="textarea" placeholder="图片配文（选填，最多 1024 字符单位）"></textarea>
        <div class="flex flex-wrap items-center justify-between gap-2 text-[11px] tabular-nums">
          <span v-if="overLimitAltCount > 0" class="font-medium text-rose-600 dark:text-rose-400">
            轮播池中有 {{ overLimitAltCount }} 条备选配文超过 1024 字符单位上限
          </span>
          <span v-else class="text-[var(--muted)]">
            已上传 {{ uploadedImages.length }} / 12 张配图 · 图片配文上限 1024 UTF-16 单位{{ parsedAltTexts.length > 0 ? ` · 已配置 ${parsedAltTexts.length} 条备选配文` : '' }}
          </span>
          <span :class="textCounterClass">{{ textUtf16Len }} / {{ textUtf16Limit }}</span>
        </div>
      </div>
      <div v-else-if="contentMode === 'document'" class="space-y-2.5">
        <div class="flex flex-wrap items-center gap-3">
          <div
            v-if="uploadedMedia"
            class="flex items-center gap-2 rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3 py-2 text-xs"
          >
            <FileUp class="h-4 w-4 text-[var(--accent)]" />
            <div>
              <div class="font-medium text-[var(--ink)]">{{ uploadedMedia.filename }}</div>
              <div class="tabular-nums text-[11px] text-[var(--muted)]">
                {{ (uploadedMedia.size / 1024 / 1024).toFixed(2) }} MB ·
                {{ uploadedMedia.is_video ? '视频内联播放' : 'PDF/文档附件' }}
              </div>
            </div>
            <button
              type="button"
              :disabled="uploadingMedia || submitting"
              class="ml-1 inline-flex h-5 w-5 items-center justify-center rounded bg-black/10 text-[var(--ink)] hover:bg-black/20 disabled:opacity-45 dark:bg-white/10 dark:hover:bg-white/20"
              @click="uploadedMedia = null"
            >
              <X class="h-3 w-3" />
            </button>
          </div>
          <label class="dropzone flex min-w-[220px] flex-1 cursor-pointer flex-col justify-center px-4 py-3.5">
            <span class="flex items-center gap-1.5 text-xs font-medium text-[var(--ink)]">
              <FileUp class="h-4 w-4 text-[var(--muted)]" />
              {{ uploadingMedia ? '附件上传中…' : '选择私信视频 / PDF 资料 / 文档（最大 25MB，多目标秒复用）' }}
            </span>
            <input
              type="file"
              accept="video/*,audio/*,.pdf,.zip,.doc,.docx,.xls,.xlsx,.ppt,.pptx,.txt"
              class="hidden"
              :disabled="uploadingMedia"
              @change="onUploadMedia"
            />
          </label>
        </div>
        <div
          v-if="topWinningVariants.length > 0"
          class="flex flex-wrap items-center gap-1.5 rounded-[7px] border border-emerald-400/35 bg-emerald-500/[0.06] px-2.5 py-1.5 text-[11px]"
        >
          <span class="inline-flex items-center gap-1 font-semibold text-emerald-800 dark:text-emerald-300">
            <TrendingUp class="h-3 w-3" />
            历史高转化胜出话术：
          </span>
          <div
            v-for="(wv, wi) in topWinningVariants"
            :key="`${wi}_${wv.variant}`"
            class="inline-flex max-w-full items-center overflow-hidden rounded-[5px] border border-emerald-400/40 bg-[var(--surface)]"
          >
            <button
              type="button"
              class="max-w-[210px] cursor-pointer truncate px-2 py-0.5 text-left font-medium text-[var(--ink)] hover:bg-[var(--surface-hover)]"
              :title="`点击设为当前主文案（${wv.variant}）\n触达 ${wv.contacted} · 回复率 ${wv.reply_rate_pct}% · 转化率 ${wv.conversion_rate_pct}%\n\n${wv.resolvedBody}`"
              @click="applyWinningVariantAsMain(wv.resolvedBody)"
            >
              {{ wv.variant }}
            </button>
            <span class="shrink-0 bg-emerald-500/15 px-1.5 py-0.5 tabular-nums text-[10px] font-semibold text-emerald-800 dark:text-emerald-300">
              回 {{ wv.reply_rate_pct }}%
            </span>
            <button
              type="button"
              class="shrink-0 cursor-pointer border-l border-[var(--line-subtle)] px-1.5 py-0.5 text-[10px] font-medium text-[var(--accent)] hover:bg-[var(--accent-soft)]"
              title="追加该胜出话术正文到多文案 A/B 轮播候选池"
              @click="appendWinningVariantToPool(wv.resolvedBody)"
            >
              +轮播
            </button>
          </div>
        </div>
        <div class="flex flex-wrap items-center justify-between gap-2">
          <MessageTemplateBar v-model="text" category="direct" :parse-mode="parseMode" />
          <AppSelect
            v-model="parseMode"
            :options="[
              { value: 'plain', label: '纯文本配文' },
              { value: 'markdown', label: 'Markdown 配文' },
              { value: 'html', label: 'HTML 配文' },
            ]"
            size="xs"
            fit
            align="right"
          />
        </div>
        <textarea v-model="text" rows="2" class="textarea" placeholder="视频/文档附带文字（选填，最多 1024 字符单位）"></textarea>
        <div class="flex flex-wrap items-center justify-between gap-2 text-[11px] tabular-nums">
          <span v-if="overLimitAltCount > 0" class="font-medium text-rose-600 dark:text-rose-400">
            轮播池中有 {{ overLimitAltCount }} 条备选配文超过 1024 字符单位上限
          </span>
          <span v-else class="text-[var(--muted)]">
            附件配文上限 1024 UTF-16 单位{{ parsedAltTexts.length > 0 ? ` · 已配置 ${parsedAltTexts.length} 条备选配文` : '' }}
          </span>
          <span :class="textCounterClass">{{ textUtf16Len }} / {{ textUtf16Limit }}</span>
        </div>
      </div>
      <div v-else class="space-y-2">
        <div>
          <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">单条频道消息链接</label>
          <input v-model="link" class="input mono" placeholder="https://t.me/channelname/123" />
        </div>
        <label class="flex cursor-pointer items-center gap-2 text-xs text-[var(--ink)]">
          <input type="checkbox" v-model="dropAuthor" />
          <span>无来源复制转发（隐藏原频道转发标识）</span>
        </label>
      </div>
      <!-- 多文案/多配文轮播候选池（按需折叠，保持编辑区聚焦主文案） -->
      <div v-if="contentMode !== 'forward'" class="rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/55">
        <div class="flex flex-wrap items-center justify-between gap-2 px-3 py-2">
          <button
            type="button"
            class="flex cursor-pointer items-center gap-1.5 text-left text-xs font-medium text-[var(--ink-secondary)]"
            @click="showAltTextsPool = !showAltTextsPool"
          >
            <ChevronDown
              class="h-3.5 w-3.5 text-[var(--muted)] transition-transform"
              :class="showAltTextsPool || altTextsRaw.trim() ? '' : '-rotate-90'"
            />
            <span>多{{ contentMode === 'text' ? '文案' : '配文' }}轮播候选池（选填，用 <code class="mono">---</code> 分隔）</span>
            <span v-if="altTextsRaw.trim()" class="badge badge-blue !py-0 !text-[10px]">已填备选</span>
          </button>
          <button
            type="button"
            class="btn btn-xs text-[var(--accent)]"
            :disabled="isComposerBusy || !text.trim()"
            title="根据主私信文案一键生成 3 套防重变体填入下方候选池"
            @click="showAltTextsPool = true; generateAiAltVariants()"
          >
            <Sparkles class="h-3 w-3" :class="aiGeneratingVariants ? 'animate-spin' : ''" />
            {{ aiGeneratingVariants ? 'AI 扩写中…' : 'AI 生成防重变体' }}
          </button>
        </div>
        <div v-if="showAltTextsPool || altTextsRaw.trim()" class="border-t border-[var(--line-subtle)] bg-[var(--surface)] p-3">
          <textarea
            v-model="altTextsRaw"
            rows="2"
            class="textarea text-xs"
            :placeholder="`备选${contentMode === 'text' ? '话术' : '配文'} 2（支持 Spintax 与 {{name}} / {{keyword}}）\n---\n备选${contentMode === 'text' ? '话术' : '配文'} 3`"
          ></textarea>
        </div>
      </div>
      <div class="flex flex-wrap items-center gap-4 text-xs text-[var(--ink-secondary)]">
        <label class="flex cursor-pointer items-center gap-1.5">
          <input type="checkbox" v-model="noWebpage" />
          <span>关闭链接大卡片预览</span>
        </label>
        <label class="flex cursor-pointer items-center gap-1.5">
          <input type="checkbox" v-model="silent" />
          <span>静默无声推送（Silent）</span>
        </label>
        <label
          v-if="contentMode === 'photo' || contentMode === 'document'"
          class="flex cursor-pointer items-center gap-1.5"
          title="为图片或视频添加 Telegram 原生剧透模糊遮罩，收件人点击后才显示高清画面"
        >
          <input type="checkbox" v-model="mediaSpoiler" />
          <span>剧透模糊遮罩（Spoiler）</span>
        </label>
      </div>
      </template>

      <div class="surface-muted flex flex-wrap items-center justify-between gap-3 px-4 py-3">
        <div class="space-y-1.5">
          <label class="flex cursor-pointer items-center gap-2.5 text-xs text-[var(--ink)]">
            <input type="checkbox" v-model="useDedupLedger" />
            <span>接入全局防重账本与黑名单（跳过已触达及拉黑用户，支持全模式防重复骚扰）</span>
          </label>
          <label v-if="!captureOnly" class="flex cursor-pointer items-center gap-2.5 text-xs text-[var(--ink)]">
            <input type="checkbox" v-model="consent" />
            <span>我确认本次将接收消息的人员已同意接收此次私信（单号遇限流自动切换号池或冷却，绝不重复重发）</span>
          </label>
        </div>
        <div class="flex shrink-0 flex-wrap items-center gap-2">
          <span
            v-if="directListEstimateLabel"
            class="badge badge-gray inline-flex items-center gap-1 tabular-nums"
            title="按当前目标人数、有效发送号池、发送间隔与拟真打字停顿估算"
          >
            <Clock class="h-3 w-3 text-[var(--accent)]" />
            {{ directListEstimateLabel }}
          </span>
          <button
            v-if="!captureOnly"
            type="button"
            class="btn"
            :disabled="healthyAccounts.length === 0 || isComposerBusy"
            title="发 1 条完整渲染效果到自己账号的「收藏夹」，先核对私信排版与附件再批量发送"
            @click="openTestSendModal"
          >
            <Eye class="h-3.5 w-3.5 text-[var(--accent)]" />
            收藏夹预览
          </button>
          <button class="btn btn-primary" :disabled="isComposerBusy" @click="submit">
            <Send class="h-3.5 w-3.5" />
            {{ submitting ? '创建中…' : captureOnly ? '创建仅采集监控任务' : modeMeta.button }}
          </button>
        </div>
      </div>
    </div>

    <!-- Task List -->
    <div class="card overflow-hidden">
      <div class="flex items-center justify-between border-b border-[var(--line-subtle)] px-5 py-3.5">
        <h3 class="text-[14px] font-semibold text-[var(--ink)]">
          任务列表 <span class="tabular-nums text-xs font-normal text-[var(--muted)]">({{ modeTasks.length }})</span>
        </h3>
      </div>
      <div class="table-wrap">
        <table class="data-table">
          <thead>
            <tr>
              <th>任务名称</th>
              <th>状态</th>
              <th>成功 / 失败 / 跳过</th>
              <th>采集与监控统计</th>
              <th>倒计时 / 摘要</th>
              <th class="w-72 text-right">操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-if="modeTasks.length === 0">
              <td colspan="6" class="py-10 text-center text-xs text-[var(--muted)]">暂无该模式下的任务记录</td>
            </tr>
            <tr v-for="t in modeTasks" :key="t.id">
              <td class="font-medium text-[var(--ink)]">{{ t.name }}</td>
              <td><span class="badge" :class="statusBadgeClass(t.status)">{{ t.status }}</span></td>
              <td class="tabular-nums text-xs">
                <span class="font-semibold text-emerald-700 dark:text-emerald-400">{{ t.succeeded }}</span> /
                <span class="font-semibold text-rose-700 dark:text-rose-400">{{ t.failed }}</span> /
                <span class="text-amber-700 dark:text-amber-400">{{ t.skipped }}</span>
              </td>
              <td class="tabular-nums text-xs text-[var(--muted)]">
                <span v-if="t.stats?.phase">
                  {{ t.stats.phase }} · 扫描 {{ t.stats.scanned || 0 }}
                  <template v-if="mode === 'keyword'"> · 命中 {{ t.stats.matched || 0 }}</template>
                  · 去重 {{ t.stats.duplicate || 0 }}
                </span>
                <span v-else>—</span>
              </td>
              <td class="text-xs text-[var(--ink-secondary)]">
                {{ t.summary }}
                <span v-if="t.countdown" class="tabular-nums ml-1 font-medium text-[var(--accent)]">· {{ t.countdown }}</span>
              </td>
              <td class="text-right">
                <div class="inline-flex flex-wrap justify-end gap-1.5">
                  <button class="btn btn-xs" @click="store.detailTaskId = t.id">明细</button>
                  <button class="btn btn-xs" :disabled="taskActionBusy" @click="cloneTask(t.id)">
                    <Copy class="h-3 w-3" />
                    克隆
                  </button>
                  <button
                    v-if="canRetryFailedTask(t)"
                    class="btn btn-xs"
                    :disabled="taskActionBusy"
                    @click="retryFailed(t.id)"
                  >
                    <RotateCcw class="h-3 w-3" />
                    重跑失败
                  </button>
                  <button v-if="isTaskRunning(t.status)" class="btn btn-danger btn-xs" :disabled="taskActionBusy" @click="stop(t.id)">停止</button>
                  <button v-else-if="canResumeTask(t)" class="btn btn-primary btn-xs" :disabled="taskActionBusy" @click="resume(t.id)">恢复</button>
                  <button v-if="!isTaskRunning(t.status)" class="btn btn-ghost btn-xs" :disabled="taskActionBusy" @click="del(t.id)">删除</button>
                </div>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
    </div>

    <!-- Dedup Ledger Viewer & Blacklist Modal -->
    <DedupLedgerModal
      :open="showDedupModal"
      @close="showDedupModal = false"
      @open-in-crm="openLeadInCrmFromDedup"
    />

    <!-- 收藏夹试投预览弹窗 -->
    <div v-if="showTestSend" class="modal-backdrop" role="dialog" aria-modal="true" @click.self="!testSending && (showTestSend = false)">
      <div class="modal-panel w-full max-w-md space-y-3.5 p-6">
        <div class="flex items-center gap-2">
          <Eye class="h-4.5 w-4.5 text-[var(--accent)]" />
          <h3 class="text-[15px] font-semibold text-[var(--ink)]">发往收藏夹（Saved Messages）预览</h3>
        </div>
        <p class="text-xs text-[var(--muted)]">
          将当前私信内容（含变量渲染、配图、视频/PDF 附件或频道转发）试投 1 条至所选账号自己的收藏夹，零客户打扰。
        </p>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">选择预览接收账号</label>
          <AppSelect
            v-model="testSendAccountId"
            :disabled="testSending"
            :options="healthyAccounts.map((a) => ({ value: a.id, label: `${accountLabel(a)} (${a.status})` }))"
            placeholder="请选择健康账号…"
            empty-text="暂无可用账号"
          />
        </div>
        <div class="flex justify-end gap-2 pt-1">
          <button class="btn" :disabled="testSending" @click="showTestSend = false">取消</button>
          <button class="btn btn-primary" :disabled="testSending || !testSendAccountId" @click="submitTestSend">
            <Send class="h-3.5 w-3.5" />
            {{ testSending ? '试投中…' : '立即发往收藏夹' }}
          </button>
        </div>
      </div>
    </div>

    <TargetPickerModal
      :open="pickerOpen"
      :single="mode === 'batch'"
      :groups-only="true"
      :initial-targets="pickedGroups"
      :title="mode === 'batch' ? '选择读取账号与单个目标群组（不含频道）' : '选择读取账号与监控群组（可多选同号群组）'"
      @close="pickerOpen = false"
      @confirm="onPickGroups"
    />
  </div>
</template>
