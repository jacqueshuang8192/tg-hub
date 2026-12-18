<script setup lang="ts">
/**
 * 手机号交互式在线登录弹窗组件。
 *
 * 支持：输入 API ID/Hash 与带区号手机号、指定专属登录代理并即时测速、
 * 发送登录验证码、提交验证码或两步验证（2FA）密码，登录成功后自动落盘为标准主号。
 */
import { onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { Activity, CheckCircle2, ShieldAlert } from 'lucide-vue-next'
import { api, type AccountConnection, type ProxyTestResult } from '../../api/client'
import { toast } from '../../stores/app'

const props = defineProps<{
  open: boolean
}>()

const emit = defineEmits<{
  (e: 'close'): void
}>()

const phone = ref('')
const apiId = ref<number | string>('')
const apiHash = ref('')
const remark = ref('手动登录主号')
const loginId = ref('')
const stage = ref<'init' | 'code_sent' | 'password_required'>('init')
const secret = ref('')
const note = ref('输入带国家区号的手机号与 API 配置后请求验证码。')
const busy = ref(false)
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

watch(
  () => props.open,
  async (val) => {
    if (!val) return
    stage.value = 'init'
    loginId.value = ''
    secret.value = ''
    testResult.value = null
    conn.value = {
      mode: 'global',
      proxy_type: 'socks5',
      addr: '',
      port: 1080,
      username: '',
      password: '',
      password_required: false,
    }
    note.value = '输入手机号与 API 配置后请求验证码（支持为该主号指定独立干净代理）。'
    try {
      const def = await api.getApiDefaults()
      if (def.api_id) apiId.value = def.api_id
      if (def.api_hash) apiHash.value = def.api_hash
    } catch {
      // 忽略默认值加载失败
    }
  },
)

/** 在发送验证码前测试当前选择的网络通道是否可连通 Telegram DC2。 */
async function testProxy() {
  testing.value = true
  testResult.value = null
  try {
    testResult.value = await api.testProxy({
      mode: conn.value.mode,
      proxy_type: conn.value.proxy_type,
      addr: conn.value.addr,
      port: Number(conn.value.port),
      username: conn.value.username,
      password: conn.value.password,
    })
  } catch (e: any) {
    testResult.value = {
      ok: false,
      latency_ms: 0,
      target: 'Telegram DC2',
      message: e.message || '测速失败',
    }
  } finally {
    testing.value = false
  }
}

/** 取消后端临时会话并重置表单回到初始步骤。 */
async function resetFlow() {
  if (loginId.value) {
    await api.phoneLoginCancel(loginId.value).catch(() => {})
  }
  loginId.value = ''
  stage.value = 'init'
  secret.value = ''
  note.value = '已重置登录流程，请确认参数后重新请求验证码。'
}

/** 关闭弹窗时若存在未完成登录会话则主动通知服务端清理释放。 */
async function closeModal() {
  if (loginId.value) {
    await api.phoneLoginCancel(loginId.value).catch(() => {})
    loginId.value = ''
  }
  emit('close')
}

async function startLogin() {
  // 防止重复点击或连按回车重复发送验证码请求
  if (busy.value) return
  busy.value = true
  try {
    const res = await api.phoneLoginStart(phone.value, Number(apiId.value), apiHash.value, conn.value)
    loginId.value = res.login_id
    stage.value = 'code_sent'
    note.value = res.note
    toast('验证码已请求，请查收 Telegram 通知', 'success')
  } catch (e: any) {
    toast(e.message, 'error')
  } finally {
    busy.value = false
  }
}

async function submitSecret() {
  // 防止 2FA 密码阶段连按回车导致并发重复验证、触发 Telegram 406 限流冷却
  if (!loginId.value || busy.value) return
  busy.value = true
  try {
    const res = await api.phoneLoginSubmit(loginId.value, secret.value, remark.value)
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
    toast(e.message, 'error')
  } finally {
    busy.value = false
  }
}

function onKeydown(e: KeyboardEvent) {
  if (e.key === 'Escape' && props.open && !busy.value) {
    void closeModal()
  }
}

onMounted(() => window.addEventListener('keydown', onKeydown))
onBeforeUnmount(() => {
  window.removeEventListener('keydown', onKeydown)
  // 组件意外卸载时释放服务端挂起的登录连接
  if (loginId.value) {
    void api.phoneLoginCancel(loginId.value).catch(() => {})
    loginId.value = ''
  }
})
</script>

<template>
  <div v-if="open" class="modal-backdrop" role="dialog" aria-modal="true" @click.self="closeModal">
    <div class="modal-panel max-h-[90dvh] w-full max-w-lg overflow-y-auto p-6">
      <h3 class="text-[16px] font-semibold text-slate-900">手机号登录主号</h3>
      <p class="mt-1 text-xs text-slate-500">{{ note }}</p>
      <div class="mt-4 space-y-3.5">
        <div class="grid grid-cols-2 gap-3">
          <div>
            <label class="mb-1 block text-xs font-medium text-slate-600">API ID</label>
            <input v-model="apiId" :disabled="stage !== 'init'" class="input mono" placeholder="例如 2040" />
          </div>
          <div>
            <label class="mb-1 block text-xs font-medium text-slate-600">手机号（带国家区号）</label>
            <input v-model="phone" :disabled="stage !== 'init'" class="input mono" placeholder="+8613800000000" />
          </div>
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-slate-600">API Hash（32 位十六进制）</label>
          <input
            v-model="apiHash"
            :disabled="stage !== 'init'"
            class="input mono"
            placeholder="my.telegram.org 申请，或自动沿用已有账号配置"
          />
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-slate-600">本地备注</label>
          <input v-model="remark" class="input" />
        </div>

        <!-- 专属登录网络 / 独立代理配置 -->
        <div class="space-y-2.5 border-t border-[var(--line-subtle)] pt-3">
          <div class="flex items-center justify-between gap-2">
            <label class="text-xs font-medium text-slate-600">登录网络 / 独立代理（登录成功后自动绑定到主号）</label>
            <button
              type="button"
              class="btn btn-xs"
              :disabled="testing || stage !== 'init'"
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
                { k: 'proxy', l: '独立代理' },
              ]"
              :key="opt.k"
              type="button"
              class="segmented-btn flex-1"
              :class="conn.mode === opt.k ? 'segmented-btn-active' : ''"
              :disabled="stage !== 'init'"
              @click="
                () => {
                  if (stage === 'init') {
                    conn.mode = opt.k as any
                    testResult = null
                  }
                }
              "
            >
              {{ opt.l }}
            </button>
          </div>
          <div v-if="conn.mode === 'proxy'" class="surface-muted grid grid-cols-2 gap-2.5 p-3">
            <select v-model="conn.proxy_type" :disabled="stage !== 'init'" class="select">
              <option value="socks5">SOCKS5</option>
              <option value="http">HTTP CONNECT</option>
            </select>
            <input
              v-model.number="conn.port"
              :disabled="stage !== 'init'"
              type="number"
              class="input tabular-nums"
              placeholder="端口"
            />
            <input
              v-model="conn.addr"
              :disabled="stage !== 'init'"
              class="input mono col-span-2"
              placeholder="代理 IP 或域名"
            />
            <input v-model="conn.username" :disabled="stage !== 'init'" class="input" placeholder="用户名（可选）" />
            <input
              v-model="conn.password"
              :disabled="stage !== 'init'"
              type="password"
              class="input"
              placeholder="密码（可选）"
            />
          </div>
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
              <CheckCircle2 v-if="testResult.ok" class="h-3.5 w-3.5 shrink-0 text-emerald-600" />
              <ShieldAlert v-else class="h-3.5 w-3.5 shrink-0 text-rose-600" />
              {{ testResult.message }}
            </span>
            <span v-if="testResult.latency_ms > 0" class="mono shrink-0 font-semibold">{{ testResult.latency_ms }} ms</span>
          </div>
        </div>

        <div v-if="stage !== 'init'" class="rounded-[6px] bg-[var(--accent-soft)] p-3.5">
          <label class="mb-1.5 block text-xs font-semibold text-[#1e56d9]">
            {{ stage === 'password_required' ? '请输入两步验证（2FA）密码' : '请输入 Telegram 登录验证码' }}
          </label>
          <input
            v-model="secret"
            :type="stage === 'password_required' ? 'password' : 'text'"
            class="input"
            @keyup.enter="submitSecret"
          />
          <p v-if="stage === 'password_required'" class="mt-2 text-[11.5px] text-amber-700 dark:text-amber-300">
            提示：请核对大小写后再提交，短时间内连续输错多次可能触发 Telegram 406 登录冷却。
          </p>
        </div>
      </div>
      <div class="mt-6 flex items-center justify-between gap-2">
        <div>
          <button v-if="stage !== 'init'" class="btn btn-ghost btn-sm" @click="resetFlow">重新开始</button>
        </div>
        <div class="flex gap-2">
          <button class="btn" @click="closeModal">取消</button>
          <button v-if="stage === 'init'" class="btn btn-primary" :disabled="busy" @click="startLogin">
            {{ busy ? '请求中…' : '请求验证码' }}
          </button>
          <button v-else class="btn btn-primary" :disabled="busy" @click="submitSecret">
            {{ busy ? '验证中…' : stage === 'password_required' ? '提交 2FA 密码' : '提交验证码' }}
          </button>
        </div>
      </div>
    </div>
  </div>
</template>
