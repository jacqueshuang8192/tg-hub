<script setup lang="ts">
/**
 * 账号导入弹窗组件（支持协议号 .session/.json、tdata ZIP 压缩包与 Telethon StringSession 批量粘贴）。
 *
 * 内置初始标签赋值、独立代理配置与「导入后自动从代理资产池均衡分配健康节点」开关。
 */
import { computed, onBeforeUnmount, ref, watch } from 'vue'
import { Upload } from 'lucide-vue-next'
import { api, type AccountConnection, type AccountRecord } from '../../api/client'
import { store, toast } from '../../stores/app'
import { useEscapeKey } from '../../composables/useEscapeKey'
import AppSelect from '../AppSelect.vue'

const props = defineProps<{
  open: boolean
}>()

const emit = defineEmits<{ (e: 'close'): void }>()
useEscapeKey(
  () => props.open && !importing.value,
  () => emit('close'),
)

const importTab = ref<'files' | 'string'>('files')
const importFiles = ref<File[]>([])
const importDragging = ref(false)
const importRemark = ref('')
const importTagsText = ref('')
const importPasscode = ref('')
const importStringText = ref('')
const importErrors = ref<string[]>([])
const importConn = ref<AccountConnection>({
  mode: 'global',
  proxy_type: 'socks5',
  addr: '',
  port: 1080,
  username: '',
  password: '',
  password_required: false,
})
const importAutoAssignProxy = ref(false)
const importAutoCheckLogin = ref(true)
const importing = ref(false)
let isUnmounted = false
onBeforeUnmount(() => {
  isUnmounted = true
})

/** 自动孵化目标标签（若全局开启自动养号孵化且当前权限允许，置顶提供一键挂标） */
const autoNurtureImportTag = computed(() => {
  const tag = (store.settings?.auto_nurture_tag || '').trim().replace(/^#+/, '').trim()
  if (!tag) return ''
  if (
    store.role !== 'admin' &&
    store.allowedTags.length > 0 &&
    !store.allowedTags.some((t) => t.toLowerCase() === tag.toLowerCase())
  ) {
    return ''
  }
  return tag
})

/** 汇总所有已知账号标签（含受限子账号授权标签）供一键点选，避免手输拼写漂移。 */
const quickImportTags = computed(() => {
  const set = new Set<string>()
  const nurture = autoNurtureImportTag.value
  for (const t of store.allowedTags || []) {
    if (t.trim() && t.trim().toLowerCase() !== nurture.toLowerCase()) set.add(t.trim())
  }
  for (const a of store.accounts) {
    for (const t of a.tags || []) {
      if (t.trim() && t.trim().toLowerCase() !== nurture.toLowerCase()) set.add(t.trim())
    }
  }
  return Array.from(set).sort().slice(0, 12)
})

/** 协议号/ZIP 待导入文件配对实时自检（提示缺少配对的 .session/.json 文件数） */
const importFilesPreview = computed(() => {
  const sessionStems = new Set<string>()
  const jsonStems = new Set<string>()
  let zipCount = 0
  let otherCount = 0
  for (const f of importFiles.value) {
    const lower = f.name.toLowerCase()
    if (lower.endsWith('.session')) sessionStems.add(lower.slice(0, -8))
    else if (lower.endsWith('.json')) jsonStems.add(lower.slice(0, -5))
    else if (lower.endsWith('.zip')) zipCount += 1
    else otherCount += 1
  }
  let paired = 0
  let sessionOnly = 0
  for (const s of sessionStems) {
    if (jsonStems.has(s)) paired += 1
    else sessionOnly += 1
  }
  let orphanJson = 0
  for (const j of jsonStems) {
    if (!sessionStems.has(j)) orphanJson += 1
  }
  return { paired, sessionOnly, orphanJson, zipCount, otherCount }
})

/** StringSession 粘贴框实时去重与格式预检 */
const importStringsPreview = computed(() => {
  const lines = importStringText.value
    .split(/\r?\n/)
    .map((l) => l.trim())
    .filter(Boolean)
  const seen = new Set<string>()
  let unique = 0
  let duplicates = 0
  let suspectShort = 0
  for (const line of lines) {
    if (seen.has(line)) {
      duplicates += 1
      continue
    }
    seen.add(line)
    unique += 1
    if (line.length < 40 || /\s/.test(line)) suspectShort += 1
  }
  return { total: lines.length, unique, duplicates, suspectShort }
})

function dedupImportStrings() {
  const seen = new Set<string>()
  const out: string[] = []
  for (const raw of importStringText.value.split(/\r?\n/)) {
    const line = raw.trim()
    if (!line || seen.has(line)) continue
    seen.add(line)
    out.push(line)
  }
  importStringText.value = out.join('\n')
  toast(`已去重并保留 ${out.length} 条 StringSession`, 'success')
}

function parsedImportTagList(): string[] {
  return importTagsText.value
    .split(/[,，\n;；]+/)
    .map((s) => s.trim().replace(/^#+/, '').replace(/[\u0000-\u001F\u007F]/g, '').trim())
    .filter(Boolean)
}

function isQuickTagActive(tag: string): boolean {
  return parsedImportTagList().some((t) => t.toLowerCase() === tag.toLowerCase())
}

function toggleQuickImportTag(tag: string) {
  const list = parsedImportTagList()
  const idx = list.findIndex((t) => t.toLowerCase() === tag.toLowerCase())
  if (idx >= 0) list.splice(idx, 1)
  else list.push(tag)
  importTagsText.value = list.join(', ')
}

watch(
  () => props.open,
  (val) => {
    importDragging.value = false
    importPasscode.value = ''
    importConn.value = {
      mode: 'global',
      proxy_type: 'socks5',
      addr: '',
      port: 1080,
      username: '',
      password: '',
      password_required: false,
    }
    if (!val) return
    importErrors.value = []
    importFiles.value = []
    importStringText.value = ''
    importRemark.value = ''
    // 标签隔离运营员打开导入弹窗时自动预填首个授权标签，防止导入后账号脱离视野
    importTagsText.value = store.allowedTags.length > 0 ? store.allowedTags[0] : ''
    importTab.value = 'files'
  },
)

function onPickFiles(e: Event) {
  const input = e.target as HTMLInputElement
  if (importing.value) {
    input.value = ''
    return
  }
  if (input.files && input.files.length > 0) {
    importFiles.value = Array.from(input.files)
    importErrors.value = []
  }
  // 清空原生 file input 值，确保再次选择同名文件时依然触发 change 事件
  input.value = ''
}

function onDropFiles(e: DragEvent) {
  importDragging.value = false
  if (importing.value) return
  if (e.dataTransfer?.files?.length) {
    importFiles.value = Array.from(e.dataTransfer.files)
    importErrors.value = []
  }
}

function buildCleanImportConn(): AccountConnection {
  const rawPort = Number(importConn.value.port)
  const safePort = Number.isInteger(rawPort) && rawPort >= 1 && rawPort <= 65535 ? rawPort : 1080
  return {
    ...importConn.value,
    addr: importConn.value.addr.trim(),
    username: importConn.value.username.trim(),
    port: safePort,
  }
}

async function doImport() {
  if (importing.value) return
  const rawTags = importTagsText.value.trim()
  const parsedTags = parsedImportTagList()
  if (rawTags && parsedTags.length === 0) {
    return toast('初始分组标签格式无效（请勿仅包含 #、分隔符或控制字符；不打标签请留空）', 'error')
  }
  if (importConn.value.mode === 'proxy') {
    if (!importConn.value.addr.trim()) {
      return toast('独立代理模式下请填写代理服务器 IP 或域名', 'error')
    }
    const port = Number(importConn.value.port)
    if (!Number.isInteger(port) || port < 1 || port > 65535) {
      return toast('代理端口需为 1–65535 之间的整数', 'error')
    }
  }
  const cleanConn = buildCleanImportConn()
  importing.value = true
  importErrors.value = []
  try {
    let res: {
      added: number
      skipped: number
      errors: string[]
      accounts: AccountRecord[]
      auto_assigned_proxies?: number
    }
    if (importTab.value === 'string') {
      if (!importStringText.value.trim()) {
        toast('请粘贴至少一条 Telethon StringSession', 'error')
        return
      }
      res = await api.importStringSessions({
        sessions_text: importStringText.value,
        remark: importRemark.value.trim(),
        tags: parsedTags,
        connection: cleanConn,
        auto_assign_proxy: importAutoAssignProxy.value,
      })
    } else {
      if (importFiles.value.length === 0) {
        toast('请先选择或拖入 .session / .json / .zip / tdata 文件', 'error')
        return
      }
      const fd = new FormData()
      fd.append('remark', importRemark.value.trim())
      if (parsedTags.length > 0) fd.append('tags', parsedTags.join(','))
      if (importPasscode.value) fd.append('passcode', importPasscode.value)
      fd.append('connection', JSON.stringify(cleanConn))
      if (importAutoAssignProxy.value) fd.append('auto_assign_proxy', '1')
      for (const f of importFiles.value) {
        fd.append('files', f, f.name)
      }
      res = await api.importAccounts(fd)
    }
    if (isUnmounted) return
    const proxyHint =
      res.auto_assigned_proxies && res.auto_assigned_proxies > 0
        ? `，已从代理池自动绑定 ${res.auto_assigned_proxies} 个节点`
        : ''
    const msg = `新增 ${res.added} 个账号，跳过重复 ${res.skipped} 个${proxyHint}${res.errors.length ? `，异常 ${res.errors.length} 个` : ''}`
    toast(msg, res.errors.length > 0 ? 'info' : 'success')
    const addedIds = (res.accounts || []).map((a) => a.id).filter(Boolean)
    if (importAutoCheckLogin.value && addedIds.length > 0) {
      api
        .checkLogin(addedIds, undefined, Math.min(3, addedIds.length))
        .then((task) => {
          if (isUnmounted) return
          toast(`已自动启动新导入 ${addedIds.length} 个账号的登录状态检测`, 'info')
          if (res.errors.length === 0) {
            store.detailTaskId = task.id
          }
        })
        .catch((err: any) => {
          if (!isUnmounted) toast(`导入成功，但自动登录检测未能启动：${err?.message || '请手动触发检测'}`, 'info')
        })
    }
    if (res.errors.length > 0) {
      importErrors.value = res.errors
    } else {
      emit('close')
      importFiles.value = []
      importStringText.value = ''
      importRemark.value = ''
      importTagsText.value = ''
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '导入失败', 'error')
  } finally {
    if (!isUnmounted) importing.value = false
  }
}
</script>

<template>
  <div v-if="open" class="modal-backdrop" role="dialog" aria-modal="true" @click.self="!importing && emit('close')">
    <div class="modal-panel w-full max-w-lg p-6">
      <h3 class="text-[16px] font-semibold text-[var(--ink)]">导入账号（协议号 / tdata / StringSession）</h3>
      <div class="segmented mt-3 w-full">
        <button
          type="button"
          class="segmented-btn flex-1"
          :class="importTab === 'files' ? 'segmented-btn-active' : ''"
          :disabled="importing"
          @click="importTab = 'files'"
        >
          .session + .json / ZIP / tdata
        </button>
        <button
          type="button"
          class="segmented-btn flex-1"
          :class="importTab === 'string' ? 'segmented-btn-active' : ''"
          :disabled="importing"
          @click="importTab = 'string'"
        >
          StringSession 批量粘贴
        </button>
      </div>

      <div class="mt-4 space-y-3.5">
        <template v-if="importTab === 'files'">
          <label
            class="dropzone flex flex-col items-center justify-center px-4 py-6 text-center"
            :class="[
              importDragging && !importing ? 'dropzone-active' : '',
              importing ? 'pointer-events-none opacity-60' : 'cursor-pointer',
            ]"
            @dragover.prevent="!importing && (importDragging = true)"
            @dragleave.prevent="importDragging = false"
            @drop.prevent="onDropFiles"
          >
            <Upload class="h-6 w-6 text-[var(--accent)]" />
            <span class="mt-2 text-[13px] font-medium text-[var(--ink)]">
              点击选择或拖入协议号 / Pyrogram session / tdata ZIP 压缩包
            </span>
            <span class="mt-1 text-xs text-[var(--muted)]">
              自动配对 Telethon/Pyrogram .session + .json，或自动识别 Telegram Desktop tdata ZIP
            </span>
            <span v-if="importFiles.length > 0" class="badge badge-blue mt-3 tabular-nums">
              已选择 {{ importFiles.length }} 个文件
              <template v-if="importFilesPreview.paired > 0"> · 配对 {{ importFilesPreview.paired }} 套</template>
              <template v-if="importFilesPreview.sessionOnly > 0"> · 仅 session {{ importFilesPreview.sessionOnly }}</template>
              <template v-if="importFilesPreview.zipCount > 0"> · ZIP {{ importFilesPreview.zipCount }}</template>
            </span>
            <span
              v-if="importFilesPreview.orphanJson > 0"
              class="mt-1 text-[11px] font-medium text-amber-700 dark:text-amber-300"
            >
              提示：有 {{ importFilesPreview.orphanJson }} 个 .json 缺少同名 .session 文件，导入时将自动忽略
            </span>
            <input type="file" multiple accept=".session,.json,.zip" class="hidden" :disabled="importing" @change="onPickFiles" />
          </label>
          <form @submit.prevent>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">tdata 本地密码（仅加密 tdata 需填，通常留空）</label>
            <input v-model="importPasscode" type="password" autocomplete="off" class="input" placeholder="无本地密码留空" />
          </form>
        </template>
        <template v-else>
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
              Telethon v1 / Pyrogram v1·v2 StringSession（每行一条）
            </label>
            <textarea
              v-model="importStringText"
              rows="5"
              class="textarea mono text-xs"
              placeholder="1BVtsOHoBu...（Telethon v1）&#10;BQAAAA...（Pyrogram v2）"
            ></textarea>
            <div
              v-if="importStringsPreview.total > 0"
              class="mt-1.5 flex flex-wrap items-center justify-between gap-2 rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-2.5 py-1 text-[11px] tabular-nums text-[var(--ink-secondary)]"
            >
              <div class="flex flex-wrap items-center gap-x-2.5 gap-y-0.5">
                <span>已识别 <strong>{{ importStringsPreview.unique }}</strong> 条不重复会话</span>
                <span v-if="importStringsPreview.duplicates > 0" class="text-amber-700 dark:text-amber-300">
                  · 重复 {{ importStringsPreview.duplicates }} 条
                </span>
                <span v-if="importStringsPreview.suspectShort > 0" class="text-rose-600 dark:text-rose-400">
                  · {{ importStringsPreview.suspectShort }} 条疑似格式过短或含空格
                </span>
              </div>
              <button
                v-if="importStringsPreview.duplicates > 0"
                type="button"
                class="btn btn-xs !py-0.5 !text-[10.5px]"
                @click="dedupImportStrings"
              >
                一键去重
              </button>
            </div>
            <p class="mt-1 text-[11px] text-[var(--muted)]">
              自动识别 Telethon v1 与 Pyrogram v1/v2 StringSession，并沿用已有账号 API 配置（或桌面端默认 API），导入后可直接一键检测登录读取真实手机号。
            </p>
          </div>
        </template>

        <div
          v-if="importErrors.length > 0"
          class="max-h-28 overflow-y-auto rounded-lg border border-rose-200 bg-rose-50 p-3 text-xs text-rose-700 dark:border-rose-500/30 dark:bg-rose-500/10 dark:text-rose-200"
        >
          <div class="font-semibold">以下条目校验未通过：</div>
          <ul class="mt-1 list-disc pl-4">
            <li v-for="(err, idx) in importErrors" :key="idx">{{ err }}</li>
          </ul>
        </div>

        <div class="grid grid-cols-1 gap-3 sm:grid-cols-2">
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">批量备注（可选）</label>
            <input v-model="importRemark" class="input" maxlength="100" placeholder="如：美区号-批次A" />
          </div>
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">初始分组标签（可选，逗号分隔）</label>
            <input v-model="importTagsText" class="input" placeholder="如：新号池, 欧美, 客服号" />
            <div v-if="autoNurtureImportTag || quickImportTags.length > 0" class="mt-1.5 flex flex-wrap gap-1">
              <button
                v-if="autoNurtureImportTag"
                type="button"
                class="rounded-[4px] border px-1.5 py-0.5 text-[10.5px] transition disabled:opacity-50"
                :class="
                  isQuickTagActive(autoNurtureImportTag)
                    ? 'border-emerald-500 bg-emerald-500/15 font-semibold text-emerald-700 dark:text-emerald-300'
                    : 'border-emerald-300/70 bg-emerald-50/70 text-emerald-700 hover:bg-emerald-100/80 dark:border-emerald-500/35 dark:bg-emerald-500/10 dark:text-emerald-300'
                "
                :disabled="importing"
                :title="store.settings?.auto_nurture_enabled ? '点击挂标以自动纳入每日新号渐进式养号孵化池' : '自动孵化标签（可在养号页开启自动孵化）'"
                @click="toggleQuickImportTag(autoNurtureImportTag)"
              >
                #{{ autoNurtureImportTag }}{{ store.settings?.auto_nurture_enabled ? ' · 自动养号' : '' }}
              </button>
              <button
                v-for="tg in quickImportTags"
                :key="tg"
                type="button"
                class="rounded-[4px] border px-1.5 py-0.5 text-[10.5px] transition disabled:opacity-50"
                :class="
                  isQuickTagActive(tg)
                    ? 'border-[var(--accent)] bg-[var(--accent-soft)] font-semibold text-[var(--accent)]'
                    : 'border-[var(--line-subtle)] bg-[var(--surface-alt)] text-[var(--muted)] hover:text-[var(--ink)]'
                "
                :disabled="importing"
                @click="toggleQuickImportTag(tg)"
              >
                #{{ tg }}
              </button>
            </div>
          </div>
          <div class="sm:col-span-2">
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">默认连接方式</label>
            <AppSelect
              v-model="importConn.mode"
              :options="[
                { value: 'global', label: '跟随全局设置' },
                { value: 'direct', label: '直连（不用代理）' },
                { value: 'proxy', label: '独立代理' },
              ]"
            />
          </div>
        </div>

        <form v-if="importConn.mode === 'proxy'" class="surface-muted grid grid-cols-2 gap-2.5 p-3" @submit.prevent>
          <AppSelect
            v-model="importConn.proxy_type"
            :options="[
              { value: 'socks5', label: 'SOCKS5' },
              { value: 'http', label: 'HTTP' },
            ]"
          />
          <input v-model.number="importConn.port" type="number" class="input tabular-nums" placeholder="端口" />
          <input v-model="importConn.addr" class="input col-span-2" placeholder="代理 IP 或域名" />
          <input v-model="importConn.username" class="input" autocomplete="off" placeholder="用户名（可选）" />
          <input v-model="importConn.password" type="password" autocomplete="new-password" class="input" placeholder="密码（可选）" />
        </form>

        <label
          class="flex cursor-pointer items-center gap-2 rounded-[6px] bg-[var(--surface-alt)] px-3 py-2 text-xs text-[var(--ink-secondary)]"
        >
          <input v-model="importAutoAssignProxy" type="checkbox" :disabled="importing" />
          <span>导入后自动从代理资产池均衡分配健康节点（优先最少绑号 + 低延迟，池空时自动跳过）</span>
        </label>
        <label
          class="flex cursor-pointer items-center gap-2 rounded-[6px] bg-[var(--surface-alt)] px-3 py-2 text-xs text-[var(--ink-secondary)]"
        >
          <input v-model="importAutoCheckLogin" type="checkbox" :disabled="importing" />
          <span>导入后自动检测新账号登录态（并发 3 · 同步真实手机号、昵称与用户名，即刻排查死号）</span>
        </label>
      </div>

      <div class="mt-6 flex justify-end gap-2">
        <button class="btn" :disabled="importing" @click="emit('close')">关闭</button>
        <button
          class="btn btn-primary"
          :disabled="importing || (importTab === 'files' ? importFiles.length === 0 : !importStringText.trim())"
          @click="doImport"
        >
          {{ importing ? '导入校验中…' : '开始导入' }}
        </button>
      </div>
    </div>
  </div>
</template>
