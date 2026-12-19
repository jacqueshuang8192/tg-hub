<script setup lang="ts">
/**
 * 7×24 频道 / 群组实时搬运与 AI 洗稿转发工作台视图。
 *
 * 监听源频道/源群新帖（高水位持久化不重复搬运历史旧帖），支持关键词白名单、广告屏蔽词、
 * 顺序文本替换（如替换 @handle）、自动剥离外链水印、无痕复制转发、追加自有尾部文案以及 AI 自动洗稿。
 */
import { computed, ref } from 'vue'
import { FlaskConical, FolderOpen, Play, Repeat, Sparkles, Square, Trash2 } from 'lucide-vue-next'
import {
  api,
  statusBadgeClass,
  type BroadcastTarget,
  type TextReplacementRule,
} from '../api/client'
import TargetPickerModal from '../components/TargetPickerModal.vue'
import { askConfirm, store, toast } from '../stores/app'

const taskName = ref('')
const sourcePickerOpen = ref(false)
const targetPickerOpen = ref(false)
const sources = ref<BroadcastTarget[]>([])
const targets = ref<BroadcastTarget[]>([])

const pollIntervalSecs = ref(15)
const sendInterval = ref(3)
const sendIntervalMax = ref<number | string>(6)
const activeStart = ref('')
const activeEnd = ref('')

const includeKeywordsText = ref('')
const excludeKeywordsText = ref('广告\n赞助\n博彩')
const replacementsText = ref('')
const stripLinks = ref(false)
const dropAuthor = ref(true)
const noWebpage = ref(false)
const silent = ref(false)
const appendFooter = ref('')

const aiRewrite = ref(false)
const aiPrompt = ref('')
const launching = ref(false)

// 在线洗稿与过滤规则试跑预览状态
const showPreviewBox = ref(false)
const sampleText = ref('')
const previewBusy = ref(false)
const previewResult = ref<{
  passed: boolean
  modified: boolean
  output_text: string
  ai_used: boolean
  ai_error: string | null
  reason: string
} | null>(null)

async function runRelayPreview() {
  if (previewBusy.value) return
  if (!sampleText.value.trim()) return toast('请先粘贴一条源频道示例消息', 'error')
  previewBusy.value = true
  try {
    previewResult.value = await api.previewRelayPipeline({
      sample_text: sampleText.value,
      source_title: sources.value[0]?.group_title || '示例源频道',
      include_keywords: includeKeywordsText.value
        .split('\n')
        .map((s) => s.trim())
        .filter(Boolean),
      exclude_keywords: excludeKeywordsText.value
        .split('\n')
        .map((s) => s.trim())
        .filter(Boolean),
      replacements: parseReplacements(),
      strip_links: stripLinks.value,
      append_footer: appendFooter.value.trim(),
      ai_rewrite: aiRewrite.value,
      ai_prompt: aiPrompt.value.trim(),
    })
  } catch (e: any) {
    toast(e.message || '预览洗稿规则失败', 'error')
  } finally {
    previewBusy.value = false
  }
}

const relayTasks = computed(() => store.tasks.filter((t) => t.kind === 'channel_relay'))

function onPickSources(list: BroadcastTarget[]) {
  if (list.length === 0) {
    sources.value = []
    return
  }
  const primaryAcc = list[0].account_id
  const sameAcc = list.filter((g) => g.account_id === primaryAcc)
  if (sameAcc.length < list.length) {
    toast('多源实时监听需使用同一个读取账号，已自动保留首账号下的监听源', 'info')
  }
  sources.value = sameAcc.slice(0, 20)
}

function onPickTargets(list: BroadcastTarget[]) {
  targets.value = list.slice(0, 50)
}

function parseReplacements(): TextReplacementRule[] {
  const rules: TextReplacementRule[] = []
  for (const line of replacementsText.value.split('\n')) {
    const t = line.trim()
    if (!t) continue
    const idx = t.indexOf('=>')
    if (idx > 0) {
      const find = t.slice(0, idx).trim()
      const replace = t.slice(idx + 2).trim()
      if (find) rules.push({ find, replace })
    } else if (t.includes('->')) {
      const j = t.indexOf('->')
      const find = t.slice(0, j).trim()
      const replace = t.slice(j + 2).trim()
      if (find) rules.push({ find, replace })
    }
  }
  return rules
}

async function startRelay() {
  if (launching.value) return
  if (sources.value.length === 0) return toast('请先选择至少一个监听源频道或群组', 'error')
  if (targets.value.length === 0) return toast('请先选择至少一个搬运目标频道或群组', 'error')
  launching.value = true
  try {
    const task = await api.createRelayTask({
      name: taskName.value.trim() || undefined,
      sources: sources.value,
      targets: targets.value,
      poll_interval_secs: Math.max(5, Number(pollIntervalSecs.value) || 15),
      send_interval: Math.max(0, Number(sendInterval.value) || 3),
      send_interval_max:
        sendIntervalMax.value !== '' && Number(sendIntervalMax.value) > 0
          ? Number(sendIntervalMax.value)
          : null,
      include_keywords: includeKeywordsText.value
        .split('\n')
        .map((s) => s.trim())
        .filter(Boolean),
      exclude_keywords: excludeKeywordsText.value
        .split('\n')
        .map((s) => s.trim())
        .filter(Boolean),
      replacements: parseReplacements(),
      strip_links: stripLinks.value,
      append_footer: appendFooter.value.trim(),
      drop_author: dropAuthor.value,
      ai_rewrite: aiRewrite.value,
      ai_prompt: aiPrompt.value.trim(),
      no_webpage: noWebpage.value,
      silent: silent.value,
      active_start: activeStart.value.trim() || null,
      active_end: activeEnd.value.trim() || null,
    })
    toast('7×24 频道实时搬运任务已启动（已记录最新水位）', 'success')
    store.detailTaskId = task.id
    taskName.value = ''
  } catch (e: any) {
    toast(e.message || '启动频道搬运失败', 'error')
  } finally {
    launching.value = false
  }
}

async function stop(id: string) {
  await api.stopTask(id).catch((e) => toast(e.message, 'error'))
}
async function resume(id: string) {
  await api.resumeTask(id).catch((e) => toast(e.message, 'error'))
}
async function del(id: string) {
  const ok = await askConfirm({
    title: '删除频道搬运任务',
    message: '确定删除该搬运任务记录？不会撤回已搬运发布的消息。',
    confirmText: '确认删除',
    danger: true,
  })
  if (!ok) return
  await api.deleteTask(id).catch((e) => toast(e.message, 'error'))
}
</script>

<template>
  <div class="space-y-3.5">
    <div class="card space-y-4 p-5">
      <div class="flex flex-wrap items-start justify-between gap-3">
        <div class="min-w-0 flex-1">
          <div class="flex items-center gap-2">
            <Repeat class="h-4 w-4 text-[var(--accent)]" />
            <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">7×24 频道 / 群组实时搬运与 AI 洗稿</h3>
          </div>
          <p class="mt-0.5 text-xs text-[var(--muted)]">
            持续监听源频道/源群新帖（支持多图相册组与跨号媒体直传）；容器重启自动断点续传，支持无痕复制、外链剥离、品牌词替换与大模型自动洗稿翻译。
          </p>
        </div>
        <div class="flex shrink-0 items-center gap-2">
          <button type="button" class="btn" @click="showPreviewBox = !showPreviewBox">
            <FlaskConical class="h-3.5 w-3.5 text-[var(--accent)]" />
            {{ showPreviewBox ? '收起规则预览' : '测试过滤与洗稿' }}
          </button>
          <button class="btn btn-primary" :disabled="launching" @click="startRelay">
            <Play class="h-3.5 w-3.5" />
            {{ launching ? '启动中…' : '启动实时搬运' }}
          </button>
        </div>
      </div>

      <!-- 源与目标选择 -->
      <div class="grid grid-cols-1 gap-3 md:grid-cols-12">
        <div class="md:col-span-4">
          <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">任务名称（选填）</label>
          <input v-model="taskName" class="input" placeholder="例如：行情快讯频道自动搬运" />
        </div>
        <div class="md:col-span-4">
          <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">
            监听源频道 / 源群（同号最多 20 个）
          </label>
          <button type="button" class="btn w-full justify-between" @click="sourcePickerOpen = true">
            <span class="flex min-w-0 items-center gap-1.5 truncate">
              <FolderOpen class="h-3.5 w-3.5 shrink-0 text-[var(--muted)]" />
              <span class="truncate" :class="sources.length ? 'text-[var(--ink)]' : 'text-[var(--muted)]'">
                {{
                  sources.length === 0
                    ? '点击选择监听源频道…'
                    : sources.length === 1
                      ? `${sources[0].account_label} · ${sources[0].group_title}`
                      : `${sources[0].account_label} · 已选 ${sources.length} 个源`
                }}
              </span>
            </span>
            <span class="shrink-0 text-xs font-medium text-[var(--accent)]">选择</span>
          </button>
        </div>
        <div class="md:col-span-4">
          <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">
            发布目标频道 / 群组（支持多号多目标）
          </label>
          <button type="button" class="btn w-full justify-between" @click="targetPickerOpen = true">
            <span class="flex min-w-0 items-center gap-1.5 truncate">
              <FolderOpen class="h-3.5 w-3.5 shrink-0 text-[var(--muted)]" />
              <span class="truncate" :class="targets.length ? 'text-[var(--ink)]' : 'text-[var(--muted)]'">
                {{
                  targets.length === 0
                    ? '点击选择目标频道 / 群组…'
                    : targets.length === 1
                      ? `${targets[0].account_label} · ${targets[0].group_title}`
                      : `已选 ${targets.length} 个目标`
                }}
              </span>
            </span>
            <span class="shrink-0 text-xs font-medium text-[var(--accent)]">选择</span>
          </button>
        </div>
      </div>

      <!-- 节奏与值守窗口 -->
      <div class="grid grid-cols-2 gap-3 md:grid-cols-5">
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">轮询间隔（秒）</label>
          <input v-model.number="pollIntervalSecs" type="number" min="5" max="3600" class="input tabular-nums" />
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">多目标发送间隔（秒）</label>
          <input v-model.number="sendInterval" type="number" min="0" max="3600" class="input tabular-nums" />
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">随机上限（秒）</label>
          <input v-model="sendIntervalMax" type="number" min="0" max="3600" class="input tabular-nums" placeholder="固定" />
        </div>
        <div class="col-span-2">
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">活跃搬运时段（留空 7×24 全天）</label>
          <div class="flex items-center gap-1.5">
            <input v-model="activeStart" type="time" class="input !text-xs" />
            <span class="text-xs text-[var(--muted)]">~</span>
            <input v-model="activeEnd" type="time" class="input !text-xs" />
          </div>
        </div>
      </div>

      <!-- 关键词过滤 & 替换规则 -->
      <div class="grid grid-cols-1 gap-3 md:grid-cols-3">
        <div class="flex flex-col">
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
            关键词白名单（留空全搬，每行一个）
          </label>
          <textarea v-model="includeKeywordsText" rows="3" class="textarea mt-auto text-xs" placeholder="例如：&#10;BTC&#10;快讯"></textarea>
        </div>
        <div class="flex flex-col">
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
            广告 / 排除词（命中跳过，每行一个）
          </label>
          <textarea v-model="excludeKeywordsText" rows="3" class="textarea mt-auto text-xs" placeholder="广告&#10;赞助&#10;博彩"></textarea>
        </div>
        <div class="flex flex-col">
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
            顺序文本替换（旧词 => 新词，每行一条）
          </label>
          <textarea
            v-model="replacementsText"
            rows="3"
            class="textarea mono mt-auto text-xs"
            placeholder="@old_channel => @my_brand&#10;旧水印 => 自有品牌"
          ></textarea>
        </div>
      </div>

      <!-- 洗稿与发布选项 -->
      <div class="surface-muted space-y-3 rounded-[8px] p-3.5 text-xs">
        <div class="flex flex-wrap items-center gap-x-5 gap-y-2">
          <label class="flex cursor-pointer items-center gap-1.5 font-medium text-[var(--ink)]">
            <input v-model="dropAuthor" type="checkbox" />
            <span>无痕复制转发（隐藏原频道来源）</span>
          </label>
          <label class="flex cursor-pointer items-center gap-1.5 text-[var(--ink-secondary)]">
            <input v-model="stripLinks" type="checkbox" />
            <span>自动剥离原文外链与 @引流号</span>
          </label>
          <label class="flex cursor-pointer items-center gap-1.5 text-[var(--ink-secondary)]">
            <input v-model="noWebpage" type="checkbox" />
            <span>关闭网页卡片预览</span>
          </label>
          <label class="flex cursor-pointer items-center gap-1.5 text-[var(--ink-secondary)]">
            <input v-model="silent" type="checkbox" />
            <span>静默无提示音发送</span>
          </label>
          <label class="flex cursor-pointer items-center gap-1.5 font-semibold text-[var(--accent)]">
            <input v-model="aiRewrite" type="checkbox" />
            <Sparkles class="h-3.5 w-3.5" />
            <span>启用 AI 自动洗稿 / 跨语翻译</span>
          </label>
        </div>

        <div :class="aiRewrite ? 'grid grid-cols-1 gap-3 md:grid-cols-2' : ''">
          <div>
            <label class="mb-1 block text-[11.5px] font-medium text-[var(--ink-secondary)]">
              底部追加自有品牌/引流尾部（选填，支持 Spintax 与 <code v-pre>{{group_title}}</code>）
            </label>
            <input
              v-model="appendFooter"
              class="input !bg-[var(--surface)] text-xs"
              placeholder="例如：👇 商务合作请联系 @my_support"
            />
          </div>
          <div v-if="aiRewrite">
            <label class="mb-1 block text-[11.5px] font-medium text-[var(--accent)]">
              AI 洗稿 / 翻译指令（留空按默认频道编辑风格改写）
            </label>
            <input
              v-model="aiPrompt"
              class="input !bg-[var(--surface)] text-xs"
              placeholder="例如：将英文快讯精准翻译为简练中文财经播报，保留所有数字和币种符号"
            />
          </div>
        </div>
      </div>

      <!-- 在线过滤与洗稿规则模拟器 -->
      <div
        v-if="showPreviewBox"
        class="space-y-3 rounded-[8px] border border-[var(--accent-ring)] bg-[var(--accent-soft)]/35 p-4 text-xs"
      >
        <div class="flex flex-wrap items-center justify-between gap-2">
          <div class="flex items-center gap-1.5 font-semibold text-[var(--ink)]">
            <FlaskConical class="h-3.5 w-3.5 text-[var(--accent)]" />
            <span>在线试跑过滤、替换与 AI 洗稿效果（不触发真实发送）</span>
          </div>
          <button
            type="button"
            class="btn btn-primary btn-xs"
            :disabled="previewBusy || !sampleText.trim()"
            @click="runRelayPreview"
          >
            <Play class="h-3 w-3" />
            {{ previewBusy ? '试跑中…' : '运行模拟测试' }}
          </button>
        </div>
        <textarea
          v-model="sampleText"
          rows="3"
          class="textarea !bg-[var(--surface)] text-xs"
          placeholder="粘贴一条源频道原始消息，例如：BTC 突破 100000 美元！更多快讯关注 @old_channel https://t.me/old_channel"
        ></textarea>
        <div
          v-if="previewResult"
          class="space-y-2 rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface)] p-3"
        >
          <div class="flex flex-wrap items-center gap-2">
            <span class="badge" :class="previewResult.passed ? 'badge-green' : 'badge-amber'">
              {{ previewResult.passed ? '允许搬运' : '已拦截跳过' }}
            </span>
            <span v-if="previewResult.ai_used" class="badge badge-blue">已应用 AI 洗稿</span>
            <span class="text-[11.5px] text-[var(--muted)]">{{ previewResult.reason }}</span>
          </div>
          <div
            v-if="previewResult.ai_error"
            class="rounded bg-amber-50 px-2.5 py-1.5 text-[11px] text-amber-800 dark:bg-amber-500/15 dark:text-amber-200"
          >
            AI 洗稿未生效（已自动降级为规则洗稿输出）：{{ previewResult.ai_error }}
          </div>
          <pre
            v-if="previewResult.passed"
            class="max-h-48 overflow-y-auto whitespace-pre-wrap rounded bg-[var(--surface-alt)] p-2.5 text-xs text-[var(--ink)]"
          >{{ previewResult.output_text }}</pre>
        </div>
      </div>
    </div>

    <!-- 搬运任务列表 -->
    <div class="card overflow-hidden">
      <div class="flex items-center justify-between border-b border-[var(--line-subtle)] px-5 py-3.5">
        <h3 class="text-[14px] font-semibold text-[var(--ink)]">
          实时搬运任务 <span class="tabular-nums text-xs font-normal text-[var(--muted)]">({{ relayTasks.length }})</span>
        </h3>
      </div>
      <div class="table-wrap">
        <table class="data-table">
          <thead>
            <tr>
              <th>任务名称</th>
              <th>状态</th>
              <th>成功 / 失败 / 跳过</th>
              <th>倒计时 / 摘要</th>
              <th class="w-52 text-right">操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-if="relayTasks.length === 0">
              <td colspan="5" class="py-10 text-center text-xs text-[var(--muted)]">
                暂无频道搬运任务，选择源频道与目标频道后点击「启动实时搬运」。
              </td>
            </tr>
            <tr v-for="t in relayTasks" :key="t.id">
              <td class="font-medium text-[var(--ink)]">{{ t.name }}</td>
              <td><span class="badge" :class="statusBadgeClass(t.status)">{{ t.status }}</span></td>
              <td class="tabular-nums text-xs">
                <span class="font-semibold text-emerald-700 dark:text-emerald-400">{{ t.succeeded }}</span> /
                <span class="font-semibold text-rose-600 dark:text-rose-400">{{ t.failed }}</span> /
                <span class="text-amber-600 dark:text-amber-400">{{ t.skipped }}</span>
              </td>
              <td class="text-xs text-[var(--ink-secondary)]">
                {{ t.summary }}
                <span v-if="t.countdown" class="ml-1 tabular-nums font-medium text-[var(--accent)]">· {{ t.countdown }}</span>
              </td>
              <td class="text-right">
                <div class="inline-flex items-center gap-1.5">
                  <button class="btn btn-xs" @click="store.detailTaskId = t.id">明细</button>
                  <button
                    v-if="['执行中', '正在停止'].includes(t.status)"
                    class="btn btn-danger btn-xs"
                    @click="stop(t.id)"
                  >
                    <Square class="h-3 w-3" />
                    停止
                  </button>
                  <button v-else class="btn btn-primary btn-xs" @click="resume(t.id)">恢复</button>
                  <button
                    v-if="!['执行中', '正在停止'].includes(t.status)"
                    class="btn btn-ghost btn-xs"
                    @click="del(t.id)"
                  >
                    <Trash2 class="h-3 w-3" />
                  </button>
                </div>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
    </div>

    <TargetPickerModal
      :open="sourcePickerOpen"
      :single="false"
      :groups-only="false"
      :initial-targets="sources"
      title="选择监听源频道 / 群组（支持多选同号源）"
      @close="sourcePickerOpen = false"
      @confirm="onPickSources"
    />
    <TargetPickerModal
      :open="targetPickerOpen"
      :single="false"
      :groups-only="false"
      :initial-targets="targets"
      title="选择搬运发布的目标频道 / 群组（可跨账号多选）"
      @close="targetPickerOpen = false"
      @confirm="onPickTargets"
    />
  </div>
</template>
