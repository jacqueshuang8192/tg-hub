<script setup lang="ts">
/**
 * 账号安全管理弹窗组件（活跃登录设备查看/踢出 + 两步验证 2FA 云密码管理）。
 */
import { ref, watch } from 'vue'
import { KeyRound, Laptop } from 'lucide-vue-next'
import {
  accountLabel,
  api,
  type AccountRecord,
  type ActiveDeviceInfo,
  type TwoFaStatus,
} from '../../api/client'
import { askConfirm, toast } from '../../stores/app'
import { useEscapeKey } from '../../composables/useEscapeKey'

const props = defineProps<{
  account: AccountRecord | null
}>()

const emit = defineEmits<{
  (e: 'close'): void
}>()

const activeTab = ref<'devices' | '2fa'>('devices')
const devicesList = ref<ActiveDeviceInfo[]>([])
const devicesLoading = ref(false)
const kickingDevice = ref(false)

const twoFaStatus = ref<TwoFaStatus | null>(null)
const twoFaLoading = ref(false)
const twoFaCurPass = ref('')
const twoFaNewPass = ref('')
const twoFaHint = ref('')
const twoFaBusy = ref(false)
let devicesSeq = 0
let twoFaSeq = 0

watch(
  () => props.account,
  (acc) => {
    devicesSeq += 1
    twoFaSeq += 1
    twoFaCurPass.value = ''
    twoFaNewPass.value = ''
    twoFaHint.value = ''
    if (!acc) {
      devicesLoading.value = false
      twoFaLoading.value = false
      return
    }
    activeTab.value = 'devices'
    devicesList.value = []
    twoFaStatus.value = null
    loadDevices()
  },
)

/** 查询当前账号在 Telegram 服务器的全部活跃登录设备列表（含切号与连点竞态保护）。 */
async function loadDevices() {
  if (!props.account) return
  const targetId = props.account.id
  const seq = ++devicesSeq
  devicesLoading.value = true
  try {
    const res = await api.listAccountDevices(targetId)
    if (seq !== devicesSeq || props.account?.id !== targetId) return
    devicesList.value = res.devices
  } catch (e: any) {
    if (seq === devicesSeq && props.account?.id === targetId) {
      toast(e.message || '读取登录设备失败', 'error')
    }
  } finally {
    if (seq === devicesSeq) {
      devicesLoading.value = false
    }
  }
}

/** 踢出单个设备或一键强制下线除当前会话外的全部其他设备。 */
async function kickDevice(hash?: string | null) {
  if (!props.account || kickingDevice.value) return
  const targetId = props.account.id
  const ok = await askConfirm({
    title: hash ? '踢出该登录设备' : '踢出全部其他设备',
    message: hash
      ? '确定强制下线该设备？此操作会立即撤销该设备的登录会话。'
      : '确定下线除当前会话之外的所有其他登录设备？',
    confirmText: '确认踢出',
    danger: true,
  })
  if (!ok || !props.account || props.account.id !== targetId) return
  kickingDevice.value = true
  try {
    const res = await api.kickAccountDevices(targetId, hash)
    toast(res.message, 'success')
    if (props.account?.id === targetId) {
      await loadDevices()
    }
  } catch (e: any) {
    toast(e.message || '踢出设备失败', 'error')
  } finally {
    kickingDevice.value = false
  }
}

/** 查询账号两步验证（2FA）开启状态与密码提示（含切号与连点竞态保护）。 */
async function loadTwoFa() {
  if (!props.account) return
  const targetId = props.account.id
  const seq = ++twoFaSeq
  twoFaLoading.value = true
  try {
    const res = await api.getAccountTwoFa(targetId)
    if (seq !== twoFaSeq || props.account?.id !== targetId) return
    twoFaStatus.value = res
    twoFaHint.value = res.hint || ''
  } catch (e: any) {
    if (seq === twoFaSeq && props.account?.id === targetId) {
      toast(e.message || '读取 2FA 状态失败', 'error')
    }
  } finally {
    if (seq === twoFaSeq) {
      twoFaLoading.value = false
    }
  }
}

/** 设置、修改或清除账号两步验证云密码。 */
async function submitTwoFaUpdate(disable = false) {
  if (!props.account || twoFaBusy.value) return
  const targetId = props.account.id
  if (twoFaStatus.value?.has_password && !twoFaCurPass.value) {
    return toast('该账号已开启 2FA，请先输入当前两步验证密码', 'error')
  }
  if (!disable && twoFaNewPass.value.trim().length < 4) {
    return toast('新两步验证密码至少 4 位字符', 'error')
  }
  const ok = await askConfirm({
    title: disable ? '关闭两步验证密码' : '更新两步验证密码',
    message: disable
      ? '确定清除该 Telegram 账号的两步验证云密码？'
      : '确定为该账号设置 / 修改两步验证云密码？请妥善记录新密码。',
    confirmText: disable ? '确认关闭' : '确认更新',
    danger: disable,
  })
  if (!ok || !props.account || props.account.id !== targetId) return
  twoFaBusy.value = true
  try {
    const res = await api.updateAccountTwoFa(targetId, {
      current_password: twoFaCurPass.value,
      new_password: disable ? '' : twoFaNewPass.value,
      hint: disable ? '' : twoFaHint.value,
    })
    toast(res.message, 'success')
    twoFaCurPass.value = ''
    twoFaNewPass.value = ''
    if (props.account?.id === targetId) {
      await loadTwoFa()
    }
  } catch (e: any) {
    toast(e.message || '更新两步验证失败', 'error')
  } finally {
    twoFaBusy.value = false
  }
}

/** 支持按 Escape 快捷键关闭账号安全弹窗（当上层确认框打开时由确认框优先消费 Escape）。 */
useEscapeKey(
  () => Boolean(props.account) && !kickingDevice.value && !twoFaBusy.value,
  () => emit('close'),
)
</script>

<template>
  <div
    v-if="account"
    class="modal-backdrop"
    role="dialog"
    aria-modal="true"
    @click.self="!kickingDevice && !twoFaBusy && emit('close')"
  >
    <div class="modal-panel flex max-h-[88dvh] w-full max-w-3xl flex-col overflow-hidden">
      <div class="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--line-subtle)] px-6 py-4">
        <div>
          <h3 class="text-[15.5px] font-semibold text-[var(--ink)]">
            账号安全管理 · {{ accountLabel(account) }}
          </h3>
          <p class="mt-0.5 text-xs text-[var(--muted)]">管理当前 Telegram 账号的活跃登录设备与两步验证（2FA）云密码</p>
        </div>
        <button class="btn btn-xs" :disabled="kickingDevice || twoFaBusy" @click="emit('close')">关闭</button>
      </div>

      <div class="flex items-center justify-between gap-2 border-b border-[var(--line-subtle)] bg-[var(--surface-alt)] px-6 py-2.5">
        <div class="segmented">
          <button
            type="button"
            class="segmented-btn"
            :class="activeTab === 'devices' ? 'segmented-btn-active' : ''"
            :disabled="kickingDevice || twoFaBusy"
            @click="
              () => {
                activeTab = 'devices'
                loadDevices()
              }
            "
          >
            <Laptop class="mr-1 inline h-3.5 w-3.5" />
            活跃登录设备
          </button>
          <button
            type="button"
            class="segmented-btn"
            :class="activeTab === '2fa' ? 'segmented-btn-active' : ''"
            :disabled="kickingDevice || twoFaBusy"
            @click="
              () => {
                activeTab = '2fa'
                loadTwoFa()
              }
            "
          >
            <KeyRound class="mr-1 inline h-3.5 w-3.5" />
            两步验证（2FA）
          </button>
        </div>
        <div v-if="activeTab === 'devices'" class="flex items-center gap-2">
          <button class="btn btn-xs" :disabled="devicesLoading || kickingDevice" @click="loadDevices">刷新列表</button>
          <button
            class="btn btn-danger btn-xs"
            :disabled="kickingDevice || devicesLoading || devicesList.length <= 1"
            @click="kickDevice(null)"
          >
            踢出全部其他设备
          </button>
        </div>
      </div>

      <div v-if="activeTab === 'devices'" class="table-wrap flex-1 overflow-y-auto px-2 py-2">
        <div v-if="devicesLoading" class="py-12 text-center text-xs text-[var(--muted)]">正在读取 Telegram 活跃会话…</div>
        <table v-else class="data-table">
          <thead>
            <tr>
              <th>设备 / 客户端</th>
              <th>IP 与地区</th>
              <th>最近活跃</th>
              <th class="w-24 text-right">操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-if="devicesList.length === 0">
              <td colspan="4" class="py-10 text-center text-xs text-[var(--muted)]">未读取到设备列表</td>
            </tr>
            <tr v-for="d in devicesList" :key="d.hash">
              <td>
                <div class="flex items-center gap-1.5 font-medium text-[var(--ink)]">
                  <span>{{ d.device_model || '未知设备' }}</span>
                  <span v-if="d.current" class="badge badge-green">当前会话</span>
                </div>
                <div class="text-[11.5px] text-[var(--muted)]">
                  {{ d.app_name }} {{ d.app_version }} · {{ d.platform }} {{ d.system_version }}
                </div>
              </td>
              <td class="text-xs text-[var(--ink-secondary)]">
                <div class="mono">{{ d.ip }}</div>
                <div class="text-[11px] text-[var(--muted)]">{{ d.country }} {{ d.region }}</div>
              </td>
              <td class="tabular-nums text-xs text-[var(--muted)]">
                <div>{{ d.date_active }}</div>
                <div class="text-[11px] opacity-80">登录：{{ d.date_created }}</div>
              </td>
              <td class="text-right">
                <button
                  v-if="!d.current"
                  class="btn btn-danger btn-xs"
                  :disabled="kickingDevice"
                  @click="kickDevice(d.hash)"
                >
                  踢出
                </button>
                <span v-else class="text-[11px] text-[var(--muted)]">本机</span>
              </td>
            </tr>
          </tbody>
        </table>
      </div>

      <div v-else class="space-y-4 overflow-y-auto p-6">
        <div v-if="twoFaLoading" class="py-8 text-center text-xs text-[var(--muted)]">正在查询两步验证状态…</div>
        <template v-else-if="twoFaStatus">
          <div class="surface-muted flex flex-wrap items-center justify-between gap-2 p-3.5 text-xs">
            <div>
              <span class="font-semibold text-[var(--ink)]">当前状态：</span>
              <span class="badge ml-1" :class="twoFaStatus.has_password ? 'badge-green' : 'badge-amber'">
                {{ twoFaStatus.has_password ? '已开启两步验证' : '未设置两步验证' }}
              </span>
              <span v-if="twoFaStatus.hint" class="ml-3 text-[var(--muted)]">密码提示：{{ twoFaStatus.hint }}</span>
            </div>
            <button class="btn btn-xs" :disabled="twoFaLoading || twoFaBusy" @click="loadTwoFa">刷新状态</button>
          </div>

          <div class="grid grid-cols-1 gap-3 sm:grid-cols-2">
            <div v-if="twoFaStatus.has_password" class="sm:col-span-2">
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">当前两步验证密码（必填）</label>
              <input v-model="twoFaCurPass" type="password" autocomplete="current-password" class="input" placeholder="输入原 2FA 密码" />
            </div>
            <div>
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">新两步验证密码</label>
              <input v-model="twoFaNewPass" type="password" autocomplete="new-password" class="input" placeholder="输入新密码（至少 4 位）" />
            </div>
            <div>
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">密码提示（可选）</label>
              <input
                v-model="twoFaHint"
                class="input"
                placeholder="方便记忆的提示词"
                @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); submitTwoFaUpdate(false) } }"
              />
            </div>
          </div>

          <div class="flex flex-wrap items-center justify-between gap-2 pt-2">
            <button
              v-if="twoFaStatus.has_password"
              class="btn btn-danger btn-sm"
              :disabled="twoFaBusy"
              @click="submitTwoFaUpdate(true)"
            >
              清除 / 关闭 2FA
            </button>
            <span v-else class="text-xs text-[var(--muted)]">设置 2FA 可有效防止账号被其他设备盗用</span>
            <button class="btn btn-primary btn-sm" :disabled="twoFaBusy" @click="submitTwoFaUpdate(false)">
              {{ twoFaBusy ? '提交中…' : twoFaStatus.has_password ? '修改 2FA 密码' : '开启并设置 2FA' }}
            </button>
          </div>
        </template>
        <div v-else class="flex flex-col items-center gap-2.5 py-10 text-center text-xs text-[var(--muted)]">
          <span>未能读取到该账号的两步验证状态，请检查网络或代理连通性后重试。</span>
          <button type="button" class="btn btn-xs" :disabled="twoFaLoading || twoFaBusy" @click="loadTwoFa">重新读取 2FA 状态</button>
        </div>
      </div>
    </div>
  </div>
</template>
