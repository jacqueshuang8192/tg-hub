<script setup lang="ts">
/**
 * 批量代理配置弹窗组件。
 *
 * 支持「代理池一对一/循环分配」与「统一设置全局/直连/共享独立代理」两种批量更新模式。
 */
import { computed, onBeforeUnmount, ref, watch } from 'vue'
import { api, type AccountConnection, type ProxyType } from '../../api/client'
import { extractProxyEndpointKey, isProxyCommentOrBlank } from '../../api/formatters'
import { toast } from '../../stores/app'
import { useEscapeKey } from '../../composables/useEscapeKey'
import AppSelect from '../AppSelect.vue'

const props = defineProps<{
  open: boolean
  accountIds: string[]
}>()

const emit = defineEmits<{
  (e: 'close'): void
}>()

const mode = ref<'pool' | 'single'>('pool')
const proxyLines = ref('')
const defaultType = ref<ProxyType>('socks5')
const cycle = ref(false)
const singleConn = ref<AccountConnection>({
  mode: 'global',
  proxy_type: 'socks5',
  addr: '',
  port: 1080,
  username: '',
  password: '',
  password_required: false,
})
const busy = ref(false)
let isUnmounted = false

/** 批量代理行实时解析预检：识别去重有效条数、重复条数、账号覆盖数与单代理最大密度预警 */
const poolLinesPreview = computed(() => {
  const rawLines = proxyLines.value
    .split(/\r?\n/)
    .map((l) => l.trim())
    .filter((l) => !isProxyCommentOrBlank(l))
  const seen = new Set<string>()
  let unique = 0
  let duplicates = 0
  let invalid = 0
  for (const line of rawLines) {
    const k = line.toLowerCase()
    if (seen.has(k)) {
      duplicates += 1
      continue
    }
    seen.add(k)
    if (!extractProxyEndpointKey(line)) invalid += 1
    else unique += 1
  }
  const accCnt = props.accountIds.length
  const covered = unique === 0 ? 0 : cycle.value ? accCnt : Math.min(unique, accCnt)
  const untouched = Math.max(0, accCnt - covered)
  const maxDensity = unique > 0 && covered > 0 ? Math.ceil(covered / unique) : 0
  return { total: rawLines.length, unique, duplicates, invalid, covered, untouched, maxDensity }
})

function dedupBatchProxyLines() {
  const seen = new Set<string>()
  const kept: string[] = []
  for (const raw of proxyLines.value.split(/\r?\n/)) {
    const line = raw.trim()
    if (isProxyCommentOrBlank(line) || !extractProxyEndpointKey(line)) continue
    const k = line.toLowerCase()
    if (seen.has(k)) continue
    seen.add(k)
    kept.push(line)
  }
  proxyLines.value = kept.join('\n')
  toast(`已清洗去重并保留 ${kept.length} 条代理配置`, 'success')
}
onBeforeUnmount(() => {
  isUnmounted = true
})

useEscapeKey(
  () => props.open && !busy.value,
  () => emit('close'),
)

watch(
  () => props.open,
  (val) => {
    if (val) {
      proxyLines.value = ''
      singleConn.value = {
        mode: 'global',
        proxy_type: 'socks5',
        addr: '',
        port: 1080,
        username: '',
        password: '',
        password_required: false,
      }
    }
  },
)

/** 提交批量代理配置更新。 */
async function submit() {
  if (busy.value || props.accountIds.length === 0) return
  if (mode.value === 'pool' && !proxyLines.value.trim()) {
    return toast('请先粘贴至少一条代理配置行', 'error')
  }
  if (mode.value === 'single' && singleConn.value.mode === 'proxy') {
    if (!singleConn.value.addr.trim()) {
      return toast('请填写代理服务器 IP 或域名', 'error')
    }
    const port = Number(singleConn.value.port)
    if (!Number.isInteger(port) || port < 1 || port > 65535) {
      return toast('代理端口需为 1–65535 之间的整数', 'error')
    }
  }
  const rawPort = Number(singleConn.value.port)
  const cleanSingleConn: AccountConnection = {
    ...singleConn.value,
    addr: singleConn.value.addr.trim(),
    username: singleConn.value.username.trim(),
    port: Number.isInteger(rawPort) && rawPort >= 1 && rawPort <= 65535 ? rawPort : 1080,
  }
  busy.value = true
  try {
    const res = await api.batchUpdateConnection(
      mode.value === 'pool'
        ? {
            account_ids: props.accountIds,
            mode: 'pool',
            proxy_lines: proxyLines.value,
            default_proxy_type: defaultType.value,
            cycle: cycle.value,
          }
        : {
            account_ids: props.accountIds,
            mode: 'single',
            connection: cleanSingleConn,
          },
    )
    if (isUnmounted) return
    toast(`已为 ${res.updated} 个账号更新连接配置`, 'success')
    emit('close')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '批量配置代理失败', 'error')
  } finally {
    if (!isUnmounted) busy.value = false
  }
}
</script>

<template>
  <div v-if="open" class="modal-backdrop" role="dialog" aria-modal="true" @click.self="!busy && emit('close')">
    <div class="modal-panel w-full max-w-lg p-6">
      <h3 class="text-[15.5px] font-semibold text-[var(--ink)]">
        批量配置代理（已选 {{ accountIds.length }} 个账号）
      </h3>
      <div class="mt-4 space-y-3.5">
        <div class="segmented w-full">
          <button
            type="button"
            class="segmented-btn flex-1"
            :class="{ 'segmented-btn-active': mode === 'pool' }"
            :disabled="busy"
            @click="mode = 'pool'"
          >
            代理池一对一分配
          </button>
          <button
            type="button"
            class="segmented-btn flex-1"
            :class="{ 'segmented-btn-active': mode === 'single' }"
            :disabled="busy"
            @click="mode = 'single'"
          >
            统一连接配置
          </button>
        </div>

        <template v-if="mode === 'pool'">
          <div class="flex flex-wrap items-center justify-between gap-2 text-xs text-[var(--muted)]">
            <span>每行一条代理，支持多种常见格式：</span>
            <AppSelect
              v-model="defaultType"
              :options="[
                { value: 'socks5', label: '无协议前缀默认 SOCKS5' },
                { value: 'http', label: '无协议前缀默认 HTTP' },
              ]"
              size="xs"
              fit
            />
          </div>
          <textarea
            v-model="proxyLines"
            rows="6"
            class="textarea mono text-xs leading-relaxed"
            placeholder="socks5://user:pass@1.2.3.4:1080&#10;http://user:pass@5.6.7.8:8080&#10;9.10.11.12:1080:user:pass&#10;13.14.15.16:7890"
          ></textarea>
          <div
            v-if="poolLinesPreview.total > 0"
            class="flex flex-wrap items-center justify-between gap-2 rounded-[6px] border px-2.5 py-1.5 text-[11px] tabular-nums"
            :class="
              poolLinesPreview.invalid > 0 || poolLinesPreview.maxDensity >= 5 || poolLinesPreview.untouched > 0
                ? 'border-amber-300/75 bg-amber-50/80 text-amber-900 dark:border-amber-500/35 dark:bg-amber-500/12 dark:text-amber-200'
                : 'border-[var(--line-subtle)] bg-[var(--surface-alt)] text-[var(--ink-secondary)]'
            "
          >
            <div class="flex flex-wrap items-center gap-x-2.5 gap-y-0.5">
              <span>有效代理 <strong>{{ poolLinesPreview.unique }}</strong> 条</span>
              <span>· 覆盖 <strong>{{ poolLinesPreview.covered }}</strong> / {{ accountIds.length }} 号</span>
              <span v-if="poolLinesPreview.maxDensity > 0" :class="poolLinesPreview.maxDensity >= 5 ? 'font-semibold text-rose-600 dark:text-rose-400' : ''">
                · 密度 ≤{{ poolLinesPreview.maxDensity }} 号/IP
              </span>
              <span v-if="poolLinesPreview.untouched > 0" class="text-amber-700 dark:text-amber-300">
                · 剩余 {{ poolLinesPreview.untouched }} 号未覆盖（可勾选循环复用）
              </span>
              <span v-if="poolLinesPreview.duplicates > 0" class="text-amber-700 dark:text-amber-300">
                · 重复 {{ poolLinesPreview.duplicates }}
              </span>
              <span v-if="poolLinesPreview.invalid > 0" class="font-medium text-rose-600 dark:text-rose-400">
                · 疑似格式异常 {{ poolLinesPreview.invalid }}
              </span>
            </div>
            <button
              v-if="poolLinesPreview.duplicates > 0 || poolLinesPreview.invalid > 0"
              type="button"
              class="btn btn-xs !py-0.5 !text-[10.5px]"
              @click="dedupBatchProxyLines"
            >
              一键清洗去重
            </button>
          </div>
          <label class="flex cursor-pointer items-center gap-2 text-xs text-[var(--ink-secondary)]">
            <input type="checkbox" v-model="cycle" :disabled="busy" />
            <span>代理条数少于账号数时自动循环复用</span>
          </label>
        </template>

        <template v-else>
          <div class="segmented w-full">
            <button
              v-for="opt in [
                { k: 'global', l: '跟随全局' },
                { k: 'direct', l: '直连' },
                { k: 'proxy', l: '共用独立代理' },
              ]"
              :key="opt.k"
              type="button"
              class="segmented-btn flex-1"
              :class="singleConn.mode === opt.k ? 'segmented-btn-active' : ''"
              :disabled="busy"
              @click="singleConn.mode = opt.k as any"
            >
              {{ opt.l }}
            </button>
          </div>
          <form v-if="singleConn.mode === 'proxy'" class="surface-muted grid grid-cols-2 gap-2.5 p-3" @submit.prevent="submit">
            <AppSelect
              v-model="singleConn.proxy_type"
              :options="[
                { value: 'socks5', label: 'SOCKS5' },
                { value: 'http', label: 'HTTP CONNECT' },
              ]"
            />
            <input v-model.number="singleConn.port" type="number" class="input tabular-nums" placeholder="端口" />
            <input v-model="singleConn.addr" class="input mono col-span-2" placeholder="代理 IP 或域名" />
            <input v-model="singleConn.username" class="input" autocomplete="off" placeholder="用户名（可选）" />
            <input v-model="singleConn.password" type="password" autocomplete="new-password" class="input" placeholder="密码（可选）" />
          </form>
        </template>
      </div>
      <div class="mt-6 flex justify-end gap-2">
        <button class="btn" :disabled="busy" @click="emit('close')">取消</button>
        <button class="btn btn-primary" :disabled="busy || accountIds.length === 0" @click="submit">
          {{ busy ? '应用中…' : '确认批量应用' }}
        </button>
      </div>
    </div>
  </div>
</template>
