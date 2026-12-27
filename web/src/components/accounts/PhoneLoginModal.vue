<script setup lang="ts">
/**
 * 交互式在线登录主号弹窗组件（支持「手机号验证码登录」与「原生二维码扫码登录」双模式）。
 *
 * 支持：输入 API ID/Hash、指定专属登录代理并即时测速、
 * 手机号验证码/2FA 登录 或 原生 Telegram QR 扫码（自动轮询、跨 DC 迁移与 2FA 承接），
 * 登录成功后自动落盘为标准 `.session` + `.json` 主号。
 */
import { computed, onBeforeUnmount, ref, watch } from 'vue'
import { Activity, CheckCircle2, Phone, QrCode, RefreshCw, ShieldAlert, Tag } from 'lucide-vue-next'
import {
  api,
  type AccountConnection,
  type ProxyPoolItem,
  type ProxyTestResult,
} from '../../api/client'
import { useEscapeKey } from '../../composables/useEscapeKey'
import { store, toast } from '../../stores/app'
import { renderQrSvg } from '../../utils/qrSvg'
import AppSelect from '../AppSelect.vue'

const props = defineProps<{
  open: boolean
}>()

const emit = defineEmits<{
  (e: 'close'): void
}>()

const loginMode = ref<'phone' | 'qr'>('qr')
const phone = ref('')
const apiId = ref<number | string>('')
const apiHash = ref('')
const remark = ref('手动登录主号')
const tagsText = ref('')
const loginId = ref('')
const stage = ref<'init' | 'code_sent' | 'qr_waiting' | 'password_required'>('init')
const secret = ref('')
const note = ref('支持二维码扫码免验证码登录，或使用带区号手机号接收验证码登录。')
const busy = ref(false)

/** 系统配置的新号自动孵化标签（若启用且当前角色有权使用，则置顶提供一键快捷勾选）。 */
const autoNurtureLoginTag = computed(() => {
  const s = store.settings
  if (!s || !s.auto_nurture_enabled) return ''
  const clean = (s.auto_nurture_tag || '孵化中').trim().replace(/^#+/, '').trim()
  if (!clean) return ''
  if (store.role !== 'admin' && store.allowedTags.length > 0) {
    const allowed = store.allowedTags.some(
      (t) => t.trim().replace(/^#+/, '').trim().toLowerCase() === clean.toLowerCase(),
    )
    if (!allowed) return ''
  }
  return clean
})

/** 汇总所有已知账号标签（含受限子账号授权标签）供一键点选。 */
const quickTags = computed(() => {
  const set = new Set<string>()
  const nurtureLower = autoNurtureLoginTag.value.toLowerCase()
  for (const t of store.allowedTags || []) {
    const clean = t.trim()
    if (clean && clean.toLowerCase() !== nurtureLower) set.add(clean)
  }
  for (const a of store.accounts) {
    for (const t of a.tags || []) {
      const clean = t.trim()
      if (clean && clean !== '主号' && clean.toLowerCase() !== nurtureLower) set.add(clean)
    }
  }
  return Array.from(set).sort().slice(0, 12)
})

function parsedTagList(): string[] {
  return tagsText.value
    .split(/[,，\n;；]+/)
    .map((s) => s.trim().replace(/^#+/, '').replace(/[\u0000-\u001F\u007F]/g, '').trim())
    .filter(Boolean)
}

function validateInitialTags(): boolean {
  if (tagsText.value.trim() && parsedTagList().length === 0) {
    toast('初始分组标签格式无效（请勿仅包含 #、分隔符或控制字符；不打标签请留空）', 'error')
    return false
  }
  return true
}

function isQuickTagActive(tag: string): boolean {
  return parsedTagList().some((t) => t.toLowerCase() === tag.toLowerCase())
}

function toggleQuickTag(tag: string) {
  const list = parsedTagList()
  const idx = list.findIndex((t) => t.toLowerCase() === tag.toLowerCase())
  if (idx >= 0) list.splice(idx, 1)
  else list.push(tag)
  tagsText.value = list.join(', ')
}

// 二维码扫码状态
const qrUrl = ref('')
const qrExpiresAt = ref<number | null>(null)
const nowEpochSec = ref(Math.floor(Date.now() / 1000))
let pollTimer: number | null = null
let tickTimer: number | null = null
let pollInFlight = false
let qrPollGen = 0
let openSeq = 0
let isUnmounted = false

const qrSvgHtml = computed(() => {
  if (!qrUrl.value) return ''
  try {
    return renderQrSvg(qrUrl.value, 4)
  } catch {
    return ''
  }
})

const qrSecondsLeft = computed(() => {
  if (!qrExpiresAt.value) return 0
  return Math.max(0, qrExpiresAt.value - nowEpochSec.value)
})

const netChoice = ref<'global' | 'direct' | 'pool' | 'proxy'>('global')
const poolProxies = ref<ProxyPoolItem[]>([])
const loadingPool = ref(false)
const selectedProxyId = ref('')

const conn = ref<AccountConnection>({
  mode: 'global',
  proxy_type: 'socks5',
  addr: '',
  port: 1080,
  username: '',
  password: '',
  password_required: false,
})
const testing = ref(false)
const testResult = ref<ProxyTestResult | null>(null)
let testProxySeq = 0

const sortedPoolProxies = computed(() => {
  const rank = (s: string) => (s === 'ok' ? 0 : s === 'failed' ? 2 : 1)
  return [...poolProxies.value].sort((a, b) => {
    const r = rank(a.status) - rank(b.status)
    if (r !== 0) return r
    if (a.bound_accounts !== b.bound_accounts) return a.bound_accounts - b.bound_accounts
    const la = a.latency_ms > 0 ? a.latency_ms : 999999
    const lb = b.latency_ms > 0 ? b.latency_ms : 999999
    return la - lb
  })
})

const poolProxyOptions = computed(() =>
  sortedPoolProxies.value.map((p) => {
    const statusIcon = p.status === 'ok' ? '正常' : p.status === 'failed' ? '异常' : '未测'
    const lat = p.latency_ms > 0 ? ` ${p.latency_ms}ms` : ''
    const notePart = p.note ? ` · ${p.note}` : ''
    return {
      value: p.id,
      label: `[${statusIcon}${lat}] ${p.bound_accounts}号 · ${p.proxy_type}://${p.addr}:${p.port}${p.username ? `@${p.username}` : ''}${notePart}`,
    }
  }),
)

function pickBestPoolProxy() {
  const best = sortedPoolProxies.value[0]
  if (best) {
    selectedProxyId.value = best.id
    testResult.value = null
  }
}

async function loadPoolProxies(seq = openSeq) {
  loadingPool.value = true
  try {
    const res = await api.listProxies()
    if (seq !== openSeq || !props.open) return
    poolProxies.value = res.proxies || []
    if (selectedProxyId.value && !poolProxies.value.some((p) => p.id === selectedProxyId.value)) {
      selectedProxyId.value = ''
    }
    if (netChoice.value === 'pool' && !selectedProxyId.value) {
      pickBestPoolProxy()
    }
  } catch {
    if (seq === openSeq) poolProxies.value = []
  } finally {
    if (seq === openSeq) loadingPool.value = false
  }
}

function selectNetChoice(next: 'global' | 'direct' | 'pool' | 'proxy') {
  if (busy.value || testing.value) return
  testProxySeq += 1
  netChoice.value = next
  testResult.value = null
  if (next === 'pool') {
    conn.value.mode = 'proxy'
    if (!selectedProxyId.value) pickBestPoolProxy()
  } else {
    conn.value.mode = next
  }
}

function validateManualProxyIfNeeded(): boolean {
  if (netChoice.value !== 'proxy') return true
  if (!conn.value.addr.trim()) {
    toast('手动代理模式下请填写代理服务器 IP 或域名', 'error')
    return false
  }
  const port = Number(conn.value.port)
  if (!Number.isInteger(port) || port < 1 || port > 65535) {
    toast('代理端口需为 1–65535 之间的整数', 'error')
    return false
  }
  return true
}

function stopQrTimers() {
  qrPollGen += 1
  if (pollTimer !== null) {
    window.clearInterval(pollTimer)
    pollTimer = null
  }
  if (tickTimer !== null) {
    window.clearInterval(tickTimer)
    tickTimer = null
  }
  pollInFlight = false
}

function startQrTimers() {
  stopQrTimers()
  nowEpochSec.value = Math.floor(Date.now() / 1000)
  tickTimer = window.setInterval(() => {
    nowEpochSec.value = Math.floor(Date.now() / 1000)
  }, 1000)
  pollTimer = window.setInterval(() => {
    void pollQrOnce()
  }, 2500)
}

function defaultNoteForMode(m: 'phone' | 'qr') {
  return m === 'qr'
    ? '填写 API 配置后生成二维码，使用手机 Telegram（设置 → 设备 → 连接桌面设备）扫码即可一键生成标准协议号。'
    : '输入带国家区号的手机号与 API 配置后请求验证码（支持为该主号指定独立干净代理）。'
}

watch(
  () => props.open,
  async (val) => {
    const seq = ++openSeq
    testProxySeq += 1
    if (!val) {
      stopQrTimers()
      secret.value = ''
      conn.value.password = ''
      testing.value = false
      return
    }
    stopQrTimers()
    stage.value = 'init'
    loginId.value = ''
    secret.value = ''
    qrUrl.value = ''
    qrExpiresAt.value = null
    testResult.value = null
    netChoice.value = 'global'
    selectedProxyId.value = ''
    tagsText.value = store.allowedTags.length > 0 ? store.allowedTags[0] : ''
    conn.value = {
      mode: 'global',
      proxy_type: 'socks5',
      addr: '',
      port: 1080,
      username: '',
      password: '',
      password_required: false,
    }
    note.value = defaultNoteForMode(loginMode.value)
    const initApiId = apiId.value
    const initApiHash = apiHash.value
    void loadPoolProxies(seq)
    try {
      const def = await api.getApiDefaults()
      if (seq !== openSeq || !props.open) return
      if (def.api_id && apiId.value === initApiId) apiId.value = def.api_id
      if (def.api_hash && apiHash.value === initApiHash) apiHash.value = def.api_hash
    } catch {
      // 忽略默认值加载失败
    }
  },
)

function fillDesktopApiDefaults() {
  apiId.value = 2040
  apiHash.value = 'b18441a1ff607e10a989891a5462e627'
  toast('已填入官方 Telegram Desktop API 参数', 'info')
}

async function switchMode(nextMode: 'phone' | 'qr') {
  if (loginMode.value === nextMode || busy.value) return
  busy.value = true
  try {
    if (loginId.value) {
      stopQrTimers()
      const idToCancel = loginId.value
      loginId.value = ''
      await (loginMode.value === 'qr'
        ? api.qrLoginCancel(idToCancel)
        : api.phoneLoginCancel(idToCancel)
      ).catch(() => {})
    }
    loginMode.value = nextMode
    stage.value = 'init'
    secret.value = ''
    qrUrl.value = ''
    qrExpiresAt.value = null
    remark.value = nextMode === 'qr' ? '扫码登录主号' : '手动登录主号'
    note.value = defaultNoteForMode(nextMode)
  } finally {
    busy.value = false
  }
}

/** 在发起登录前测试当前选择的网络通道是否可连通 Telegram DC2。 */
async function testProxy() {
  if (testing.value || busy.value) return
  if (netChoice.value === 'pool' && !selectedProxyId.value) {
    return toast('请先从代理资产池选择一个可用节点', 'error')
  }
  if (!validateManualProxyIfNeeded()) return
  const seq = ++testProxySeq
  testing.value = true
  testResult.value = null
  try {
    const res = await api.testProxy(
      netChoice.value === 'pool'
        ? { mode: 'proxy', proxy_id: selectedProxyId.value }
        : {
            mode: conn.value.mode,
            proxy_type: conn.value.proxy_type,
            addr: conn.value.addr.trim(),
            port: Number(conn.value.port) || 0,
            username: conn.value.username,
            password: conn.value.password,
          },
    )
    if (seq !== testProxySeq || !props.open) return
    testResult.value = res
  } catch (e: any) {
    if (isUnmounted || seq !== testProxySeq || !props.open) return
    testResult.value = {
      ok: false,
      latency_ms: 0,
      target: 'Telegram DC2',
      message: e?.message || '测速失败',
    }
  } finally {
    if (!isUnmounted && seq === testProxySeq) testing.value = false
  }
}

/** 取消后端临时会话并重置表单回到初始步骤。 */
async function resetFlow() {
  if (busy.value) return
  busy.value = true
  try {
    stopQrTimers()
    if (loginId.value) {
      const id = loginId.value
      loginId.value = ''
      await (loginMode.value === 'qr' ? api.qrLoginCancel(id) : api.phoneLoginCancel(id)).catch(() => {})
    }
    stage.value = 'init'
    secret.value = ''
    qrUrl.value = ''
    qrExpiresAt.value = null
    note.value = defaultNoteForMode(loginMode.value)
  } finally {
    busy.value = false
  }
}

/** 关闭弹窗时若存在未完成登录会话则主动通知服务端清理释放。 */
async function closeModal() {
  if (busy.value) return
  busy.value = true
  try {
    stopQrTimers()
    if (loginId.value) {
      const id = loginId.value
      loginId.value = ''
      await (loginMode.value === 'qr' ? api.qrLoginCancel(id) : api.phoneLoginCancel(id)).catch(() => {})
    }
    emit('close')
  } finally {
    busy.value = false
  }
}

async function startPhoneLogin() {
  if (busy.value) return
  if (!phone.value.trim()) {
    return toast('请输入带国家区号的手机号（例如 +8613800000000）', 'error')
  }
  if (!Number(apiId.value) || !apiHash.value.trim()) {
    return toast('请先填写有效的 API ID 和 API Hash（或点击右上角填入默认值）', 'error')
  }
  if (netChoice.value === 'pool' && !selectedProxyId.value) {
    return toast('请先从代理资产池选择一个节点，或切换为其他网络模式', 'error')
  }
  if (!validateInitialTags()) return
  if (!validateManualProxyIfNeeded()) return
  busy.value = true
  try {
    const res = await api.phoneLoginStart(
      phone.value.trim(),
      Number(apiId.value),
      apiHash.value.trim(),
      netChoice.value === 'pool' ? undefined : conn.value,
      netChoice.value === 'pool' ? selectedProxyId.value : undefined,
    )
    if (isUnmounted || !props.open) {
      void api.phoneLoginCancel(res.login_id).catch(() => {})
      return
    }
    loginId.value = res.login_id
    stage.value = 'code_sent'
    note.value = res.note
    toast('验证码已请求，请查收 Telegram 通知', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '请求验证码失败', 'error')
  } finally {
    if (!isUnmounted) busy.value = false
  }
}

async function startQrLogin() {
  if (busy.value) return
  if (!Number(apiId.value) || !apiHash.value.trim()) {
    return toast('请先填写有效的 API ID 和 API Hash（或点击右侧一键填入默认值）', 'error')
  }
  if (netChoice.value === 'pool' && !selectedProxyId.value) {
    return toast('请先从代理资产池选择一个节点，或切换为其他网络模式', 'error')
  }
  if (!validateInitialTags()) return
  if (!validateManualProxyIfNeeded()) return
  busy.value = true
  stopQrTimers()
  try {
    if (loginId.value) {
      await api.qrLoginCancel(loginId.value).catch(() => {})
      loginId.value = ''
    }
    const res = await api.qrLoginStart(
      Number(apiId.value),
      apiHash.value.trim(),
      netChoice.value === 'pool' ? undefined : conn.value,
      netChoice.value === 'pool' ? selectedProxyId.value : undefined,
    )
    if (isUnmounted || !props.open) {
      void api.qrLoginCancel(res.login_id).catch(() => {})
      return
    }
    loginId.value = res.login_id
    qrUrl.value = res.qr_url || ''
    qrExpiresAt.value = res.expires_at ?? null
    stage.value = 'qr_waiting'
    note.value = res.note
    startQrTimers()
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '生成二维码失败', 'error')
  } finally {
    if (!isUnmounted) busy.value = false
  }
}

async function pollQrOnce() {
  const targetLoginId = loginId.value
  if (!targetLoginId || stage.value !== 'qr_waiting' || pollInFlight) return
  const gen = qrPollGen
  pollInFlight = true
  try {
    const res = await api.qrLoginPoll(targetLoginId, remark.value, parsedTagList())
    if (isUnmounted || gen !== qrPollGen || !props.open || loginId.value !== targetLoginId || stage.value !== 'qr_waiting') return
    if (res.stage === 'waiting') {
      if (res.qr_url) qrUrl.value = res.qr_url
      if (res.expires_at) qrExpiresAt.value = res.expires_at
      if (res.note) note.value = res.note
    } else if (res.stage === 'password_required') {
      stopQrTimers()
      stage.value = 'password_required'
      secret.value = ''
      note.value = res.hint ? `${res.note}（密码提示：${res.hint}）` : res.note
      toast('手机已确认扫码，请输入该账号的 2FA 两步验证密码', 'info')
    } else if (res.stage === 'completed') {
      stopQrTimers()
      toast('扫码登录成功，已自动转换为标准协议号并保存为主号', 'success')
      loginId.value = ''
      emit('close')
    }
  } catch (e: any) {
    if (isUnmounted || gen !== qrPollGen || !props.open || loginId.value !== targetLoginId) return
    // 若会话已过期或服务端报错，暂停轮询并提示用户重新生成
    stopQrTimers()
    note.value = `扫码轮询中断：${e?.message || '连接异常'}，可点击下方「手动刷新二维码」重试。`
  } finally {
    if (!isUnmounted && gen === qrPollGen) pollInFlight = false
  }
}

async function submitSecret() {
  if (!loginId.value || busy.value) return
  if (!secret.value.trim()) {
    return toast(stage.value === 'password_required' ? '请输入两步验证密码' : '请输入 Telegram 验证码', 'error')
  }
  if (!validateInitialTags()) return
  const targetLoginId = loginId.value
  const curMode = loginMode.value
  busy.value = true
  try {
    if (curMode === 'qr') {
      const res = await api.qrLoginPassword(targetLoginId, secret.value, remark.value, parsedTagList())
      if (isUnmounted || loginId.value !== targetLoginId) return
      if (res.stage === 'completed') {
        toast('扫码 + 2FA 验证成功，已保存为主号', 'success')
        loginId.value = ''
        emit('close')
      }
      return
    }
    const res = await api.phoneLoginSubmit(targetLoginId, secret.value, remark.value, parsedTagList())
    if (isUnmounted || loginId.value !== targetLoginId) return
    if (res.stage === 'password_required') {
      stage.value = 'password_required'
      secret.value = ''
      note.value = res.hint ? `${res.note}（密码提示：${res.hint}）` : res.note
    } else if (res.stage === 'completed') {
      toast('手机号登录成功，已保存为主号', 'success')
      loginId.value = ''
      emit('close')
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '验证提交失败', 'error')
  } finally {
    if (!isUnmounted) busy.value = false
  }
}

useEscapeKey(
  () => props.open && !busy.value,
  () => {
    void closeModal()
  },
)

onBeforeUnmount(() => {
  isUnmounted = true
  stopQrTimers()
  if (loginId.value) {
    const id = loginId.value
    loginId.value = ''
    void (loginMode.value === 'qr' ? api.qrLoginCancel(id) : api.phoneLoginCancel(id)).catch(() => {})
  }
})
</script>

<template>
  <div v-if="open" class="modal-backdrop" role="dialog" aria-modal="true" @click.self="!busy && closeModal()">
    <div class="modal-panel max-h-[90dvh] w-full max-w-lg overflow-y-auto p-6">
      <div class="flex flex-wrap items-center justify-between gap-2">
        <h3 class="text-[16px] font-semibold text-[var(--ink)]">在线登录主号</h3>
        <button
          v-if="stage === 'init' && (!apiId || !apiHash)"
          type="button"
          class="btn btn-ghost btn-xs text-[var(--accent)]"
          :disabled="busy"
          @click="fillDesktopApiDefaults"
        >
          填入官方 Desktop API
        </button>
      </div>

      <!-- 双模式切换：扫码登录 vs 手机号验证码 -->
      <div class="segmented mt-3 w-full">
        <button
          type="button"
          class="segmented-btn flex-1 justify-center"
          :class="loginMode === 'qr' ? 'segmented-btn-active' : ''"
          :disabled="busy"
          @click="switchMode('qr')"
        >
          <QrCode class="h-3.5 w-3.5" />
          二维码扫码登录（免验证码）
        </button>
        <button
          type="button"
          class="segmented-btn flex-1 justify-center"
          :class="loginMode === 'phone' ? 'segmented-btn-active' : ''"
          :disabled="busy"
          @click="switchMode('phone')"
        >
          <Phone class="h-3.5 w-3.5" />
          手机号验证码登录
        </button>
      </div>

      <p class="mt-2.5 text-xs text-[var(--muted)]">{{ note }}</p>

      <div class="mt-4 space-y-3.5">
        <div class="grid grid-cols-2 gap-3">
          <div :class="loginMode === 'qr' ? 'col-span-2 sm:col-span-1' : ''">
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">API ID</label>
            <input v-model="apiId" :disabled="stage !== 'init'" class="input mono" placeholder="例如 2040" />
          </div>
          <div v-if="loginMode === 'phone'">
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">手机号（带国家区号）</label>
            <input v-model="phone" :disabled="stage !== 'init'" class="input mono" placeholder="+8613800000000" />
          </div>
          <div v-else class="col-span-2 sm:col-span-1">
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">本地备注</label>
            <input v-model="remark" class="input" placeholder="例如：扫码主号 01" />
          </div>
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">API Hash（32 位十六进制）</label>
          <input
            v-model="apiHash"
            :disabled="stage !== 'init'"
            class="input mono"
            placeholder="my.telegram.org 申请，或点击右上角填入默认配置"
          />
        </div>
        <div v-if="loginMode === 'phone'">
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">本地备注</label>
          <input v-model="remark" class="input" />
        </div>

        <!-- 初始分组标签（支持快速点选已有分组，登录完成后自动与「主号」标签合并） -->
        <div>
          <label class="mb-1 flex items-center justify-between text-xs font-medium text-[var(--ink-secondary)]">
            <span class="inline-flex items-center gap-1">
              <Tag class="h-3 w-3 text-[var(--muted)]" />
              初始分组标签（可选，逗号分隔）
            </span>
            <span class="text-[11px] font-normal text-[var(--muted)]">自动保留 #主号</span>
          </label>
          <input
            v-model="tagsText"
            class="input"
            placeholder="例如：华东组, 客服主力（留空仅打 #主号）"
          />
          <div v-if="autoNurtureLoginTag || quickTags.length > 0" class="mt-1.5 flex flex-wrap gap-1">
            <button
              v-if="autoNurtureLoginTag"
              type="button"
              class="rounded-full border px-2 py-0.5 text-[11px] font-medium transition-colors"
              :class="
                isQuickTagActive(autoNurtureLoginTag)
                  ? 'border-amber-500 bg-amber-500/20 text-amber-800 dark:text-amber-200'
                  : 'border-amber-400/50 bg-amber-500/10 text-amber-700 hover:border-amber-500 dark:text-amber-300'
              "
              title="勾选后新登录账号将自动进入每日渐进式安全养号孵化流水线"
              @click="toggleQuickTag(autoNurtureLoginTag)"
            >
              #{{ autoNurtureLoginTag }} · 自动养号
            </button>
            <button
              v-for="qt in quickTags"
              :key="qt"
              type="button"
              class="rounded-full border px-2 py-0.5 text-[11px] font-medium transition-colors"
              :class="
                isQuickTagActive(qt)
                  ? 'border-[var(--accent)] bg-[var(--accent-soft)] text-[var(--accent)]'
                  : 'border-[var(--line-subtle)] bg-[var(--surface-alt)] text-[var(--ink-secondary)] hover:border-[var(--line)]'
              "
              @click="toggleQuickTag(qt)"
            >
              #{{ qt }}
            </button>
          </div>
        </div>

        <!-- 专属登录网络 / 独立代理配置（仅初始阶段展示，扫码展示中自动折叠以保持界面清爽） -->
        <div v-if="stage === 'init'" class="space-y-2.5 border-t border-[var(--line-subtle)] pt-3">
          <div class="flex items-center justify-between gap-2">
            <label class="text-xs font-medium text-[var(--ink-secondary)]">登录网络 / 独立代理（登录成功后自动绑定到主号）</label>
            <button
              type="button"
              class="btn btn-xs"
              :disabled="testing || busy"
              @click="testProxy"
            >
              <Activity class="h-3 w-3" />
              {{ testing ? '测速中…' : '测试连通' }}
            </button>
          </div>
          <div class="segmented w-full">
            <button
              v-for="opt in [
                { k: 'global', l: '跟随全局' },
                { k: 'direct', l: '直连' },
                { k: 'pool', l: poolProxies.length > 0 ? `代理池 (${poolProxies.length})` : '代理池' },
                { k: 'proxy', l: '手动代理' },
              ]"
              :key="opt.k"
              type="button"
              class="segmented-btn flex-1"
              :class="netChoice === opt.k ? 'segmented-btn-active' : ''"
              :disabled="busy || testing"
              @click="selectNetChoice(opt.k as any)"
            >
              {{ opt.l }}
            </button>
          </div>
          <div v-if="netChoice === 'pool'" class="surface-muted space-y-2 p-3">
            <div v-if="loadingPool" class="text-xs text-[var(--muted)]">正在加载代理资产池…</div>
            <template v-else-if="poolProxyOptions.length > 0">
              <div class="flex items-center justify-between gap-2">
                <span class="text-[11.5px] font-medium text-[var(--ink-secondary)]">选择可复用代理节点（按健康度与绑号密度排序）</span>
                <button
                  type="button"
                  class="btn btn-ghost btn-xs text-[var(--accent)]"
                  :disabled="busy || testing"
                  @click="pickBestPoolProxy"
                >
                  选最轻健康节点
                </button>
              </div>
              <AppSelect
                v-model="selectedProxyId"
                :options="poolProxyOptions"
                placeholder="请选择代理池节点…"
              />
              <p class="text-[11px] text-[var(--muted)]">
                服务端将安全注入该节点完整认证凭据并直接绑定至新主号，全程不向浏览器暴露代理密码。
              </p>
            </template>
            <div v-else class="text-xs text-[var(--muted)]">
              当前代理资产池暂无节点，请先在账号页「代理池」导入节点，或切换「手动代理」输入独立代理。
            </div>
          </div>
          <form v-if="netChoice === 'proxy'" class="surface-muted grid grid-cols-2 gap-2.5 p-3" @submit.prevent>
            <AppSelect
              v-model="conn.proxy_type"
              :options="[
                { value: 'socks5', label: 'SOCKS5' },
                { value: 'http', label: 'HTTP CONNECT' },
              ]"
            />
            <input
              v-model.number="conn.port"
              type="number"
              class="input tabular-nums"
              placeholder="端口"
            />
            <input
              v-model="conn.addr"
              class="input mono col-span-2"
              placeholder="代理 IP 或域名"
            />
            <input v-model="conn.username" autocomplete="off" class="input" placeholder="用户名（可选）" />
            <input
              v-model="conn.password"
              type="password"
              autocomplete="new-password"
              class="input"
              placeholder="密码（可选）"
            />
          </form>
          <div
            v-if="testResult"
            class="flex items-center justify-between gap-2 rounded-lg border px-3 py-2 text-xs"
            :class="
              testResult.ok
                ? 'border-emerald-200 bg-emerald-50 text-emerald-900 dark:border-emerald-500/30 dark:bg-emerald-500/10 dark:text-emerald-200'
                : 'border-rose-200 bg-rose-50 text-rose-900 dark:border-rose-500/30 dark:bg-rose-500/10 dark:text-rose-200'
            "
          >
            <span class="flex items-center gap-1.5">
              <CheckCircle2 v-if="testResult.ok" class="h-3.5 w-3.5 shrink-0 text-emerald-600 dark:text-emerald-400" />
              <ShieldAlert v-else class="h-3.5 w-3.5 shrink-0 text-rose-600 dark:text-rose-400" />
              {{ testResult.message }}
            </span>
            <span v-if="testResult.latency_ms > 0" class="mono shrink-0 font-semibold">{{ testResult.latency_ms }} ms</span>
          </div>
        </div>

        <!-- 原生 SVG 二维码展示区 -->
        <div
          v-if="stage === 'qr_waiting'"
          class="flex flex-col items-center gap-3 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-4"
        >
          <div
            v-if="qrSvgHtml"
            class="h-52 w-52 overflow-hidden rounded-xl border border-slate-200 bg-white p-2 shadow-sm"
            v-html="qrSvgHtml"
          ></div>
          <div v-else class="flex h-52 w-52 items-center justify-center rounded-xl bg-white text-xs text-slate-400">
            正在生成二维码…
          </div>
          <div class="flex flex-wrap items-center justify-center gap-2 text-xs text-[var(--ink-secondary)]">
            <span class="inline-flex items-center gap-1.5">
              <span class="h-2 w-2 animate-pulse rounded-full bg-emerald-500"></span>
              正在自动监测扫码状态
            </span>
            <span v-if="qrExpiresAt" class="badge badge-blue tabular-nums">
              {{ qrSecondsLeft > 0 ? `${qrSecondsLeft} 秒后自动刷新` : '自动刷新中…' }}
            </span>
          </div>
          <ol class="space-y-0.5 text-center text-[11.5px] text-[var(--muted)]">
            <li>1. 打开手机端 Telegram → <strong>设置（Settings）</strong></li>
            <li>2. 点击 <strong>设备（Devices）</strong> → <strong>连接桌面设备（Link Desktop Device）</strong></li>
            <li>3. 对准上方二维码扫一扫即可完成安全导入</li>
          </ol>
          <button type="button" class="btn btn-xs" :disabled="busy" @click="startQrLogin">
            <RefreshCw class="h-3 w-3" />
            手动刷新二维码
          </button>
        </div>

        <!-- 验证码 / 2FA 密码输入区 -->
        <form
          v-if="stage === 'code_sent' || stage === 'password_required'"
          class="rounded-[6px] bg-[var(--accent-soft)] p-3.5"
          @submit.prevent="submitSecret"
        >
          <label class="mb-1.5 block text-xs font-semibold text-[var(--accent)]">
            {{ stage === 'password_required' ? '请输入两步验证（2FA）密码' : '请输入 Telegram 登录验证码' }}
          </label>
          <input
            v-model="secret"
            :type="stage === 'password_required' ? 'password' : 'text'"
            :autocomplete="stage === 'password_required' ? 'current-password' : 'one-time-code'"
            class="input"
            @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); submitSecret() } }"
          />
          <p v-if="stage === 'password_required'" class="mt-2 text-[11.5px] text-amber-700 dark:text-amber-300">
            提示：请核对大小写后再提交，短时间内连续输错多次可能触发 Telegram 406 登录冷却。
          </p>
        </form>
      </div>

      <div class="mt-6 flex items-center justify-between gap-2">
        <div>
          <button v-if="stage !== 'init'" class="btn btn-ghost btn-sm" :disabled="busy" @click="resetFlow">重新开始</button>
        </div>
        <div class="flex gap-2">
          <button class="btn" :disabled="busy" @click="closeModal">取消</button>
          <button
            v-if="stage === 'init' && loginMode === 'qr'"
            class="btn btn-primary"
            :disabled="busy"
            @click="startQrLogin"
          >
            <QrCode class="h-3.5 w-3.5" />
            {{ busy ? '连接生成中…' : '生成登录二维码' }}
          </button>
          <button
            v-else-if="stage === 'init' && loginMode === 'phone'"
            class="btn btn-primary"
            :disabled="busy"
            @click="startPhoneLogin"
          >
            {{ busy ? '请求中…' : '请求验证码' }}
          </button>
          <button
            v-else-if="stage === 'code_sent' || stage === 'password_required'"
            class="btn btn-primary"
            :disabled="busy"
            @click="submitSecret"
          >
            {{ busy ? '验证中…' : stage === 'password_required' ? '提交 2FA 密码' : '提交验证码' }}
          </button>
        </div>
      </div>
    </div>
  </div>
</template>
