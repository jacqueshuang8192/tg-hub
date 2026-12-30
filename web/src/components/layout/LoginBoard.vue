<script setup lang="ts">
/**
 * Asp 管理后台双栏建筑美学登录屏。
 *
 * 采用 Double-Bezel 嵌套工艺与非对称 7/5 编辑排版：
 * 左侧呈现品牌徽章、核心引擎能力卡片与安全架构说明；右侧提供高对比管理员/子账号登录表单。
 */
import { ref } from 'vue'
import { ArrowUpRight, Bot, Cpu, Eye, EyeOff, Lock, Moon, QrCode, ShieldAlert, Sun } from 'lucide-vue-next'
import { api } from '../../api/client'
import { connectSse, refreshAll, store, toast, toggleTheme } from '../../stores/app'
import { STUDIO_VISUAL_ASSETS } from '../../utils/avatarAssets'
import AspLogoMark from './AspLogoMark.vue'

const heroVisualNodes = [
  { src: STUDIO_VISUAL_ASSETS.admin, label: '总控指挥官', sub: 'RBAC 权限隔离' },
  { src: STUDIO_VISUAL_ASSETS.bot01, label: 'AI 客服矩阵', sub: '7×24 托管响应' },
  { src: STUDIO_VISUAL_ASSETS.group, label: '社群矩阵引擎', sub: '多群防风控联动' },
  { src: STUDIO_VISUAL_ASSETS.channel, label: '频道搬运分发', sub: 'AI 洗稿无痕转发' },
  { src: STUDIO_VISUAL_ASSETS.official, label: '安全风控护航', sub: '会话加密与体检' },
]

const loginUser = ref('admin')
const loginPass = ref('')
const showPass = ref(false)
const loginError = ref('')
const loggingIn = ref(false)

/** 提交管理端或团队子账号凭据，登录成功后初始化全局状态并建立 SSE 实时通道。 */
async function doLogin() {
  if (loggingIn.value) return
  const cleanUser = loginUser.value.trim()
  if (!cleanUser) {
    loginError.value = '请输入登录账号'
    return
  }
  if (!loginPass.value) {
    loginError.value = '请输入访问密码'
    return
  }
  loginError.value = ''
  loggingIn.value = true
  try {
    const res = await api.login(cleanUser, loginPass.value)
    loginUser.value = cleanUser
    store.authenticated = true
    store.username = res.username
    store.role = res.role || 'admin'
    store.allowedTags = Array.isArray(res.allowed_tags) ? res.allowed_tags : []
    store.isDefaultPassword = res.is_default_password
    loginPass.value = ''
    showPass.value = false
    try {
      await refreshAll()
    } catch {
      toast('初始化数据同步失败，请稍后点击顶部「同步」重试', 'error')
    }
    if (store.authenticated) {
      store.workspaceReady = true
      connectSse()
      toast('已进入 Asp 控制台', 'success')
    }
  } catch (e: any) {
    loginError.value = e?.message || '用户名或密码不正确'
  } finally {
    loggingIn.value = false
  }
}
</script>

<template>
  <div class="mx-auto grid min-h-dvh max-w-[1440px] grid-cols-1 gap-3.5 p-3.5 sm:p-5 lg:grid-cols-12">
    <!-- 左侧 7 列：品牌主展板 + 双特性卡片（Double-Bezel 嵌套框架） -->
    <div class="flex flex-col gap-3.5 lg:col-span-7">
      <div class="bezel-outer tile-reveal flex flex-1 flex-col">
        <div
          class="bezel-inner relative flex min-h-[290px] flex-1 flex-col justify-between overflow-hidden p-7 sm:p-10"
        >
          <!-- 极淡建筑网格与翡翠光晕装饰 -->
          <div
            class="pointer-events-none absolute -right-24 -top-24 h-72 w-72 rounded-full opacity-60 blur-3xl"
            style="background: radial-gradient(circle, var(--accent-soft) 0%, transparent 70%)"
          ></div>
          <div
            class="pointer-events-none absolute inset-0 opacity-[0.035] dark:opacity-[0.06]"
            style="background-image: radial-gradient(var(--ink) 1px, transparent 1px); background-size: 22px 22px"
          ></div>

          <div class="relative flex items-center justify-between">
            <div class="flex items-center gap-3">
              <AspLogoMark size="lg" />
              <div>
                <div class="flex items-center gap-2">
                  <span class="text-[16px] font-bold tracking-[-0.03em] text-[var(--ink)]">Asp</span>
                  <span class="badge badge-blue !py-0.5 !text-[10.5px]">Self-Hosted</span>
                </div>
                <div class="text-[11.5px] text-[var(--muted)]">Telegram 多账号矩阵运营与私域客服中台</div>
              </div>
            </div>
            <button
              type="button"
              class="btn btn-sm lg:hidden"
              :title="store.theme === 'dark' ? '切换浅色模式' : '切换暗色模式'"
              @click="toggleTheme"
            >
              <Sun v-if="store.theme === 'dark'" class="h-3.5 w-3.5 text-amber-400" />
              <Moon v-else class="h-3.5 w-3.5" />
            </button>
          </div>

          <div class="relative mt-12">
            <div class="mb-3 inline-flex items-center gap-2 rounded-full border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3 py-1 text-[11px] font-medium text-[var(--muted)]">
              <span class="h-1.5 w-1.5 rounded-full bg-[var(--accent)]"></span>
              Rust 原生异步引擎 · SQLite / MySQL 双存储持久化
            </div>
            <h1 class="max-w-xl text-balance text-[34px] font-bold leading-[1.06] tracking-[-0.035em] text-[var(--ink)] sm:text-[48px]">
              掌控每一条私域对话与自动化触达
            </h1>
            <p class="mt-4 max-w-lg text-pretty text-[14.5px] leading-relaxed text-[var(--muted)]">
              集协议号与原生扫码接入、AI 拟人客服、跨账号聚合收件箱、CRM 转化漏斗、代理池故障切换与断点续跑调度于一体，单容器轻量部署。
            </p>
          </div>

          <div class="relative mt-8 space-y-4">
            <!-- 3D 工作室视觉节点展示带（真实生成图像填充，告别纯文字空白） -->
            <div class="grid grid-cols-2 gap-2.5 sm:grid-cols-5">
              <div
                v-for="node in heroVisualNodes"
                :key="node.label"
                class="group flex items-center gap-2.5 rounded-[11px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/80 p-2 backdrop-blur-sm transition hover:border-[var(--accent)]/40 sm:flex-col sm:items-start sm:gap-2 sm:p-2.5"
              >
                <img
                  :src="node.src"
                  :alt="node.label"
                  draggable="false"
                  class="h-10 w-10 shrink-0 rounded-[8px] object-cover ring-1 ring-black/10 transition-transform duration-300 group-hover:scale-105 dark:ring-white/12 sm:h-12 sm:w-12"
                />
                <div class="min-w-0">
                  <div class="truncate text-[11.5px] font-semibold text-[var(--ink)]">{{ node.label }}</div>
                  <div class="truncate text-[10px] text-[var(--muted)]">{{ node.sub }}</div>
                </div>
              </div>
            </div>

            <div class="flex flex-wrap items-center gap-2 border-t border-[var(--line-subtle)] pt-4 text-xs text-[var(--muted)]">
              <span class="inline-flex items-center gap-1.5 rounded-full bg-[var(--surface-alt)] px-3 py-1">
                <QrCode class="h-3.5 w-3.5 text-[var(--accent)]" />
                原生扫码免验证码登录
              </span>
              <span class="inline-flex items-center gap-1.5 rounded-full bg-[var(--surface-alt)] px-3 py-1">
                <Bot class="h-3.5 w-3.5 text-[var(--accent)]" />
                AI 客服拟稿与自动回复
              </span>
              <span class="inline-flex items-center gap-1.5 rounded-full bg-[var(--surface-alt)] px-3 py-1">
                <Lock class="h-3.5 w-3.5 text-[var(--accent)]" />
                RBAC 多角色权限隔离
              </span>
            </div>
          </div>
        </div>
      </div>

      <!-- 底部非对称双特性色块 -->
      <div class="grid grid-cols-1 gap-3.5 sm:grid-cols-12">
        <div
          class="bezel-outer tile-reveal sm:col-span-7"
          style="animation-delay: 60ms"
        >
          <div class="flex h-full min-h-[154px] flex-col justify-between rounded-[13px] bg-[#161715] p-6 text-[#f5f4ef] dark:bg-[#191d23]">
            <div class="flex items-center justify-between">
              <span class="text-[11.5px] font-medium tracking-[0.04em] text-white/60">高可用持久化执行</span>
              <Cpu class="h-4 w-4 text-[#14b89a]" />
            </div>
            <p class="mt-4 text-[15.5px] font-medium leading-snug tracking-[-0.015em] text-white/95">
              服务重启自动恢复常驻监听与多轮群发，任务断点与私信去重账本实时落盘，关闭网页持续运行。
            </p>
          </div>
        </div>
        <div
          class="bezel-outer tile-reveal sm:col-span-5"
          style="animation-delay: 110ms"
        >
          <div
            class="flex h-full min-h-[154px] flex-col justify-between rounded-[13px] p-6 text-white"
            style="background: linear-gradient(145deg, #0e8f76 0%, #096352 100%)"
          >
            <span class="text-[11.5px] font-medium tracking-[0.04em] text-white/75">智能风控防护</span>
            <p class="mt-4 text-[15px] font-medium leading-snug tracking-[-0.015em]">
              跨任务限流协同、每日发送上限、坏代理自动切换与 AI 多变体防重改写。
            </p>
          </div>
        </div>
      </div>
    </div>

    <!-- 右侧 5 列：Double-Bezel 精工登录卡片 -->
    <div class="bezel-outer tile-reveal flex flex-col lg:col-span-5" style="animation-delay: 140ms">
      <div class="bezel-inner flex flex-1 flex-col justify-between p-7 sm:p-9">
        <div class="flex items-center justify-between">
          <span class="text-[12px] font-medium tracking-[0.03em] text-[var(--muted)]">
            WORKSPACE ACCESS
          </span>
          <button
            type="button"
            class="btn btn-sm hidden lg:inline-flex"
            :title="store.theme === 'dark' ? '切换浅色模式' : '切换暗色模式'"
            @click="toggleTheme"
          >
            <Sun v-if="store.theme === 'dark'" class="h-3.5 w-3.5 text-amber-400" />
            <Moon v-else class="h-3.5 w-3.5" />
            <span>{{ store.theme === 'dark' ? '浅色工作室' : '碳黑模式' }}</span>
          </button>
        </div>

        <div class="mx-auto my-10 w-full max-w-[360px]">
          <h2 class="text-[26px] font-bold tracking-[-0.03em] text-[var(--ink)]">欢迎回来</h2>
          <p class="mt-1.5 text-[13px] text-[var(--muted)]">
            使用管理员或团队子账号凭据进入控制台
          </p>

          <form class="mt-7 space-y-4" @submit.prevent="doLogin">
            <div>
              <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">登录账号</label>
              <input v-model="loginUser" class="input" autocomplete="username" required />
            </div>
            <div>
              <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">访问密码</label>
              <div class="relative">
                <input
                  v-model="loginPass"
                  :type="showPass ? 'text' : 'password'"
                  class="input !pr-10"
                  autocomplete="current-password"
                  placeholder="输入登录密码"
                  required
                />
                <button
                  type="button"
                  class="absolute right-2.5 top-1/2 -translate-y-1/2 rounded-md p-1 text-[var(--muted)] transition hover:text-[var(--ink)]"
                  :title="showPass ? '隐藏密码' : '显示密码'"
                  :aria-label="showPass ? '隐藏密码' : '显示密码'"
                  @click="showPass = !showPass"
                >
                  <EyeOff v-if="showPass" class="h-4 w-4" />
                  <Eye v-else class="h-4 w-4" />
                </button>
              </div>
            </div>
            <div
              v-if="loginError"
              class="flex items-center gap-2 rounded-[10px] border border-rose-500/20 bg-rose-500/10 px-3.5 py-2.5 text-xs font-medium text-rose-700 dark:text-rose-200"
            >
              <ShieldAlert class="h-4 w-4 shrink-0" />
              <span>{{ loginError }}</span>
            </div>

            <!-- Button-in-Button 旗舰主 CTA -->
            <button
              type="submit"
              class="btn btn-primary group mt-2 w-full justify-between !rounded-full !py-2 !pl-5 !pr-2 text-[13.5px] font-semibold"
              :disabled="loggingIn"
            >
              <span>{{ loggingIn ? '正在验证身份…' : '进入运营控制台' }}</span>
              <span
                class="inline-flex h-8 w-8 items-center justify-center rounded-full bg-white/15 transition-transform duration-200 group-hover:translate-x-0.5 group-hover:-translate-y-0.5 dark:bg-black/15"
              >
                <ArrowUpRight class="h-4 w-4" />
              </span>
            </button>
          </form>
        </div>

        <div class="flex items-center justify-between border-t border-[var(--line-subtle)] pt-4 text-[11.5px] text-[var(--muted)]">
          <span>登录失败自动触发 IP 限流</span>
          <span class="mono">HttpOnly · SameSite</span>
        </div>
      </div>
    </div>
  </div>
</template>
