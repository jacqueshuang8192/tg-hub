<script setup lang="ts">
/**
 * 系统设置右侧栏：团队多角色子账号（RBAC）、开放 API Key 与接入文档弹窗。
 *
 * 仅对超级管理员展示与挂载，内部自维护子账号与 API Key 的加载、签发、角色/标签隔离与撤销流程。
 */
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { Code2, Copy, Download, KeyRound, Plus, Power, RefreshCw, Trash2, UserPlus, Users } from 'lucide-vue-next'
import { api, roleLabel, type ApiKeyRecord, type PanelUser, type UserRole } from '../../api/client'
import { downloadAuthenticatedFile } from '../../api/http'
import { askConfirm, refreshPanelUsers, store, toast } from '../../stores/app'
import { useEscapeKey } from '../../composables/useEscapeKey'
import AppSelect from '../AppSelect.vue'

const allKnownAccountTags = computed(() => {
  const set = new Set<string>()
  for (const a of store.accounts) {
    for (const t of a.tags || []) {
      const clean = t.trim()
      if (clean) set.add(clean)
    }
  }
  return Array.from(set).sort()
})

/** 统计指定隔离标签白名单当前实际命中的账号数量，帮助管理员即时发现拼写错误或孤立空分组。 */
function countScopedVisibleAccounts(tags?: string[]): number {
  const cleanSet = new Set(
    (tags || [])
      .map((t) => t.trim().replace(/^#+/, '').trim().toLowerCase())
      .filter(Boolean),
  )
  if (cleanSet.size === 0) return store.accounts.length
  return store.accounts.filter((a) =>
    (a.tags || []).some((t) => cleanSet.has(t.trim().replace(/^#+/, '').trim().toLowerCase())),
  ).length
}

// RBAC 子账号管理状态
const newUserForm = ref<{
  username: string
  password: string
  role: UserRole
  remark: string
  allowedTagsText: string
}>({
  username: '',
  password: '',
  role: 'operator',
  remark: '',
  allowedTagsText: '',
})
const creatingUser = ref(false)
const updatingUserId = ref<string | null>(null)
const resetPassTargetId = ref<string | null>(null)
const resetPassValue = ref('')
const editScopeTargetId = ref<string | null>(null)
const editScopeTagsText = ref('')
const editRemarkTargetId = ref<string | null>(null)
const editRemarkValue = ref('')

// 开放 API Key 管理与接入文档弹窗状态
const apiKeys = ref<ApiKeyRecord[]>([])
const disablingStaleKeys = ref(false)

function parseSqlDateMs(raw?: string): number {
  if (!raw || !raw.trim()) return 0
  const ms = Date.parse(raw.trim().replace(' ', 'T'))
  return Number.isFinite(ms) ? ms : 0
}

/** 识别长期闲置或签发超 14 天从未调用过的启用中开放 API Key，辅助定期收敛凭证暴露面。 */
function apiKeyStaleLabel(k: ApiKeyRecord): string {
  if (!k.enabled) return ''
  const now = Date.now()
  const dayMs = 86_400_000
  if (k.last_used_at) {
    const lastMs = parseSqlDateMs(k.last_used_at)
    if (lastMs > 0) {
      const idleDays = Math.floor((now - lastMs) / dayMs)
      if (idleDays >= 30) return `已闲置 ${idleDays} 天`
    }
    return ''
  }
  const createdMs = parseSqlDateMs(k.created_at)
  if (createdMs > 0) {
    const ageDays = Math.floor((now - createdMs) / dayMs)
    if (ageDays >= 14) return `签发 ${ageDays} 天从未调用`
  }
  return ''
}

const staleEnabledApiKeys = computed(() =>
  apiKeys.value.filter((k) => Boolean(apiKeyStaleLabel(k))),
)

async function disableAllStaleApiKeys() {
  if (disablingStaleKeys.value || Boolean(busyApiKeyId.value)) return
  const targets = staleEnabledApiKeys.value
  if (targets.length === 0) return
  const ok = await askConfirm({
    title: `一键停用 ${targets.length} 个长期闲置 API Key`,
    message: `确定停用以下长期未调用的开放 API Key（停用后可随时重新启用或轮换）：\n${targets.slice(0, 6).map((k) => `• ${k.name} (${k.key_prefix}…)`).join('\n')}${targets.length > 6 ? `\n…等共 ${targets.length} 个` : ''}`,
    confirmText: `确认停用 (${targets.length})`,
    danger: true,
  })
  if (!ok) return
  disablingStaleKeys.value = true
  let disabledCount = 0
  try {
    for (const k of targets) {
      try {
        await api.toggleApiKey(k.id, false)
        disabledCount += 1
      } catch {
        // skip current authenticating key if applicable
      }
    }
    await loadApiKeys()
    toast(
      disabledCount > 0
        ? `已停用 ${disabledCount} 个长期闲置 API Key，安全暴露面已收敛`
        : '未能停用目标密钥（可能为当前鉴权密钥）',
      disabledCount > 0 ? 'success' : 'info',
    )
  } finally {
    disablingStaleKeys.value = false
  }
}
const newKeyName = ref('')
const newKeyRole = ref<UserRole>('operator')
const newKeyTagsText = ref('')
const creatingApiKey = ref(false)
const busyApiKeyId = ref<string | null>(null)
const editApiKeyScopeId = ref<string | null>(null)
const editApiKeyScopeTagsText = ref('')
const editApiKeyNameId = ref<string | null>(null)
const editApiKeyNameValue = ref('')
const revealedPlaintextKey = ref('')
const revealedKeyId = ref('')
const revealedKeyName = ref('')
const revealedKeyActionLabel = ref('新生成的 API Key')
const showApiDocsModal = ref(false)
const apiDocsTab = ref<'curl' | 'webhook' | 'openapi'>('curl')
const downloadingOpenApi = ref(false)
useEscapeKey(
  () => showApiDocsModal.value,
  () => {
    showApiDocsModal.value = false
  },
)

async function downloadOpenApiSpec() {
  if (downloadingOpenApi.value) return
  downloadingOpenApi.value = true
  try {
    const res = await downloadAuthenticatedFile('/api/openapi.json', 'tg-hub-openapi.json')
    toast(`已下载 OpenAPI 3.0 规范文件 ${res.filename}`, 'success')
  } catch (e: any) {
    toast(e?.message || '下载 OpenAPI 规范失败', 'error')
  } finally {
    downloadingOpenApi.value = false
  }
}

const apiBaseOrigin = computed(() =>
  typeof window !== 'undefined' && window.location?.origin
    ? window.location.origin
    : 'http://127.0.0.1:8080',
)

const apiCurlGuide = computed(() => {
  const base = apiBaseOrigin.value
  return `# 0. 自检 API Key 有效性、角色与标签隔离范围
curl -s "${base}/api/auth/me" \\
  -H "X-API-Key: tghub_YOUR_API_KEY"

# 1. 查询号池列表（受 API Key 角色与标签范围隔离约束）
curl -s "${base}/api/accounts" \\
  -H "X-API-Key: tghub_YOUR_API_KEY"

# 2. 外部表单 / n8n 写入潜在客户至 CRM 线索池（支持筛选大会员/有用户名客户）
curl -s -X POST "${base}/api/direct/leads/import" \\
  -H "Content-Type: application/json" \\
  -H "X-API-Key: tghub_YOUR_API_KEY" \\
  -d '{"text":"@alice_vip\\n@bob_trader","tag":"官网表单","note":"来自广告落地页"}'

curl -s "${base}/api/direct/leads?premium_only=true&require_username=true&limit=200" \\
  -H "X-API-Key: tghub_YOUR_API_KEY"

# 3. 触发 AI 企业知识库在线检索与拟稿
curl -s -X POST "${base}/api/kb/test" \\
  -H "Content-Type: application/json" \\
  -H "X-API-Key: tghub_YOUR_API_KEY" \\
  -d '{"query":"你们套餐怎么收费，支持USDT吗？","with_ai":true}'

# 4. 查询跨账号群组资产库（自动受标签隔离约束）
curl -s "${base}/api/groups/directory" \\
  -H "X-API-Key: tghub_YOUR_API_KEY"

# 5. 紧急维护窗口批量暂停 / 恢复定时计划、自动回复规则或 AI 知识库（均支持传 ids 精确指定）
curl -s -X POST "${base}/api/schedules/batch-toggle" \\
  -H "Content-Type: application/json" \\
  -H "X-API-Key: tghub_YOUR_API_KEY" \\
  -d '{"enabled":false}'

curl -s -X POST "${base}/api/auto-reply/rules/batch-toggle" \\
  -H "Content-Type: application/json" \\
  -H "X-API-Key: tghub_YOUR_API_KEY" \\
  -d '{"enabled":false}'

curl -s -X POST "${base}/api/kb/batch-toggle" \\
  -H "Content-Type: application/json" \\
  -H "X-API-Key: tghub_YOUR_API_KEY" \\
  -d '{"enabled":false}'

# 6. 按操作人筛选系统审计日志（支持 CSV 导出 /api/logs/export-csv）
curl -s "${base}/api/logs?limit=200&operator=alice" \\
  -H "X-API-Key: tghub_YOUR_API_KEY"

# 7. 客服排班一键交接 / 释放 / 批量结单（支持标签范围隔离）
curl -s -X POST "${base}/api/inbox/handover" \\
  -H "Content-Type: application/json" \\
  -H "X-API-Key: tghub_YOUR_API_KEY" \\
  -d '{"from_assignee":"alice","mode":"transfer","to_assignee":"bob","include_resolved":false}'

# 8. Prometheus / Grafana / Uptime Kuma 监控指标抓取
curl -s "${base}/api/system/metrics?format=prometheus" \\
  -H "X-API-Key: tghub_YOUR_API_KEY"

# 9. 出站 JSON Webhook 失败事件按序批量补发与流水清空（仅 admin 密钥）
curl -s -X POST "${base}/api/notifications/event-webhook-logs/replay-failed" \\
  -H "Content-Type: application/json" \\
  -H "X-API-Key: tghub_YOUR_API_KEY" \\
  -d '{}'

curl -s -X DELETE "${base}/api/notifications/event-webhook-logs" \\
  -H "X-API-Key: tghub_YOUR_API_KEY"

# 10. 批量静音归档 / 代理真实出口 IP 撞 IP 排查 / 聚合收件箱批量处理
curl -s -X POST "${base}/api/accounts/batch-mute-archive" \\
  -H "Content-Type: application/json" \\
  -H "X-API-Key: tghub_YOUR_API_KEY" \\
  -d '{"account_ids":["ACC_ID_1","ACC_ID_2"],"concurrency":2}'

curl -s -X POST "${base}/api/proxies/probe-exit-ips" \\
  -H "Content-Type: application/json" \\
  -H "X-API-Key: tghub_YOUR_API_KEY" \\
  -d '{}'

curl -s -X POST "${base}/api/inbox/batch-action" \\
  -H "Content-Type: application/json" \\
  -H "X-API-Key: tghub_YOUR_API_KEY" \\
  -d '{"action":"claim","items":[{"account_id":"ACC_ID_1","dialog_id":123456}]}'

# 11. 拉取自托管 OpenAPI 3.0.3 规范或订阅 SSE 实时事件流
curl -s "${base}/api/openapi.json" \\
  -H "X-API-Key: tghub_YOUR_API_KEY" -o tg-hub-openapi.json

curl -N "${base}/api/events" \\
  -H "Authorization: Bearer tghub_YOUR_API_KEY"`
})

const webhookVerifyGuide = `# 支持的全部 16 类出站 JSON 业务事件：
# 账号与 CRM：inbound_dm | lead_created | lead_status_changed | task_finished | account_error | follow_up_due
# Bot 矩阵：bot_message | bot_callback | bot_join_request | bot_inline_query | bot_antispam |
#           bot_force_sub_verified | bot_captcha_verified | bot_health_alert | bot_payment | bot_business_connection

# Node.js (Express / n8n Code Node) 校验 X-TGHub-Signature-256
const crypto = require('crypto');

function verifyTgHubSignature(rawBodyBuffer, signatureHeader, secret) {
  const expected = 'sha256=' + crypto
    .createHmac('sha256', secret)
    .update(rawBodyBuffer)
    .digest('hex');
  const a = Buffer.from(expected);
  const b = Buffer.from(signatureHeader || '');
  return a.length === b.length && crypto.timingSafeEqual(a, b);
}

# Python (FastAPI / Flask) 校验 X-TGHub-Signature-256
import hmac, hashlib

def verify_tghub_signature(raw_body: bytes, signature_header: str, secret: str) -> bool:
    expected = "sha256=" + hmac.new(secret.encode(), raw_body, hashlib.sha256).hexdigest()
    return hmac.compare_digest(expected, signature_header or "")`

function parseTagsCsv(raw: string): string[] {
  return Array.from(
    new Set(
      raw
        .split(/[,，;；\n]+/)
        .map((s) => s.trim().replace(/^#+/, '').trim())
        .filter(Boolean),
    ),
  )
}

/** 校验非管理员隔离标签输入：填写了非空内容但解析后为空（如 "#"、",,,"）时强制 fail-closed，防止静默降级为全局无限制权限。 */
function parseScopedTagsStrict(raw: string): { ok: true; tags: string[] } | { ok: false; error: string } {
  const tags = parseTagsCsv(raw)
  if (raw.trim().length > 0 && tags.length === 0) {
    return {
      ok: false,
      error: '账号隔离标签格式无效（不可仅填写 # 或分隔符）；如需不限分组请清空输入框',
    }
  }
  return { ok: true, tags }
}

function appendTagToInput(current: string, tag: string): string {
  const list = parseTagsCsv(current)
  const idx = list.findIndex((x) => x.toLowerCase() === tag.toLowerCase())
  if (idx >= 0) list.splice(idx, 1)
  else list.push(tag)
  return list.join(', ')
}

async function copyDocSnippet(text: string, label: string) {
  try {
    await navigator.clipboard.writeText(text)
    toast(`已复制${label}到剪贴板`, 'success')
  } catch {
    toast('复制失败，请手动选中复制', 'error')
  }
}

let apiKeysSeq = 0
let isUnmounted = false

async function loadApiKeys() {
  const seq = ++apiKeysSeq
  try {
    const rows = await api.listApiKeys()
    if (isUnmounted || seq !== apiKeysSeq) return
    apiKeys.value = rows
    const liveIds = new Set(rows.map((k) => k.id))
    if (editApiKeyScopeId.value && !liveIds.has(editApiKeyScopeId.value)) {
      editApiKeyScopeId.value = null
      editApiKeyScopeTagsText.value = ''
    }
    if (editApiKeyNameId.value && !liveIds.has(editApiKeyNameId.value)) {
      editApiKeyNameId.value = null
      editApiKeyNameValue.value = ''
    }
    if (revealedKeyId.value && !liveIds.has(revealedKeyId.value)) {
      dismissRevealedKey()
    }
  } catch {
    // ignore
  }
}

watch(
  () => store.panelUsers,
  (list) => {
    const liveIds = new Set(list.map((u) => u.id))
    if (editScopeTargetId.value && !liveIds.has(editScopeTargetId.value)) {
      editScopeTargetId.value = null
      editScopeTagsText.value = ''
    }
    if (editRemarkTargetId.value && !liveIds.has(editRemarkTargetId.value)) {
      editRemarkTargetId.value = null
      editRemarkValue.value = ''
    }
    if (resetPassTargetId.value && !liveIds.has(resetPassTargetId.value)) {
      resetPassTargetId.value = null
      resetPassValue.value = ''
    }
  },
)

defineExpose({ reloadApiKeys: loadApiKeys })

onMounted(() => {
  if (store.role === 'admin') {
    refreshPanelUsers()
    loadApiKeys()
  }
})

onBeforeUnmount(() => {
  isUnmounted = true
  apiKeysSeq += 1
})

async function submitCreateUser() {
  if (creatingUser.value) return
  const uname = newUserForm.value.username.trim()
  if (uname.length < 2) return toast('子账号用户名至少 2 位', 'error')
  if (newUserForm.value.password.trim().length < 6) return toast('子账号密码至少 6 位', 'error')
  let allowed_tags: string[] = []
  if (newUserForm.value.role !== 'admin') {
    const parsed = parseScopedTagsStrict(newUserForm.value.allowedTagsText)
    if (!parsed.ok) return toast(parsed.error, 'error')
    allowed_tags = parsed.tags
  }
  const roleVal = newUserForm.value.role
  creatingUser.value = true
  try {
    await api.createUser({
      username: uname,
      password: newUserForm.value.password.trim(),
      role: roleVal,
      remark: newUserForm.value.remark.trim(),
      allowed_tags,
    })
    if (isUnmounted) return
    toast(`已创建子账号 ${uname}（${roleLabel(roleVal)}）`, 'success')
    newUserForm.value = { username: '', password: '', role: 'operator', remark: '', allowedTagsText: '' }
    await refreshPanelUsers()
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '创建子账号失败', 'error')
  } finally {
    if (!isUnmounted) creatingUser.value = false
  }
}

async function submitEditSubUserScope(u: PanelUser) {
  if (updatingUserId.value) return
  let allowed_tags: string[] = []
  if (u.role !== 'admin') {
    const parsed = parseScopedTagsStrict(editScopeTagsText.value)
    if (!parsed.ok) return toast(parsed.error, 'error')
    allowed_tags = parsed.tags
  }
  updatingUserId.value = u.id
  try {
    await api.updateUser(u.id, { allowed_tags })
    if (isUnmounted) return
    toast(
      allowed_tags.length > 0
        ? `已将 ${u.username} 权限隔离至标签 [${allowed_tags.join(' / ')}]（超出范围的进行中会话将自动释放回未认领池）`
        : `已解除 ${u.username} 的账号分组限制（可访问全部账号）`,
      'success',
    )
    if (editScopeTargetId.value === u.id) {
      editScopeTargetId.value = null
      editScopeTagsText.value = ''
    }
    await refreshPanelUsers()
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '更新账号范围失败', 'error')
  } finally {
    if (!isUnmounted) updatingUserId.value = null
  }
}

function isSelfUser(u: PanelUser): boolean {
  return u.username.trim().toLowerCase() === (store.username || '').trim().toLowerCase()
}

async function toggleSubUserEnabled(u: PanelUser) {
  if (updatingUserId.value) return
  if (isSelfUser(u)) return toast('不可禁用当前登录账号', 'error')
  updatingUserId.value = u.id
  try {
    await api.updateUser(u.id, { enabled: !u.enabled })
    if (isUnmounted) return
    toast(`${u.username} 已${!u.enabled ? '启用' : '禁用并强制下线'}`, 'success')
    await refreshPanelUsers()
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '更新失败', 'error')
  } finally {
    if (!isUnmounted) updatingUserId.value = null
  }
}

async function changeSubUserRole(u: PanelUser, role: UserRole) {
  if (updatingUserId.value || u.role === role) return
  updatingUserId.value = u.id
  try {
    await api.updateUser(u.id, { role })
    if (isUnmounted) return
    if (role === 'admin' && editScopeTargetId.value === u.id) {
      editScopeTargetId.value = null
      editScopeTagsText.value = ''
    }
    toast(`${u.username} 角色已更新为 ${roleLabel(role)}`, 'success')
    await refreshPanelUsers()
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '更新角色失败', 'error')
  } finally {
    if (!isUnmounted) updatingUserId.value = null
  }
}

async function submitResetSubUserPassword(u: PanelUser) {
  if (updatingUserId.value) return
  if (resetPassValue.value.trim().length < 6) {
    return toast('重置密码长度至少 6 位', 'error')
  }
  updatingUserId.value = u.id
  try {
    await api.updateUser(u.id, { password: resetPassValue.value.trim() })
    if (isUnmounted) return
    toast(`已重置 ${u.username} 密码并作废其旧会话`, 'success')
    if (resetPassTargetId.value === u.id) {
      resetPassTargetId.value = null
      resetPassValue.value = ''
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '重置密码失败', 'error')
  } finally {
    if (!isUnmounted) updatingUserId.value = null
  }
}

async function submitEditSubUserRemark(u: PanelUser) {
  if (updatingUserId.value) return
  updatingUserId.value = u.id
  try {
    const trimmed = editRemarkValue.value.trim()
    await api.updateUser(u.id, { remark: trimmed })
    if (isUnmounted) return
    toast(trimmed ? `已更新 ${u.username} 备注为「${trimmed}」` : `已清空 ${u.username} 备注`, 'success')
    if (editRemarkTargetId.value === u.id) {
      editRemarkTargetId.value = null
      editRemarkValue.value = ''
    }
    await refreshPanelUsers()
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '更新备注失败', 'error')
  } finally {
    if (!isUnmounted) updatingUserId.value = null
  }
}

async function removeSubUser(u: PanelUser) {
  if (updatingUserId.value) return
  if (isSelfUser(u)) return toast('不可删除当前登录账号', 'error')
  updatingUserId.value = u.id
  try {
    const ok = await askConfirm({
      title: `删除子账号「${u.username}」`,
      message: '删除后该成员将立即无法登录控制台，其名下未结单的收件箱会话将自动释放回未认领池，此操作不可撤销。确认删除？',
      confirmText: '确认删除',
      danger: true,
    })
    if (!ok || isUnmounted) return
    const res = await api.deleteUser(u.id)
    if (isUnmounted) return
    if (editScopeTargetId.value === u.id) {
      editScopeTargetId.value = null
      editScopeTagsText.value = ''
    }
    if (editRemarkTargetId.value === u.id) {
      editRemarkTargetId.value = null
      editRemarkValue.value = ''
    }
    if (resetPassTargetId.value === u.id) {
      resetPassTargetId.value = null
      resetPassValue.value = ''
    }
    const released = res?.released_dialogs || 0
    const reassigned = res?.reassigned_rules || 0
    const notes: string[] = []
    if (released > 0) notes.push(`自动释放 ${released} 条进行中会话回未认领池`)
    if (reassigned > 0) notes.push(`已将 ${reassigned} 条专属派单自动回复规则切换为均衡轮询`)
    toast(
      notes.length > 0 ? `已删除子账号 ${u.username}（${notes.join('，')}）` : `已删除子账号 ${u.username}`,
      'success',
    )
    if (reassigned > 0) {
      api
        .listAutoReplyRules()
        .then((rules) => {
          store.autoReplyRules = rules
        })
        .catch(() => {})
    }
    await refreshPanelUsers()
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '删除失败', 'error')
  } finally {
    if (!isUnmounted) updatingUserId.value = null
  }
}

async function submitCreateApiKey() {
  if (creatingApiKey.value) return
  if (!newKeyName.value.trim()) return toast('请填写 API Key 备注名称', 'error')
  let allowed_tags: string[] = []
  if (newKeyRole.value !== 'admin') {
    const parsed = parseScopedTagsStrict(newKeyTagsText.value)
    if (!parsed.ok) return toast(parsed.error, 'error')
    allowed_tags = parsed.tags
  }
  creatingApiKey.value = true
  try {
    const res = await api.createApiKey({
      name: newKeyName.value.trim(),
      role: newKeyRole.value,
      allowed_tags,
    })
    if (isUnmounted) return
    revealedPlaintextKey.value = res.plaintext_key
    revealedKeyId.value = res.record.id
    revealedKeyName.value = res.record.name
    revealedKeyActionLabel.value = '新生成的 API Key'
    newKeyName.value = ''
    newKeyTagsText.value = ''
    await loadApiKeys()
    toast(`API Key「${res.record.name}」已生成，请立即复制妥善保存（明文仅展示一次）`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '创建 API Key 失败', 'error')
  } finally {
    if (!isUnmounted) creatingApiKey.value = false
  }
}

async function copyRevealedApiKey() {
  if (!revealedPlaintextKey.value) return
  try {
    await navigator.clipboard.writeText(revealedPlaintextKey.value)
    toast('已复制 API Key 明文到剪贴板', 'success')
  } catch {
    toast('复制失败，请手动全选复制', 'error')
  }
}

async function changeApiKeyRole(k: ApiKeyRecord, role: UserRole) {
  if (busyApiKeyId.value || k.role === role) return
  busyApiKeyId.value = k.id
  try {
    await api.updateApiKey(k.id, { role })
    if (isUnmounted) return
    if (role === 'admin' && editApiKeyScopeId.value === k.id) {
      editApiKeyScopeId.value = null
      editApiKeyScopeTagsText.value = ''
    }
    await loadApiKeys()
    toast(`API Key「${k.name}」角色已平滑切换为 ${roleLabel(role)}（原密钥继续有效）`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '更新 API Key 角色失败', 'error')
  } finally {
    if (!isUnmounted) busyApiKeyId.value = null
  }
}

async function submitEditApiKeyScope(k: ApiKeyRecord) {
  if (busyApiKeyId.value) return
  let allowed_tags: string[] = []
  if (k.role !== 'admin') {
    const parsed = parseScopedTagsStrict(editApiKeyScopeTagsText.value)
    if (!parsed.ok) return toast(parsed.error, 'error')
    allowed_tags = parsed.tags
  }
  busyApiKeyId.value = k.id
  try {
    await api.updateApiKey(k.id, { allowed_tags })
    if (isUnmounted) return
    toast(
      allowed_tags.length > 0
        ? `已将 API Key「${k.name}」隔离至标签 [${allowed_tags.join(' / ')}]（原密钥零中断生效）`
        : `已解除 API Key「${k.name}」的账号分组限制（可访问全部账号）`,
      'success',
    )
    if (editApiKeyScopeId.value === k.id) {
      editApiKeyScopeId.value = null
      editApiKeyScopeTagsText.value = ''
    }
    await loadApiKeys()
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '更新 API Key 标签范围失败', 'error')
  } finally {
    if (!isUnmounted) busyApiKeyId.value = null
  }
}

async function submitRenameApiKey(k: ApiKeyRecord) {
  if (busyApiKeyId.value) return
  const trimmed = editApiKeyNameValue.value.trim()
  if (!trimmed) return toast('API Key 名称不能为空', 'error')
  busyApiKeyId.value = k.id
  try {
    await api.updateApiKey(k.id, { name: trimmed })
    if (isUnmounted) return
    if (revealedKeyId.value === k.id) revealedKeyName.value = trimmed
    toast(`已将 API Key 改名为「${trimmed}」`, 'success')
    if (editApiKeyNameId.value === k.id) {
      editApiKeyNameId.value = null
      editApiKeyNameValue.value = ''
    }
    await loadApiKeys()
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '修改 API Key 名称失败', 'error')
  } finally {
    if (!isUnmounted) busyApiKeyId.value = null
  }
}

function dismissRevealedKey() {
  revealedPlaintextKey.value = ''
  revealedKeyId.value = ''
  revealedKeyName.value = ''
}

async function rotateApiKeySecret(k: ApiKeyRecord) {
  if (busyApiKeyId.value) return
  busyApiKeyId.value = k.id
  try {
    const ok = await askConfirm({
      title: `轮换 API Key「${k.name}」密钥`,
      message:
        '轮换后将保留原名称、角色与标签范围，但旧密钥明文会立即失效，正在调用的 n8n / 脚本需同步替换为新密钥。确认立即轮换？',
      confirmText: '确认轮换',
      danger: true,
    })
    if (!ok || isUnmounted) return
    const res = await api.rotateApiKey(k.id)
    if (isUnmounted) return
    revealedPlaintextKey.value = res.plaintext_key
    revealedKeyId.value = res.record.id
    revealedKeyName.value = res.record.name
    revealedKeyActionLabel.value = '已轮换的 API Key 新密钥'
    await loadApiKeys()
    toast(`API Key「${res.record.name}」已轮换，请立即复制新密钥（旧密钥已作废）`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '轮换 API Key 失败', 'error')
  } finally {
    if (!isUnmounted) busyApiKeyId.value = null
  }
}

async function toggleApiKeyStatus(k: ApiKeyRecord) {
  if (busyApiKeyId.value) return
  busyApiKeyId.value = k.id
  try {
    await api.toggleApiKey(k.id, !k.enabled)
    if (isUnmounted) return
    await loadApiKeys()
    toast(`API Key「${k.name}」已${!k.enabled ? '启用' : '停用'}`, 'info')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '操作失败', 'error')
  } finally {
    if (!isUnmounted) busyApiKeyId.value = null
  }
}

async function removeApiKey(k: ApiKeyRecord) {
  if (busyApiKeyId.value) return
  busyApiKeyId.value = k.id
  try {
    const ok = await askConfirm({
      title: `撤销并删除 API Key「${k.name}」`,
      message: '删除后使用该 Key 调用 API 的外部脚本或系统（如 n8n / Zapier / CRM）将立即鉴权失败。确认删除？',
      confirmText: '确认撤销',
      danger: true,
    })
    if (!ok || isUnmounted) return
    await api.deleteApiKey(k.id)
    if (isUnmounted) return
    if (revealedKeyId.value === k.id) {
      dismissRevealedKey()
    }
    if (editApiKeyScopeId.value === k.id) {
      editApiKeyScopeId.value = null
      editApiKeyScopeTagsText.value = ''
    }
    if (editApiKeyNameId.value === k.id) {
      editApiKeyNameId.value = null
      editApiKeyNameValue.value = ''
    }
    await loadApiKeys()
    toast('API Key 已撤销删除', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '删除失败', 'error')
  } finally {
    if (!isUnmounted) busyApiKeyId.value = null
  }
}
</script>

<template>
  <div class="space-y-2">
    <!-- 团队多角色子账号管理（RBAC） -->
    <div class="card space-y-3.5 p-5">
      <div class="flex items-start justify-between gap-2">
        <div class="flex items-start gap-2.5">
          <div class="flex h-8 w-8 shrink-0 items-center justify-center rounded-[6px] bg-[var(--ink-field)] text-[var(--ink-field-text)]">
            <Users class="h-4 w-4" />
          </div>
          <div>
            <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">团队多角色子账号（RBAC）</h3>
            <p class="mt-0.5 text-xs text-[var(--muted)]">
              支持 <span class="font-medium text-[var(--ink-secondary)]">运营员</span>（日常群发/采集/养号，禁导出协议号与改系统库）与
              <span class="font-medium text-[var(--ink-secondary)]">仅客服回复</span>（仅聚合收件箱、聊天回复与自动回复）。
            </p>
          </div>
        </div>
        <span class="badge badge-blue shrink-0 tabular-nums">{{ store.panelUsers.length }} 位成员</span>
      </div>

      <form class="surface-muted grid grid-cols-1 gap-2.5 p-3 sm:grid-cols-2" @submit.prevent="submitCreateUser">
        <input
          v-model="newUserForm.username"
          class="input !bg-[var(--surface)] text-xs"
          placeholder="用户名（字母/数字/_/-）"
        />
        <input
          v-model="newUserForm.password"
          type="password"
          class="input !bg-[var(--surface)] text-xs"
          placeholder="初始密码（至少 6 位）"
        />
        <AppSelect
          v-model="newUserForm.role"
          :options="[
            { value: 'operator', label: '运营员 · 禁导出设置' },
            { value: 'support', label: '仅客服 · 收件箱回复' },
            { value: 'admin', label: '超级管理员 · 全权限' },
          ]"
          surface="card"
        />
        <input
          v-model="newUserForm.remark"
          class="input !bg-[var(--surface)] text-xs"
          placeholder="备注（如：白班客服）"
        />
        <div v-if="newUserForm.role !== 'admin'" class="sm:col-span-2 space-y-1.5">
          <input
            v-model="newUserForm.allowedTagsText"
            class="input !bg-[var(--surface)] text-xs"
            placeholder="限定账号标签（逗号分隔，留空=全部，如：欧美线, VIP）"
          />
          <div v-if="allKnownAccountTags.length > 0" class="flex flex-wrap items-center gap-1">
            <span class="text-[10.5px] text-[var(--muted)]">快捷点选标签：</span>
            <button
              v-for="tg in allKnownAccountTags"
              :key="tg"
              type="button"
              class="rounded-full border px-2 py-0.5 text-[10.5px] transition"
              :class="
                parseTagsCsv(newUserForm.allowedTagsText).some((x) => x.toLowerCase() === tg.toLowerCase())
                  ? 'border-[var(--accent)] bg-[var(--accent-soft)] font-semibold text-[var(--accent)]'
                  : 'border-[var(--line-subtle)] bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--ink)]'
              "
              @click="newUserForm.allowedTagsText = appendTagToInput(newUserForm.allowedTagsText, tg)"
            >
              #{{ tg }}
            </button>
          </div>
        </div>
        <div class="sm:col-span-2 flex justify-end">
          <button type="submit" class="btn btn-primary btn-xs" :disabled="creatingUser">
            <UserPlus class="h-3.5 w-3.5" />
            {{ creatingUser ? '创建中…' : '新增子账号' }}
          </button>
        </div>
      </form>

      <div
        v-if="store.panelUsers.length === 0"
        class="rounded-[6px] bg-[var(--surface-alt)] px-3.5 py-4 text-center text-xs text-[var(--muted)]"
      >
        暂未创建子账号，当前仅主管理员 <code class="mono">{{ store.username }}</code> 可登录。
      </div>
      <div v-else class="space-y-2">
        <div
          v-for="u in store.panelUsers"
          :key="u.id"
          class="rounded-[6px] bg-[var(--surface-alt)] px-3 py-2.5 text-xs"
        >
          <div class="flex flex-wrap items-center justify-between gap-2">
            <div class="min-w-0">
              <div class="flex items-center gap-1.5">
                <span class="mono font-semibold text-[var(--ink)]">{{ u.username }}</span>
                <span v-if="isSelfUser(u)" class="badge badge-blue">当前登录</span>
                <span class="badge" :class="u.enabled ? 'badge-green' : 'badge-red'">
                  {{ u.enabled ? '启用' : '已禁用' }}
                </span>
                <span v-if="u.remark" class="truncate text-[11px] text-[var(--muted)]">
                  · {{ u.remark }}
                </span>
              </div>
              <div v-if="u.role !== 'admin'" class="mt-1 flex flex-wrap items-center gap-1">
                <span
                  v-if="!u.allowed_tags || u.allowed_tags.length === 0"
                  class="rounded bg-[var(--surface)] px-1.5 py-0.5 text-[10px] text-[var(--muted)]"
                >
                  账号范围：全部分组
                </span>
                <span
                  v-for="tg in u.allowed_tags || []"
                  :key="tg"
                  class="rounded bg-[var(--accent-soft)] px-1.5 py-0.5 text-[10px] font-medium text-[var(--accent)]"
                >
                  限 #{{ tg }}
                </span>
                <span
                  v-if="u.allowed_tags && u.allowed_tags.length > 0"
                  class="rounded px-1.5 py-0.5 text-[10px] font-semibold tabular-nums"
                  :class="
                    countScopedVisibleAccounts(u.allowed_tags) === 0
                      ? 'bg-amber-500/15 text-amber-700 dark:text-amber-300'
                      : 'bg-emerald-500/12 text-emerald-700 dark:text-emerald-300'
                  "
                  :title="
                    countScopedVisibleAccounts(u.allowed_tags) === 0
                      ? '当前账号库中无匹配该隔离标签的账号，请核对标签拼写或给账号打标'
                      : `当前可操作 ${countScopedVisibleAccounts(u.allowed_tags)} 个匹配标签的账号`
                  "
                >
                  {{
                    countScopedVisibleAccounts(u.allowed_tags) === 0
                      ? '⚠ 0 号匹配'
                      : `可见 ${countScopedVisibleAccounts(u.allowed_tags)} 号`
                  }}
                </span>
              </div>
            </div>
            <div class="flex flex-wrap items-center gap-1.5">
              <AppSelect
                :model-value="u.role"
                :options="[
                  { value: 'operator', label: '运营员' },
                  { value: 'support', label: '仅客服回复' },
                  { value: 'admin', label: '超级管理员' },
                ]"
                size="xs"
                fit
                align="right"
                :disabled="updatingUserId === u.id || isSelfUser(u)"
                :title="isSelfUser(u) ? '为防自我锁死，不可降级当前登录账号角色' : '切换成员角色'"
                @update:model-value="changeSubUserRole(u, $event)"
              />
              <button
                v-if="u.role !== 'admin'"
                type="button"
                class="btn btn-xs"
                :disabled="Boolean(updatingUserId)"
                @click="
                  () => {
                    if (editScopeTargetId === u.id) {
                      editScopeTargetId = null
                    } else {
                      editScopeTargetId = u.id
                      editScopeTagsText = (u.allowed_tags || []).join(', ')
                      editRemarkTargetId = null
                      resetPassTargetId = null
                      resetPassValue = ''
                    }
                  }
                "
              >
                分组范围
              </button>
              <button
                type="button"
                class="btn btn-xs"
                :disabled="Boolean(updatingUserId) || isSelfUser(u)"
                :title="isSelfUser(u) ? '为防自我锁死，不可禁用当前登录账号' : ''"
                @click="toggleSubUserEnabled(u)"
              >
                {{ u.enabled ? '禁用' : '启用' }}
              </button>
              <button
                type="button"
                class="btn btn-xs"
                :disabled="Boolean(updatingUserId)"
                @click="
                  () => {
                    if (editRemarkTargetId === u.id) {
                      editRemarkTargetId = null
                    } else {
                      editRemarkTargetId = u.id
                      editRemarkValue = u.remark || ''
                      editScopeTargetId = null
                      resetPassTargetId = null
                      resetPassValue = ''
                    }
                  }
                "
              >
                改备注
              </button>
              <button
                type="button"
                class="btn btn-xs"
                :disabled="Boolean(updatingUserId) || isSelfUser(u)"
                :title="isSelfUser(u) ? '修改当前登录管理员自身密码请使用上方「修改我的登录密码」卡片，避免当前会话失效' : '重置该子账号登录密码'"
                @click="
                  () => {
                    if (isSelfUser(u)) return
                    if (resetPassTargetId === u.id) {
                      resetPassTargetId = null
                    } else {
                      resetPassTargetId = u.id
                      editScopeTargetId = null
                      editRemarkTargetId = null
                    }
                    resetPassValue = ''
                  }
                "
              >
                改密
              </button>
              <button
                type="button"
                class="btn btn-danger btn-xs"
                :disabled="isSelfUser(u) || Boolean(updatingUserId)"
                :title="isSelfUser(u) ? '不可删除当前登录账号' : '删除子账号'"
                @click="removeSubUser(u)"
              >
                <Trash2 class="h-3 w-3" />
              </button>
            </div>
          </div>
          <div v-if="editScopeTargetId === u.id" class="mt-2 space-y-1.5 rounded-[7px] border border-[var(--line-subtle)] bg-[var(--surface)] p-2">
            <div class="flex items-center gap-1.5">
              <input
                v-model="editScopeTagsText"
                class="input !h-7 flex-1 !bg-[var(--field-bg)] text-xs"
                placeholder="逗号分隔允许访问的标签（留空 = 不限制全量可见）"
                @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); submitEditSubUserScope(u) } }"
                @keydown.escape.stop="(e) => { if (!e.isComposing && updatingUserId !== u.id) editScopeTargetId = null }"
              />
              <button
                type="button"
                class="btn btn-primary btn-xs shrink-0"
                :disabled="updatingUserId === u.id"
                @click="submitEditSubUserScope(u)"
              >
                保存范围
              </button>
            </div>
            <div v-if="allKnownAccountTags.length > 0" class="flex flex-wrap gap-1">
              <button
                v-for="tg in allKnownAccountTags"
                :key="tg"
                type="button"
                class="rounded-full border px-2 py-0.5 text-[10px] transition"
                :class="
                  parseTagsCsv(editScopeTagsText).some((x) => x.toLowerCase() === tg.toLowerCase())
                    ? 'border-[var(--accent)] bg-[var(--accent-soft)] font-semibold text-[var(--accent)]'
                    : 'border-[var(--line-subtle)] text-[var(--muted)] hover:text-[var(--ink)]'
                "
                @click="editScopeTagsText = appendTagToInput(editScopeTagsText, tg)"
              >
                #{{ tg }}
              </button>
            </div>
          </div>
          <div v-if="editRemarkTargetId === u.id" class="mt-2 flex items-center gap-1.5">
            <input
              v-model="editRemarkValue"
              maxlength="100"
              class="input !h-7 !bg-[var(--surface)] text-xs"
              placeholder="输入成员备注（如：夜班客服 / 欧洲推广组，留空清空）"
              @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); submitEditSubUserRemark(u) } }"
              @keydown.escape.stop="(e) => { if (!e.isComposing && updatingUserId !== u.id) editRemarkTargetId = null }"
            />
            <button
              type="button"
              class="btn btn-primary btn-xs shrink-0"
              :disabled="updatingUserId === u.id"
              @click="submitEditSubUserRemark(u)"
            >
              保存备注
            </button>
          </div>
          <form v-if="resetPassTargetId === u.id" class="mt-2 flex items-center gap-1.5" @submit.prevent="submitResetSubUserPassword(u)">
            <input
              v-model="resetPassValue"
              type="password"
              autocomplete="new-password"
              class="input !h-7 !bg-[var(--surface)] text-xs"
              placeholder="输入新密码（至少 6 位）"
              @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); submitResetSubUserPassword(u) } }"
              @keydown.escape.stop="(e) => { if (!e.isComposing && updatingUserId !== u.id) { resetPassTargetId = null; resetPassValue = '' } }"
            />
            <button
              type="submit"
              class="btn btn-primary btn-xs shrink-0"
              :disabled="updatingUserId === u.id"
            >
              保存
            </button>
          </form>
        </div>
      </div>
    </div>

    <!-- 开放 API Key（Personal Access Token）管理 -->
    <div class="card space-y-3.5 p-5">
      <div class="flex flex-wrap items-start justify-between gap-2">
        <div class="flex min-w-0 flex-1 items-start gap-2.5">
          <div class="flex h-8 w-8 shrink-0 items-center justify-center rounded-[6px] bg-[var(--ink-field)] text-[var(--ink-field-text)]">
            <KeyRound class="h-4 w-4" />
          </div>
          <div class="min-w-0">
            <h3 class="whitespace-nowrap text-[14.5px] font-semibold text-[var(--ink)]">开放 API Key</h3>
            <p class="mt-0.5 text-xs text-[var(--muted)]">
              支持外部脚本 / n8n / ERP 通过 <code>X-API-Key</code> 或 <code>Authorization: Bearer tghub_...</code> 直接调用本系统全部 REST API，受角色与标签隔离约束。
            </p>
          </div>
        </div>
        <div class="flex shrink-0 items-center gap-1.5">
          <button
            type="button"
            class="btn btn-xs"
            @click="
              () => {
                apiDocsTab = 'curl'
                showApiDocsModal = true
              }
            "
          >
            <Code2 class="h-3 w-3 text-[var(--accent)]" />
            接入文档
          </button>
          <span class="badge badge-blue tabular-nums">{{ apiKeys.length }} 个密钥</span>
        </div>
      </div>

      <div
        v-if="revealedPlaintextKey"
        class="space-y-2 rounded-[8px] border border-emerald-400/60 bg-emerald-50/80 p-3 text-xs text-emerald-900 dark:border-emerald-500/40 dark:bg-emerald-500/15 dark:text-emerald-100"
      >
        <div class="flex items-center justify-between gap-2 font-semibold">
          <span>{{ revealedKeyActionLabel }}「{{ revealedKeyName }}」（明文仅展示此一次，请立即保存）：</span>
          <button type="button" class="text-[11px] underline" @click="dismissRevealedKey">关闭提示</button>
        </div>
        <div class="flex items-center gap-2">
          <code class="mono flex-1 break-all rounded bg-white/80 px-2 py-1 text-[11.5px] text-slate-900 dark:bg-black/30 dark:text-emerald-100">
            {{ revealedPlaintextKey }}
          </code>
          <button type="button" class="btn btn-primary btn-xs shrink-0" @click="copyRevealedApiKey">
            <Copy class="h-3 w-3" />
            复制
          </button>
        </div>
      </div>

      <form class="surface-muted grid grid-cols-1 gap-2.5 p-3 sm:grid-cols-2" @submit.prevent="submitCreateApiKey">
        <input
          v-model="newKeyName"
          class="input !bg-[var(--surface)] text-xs"
          placeholder="密钥名称（如：n8n 同步）"
        />
        <AppSelect
          v-model="newKeyRole"
          :options="[
            { value: 'operator', label: '运营员权限' },
            { value: 'support', label: '仅客服权限' },
            { value: 'admin', label: '超级管理员' },
          ]"
          surface="card"
        />
        <div v-if="newKeyRole !== 'admin'" class="space-y-1.5 sm:col-span-2">
          <input
            v-model="newKeyTagsText"
            class="input !bg-[var(--surface)] text-xs"
            placeholder="限定可访问账号标签（逗号分隔，留空=全部账号）"
          />
          <div v-if="allKnownAccountTags.length > 0" class="flex flex-wrap items-center gap-1">
            <span class="text-[10.5px] text-[var(--muted)]">快捷点选标签：</span>
            <button
              v-for="tg in allKnownAccountTags"
              :key="tg"
              type="button"
              class="rounded-full border px-2 py-0.5 text-[10.5px] transition"
              :class="
                parseTagsCsv(newKeyTagsText).some((x) => x.toLowerCase() === tg.toLowerCase())
                  ? 'border-[var(--accent)] bg-[var(--accent-soft)] font-semibold text-[var(--accent)]'
                  : 'border-[var(--line-subtle)] bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--ink)]'
              "
              @click="newKeyTagsText = appendTagToInput(newKeyTagsText, tg)"
            >
              #{{ tg }}
            </button>
          </div>
        </div>
        <div class="flex justify-end sm:col-span-2">
          <button type="submit" class="btn btn-primary btn-xs" :disabled="creatingApiKey">
            <Plus class="h-3.5 w-3.5" />
            {{ creatingApiKey ? '生成中…' : '签发新 API Key' }}
          </button>
        </div>
      </form>

      <div
        v-if="staleEnabledApiKeys.length > 0"
        class="flex flex-wrap items-center justify-between gap-2 rounded-[8px] border border-amber-500/35 bg-amber-500/10 px-3 py-2 text-xs text-amber-900 dark:text-amber-200"
      >
        <span>
          安全巡检：发现 <strong class="tabular-nums">{{ staleEnabledApiKeys.length }}</strong> 个启用中的 API Key 长期未调用（超 30 天闲置或签发超 14 天未使用），建议停用收敛权限暴露面。
        </span>
        <button
          type="button"
          class="btn btn-xs"
          :disabled="disablingStaleKeys || Boolean(busyApiKeyId)"
          @click="disableAllStaleApiKeys"
        >
          {{ disablingStaleKeys ? '停用中…' : `一键停用闲置密钥 (${staleEnabledApiKeys.length})` }}
        </button>
      </div>

      <div
        v-if="apiKeys.length === 0"
        class="rounded-[6px] bg-[var(--surface-alt)] px-3.5 py-4 text-center text-xs text-[var(--muted)]"
      >
        暂无已签发的开放 API Key。服务端仅保存 SHA-256 哈希，安全防泄露。
      </div>
      <div v-else class="space-y-2">
        <div
          v-for="k in apiKeys"
          :key="k.id"
          class="rounded-[6px] bg-[var(--surface-alt)] px-3 py-2.5 text-xs"
          :class="!k.enabled ? 'opacity-60' : ''"
        >
          <div class="flex flex-wrap items-center justify-between gap-2">
            <div class="min-w-0">
              <div class="flex flex-wrap items-center gap-1.5">
                <span class="font-semibold text-[var(--ink)]">{{ k.name }}</span>
                <code class="mono rounded bg-[var(--surface)] px-1.5 py-0.5 text-[10.5px] text-[var(--muted)]">
                  {{ k.key_prefix }}…
                </code>
                <span class="badge" :class="k.enabled ? 'badge-green' : 'badge-red'">
                  {{ k.enabled ? '启用' : '停用' }}
                </span>
                <span
                  v-if="apiKeyStaleLabel(k)"
                  class="badge badge-amber"
                  title="长期未调用的开放密钥存在凭证遗忘与泄漏风险，建议定期轮换或停用"
                >
                  {{ apiKeyStaleLabel(k) }}
                </span>
              </div>
              <div class="mt-1 flex flex-wrap items-center gap-2 text-[10.5px] text-[var(--muted)]">
                <span>创建：{{ k.created_at }}</span>
                <span>最近调用：{{ k.last_used_at || '尚未使用' }}</span>
              </div>
              <div v-if="k.role !== 'admin'" class="mt-1 flex flex-wrap items-center gap-1">
                <span
                  v-if="!k.allowed_tags || k.allowed_tags.length === 0"
                  class="rounded bg-[var(--surface)] px-1.5 py-0.5 text-[10px] text-[var(--muted)]"
                >
                  账号范围：全部分组
                </span>
                <span
                  v-for="tg in k.allowed_tags || []"
                  :key="tg"
                  class="rounded bg-[var(--accent-soft)] px-1.5 py-0.5 text-[10px] font-medium text-[var(--accent)]"
                >
                  限 #{{ tg }}
                </span>
                <span
                  v-if="k.allowed_tags && k.allowed_tags.length > 0"
                  class="rounded px-1.5 py-0.5 text-[10px] font-semibold tabular-nums"
                  :class="
                    countScopedVisibleAccounts(k.allowed_tags) === 0
                      ? 'bg-amber-500/15 text-amber-700 dark:text-amber-300'
                      : 'bg-emerald-500/12 text-emerald-700 dark:text-emerald-300'
                  "
                  :title="
                    countScopedVisibleAccounts(k.allowed_tags) === 0
                      ? '当前账号库中无匹配该隔离标签的账号，请核对标签拼写'
                      : `当前密钥可访问 ${countScopedVisibleAccounts(k.allowed_tags)} 个匹配标签的账号`
                  "
                >
                  {{
                    countScopedVisibleAccounts(k.allowed_tags) === 0
                      ? '⚠ 0 号匹配'
                      : `可见 ${countScopedVisibleAccounts(k.allowed_tags)} 号`
                  }}
                </span>
              </div>
            </div>
            <div class="flex flex-wrap shrink-0 items-center gap-1.5">
              <AppSelect
                :model-value="k.role"
                :options="[
                  { value: 'operator', label: '运营员' },
                  { value: 'support', label: '仅客服回复' },
                  { value: 'admin', label: '超级管理员' },
                ]"
                size="xs"
                fit
                align="right"
                :disabled="Boolean(busyApiKeyId)"
                title="在线切换密钥角色（不改变密钥明文）"
                @update:model-value="changeApiKeyRole(k, $event)"
              />
              <button
                v-if="k.role !== 'admin'"
                type="button"
                class="btn btn-xs"
                :disabled="Boolean(busyApiKeyId)"
                @click="
                  () => {
                    if (editApiKeyScopeId === k.id) {
                      editApiKeyScopeId = null
                    } else {
                      editApiKeyScopeId = k.id
                      editApiKeyScopeTagsText = (k.allowed_tags || []).join(', ')
                      editApiKeyNameId = null
                    }
                  }
                "
              >
                分组范围
              </button>
              <button
                type="button"
                class="btn btn-xs"
                :disabled="Boolean(busyApiKeyId)"
                @click="
                  () => {
                    if (editApiKeyNameId === k.id) {
                      editApiKeyNameId = null
                    } else {
                      editApiKeyNameId = k.id
                      editApiKeyNameValue = k.name || ''
                      editApiKeyScopeId = null
                    }
                  }
                "
              >
                改名
              </button>
              <button
                type="button"
                class="btn btn-xs"
                :disabled="Boolean(busyApiKeyId)"
                title="保留原权限配置，立即轮换新密钥并作废旧密钥"
                @click="rotateApiKeySecret(k)"
              >
                <RefreshCw class="h-3 w-3" />
                轮换
              </button>
              <button
                type="button"
                class="btn btn-xs"
                :disabled="Boolean(busyApiKeyId)"
                @click="toggleApiKeyStatus(k)"
              >
                <Power class="h-3 w-3" />
                {{ k.enabled ? '停用' : '启用' }}
              </button>
              <button
                type="button"
                class="btn btn-danger btn-xs"
                :disabled="Boolean(busyApiKeyId)"
                title="永久吊销并删除此 API Key"
                @click="removeApiKey(k)"
              >
                <Trash2 class="h-3 w-3" />
              </button>
            </div>
          </div>

          <div
            v-if="editApiKeyScopeId === k.id"
            class="mt-2 space-y-1.5 rounded-[7px] border border-[var(--line-subtle)] bg-[var(--surface)] p-2"
          >
            <div class="flex items-center gap-1.5">
              <input
                v-model="editApiKeyScopeTagsText"
                class="input !h-7 flex-1 !bg-[var(--field-bg)] text-xs"
                placeholder="逗号分隔允许访问的标签（留空 = 不限制全量可见）"
                @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); submitEditApiKeyScope(k) } }"
                @keydown.escape.stop="(e) => { if (!e.isComposing && busyApiKeyId !== k.id) editApiKeyScopeId = null }"
              />
              <button
                type="button"
                class="btn btn-primary btn-xs shrink-0"
                :disabled="busyApiKeyId === k.id"
                @click="submitEditApiKeyScope(k)"
              >
                保存范围
              </button>
            </div>
            <div v-if="allKnownAccountTags.length > 0" class="flex flex-wrap gap-1">
              <button
                v-for="tg in allKnownAccountTags"
                :key="tg"
                type="button"
                class="rounded-full border px-2 py-0.5 text-[10px] transition"
                :class="
                  parseTagsCsv(editApiKeyScopeTagsText).some((x) => x.toLowerCase() === tg.toLowerCase())
                    ? 'border-[var(--accent)] bg-[var(--accent-soft)] font-semibold text-[var(--accent)]'
                    : 'border-[var(--line-subtle)] text-[var(--muted)] hover:text-[var(--ink)]'
                "
                @click="editApiKeyScopeTagsText = appendTagToInput(editApiKeyScopeTagsText, tg)"
              >
                #{{ tg }}
              </button>
            </div>
          </div>

          <div v-if="editApiKeyNameId === k.id" class="mt-2 flex items-center gap-1.5">
            <input
              v-model="editApiKeyNameValue"
              maxlength="80"
              class="input !h-7 !bg-[var(--surface)] text-xs"
              placeholder="输入新的 API Key 名称（如：n8n 生产线索同步）"
              @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); submitRenameApiKey(k) } }"
              @keydown.escape.stop="(e) => { if (!e.isComposing && busyApiKeyId !== k.id) editApiKeyNameId = null }"
            />
            <button
              type="button"
              class="btn btn-primary btn-xs shrink-0"
              :disabled="busyApiKeyId === k.id"
              @click="submitRenameApiKey(k)"
            >
              保存名称
            </button>
          </div>
        </div>
      </div>
    </div>

    <!-- 开放 API 与 Webhook HMAC 验签接入文档弹窗 -->
    <div
      v-if="showApiDocsModal"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      @click.self="showApiDocsModal = false"
    >
      <div class="modal-panel max-h-[88dvh] w-full max-w-2xl space-y-4 overflow-y-auto p-6">
        <div class="flex flex-wrap items-center justify-between gap-2">
          <div>
            <h3 class="flex items-center gap-1.5 text-[15.5px] font-semibold text-[var(--ink)]">
              <Code2 class="h-4.5 w-4.5 text-[var(--accent)]" />
              TG-Hub 开放 API 与 Webhook 自动化接入指南
            </h3>
            <p class="mt-0.5 text-xs text-[var(--muted)]">
              支持通过 <code>X-API-Key</code> 或 <code>Authorization: Bearer</code> 从 n8n / Zapier / Python / ERP 自动化调度全站接口。
            </p>
          </div>
          <div class="segmented">
            <button
              type="button"
              class="segmented-btn"
              :class="{ 'segmented-btn-active': apiDocsTab === 'curl' }"
              @click="apiDocsTab = 'curl'"
            >
              REST API (cURL)
            </button>
            <button
              type="button"
              class="segmented-btn"
              :class="{ 'segmented-btn-active': apiDocsTab === 'webhook' }"
              @click="apiDocsTab = 'webhook'"
            >
              Webhook HMAC 验签
            </button>
            <button
              type="button"
              class="segmented-btn"
              :class="{ 'segmented-btn-active': apiDocsTab === 'openapi' }"
              @click="apiDocsTab = 'openapi'"
            >
              OpenAPI 3.0
            </button>
          </div>
        </div>

        <div v-if="apiDocsTab === 'curl'" class="space-y-2.5 text-xs">
          <div class="flex items-center justify-between">
            <span class="font-medium text-[var(--ink-secondary)]">常用自动化 cURL 调用示例（跨源调用已自动放行 CSRF 校验）：</span>
            <button
              type="button"
              class="btn btn-primary btn-xs"
              @click="copyDocSnippet(apiCurlGuide, 'cURL 示例')"
            >
              <Copy class="h-3 w-3" />
              复制全部示例
            </button>
          </div>
          <pre class="mono overflow-x-auto whitespace-pre rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3.5 text-[11.5px] leading-relaxed text-[var(--ink)]">{{ apiCurlGuide }}</pre>
        </div>

        <div v-else-if="apiDocsTab === 'webhook'" class="space-y-2.5 text-xs">
          <div class="flex items-center justify-between">
            <span class="font-medium text-[var(--ink-secondary)]">出站 JSON 事件请求头：<code>X-TGHub-Event</code> 与 <code>X-TGHub-Signature-256</code></span>
            <button
              type="button"
              class="btn btn-primary btn-xs"
              @click="copyDocSnippet(webhookVerifyGuide, 'HMAC 验签代码')"
            >
              <Copy class="h-3 w-3" />
              复制验签代码
            </button>
          </div>
          <pre class="mono overflow-x-auto whitespace-pre rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3.5 text-[11.5px] leading-relaxed text-[var(--ink)]">{{ webhookVerifyGuide }}</pre>
        </div>

        <div v-else class="space-y-3 text-xs">
          <div class="rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3.5 space-y-2.5">
            <div class="flex flex-wrap items-center justify-between gap-2">
              <div>
                <div class="font-semibold text-[var(--ink)]">自托管 OpenAPI 3.0.3 规范文件</div>
                <div class="mt-0.5 text-[11.5px] text-[var(--muted)]">
                  可直接导入 Postman、Apifox、Swagger Editor、Insomnia 或用于自动生成 TypeScript / Python SDK。
                </div>
              </div>
              <div class="flex flex-wrap items-center gap-1.5">
                <button
                  type="button"
                  class="btn btn-xs"
                  @click="copyDocSnippet(`${apiBaseOrigin}/api/openapi.json`, 'OpenAPI 规范地址')"
                >
                  <Copy class="h-3 w-3" />
                  复制地址
                </button>
                <button
                  type="button"
                  class="btn btn-primary btn-xs"
                  :disabled="downloadingOpenApi"
                  @click="downloadOpenApiSpec"
                >
                  <Download class="h-3 w-3" />
                  {{ downloadingOpenApi ? '下载中…' : '下载 openapi.json' }}
                </button>
              </div>
            </div>
            <div class="mono rounded bg-[var(--surface)] px-2.5 py-1.5 text-[11.5px] text-[var(--ink)] border border-[var(--line-subtle)]">
              GET {{ apiBaseOrigin }}/api/openapi.json
            </div>
          </div>
          <pre class="mono overflow-x-auto whitespace-pre rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3.5 text-[11.5px] leading-relaxed text-[var(--ink)]"># 携带长期 API Key 直接拉取最新 OpenAPI 3.0.3 规范文件
curl -fsSL "{{ apiBaseOrigin }}/api/openapi.json" \
  -H "X-API-Key: tghub_YOUR_API_KEY" \
  -o tg-hub-openapi.json</pre>
        </div>

        <div class="flex justify-end pt-1">
          <button type="button" class="btn" @click="showApiDocsModal = false">关闭</button>
        </div>
      </div>
    </div>
  </div>
</template>
