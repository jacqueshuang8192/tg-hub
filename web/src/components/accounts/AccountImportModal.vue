<script setup lang="ts">
/**
 * 账号导入弹窗组件（支持协议号 .session/.json、tdata ZIP 压缩包与 Telethon StringSession 批量粘贴）。
 *
 * 内置初始标签赋值、独立代理配置与「导入后自动从代理资产池均衡分配健康节点」开关。
 */
import { ref, watch } from 'vue'
import { Upload } from 'lucide-vue-next'
import { api, type AccountConnection, type AccountRecord } from '../../api/client'
import { toast } from '../../stores/app'
import AppSelect from '../AppSelect.vue'

const props = defineProps<{
  open: boolean
}>()

const emit = defineEmits<{ (e: 'close'): void }>()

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
const importing = ref(false)

watch(
  () => props.open,
  (val) => {
    if (!val) return
    importErrors.value = []
    importFiles.value = []
    importStringText.value = ''
    importTagsText.value = ''
    importPasscode.value = ''
    importTab.value = 'files'
  },
)

function onPickFiles(e: Event) {
  const input = e.target as HTMLInputElement
  if (input.files) {
    importFiles.value = Array.from(input.files)
    importErrors.value = []
  }
}

function onDropFiles(e: DragEvent) {
  importDragging.value = false
  if (e.dataTransfer?.files?.length) {
    importFiles.value = Array.from(e.dataTransfer.files)
    importErrors.value = []
  }
}

async function doImport() {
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
      const parsedTags = importTagsText.value
        .split(/[,，\n;]+/)
        .map((s) => s.trim().replace(/^#/, ''))
        .filter(Boolean)
      res = await api.importStringSessions({
        sessions_text: importStringText.value,
        remark: importRemark.value.trim(),
        tags: parsedTags,
        connection: importConn.value,
        auto_assign_proxy: importAutoAssignProxy.value,
      })
    } else {
      if (importFiles.value.length === 0) {
        toast('请先选择或拖入 .session / .json / .zip / tdata 文件', 'error')
        return
      }
      const fd = new FormData()
      fd.append('remark', importRemark.value.trim())
      if (importTagsText.value.trim()) fd.append('tags', importTagsText.value.trim())
      if (importPasscode.value) fd.append('passcode', importPasscode.value)
      fd.append('connection', JSON.stringify(importConn.value))
      if (importAutoAssignProxy.value) fd.append('auto_assign_proxy', '1')
      for (const f of importFiles.value) {
        fd.append('files', f, f.name)
      }
      res = await api.importAccounts(fd)
    }
    const proxyHint =
      res.auto_assigned_proxies && res.auto_assigned_proxies > 0
        ? `，已从代理池自动绑定 ${res.auto_assigned_proxies} 个节点`
        : ''
    const msg = `新增 ${res.added} 个账号，跳过重复 ${res.skipped} 个${proxyHint}${res.errors.length ? `，异常 ${res.errors.length} 个` : ''}`
    toast(msg, res.errors.length > 0 ? 'info' : 'success')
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
    toast(e.message || '导入失败', 'error')
  } finally {
    importing.value = false
  }
}
</script>

<template>
  <div v-if="open" class="modal-backdrop" role="dialog" aria-modal="true" @click.self="emit('close')">
    <div class="modal-panel w-full max-w-lg p-6">
      <h3 class="text-[16px] font-semibold text-slate-900">导入账号（协议号 / tdata / StringSession）</h3>
      <div class="segmented mt-3 w-full">
        <button
          type="button"
          class="segmented-btn flex-1"
          :class="importTab === 'files' ? 'segmented-btn-active' : ''"
          @click="importTab = 'files'"
        >
          .session + .json / ZIP / tdata
        </button>
        <button
          type="button"
          class="segmented-btn flex-1"
          :class="importTab === 'string' ? 'segmented-btn-active' : ''"
          @click="importTab = 'string'"
        >
          StringSession 批量粘贴
        </button>
      </div>

      <div class="mt-4 space-y-3.5">
        <template v-if="importTab === 'files'">
          <label
            class="dropzone flex cursor-pointer flex-col items-center justify-center px-4 py-6 text-center"
            :class="importDragging ? 'dropzone-active' : ''"
            @dragover.prevent="importDragging = true"
            @dragleave.prevent="importDragging = false"
            @drop.prevent="onDropFiles"
          >
            <Upload class="h-6 w-6 text-[#1e56d9]" />
            <span class="mt-2 text-[13px] font-medium text-slate-700">
              点击选择或拖入协议号 / Pyrogram session / tdata ZIP 压缩包
            </span>
            <span class="mt-1 text-xs text-slate-400">
              自动配对 Telethon/Pyrogram .session + .json，或自动识别 Telegram Desktop tdata ZIP
            </span>
            <span v-if="importFiles.length > 0" class="badge badge-blue mt-3 tabular-nums">
              已选择 {{ importFiles.length }} 个文件
            </span>
            <input type="file" multiple accept=".session,.json,.zip" class="hidden" @change="onPickFiles" />
          </label>
          <div>
            <label class="mb-1 block text-xs font-medium text-slate-600">tdata 本地密码（仅加密 tdata 需填，通常留空）</label>
            <input v-model="importPasscode" type="password" class="input" placeholder="无本地密码留空" />
          </div>
        </template>
        <template v-else>
          <div>
            <label class="mb-1 block text-xs font-medium text-slate-600">
              Telethon v1 StringSession（每行一条，以字符 1 开头）
            </label>
            <textarea
              v-model="importStringText"
              rows="5"
              class="textarea mono text-xs"
              placeholder="1BVtsOHoBu...&#10;1AgAOMTQ5..."
            ></textarea>
            <p class="mt-1 text-[11px] text-slate-400">
              自动沿用已有账号 API 配置（或桌面端默认 API），导入后可直接一键检测登录读取真实手机号。
            </p>
          </div>
        </template>

        <div
          v-if="importErrors.length > 0"
          class="max-h-28 overflow-y-auto rounded-lg border border-rose-200 bg-rose-50 p-3 text-xs text-rose-700"
        >
          <div class="font-semibold">以下条目校验未通过：</div>
          <ul class="mt-1 list-disc pl-4">
            <li v-for="(err, idx) in importErrors" :key="idx">{{ err }}</li>
          </ul>
        </div>

        <div class="grid grid-cols-1 gap-3 sm:grid-cols-2">
          <div>
            <label class="mb-1 block text-xs font-medium text-slate-600">批量备注（可选）</label>
            <input v-model="importRemark" class="input" placeholder="如：美区号-批次A" />
          </div>
          <div>
            <label class="mb-1 block text-xs font-medium text-slate-600">初始分组标签（可选，逗号分隔）</label>
            <input v-model="importTagsText" class="input" placeholder="如：新号池, 欧美, 客服号" />
          </div>
          <div class="sm:col-span-2">
            <label class="mb-1 block text-xs font-medium text-slate-600">默认连接方式</label>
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

        <div v-if="importConn.mode === 'proxy'" class="surface-muted grid grid-cols-2 gap-2.5 p-3">
          <AppSelect
            v-model="importConn.proxy_type"
            :options="[
              { value: 'socks5', label: 'SOCKS5' },
              { value: 'http', label: 'HTTP' },
            ]"
          />
          <input v-model.number="importConn.port" type="number" class="input tabular-nums" placeholder="端口" />
          <input v-model="importConn.addr" class="input col-span-2" placeholder="代理 IP 或域名" />
          <input v-model="importConn.username" class="input" placeholder="用户名（可选）" />
          <input v-model="importConn.password" type="password" class="input" placeholder="密码（可选）" />
        </div>

        <label
          class="flex cursor-pointer items-center gap-2 rounded-[6px] bg-[var(--surface-alt)] px-3 py-2 text-xs text-[var(--ink-secondary)]"
        >
          <input v-model="importAutoAssignProxy" type="checkbox" />
          <span>导入后自动从代理资产池均衡分配健康节点（优先最少绑号 + 低延迟，池空时自动跳过）</span>
        </label>
      </div>

      <div class="mt-6 flex justify-end gap-2">
        <button class="btn" @click="emit('close')">关闭</button>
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
