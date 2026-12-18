<script setup lang="ts">
/**
 * 管理后台双栏看板登录页。
 *
 * 左侧展示产品能力概览与核心保障卡片，右侧提供管理员凭据登录表单与主题切换按钮。
 */
import { ref } from 'vue'
import { ArrowUpRight, Moon, Send, ShieldAlert, Sun } from 'lucide-vue-next'
import { api } from '../../api/client'
import { connectSse, refreshAll, store, toast, toggleTheme } from '../../stores/app'

const loginUser = ref('admin')
const loginPass = ref('')
const loginError = ref('')
const loggingIn = ref(false)

/** 提交管理员凭据，登录成功后初始化全局数据并建立 SSE 实时同步通道。 */
async function doLogin() {
  loginError.value = ''
  loggingIn.value = true
  try {
    const res = await api.login(loginUser.value, loginPass.value)
    store.authenticated = true
    store.username = res.username
    store.role = res.role || 'admin'
    store.isDefaultPassword = res.is_default_password
    loginPass.value = ''
    await refreshAll()
    connectSse()
    toast('已登录控制台', 'success')
  } catch (e: any) {
    loginError.value = e.message || '用户名或密码不正确'
  } finally {
    loggingIn.value = false
  }
}
</script>

<template>
  <!-- 双栏建筑式看板登录屏 -->
  <div class="grid min-h-dvh grid-cols-1 gap-2 bg-[var(--bg)] p-2 lg:grid-cols-12">
    <!-- 左侧 7 列：品牌主卡片 + 两块对比特性色块 -->
    <div class="flex flex-col gap-2 lg:col-span-7">
      <div class="card tile-reveal flex min-h-[260px] flex-1 flex-col justify-between p-7 sm:p-9">
        <div class="flex items-center justify-between">
          <div class="flex items-center gap-3">
            <div class="flex h-10 w-10 items-center justify-center rounded-[6px] bg-[var(--ink-field)] text-[var(--ink-field-text)]">
              <Send class="h-4.5 w-4.5" />
            </div>
            <span class="text-[14px] font-semibold tracking-tight text-[var(--ink)]">TG Panel</span>
          </div>
          <button
            class="btn btn-sm lg:hidden"
            :title="store.theme === 'dark' ? '切换浅色模式' : '切换暗色模式'"
            @click="toggleTheme"
          >
            <Sun v-if="store.theme === 'dark'" class="h-3.5 w-3.5" />
            <Moon v-else class="h-3.5 w-3.5" />
          </button>
        </div>

        <div class="mt-12">
          <h1 class="text-[38px] font-bold leading-[0.98] tracking-[-0.035em] text-[var(--ink)] sm:text-[54px]">
            电报运营控制台
          </h1>
          <p class="mt-4 max-w-lg text-[15px] leading-relaxed text-[var(--muted)]">
            Rust 原生异步服务端与独立数据卷持久化，面向多账号 Telegram 批量运营、群组同步与私信监控。
          </p>
        </div>
      </div>

      <div class="grid grid-cols-1 gap-2 sm:grid-cols-2">
        <div
          class="tile-reveal flex min-h-[168px] flex-col justify-between rounded-[6px] bg-[#0b0c0e] p-6 text-[#f7f8fa] dark:bg-[#1e232e]"
          style="animation-delay: 50ms"
        >
          <span class="text-[12.5px] font-medium opacity-65">离线持续执行</span>
          <p class="mt-4 text-[17px] font-medium leading-snug tracking-[-0.015em]">
            所有任务进度与私信去重账本均支持 SQLite / MySQL 实时落盘，关闭浏览器后后台持续运行。
          </p>
        </div>
        <div
          class="tile-reveal flex min-h-[168px] flex-col justify-between rounded-[6px] bg-[var(--accent)] p-6 text-white"
          style="animation-delay: 90ms"
        >
          <span class="text-[12.5px] font-medium opacity-80">限流与防重保护</span>
          <p class="mt-4 text-[17px] font-medium leading-snug tracking-[-0.015em]">
            跨任务共享单账号限流协调器、Spintax 话术随机化与随机抖动间隔，降低风控概率。
          </p>
        </div>
      </div>
    </div>

    <!-- 右侧 5 列：登录表单卡片 -->
    <div
      class="card tile-reveal flex flex-col justify-between p-7 sm:p-9 lg:col-span-5"
      style="animation-delay: 120ms"
    >
      <div class="flex items-center justify-between">
        <span class="text-[13px] font-medium text-[var(--muted)]">服务端管理入口</span>
        <button
          class="btn btn-sm hidden lg:inline-flex"
          :title="store.theme === 'dark' ? '切换浅色模式' : '切换暗色模式'"
          @click="toggleTheme"
        >
          <Sun v-if="store.theme === 'dark'" class="h-3.5 w-3.5" />
          <Moon v-else class="h-3.5 w-3.5" />
          <span>{{ store.theme === 'dark' ? '浅色' : '暗色' }}</span>
        </button>
      </div>

      <div class="mx-auto my-10 w-full max-w-[360px]">
        <h2 class="text-[24px] font-bold tracking-[-0.025em] text-[var(--ink)]">登录控制台</h2>
        <p class="mt-1.5 text-[13px] text-[var(--muted)]">输入管理员凭据进入任务调度面板</p>

        <form class="mt-6 space-y-4" @submit.prevent="doLogin">
          <div>
            <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">管理员账号</label>
            <input v-model="loginUser" class="input" autocomplete="username" required />
          </div>
          <div>
            <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">登录密码</label>
            <input
              v-model="loginPass"
              type="password"
              class="input"
              autocomplete="current-password"
              placeholder="输入登录密码"
              required
            />
          </div>
          <div
            v-if="loginError"
            class="flex items-center gap-2 rounded-[6px] bg-[#fae2e4] px-3 py-2.5 text-xs font-medium text-[#b4222f] dark:bg-rose-500/20 dark:text-rose-200"
          >
            <ShieldAlert class="h-4 w-4 shrink-0" />
            <span>{{ loginError }}</span>
          </div>
          <button
            type="submit"
            class="btn btn-accent w-full justify-between px-4 py-2.5 text-[13.5px] font-semibold"
            :disabled="loggingIn"
          >
            <span>{{ loggingIn ? '正在验证…' : '进入控制台' }}</span>
            <ArrowUpRight class="h-4 w-4" />
          </button>
        </form>
      </div>

      <div class="flex items-center justify-between text-[12px] text-[var(--muted)]">
        <span>登录失败自动触发 IP 限流保护</span>
        <span>单容器自托管</span>
      </div>
    </div>
  </div>
</template>
