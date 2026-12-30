<script setup lang="ts">
/**
 * 批量资料修改视图：支持多行姓名池、简介池（Spintax）、多头像池随机/轮询分配，以及随机用户名生成与预检。
 */
import { computed, onBeforeUnmount, ref, watch } from 'vue'
import { ChevronDown, Copy, Download, ImagePlus, Play, RotateCcw, Search, Shuffle, Sparkles, Square, Trash2, Upload, X } from 'lucide-vue-next'
import {
  accountLabel,
  api,
  canResumeTask,
  canRetryFailedTask,
  isAccountUnavailable,
  isTaskRunning,
  statusBadgeClass,
} from '../api/client'
import AppSelect from '../components/AppSelect.vue'
import AccountTagQuickSelect from '../components/accounts/AccountTagQuickSelect.vue'
import { useEscapeKey } from '../composables/useEscapeKey'
import { askConfirm, store, toast } from '../stores/app'
import {
  BUILTIN_PROFILE_AVATAR_PRESETS,
  type BuiltinAvatarPreset,
} from '../utils/avatarAssets'

const selectedIds = ref<Set<string>>(new Set())
const search = ref('')
const completenessFilter = ref<'all' | 'no_username' | 'no_about' | 'incomplete'>('all')
const showPersonaMenu = ref(false)

function isBareAccountName(rawName?: string): boolean {
  const s = (rawName || '').trim()
  if (!s) return true
  return /^[+\d\s()-]+$/.test(s)
}

function isAccountProfileIncomplete(a: { name?: string; username?: string; about?: string | null }): boolean {
  return !a.username?.trim() || !(a.about || '').trim() || isBareAccountName(a.name)
}

const profileAuditCounts = computed(() => {
  let noUsername = 0
  let noAbout = 0
  let incomplete = 0
  let healthyIncomplete = 0
  for (const a of store.accounts) {
    const missU = !a.username?.trim()
    const missA = !(a.about || '').trim()
    const missN = isBareAccountName(a.name)
    if (missU) noUsername += 1
    if (missA) noAbout += 1
    if (missU || missA || missN) {
      incomplete += 1
      if (!isAccountUnavailable(a.status)) healthyIncomplete += 1
    }
  }
  return { noUsername, noAbout, incomplete, healthyIncomplete }
})

function selectHealthyIncompleteAccounts() {
  const list = store.accounts.filter(
    (a) => !isAccountUnavailable(a.status) && isAccountProfileIncomplete(a),
  )
  if (list.length === 0) {
    return toast('当前所有可用账号的姓名、@用户名与简介均已齐备', 'success')
  }
  selectedIds.value = new Set(list.map((a) => a.id))
  if (list.some((a) => !a.username?.trim())) enableUsername.value = true
  if (list.some((a) => !(a.about || '').trim())) enableAbout.value = true
  if (list.some((a) => isBareAccountName(a.name))) enableName.value = true
  toast(
    `已勾选 ${list.length} 个资料残缺可用号，并自动勾选需补全的资料模块`,
    'success',
  )
}

useEscapeKey(
  () => showPersonaMenu.value,
  () => {
    showPersonaMenu.value = false
  },
)

function consumePreselectedProfileAccounts() {
  const handoff = store.preselectedAccounts
  if (!handoff || handoff.target !== 'profile') return
  store.preselectedAccounts = null
  const valid = new Set(store.accounts.map((a) => a.id))
  const picked = handoff.ids.filter((id) => valid.has(id))
  if (picked.length > 0) {
    selectedIds.value = new Set(picked)
    toast(`已从账号管理带入 ${picked.length} 个账号`, 'success')
  }
}
consumePreselectedProfileAccounts()
watch(
  () => store.preselectedAccounts,
  () => consumePreselectedProfileAccounts(),
)

const enableName = ref(false)
const namePoolMode = ref(false)
const firstName = ref('')
const lastName = ref('')
const namePoolText = ref('')

const enableAbout = ref(false)
const aboutPoolMode = ref(false)
const about = ref('')
const aboutPoolText = ref('')

const enableAvatar = ref(false)
const clearOldAvatars = ref(false)
const uploadedAvatars = ref<{ path: string; preview: string }[]>([])
const uploadingAvatar = ref(false)
const randomizeOrder = ref(true)

const enableUsername = ref(false)
const prefix = ref(store.settings?.username_prefix || 'tg')
const length = ref(store.settings?.username_length || 10)
const suffixMode = ref<'digits' | 'alnum'>(store.settings?.username_suffix || 'digits')
const usernameRuleTouched = ref(false)
const candidates = ref<Record<string, string>>({})
const checkTaskId = ref<string | null>(null)
const generating = ref(false)
const applying = ref(false)
const taskName = ref('')
const intervalSecs = ref<number>(store.settings?.account_interval ?? 5)
const intervalTouched = ref(false)
const taskActionBusyId = ref('')
// AI 批量人设生成器
const aiPersonaOpen = ref(false)
const aiPersonaStyle = ref('海外跨境商务')
const aiPersonaLang = ref('英文 / 国际化')
const aiPersonaCount = ref<number>(10)
const aiPersonaInstruction = ref('')
const aiPersonaMode = ref<'append' | 'replace'>('append')
const aiPersonaBusy = ref(false)
const AI_PERSONA_PRESETS: { label: string; style: string; lang: string }[] = [
  { label: '海外商务', style: '海外跨境商务 / BD 经理', lang: '英文 / 国际化' },
  { label: 'Web3 玩家', style: 'Web3 / 加密社区活跃投资者与开发者', lang: '英文为主' },
  { label: '跨境客服', style: '专业耐心、亲和力强的跨境电商客服顾问', lang: '中英双语' },
  { label: '欧美日常', style: '欧美真实普通生活用户（摄影、旅行、咖啡、科技）', lang: '纯英文' },
  { label: '东南亚日常', style: '东南亚本地真实年轻用户', lang: '英文 / 东南亚常见姓名' },
  { label: '中文真实用户', style: '自然真实的中文互联网/外贸从业者', lang: '简体中文' },
]

async function runGenerateAiPersonas() {
  if (aiPersonaBusy.value) return
  const count = Math.max(1, Math.min(30, Math.round(Number(aiPersonaCount.value) || 10)))
  aiPersonaCount.value = count
  aiPersonaBusy.value = true
  try {
    const res = await api.generateAiPersonas({
      style: aiPersonaStyle.value.trim(),
      language: aiPersonaLang.value.trim(),
      count,
      instruction: aiPersonaInstruction.value.trim(),
    })
    if (isUnmounted) return
    const namesBlock = (res.name_lines || []).join('\n')
    const aboutsBlock = (res.about_lines || []).join('\n')
    if (namesBlock) {
      poolGen.name++
      enableName.value = true
      namePoolMode.value = true
      namePoolText.value =
        aiPersonaMode.value === 'replace' || !namePoolText.value.trim()
          ? namesBlock
          : `${namePoolText.value.trim()}\n${namesBlock}`
    }
    if (aboutsBlock) {
      poolGen.about++
      enableAbout.value = true
      aboutPoolMode.value = true
      aboutPoolText.value =
        aiPersonaMode.value === 'replace' || !aboutPoolText.value.trim()
          ? aboutsBlock
          : `${aboutPoolText.value.trim()}\n${aboutsBlock}`
    }
    toast(
      `AI 已生成 ${res.count} 组拟真人设并${aiPersonaMode.value === 'replace' ? '覆盖' : '追加'}填入姓名库与简介库`,
      'success',
    )
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || 'AI 生成人设池失败', 'error')
  } finally {
    if (!isUnmounted) aiPersonaBusy.value = false
  }
}
let generateSeq = 0
let isUnmounted = false
const activeReaders = new Set<FileReader>()
const poolGen = { name: 0, about: 0 }

onBeforeUnmount(() => {
  isUnmounted = true
  generateSeq += 1
  for (const r of activeReaders) {
    try {
      r.abort()
    } catch {
      /* ignore */
    }
  }
  activeReaders.clear()
})

const personaPoolImportInput = ref<HTMLInputElement | null>(null)

function exportPersonaPoolJson() {
  const nameLines = namePoolText.value
    .split('\n')
    .map((s) => s.trim())
    .filter(Boolean)
  const aboutLines = aboutPoolText.value
    .split('\n')
    .map((s) => s.trim())
    .filter(Boolean)
  if (nameLines.length === 0 && aboutLines.length === 0) {
    return toast('当前姓名池和简介池均为空，无法导出', 'info')
  }
  const payload = {
    version: 1,
    exported_at: new Date().toISOString(),
    name_lines: nameLines,
    about_lines: aboutLines,
  }
  const blob = new Blob([JSON.stringify(payload, null, 2)], {
    type: 'application/json;charset=utf-8',
  })
  const url = URL.createObjectURL(blob)
  const a = document.createElement('a')
  a.href = url
  a.download = `asp-personas-${new Date().toISOString().slice(0, 10).replace(/-/g, '')}.json`
  document.body.appendChild(a)
  a.click()
  document.body.removeChild(a)
  setTimeout(() => URL.revokeObjectURL(url), 1000)
  toast(`已导出人设池（${nameLines.length} 条姓名 + ${aboutLines.length} 条简介）`, 'success')
}

async function handleImportPersonaPoolJson(ev: Event) {
  const input = ev.target as HTMLInputElement
  const file = input.files?.[0]
  input.value = ''
  if (!file || aiPersonaBusy.value || applying.value) return
  if (file.size > 2 * 1024 * 1024) {
    return toast('人设池 JSON 文件不能超过 2 MB', 'error')
  }
  try {
    const raw = JSON.parse(await file.text())
    if (isUnmounted) return
    const names = Array.isArray(raw?.name_lines)
      ? raw.name_lines.map((s: any) => String(s ?? '').trim()).filter(Boolean)
      : []
    const abouts = Array.isArray(raw?.about_lines)
      ? raw.about_lines.map((s: any) => String(s ?? '').trim()).filter(Boolean)
      : []
    if (names.length === 0 && abouts.length === 0) {
      return toast('JSON 文件中未找到有效的 name_lines 或 about_lines', 'error')
    }
    if (names.length > 0) {
      poolGen.name++
      enableName.value = true
      namePoolMode.value = true
      namePoolText.value = names.join('\n')
    }
    if (abouts.length > 0) {
      poolGen.about++
      enableAbout.value = true
      aboutPoolMode.value = true
      aboutPoolText.value = abouts.join('\n')
    }
    toast(`已导入人设池（${names.length} 条姓名 + ${abouts.length} 条简介）`, 'success')
  } catch (e: any) {
    toast(e?.message || '解析人设池 JSON 失败', 'error')
  }
}

function clearPoolText(kind: 'name' | 'about') {
  poolGen[kind]++
  if (kind === 'name') namePoolText.value = ''
  else aboutPoolText.value = ''
}

/** 当账号列表更新（如 SSE 推送删号）时，自动裁剪已失效的勾选 ID 与候选用户名。 */
watch(
  () => store.accounts,
  (accs) => {
    if (accs.length === 0 && !store.authenticated) return
    const valid = new Set(accs.map((a) => a.id))
    let changed = false
    const next = new Set<string>()
    for (const id of selectedIds.value) {
      if (valid.has(id)) next.add(id)
      else changed = true
    }
    if (changed) selectedIds.value = next
    for (const id of Object.keys(candidates.value)) {
      if (!valid.has(id)) delete candidates.value[id]
    }
  },
)

watch(
  () => store.settings,
  (s) => {
    if (s && !usernameRuleTouched.value) {
      prefix.value = s.username_prefix || 'tg'
      length.value = s.username_length || 10
      suffixMode.value = s.username_suffix || 'digits'
    }
    if (s && !intervalTouched.value && typeof s.account_interval === 'number') {
      intervalSecs.value = s.account_interval
    }
  },
  { immediate: true },
)

const filteredAccounts = computed(() => {
  const q = search.value.trim().toLowerCase()
  return store.accounts.filter((a) => {
    if (completenessFilter.value === 'no_username' && Boolean(a.username?.trim())) return false
    if (completenessFilter.value === 'no_about' && Boolean((a.about || '').trim())) return false
    if (completenessFilter.value === 'incomplete' && !isAccountProfileIncomplete(a)) return false
    if (!q) return true
    return (
      a.phone.toLowerCase().includes(q) ||
      a.name.toLowerCase().includes(q) ||
      a.username.toLowerCase().includes(q) ||
      a.remark.toLowerCase().includes(q) ||
      (a.tags || []).some((t) => t.toLowerCase().includes(q))
    )
  })
})

const checkTask = computed(() =>
  checkTaskId.value ? store.tasks.find((t) => t.id === checkTaskId.value) || null : null,
)
const checkResults = computed<Record<string, { username: string; ok: boolean; note: string }>>(
  () => checkTask.value?.stats?.results || {},
)

watch(checkResults, (res) => {
  for (const [aid, info] of Object.entries(res)) {
    if (info?.username) candidates.value[aid] = info.username
  }
})

function selectAllFilteredHealthy() {
  const healthy = filteredAccounts.value.filter((a) => !isAccountUnavailable(a.status))
  if (healthy.length === 0) {
    return toast('当前筛选结果中没有健康可用账号（已自动跳过登录失效与疑似冻结账号）', 'info')
  }
  selectedIds.value = new Set(healthy.map((a) => a.id))
}

function toggle(id: string) {
  const next = new Set(selectedIds.value)
  if (next.has(id)) next.delete(id)
  else next.add(id)
  selectedIds.value = next
}

const namePoolCount = computed(
  () => namePoolText.value.split('\n').map((s) => s.trim()).filter(Boolean).length,
)
const namePoolDuplicateCount = computed(() => {
  const lines = namePoolText.value.split('\n').map((s) => s.trim()).filter(Boolean)
  const unique = new Set(lines.map((s) => s.toLowerCase()))
  return Math.max(0, lines.length - unique.size)
})
const aboutPoolCount = computed(
  () => aboutPoolText.value.split('\n').map((s) => s.trim()).filter(Boolean).length,
)
const aboutPoolDuplicateCount = computed(() => {
  const lines = aboutPoolText.value.split('\n').map((s) => s.trim()).filter(Boolean)
  const unique = new Set(lines.map((s) => s.toLowerCase()))
  return Math.max(0, lines.length - unique.size)
})

function dedupPoolText(kind: 'name' | 'about') {
  const raw = kind === 'name' ? namePoolText.value : aboutPoolText.value
  const lines = raw.split('\n').map((s) => s.trim()).filter(Boolean)
  const seen = new Set<string>()
  const unique: string[] = []
  for (const l of lines) {
    const k = l.toLowerCase()
    if (!seen.has(k)) {
      seen.add(k)
      unique.push(l)
    }
  }
  const removed = lines.length - unique.length
  poolGen[kind]++
  if (kind === 'name') namePoolText.value = unique.join('\n')
  else aboutPoolText.value = unique.join('\n')
  toast(
    removed > 0
      ? `已去重并保留 ${unique.length} 条${kind === 'name' ? '姓名' : '简介'}素材（移除 ${removed} 条重复）`
      : '素材库暂无重复行',
    removed > 0 ? 'success' : 'info',
  )
}

function trimAboutPoolTo70() {
  const lines = aboutPoolText.value.split('\n').map((s) => s.trim()).filter(Boolean)
  let trimmedCount = 0
  const next = lines.map((l) => {
    const chars = Array.from(l)
    if (chars.length <= 70) return l
    trimmedCount += 1
    return chars.slice(0, 70).join('').trimEnd()
  })
  poolGen.about++
  aboutPoolText.value = next.join('\n')
  toast(
    trimmedCount > 0
      ? `已将 ${trimmedCount} 条超长简介智能裁剪至 ≤70 字（兼容普通号上限）`
      : '全部简介均已在 70 字以内',
    trimmedCount > 0 ? 'success' : 'info',
  )
}
const aboutCharCount = computed(() => Array.from(about.value).length)
const aboutPoolOver70Count = computed(
  () =>
    aboutPoolText.value
      .split('\n')
      .map((s) => s.trim())
      .filter((s) => Array.from(s).length > 70).length,
)
const aboutPoolOver200Count = computed(
  () =>
    aboutPoolText.value
      .split('\n')
      .map((s) => s.trim())
      .filter((s) => Array.from(s).length > 200).length,
)
const showAllocationPreview = ref(false)
const profileAllocationPreview = computed(() => {
  const accs = store.accounts.filter((a) => selectedIds.value.has(a.id)).slice(0, 12)
  if (accs.length === 0) return []
  const names = namePoolText.value.split('\n').map((s) => s.trim()).filter(Boolean)
  const abouts = aboutPoolText.value.split('\n').map((s) => s.trim()).filter(Boolean)
  const avatars = uploadedAvatars.value
  return accs.map((a, idx) => {
    let nextName = '不变'
    if (enableName.value) {
      if (namePoolMode.value) {
        nextName =
          names.length === 0
            ? '（姓名库为空）'
            : randomizeOrder.value
              ? `随机自 ${names.length} 条（如：${names[idx % names.length]}）`
              : names[idx % names.length]
      } else {
        const joined = [firstName.value.trim(), lastName.value.trim()].filter(Boolean).join(' ')
        nextName = joined || '（未填姓名）'
      }
    }
    let nextAbout = '不变'
    let aboutOver70 = false
    if (enableAbout.value) {
      if (aboutPoolMode.value) {
        if (abouts.length === 0) {
          nextAbout = '（简介库为空）'
        } else {
          const sample = abouts[idx % abouts.length]
          aboutOver70 = Array.from(sample).length > 70
          nextAbout = randomizeOrder.value ? `随机自 ${abouts.length} 条（如：${sample}）` : sample
        }
      } else {
        const val = about.value.trim()
        aboutOver70 = Array.from(val).length > 70
        nextAbout = val || '（清空简介）'
      }
    }
    let nextAvatarPreview = ''
    let nextAvatarLabel = '不变'
    if (enableAvatar.value) {
      if (avatars.length > 0) {
        const av = avatars[idx % avatars.length]
        nextAvatarPreview = av.preview
        nextAvatarLabel = randomizeOrder.value && avatars.length > 1 ? `随机 ${avatars.length} 图` : `图 #${(idx % avatars.length) + 1}`
      } else if (clearOldAvatars.value) {
        nextAvatarLabel = '清空旧头像'
      } else {
        nextAvatarLabel = '（未上传图）'
      }
    }
    let nextUsername = '不变'
    if (enableUsername.value) {
      const cand = candidates.value[a.id]
      nextUsername = cand ? `@${cand.replace(/^@+/, '')}` : `随机 (${prefix.value || 'tg'}...)`
    }
    return {
      account: a,
      nextName,
      nextAbout,
      aboutOver70,
      nextAvatarPreview,
      nextAvatarLabel,
      nextUsername,
    }
  })
})

const profileEstimateLabel = computed(() => {
  const n = selectedIds.value.size
  if (n === 0) return ''
  const iv = Math.max(0, Math.min(86400, Math.round(Number(intervalSecs.value) || 0)))
  const totalSecs = Math.max(0, (n - 1) * iv) + n * 2
  if (totalSecs < 60) return `预计约 ${totalSecs} 秒`
  if (totalSecs < 3600) return `预计约 ${Math.ceil(totalSecs / 60)} 分钟`
  return `预计约 ${(totalSecs / 3600).toFixed(1)} 小时`
})

function onLoadPoolFile(kind: 'name' | 'about', e: Event) {
  const input = e.target as HTMLInputElement
  const f = input.files?.[0]
  if (!f) return
  if (f.size > 1024 * 1024) {
    input.value = ''
    return toast('文本资料库文件不能超过 1 MB', 'error')
  }
  const gen = ++poolGen[kind]
  const reader = new FileReader()
  activeReaders.add(reader)
  reader.onload = () => {
    activeReaders.delete(reader)
    if (isUnmounted || gen !== poolGen[kind]) return
    const raw = typeof reader.result === 'string' ? reader.result.replace(/^\uFEFF/, '') : ''
    const lines = raw
      .split(/\r?\n/)
      .map((s) => s.trim())
      .filter(Boolean)
    if (lines.length === 0) {
      toast(`文件「${f.name}」中未读取到有效文本行`, 'error')
      return
    }
    const targetRef = kind === 'name' ? namePoolText : aboutPoolText
    targetRef.value = targetRef.value.trim()
      ? `${targetRef.value.trim()}\n${lines.join('\n')}`
      : lines.join('\n')
    toast(`已载入 ${lines.length} 条${kind === 'name' ? '姓名' : '简介'}素材（${f.name}）`, 'success')
  }
  reader.onerror = () => {
    activeReaders.delete(reader)
    if (isUnmounted || gen !== poolGen[kind]) return
    toast(`读取素材文件「${f.name}」失败，请确认文件可读`, 'error')
  }
  reader.onabort = () => {
    activeReaders.delete(reader)
  }
  reader.readAsText(f)
  input.value = ''
}

const exampleUsername = computed(() => {
  const p = (prefix.value.trim() || 'abc').toLowerCase()
  const rem = Math.max(1, (length.value || 10) - p.length)
  const pool = suffixMode.value === 'digits' ? '1234567890' : 'a1b2c3d4e5'
  let s = ''
  for (let i = 0; i < rem; i++) s += pool[i % pool.length]
  return `@${p}${s}`
})

async function onUploadAvatars(e: Event) {
  const input = e.target as HTMLInputElement
  const files = Array.from(input.files || [])
  if (files.length === 0 || uploadingAvatar.value) {
    input.value = ''
    return
  }
  const remaining = Math.max(0, 500 - uploadedAvatars.value.length)
  if (remaining === 0) {
    input.value = ''
    return toast('批量轮换头像库最多支持 500 张图片，请先移除旧图再上传', 'info')
  }
  const batch = files.slice(0, Math.min(20, remaining))
  const oversized = batch.find((f) => f.size > 20 * 1024 * 1024)
  if (oversized) {
    input.value = ''
    return toast(`头像文件「${oversized.name}」超过 20 MB 上限`, 'error')
  }
  uploadingAvatar.value = true
  try {
    let uploadedCount = 0
    for (const f of batch) {
      if (isUnmounted) break
      const fd = new FormData()
      fd.append('file', f, f.name)
      const res = await api.uploadAvatar(fd)
      if (isUnmounted) break
      uploadedAvatars.value.push({ path: res.path, preview: res.preview_data_url })
      enableAvatar.value = true
      uploadedCount++
    }
    if (isUnmounted) return
    const clipped =
      files.length > batch.length ? `（单批最多 20 张且总库上限 500 张，已忽略其余 ${files.length - batch.length} 张）` : ''
    toast(`已上传 ${uploadedCount} 张头像（自动裁切为正方形 JPEG，多图自动分发防关联）${clipped}`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '头像上传失败', 'error')
  } finally {
    input.value = ''
    if (!isUnmounted) {
      uploadingAvatar.value = false
    }
  }
}

/** 将内置精工 3D WebP 头像转换为标准 JPEG Blob 并复用官方上传接口加入当前头像分发池。 */
async function uploadPresetAvatarBlob(preset: BuiltinAvatarPreset): Promise<void> {
  const resp = await fetch(preset.url)
  if (!resp.ok) throw new Error(`加载内置头像「${preset.label}」失败`)
  const blob = await resp.blob()
  const imgUrl = URL.createObjectURL(blob)
  let jpegBlob: Blob = blob
  try {
    const img = await new Promise<HTMLImageElement>((resolve, reject) => {
      const el = new Image()
      el.onload = () => resolve(el)
      el.onerror = () => reject(new Error('解码内置头像失败'))
      el.src = imgUrl
    })
    const canvas = document.createElement('canvas')
    canvas.width = img.naturalWidth || 512
    canvas.height = img.naturalHeight || 512
    const ctx = canvas.getContext('2d')
    if (ctx) {
      ctx.drawImage(img, 0, 0, canvas.width, canvas.height)
      const encoded = await new Promise<Blob | null>((resolve) =>
        canvas.toBlob((b) => resolve(b), 'image/jpeg', 0.92),
      )
      if (encoded) jpegBlob = encoded
    }
  } finally {
    URL.revokeObjectURL(imgUrl)
  }
  const fd = new FormData()
  fd.append('file', jpegBlob, `${preset.id}.jpg`)
  const res = await api.uploadAvatar(fd)
  if (isUnmounted) return
  uploadedAvatars.value.push({ path: res.path, preview: res.preview_data_url })
  enableAvatar.value = true
}

async function importBuiltinAvatarPresets(presets: ReadonlyArray<BuiltinAvatarPreset>) {
  if (uploadingAvatar.value || presets.length === 0) return
  const remaining = Math.max(0, 500 - uploadedAvatars.value.length)
  if (remaining === 0) {
    return toast('批量轮换头像库已达 500 张上限，请先移除部分旧图', 'info')
  }
  const batch = presets.slice(0, remaining)
  uploadingAvatar.value = true
  try {
    let ok = 0
    for (const p of batch) {
      if (isUnmounted) break
      await uploadPresetAvatarBlob(p)
      ok += 1
    }
    if (!isUnmounted && ok > 0) {
      toast(`已从内置精工头像库导入 ${ok} 张 512×512 高清头像至分发池`, 'success')
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '导入内置头像失败', 'error')
  } finally {
    if (!isUnmounted) uploadingAvatar.value = false
  }
}

async function generateAndCheck() {
  if (generating.value) return
  const ids = Array.from(selectedIds.value)
  if (ids.length === 0) return toast('请先勾选要修改的账号', 'error')
  const rawLen = Number(length.value)
  if (!Number.isFinite(rawLen) || rawLen < 5 || rawLen > 32) {
    return toast('用户名总长度需在 5–32 之间', 'error')
  }
  const safeLen = Math.floor(rawLen)
  const seq = ++generateSeq
  // 先清空旧检测任务引用，避免旧 SSE checkResults 在新批次请求期间覆盖新候选或显示误导「可用」标记
  checkTaskId.value = null
  generating.value = true
  try {
    const gen = await api.generateUsernames(ids, {
      prefix: prefix.value.trim(),
      length: safeLen,
      suffix_mode: suffixMode.value,
    })
    if (isUnmounted || seq !== generateSeq) return
    candidates.value = gen.candidates
    const task = await api.checkUsernames(ids, gen.candidates, {
      prefix: prefix.value.trim(),
      length: safeLen,
      suffix_mode: suffixMode.value,
    })
    if (isUnmounted || seq !== generateSeq) return
    checkTaskId.value = task.id
    toast('已生成候选用户名并启动在线可用性检测', 'success')
  } catch (e: any) {
    if (!isUnmounted && seq === generateSeq) toast(e?.message || '生成或检测候选用户名失败', 'error')
  } finally {
    if (!isUnmounted && seq === generateSeq) generating.value = false
  }
}

async function startApply() {
  if (applying.value || generating.value) return
  if (uploadingAvatar.value) return toast('头像正在上传处理中，请稍候完成后再提交', 'info')
  const ids = Array.from(selectedIds.value)
  if (ids.length === 0) return toast('请先勾选账号', 'error')

  const nameLines = namePoolText.value
    .split('\n')
    .map((s) => s.trim())
    .filter(Boolean)
  const aboutLines = aboutPoolText.value
    .split('\n')
    .map((s) => s.trim())
    .filter(Boolean)

  const plan: Record<string, any> = {
    first_name: enableName.value && !namePoolMode.value ? firstName.value.trim() : null,
    last_name: enableName.value && !namePoolMode.value ? lastName.value.trim() : '',
    first_names: enableName.value && namePoolMode.value ? nameLines : [],
    about: enableAbout.value && !aboutPoolMode.value ? about.value : null,
    abouts: enableAbout.value && aboutPoolMode.value ? aboutLines : [],
    avatar_path: enableAvatar.value ? uploadedAvatars.value[0]?.path || null : null,
    avatar_paths: enableAvatar.value ? uploadedAvatars.value.map((a) => a.path) : [],
    clear_old_avatars: enableAvatar.value && clearOldAvatars.value,
    randomize_order: randomizeOrder.value,
    usernames: {},
  }
  if (!enableName.value && !enableAbout.value && !enableAvatar.value && !enableUsername.value) {
    return toast('请至少勾选一项要修改的资料（姓名 / 简介 / 头像 / 用户名）', 'error')
  }
  if (enableName.value) {
    if (namePoolMode.value && nameLines.length === 0) {
      return toast('已开启多行姓名库，请至少录入一条姓名素材', 'error')
    }
    if (namePoolMode.value && nameLines.some((s) => Array.from(s).length > 128)) {
      return toast('多行姓名库中存在超过 128 字符的条目，请精简后再提交', 'error')
    }
    if (
      namePoolMode.value &&
      nameLines.some((s) => {
        const sep = s.indexOf('|')
        return sep >= 0 && !s.slice(0, sep).trim()
      })
    ) {
      return toast('多行姓名库存在仅含「| 姓氏」而名字为空的条目，请补全名字后再提交', 'error')
    }
    if (!namePoolMode.value && !firstName.value.trim()) {
      return toast('已勾选修改姓名，请填写名字（Telegram 不允许空名字）', 'error')
    }
    if (!namePoolMode.value && Array.from(firstName.value.trim()).length > 128) {
      return toast('名字长度不能超过 128 字符', 'error')
    }
    if (!namePoolMode.value && Array.from(lastName.value.trim()).length > 128) {
      return toast('姓氏长度不能超过 128 字符', 'error')
    }
  }
  if (enableAbout.value && !aboutPoolMode.value && aboutCharCount.value > 200) {
    return toast('统一简介模板长度超过 200 字上限，请精简后再提交（普通号限 70 字，大会员 140 字）', 'error')
  }
  if (enableAbout.value && aboutPoolMode.value && aboutLines.length === 0) {
    return toast('已开启多行简介库，请至少录入一条简介素材', 'error')
  }
  if (enableAbout.value && aboutPoolMode.value && aboutPoolOver200Count.value > 0) {
    return toast(`多行简介库中有 ${aboutPoolOver200Count.value} 条超过 200 字上限，请精简后再提交`, 'error')
  }
  if (enableAvatar.value && uploadedAvatars.value.length === 0 && !clearOldAvatars.value) {
    return toast('已勾选头像模块，请上传新头像或勾选「清理历史旧头像」', 'error')
  }
  if (enableUsername.value) {
    let skippedUnavailable = 0
    for (const id of ids) {
      const cand = candidates.value[id]
      if (!cand) continue
      const chk = checkResults.value[id]
      if (chk && chk.username === cand && chk.ok === false) {
        skippedUnavailable += 1
        continue
      }
      plan.usernames[id] = cand
    }
    if (Object.keys(plan.usernames).length === 0) {
      return toast(
        skippedUnavailable > 0
          ? '所选账号的候选用户名检测均不可用，请重新点击“生成并在线检测可用性”'
          : '已勾选用户名修改，请先点击“生成并在线检测可用性”',
        'error',
      )
    }
  }

  const clearHint =
    enableAvatar.value && clearOldAvatars.value
      ? '\n• 已开启「清理历史旧头像」：将先删除账号相册内所有旧头像后再上传新头像（若未传新图则仅清空头像）'
      : ''
  const rawIvVal = intervalSecs.value as number | string
  if (rawIvVal === '' || rawIvVal === null || rawIvVal === undefined) {
    return toast('请填写账号间隔时间（0–86400 秒）', 'error')
  }
  const parsedIv = Number(rawIvVal)
  if (!Number.isFinite(parsedIv) || parsedIv < 0 || parsedIv > 86400) {
    return toast('账号间隔需在 0–86400 秒之间', 'error')
  }
  const iv = Math.floor(parsedIv)
  const customName = taskName.value.trim()
  applying.value = true
  try {
    const ok = await askConfirm({
      title: '确认批量修改资料',
      message: `即将修改所选的 ${ids.length} 个 Telegram 账号资料（账号间隔 ${iv} 秒）。\n\n已启用的多行资料库/多头像池将按「${randomizeOrder.value ? '随机抽样' : '顺序轮换'}」分配给各账号防同质化，未勾选项目保持原样。${clearHint}`,
      confirmText: '确认执行修改',
    })
    if (!ok || isUnmounted) return
    const aliveIds = new Set(store.accounts.map((a) => a.id))
    const liveIds = ids.filter((id) => aliveIds.has(id))
    if (liveIds.length === 0) {
      toast('所选账号均已被移除，批量改资料已取消', 'info')
      return
    }
    if (enableUsername.value && plan.usernames) {
      const prunedUsernames: Record<string, string> = {}
      for (const id of liveIds) {
        if (plan.usernames[id]) prunedUsernames[id] = plan.usernames[id]
      }
      plan.usernames = prunedUsernames
      if (
        !enableName.value &&
        !enableAbout.value &&
        !enableAvatar.value &&
        Object.keys(prunedUsernames).length === 0
      ) {
        toast('剩余存活账号没有可用的候选用户名，已取消提交', 'info')
        return
      }
    }
    const task = await api.applyProfile(liveIds, plan, iv, customName || undefined)
    if (isUnmounted) return
    taskName.value = ''
    toast('已启动批量修改资料任务', 'success')
    store.detailTaskId = task.id
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '启动批量修改资料失败', 'error')
  } finally {
    if (!isUnmounted) applying.value = false
  }
}

const profileTasks = computed(() =>
  store.tasks.filter((t) => t.kind === 'profile_edit' || t.kind === 'username_check').slice(0, 12),
)

async function stopProfileTask(id: string) {
  if (taskActionBusyId.value) return
  taskActionBusyId.value = id
  try {
    await api.stopTask(id)
    if (!isUnmounted) toast('已发送停止信号', 'info')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '停止任务失败', 'error')
  } finally {
    if (!isUnmounted) taskActionBusyId.value = ''
  }
}

async function resumeProfileTask(id: string) {
  if (taskActionBusyId.value) return
  taskActionBusyId.value = id
  try {
    await api.resumeTask(id)
    if (!isUnmounted) toast('任务已恢复执行（已处理项自动跳过）', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '恢复任务失败', 'error')
  } finally {
    if (!isUnmounted) taskActionBusyId.value = ''
  }
}

async function retryFailedProfileTask(id: string) {
  if (taskActionBusyId.value) return
  taskActionBusyId.value = id
  try {
    const t = await api.retryFailedTask(id)
    if (isUnmounted) return
    toast('已启动仅重跑失败账号', 'success')
    store.detailTaskId = t.id
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '重跑失败项失败', 'error')
  } finally {
    if (!isUnmounted) taskActionBusyId.value = ''
  }
}

async function cloneProfileTask(id: string) {
  if (taskActionBusyId.value) return
  taskActionBusyId.value = id
  try {
    const t = await api.cloneTask(id)
    if (isUnmounted) return
    toast('已复刻该资料任务并启动新批次', 'success')
    store.detailTaskId = t.id
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '克隆任务失败', 'error')
  } finally {
    if (!isUnmounted) taskActionBusyId.value = ''
  }
}

async function deleteProfileTask(id: string) {
  if (taskActionBusyId.value) return
  taskActionBusyId.value = id
  try {
    const ok = await askConfirm({
      title: '删除任务记录',
      message: '确定删除此资料修改/用户名检测任务记录？已修改的账号资料不受影响。',
      confirmText: '确认删除',
      danger: true,
    })
    if (!ok || isUnmounted) return
    await api.deleteTask(id)
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '删除任务失败', 'error')
  } finally {
    if (!isUnmounted) taskActionBusyId.value = ''
  }
}
</script>

<template>
  <div class="grid grid-cols-1 gap-3.5 xl:grid-cols-12">
    <!-- Left: Account Selector -->
    <div class="card flex flex-col p-5 xl:col-span-5">
      <div class="flex items-center justify-between gap-2">
        <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">
          选择账号 <span class="tabular-nums text-xs font-normal text-[var(--muted)]">（已选 {{ selectedIds.size }}）</span>
        </h3>
        <div class="flex gap-1.5">
          <button class="btn btn-xs" title="优先全选当前列表中的健康可用账号" @click="selectAllFilteredHealthy">全选可用</button>
          <button class="btn btn-ghost btn-xs" @click="selectedIds = new Set()">清空</button>
        </div>
      </div>

      <div class="relative mt-3">
        <Search class="pointer-events-none absolute left-3 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
        <input
          v-model="search"
          class="input !pl-8 !pr-8"
          placeholder="搜索手机号 / 姓名 / 用户名 / 备注 / 标签…"
        />
        <button
          v-if="search"
          type="button"
          class="absolute right-2 top-1/2 -translate-y-1/2 rounded p-0.5 text-[var(--muted)] hover:text-[var(--ink)]"
          title="清除搜索词"
          @click="search = ''"
        >
          <X class="h-3.5 w-3.5" />
        </button>
      </div>
      <div class="mt-2">
        <AccountTagQuickSelect @select-ids="(ids) => (selectedIds = new Set(ids))" />
      </div>

      <!-- 裸号 / 资料完整度智能诊断筛选栏 -->
      <div
        v-if="store.accounts.length > 0"
        class="mt-2.5 flex flex-wrap items-center justify-between gap-1.5 rounded-[7px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/75 px-2.5 py-2 text-[11px]"
      >
        <div class="flex flex-wrap items-center gap-1">
          <button
            type="button"
            class="cursor-pointer rounded px-2 py-0.5 font-medium transition"
            :class="
              completenessFilter === 'all'
                ? 'bg-[var(--ink-field)] text-[var(--ink-field-text)]'
                : 'bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--ink)]'
            "
            @click="completenessFilter = 'all'"
          >
            全部 ({{ store.accounts.length }})
          </button>
          <button
            type="button"
            class="cursor-pointer rounded px-2 py-0.5 font-medium transition tabular-nums"
            :class="
              completenessFilter === 'incomplete'
                ? 'bg-amber-500 text-white'
                : 'bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--ink)]'
            "
            title="筛选缺少 @用户名、缺少个人简介或姓名为空/纯数字的裸号"
            @click="completenessFilter = 'incomplete'"
          >
            残缺裸号 ({{ profileAuditCounts.incomplete }})
          </button>
          <button
            type="button"
            class="cursor-pointer rounded px-2 py-0.5 font-medium transition tabular-nums"
            :class="
              completenessFilter === 'no_username'
                ? 'bg-[var(--ink-field)] text-[var(--ink-field-text)]'
                : 'bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--ink)]'
            "
            @click="completenessFilter = 'no_username'"
          >
            无用户名 ({{ profileAuditCounts.noUsername }})
          </button>
          <button
            type="button"
            class="cursor-pointer rounded px-2 py-0.5 font-medium transition tabular-nums"
            :class="
              completenessFilter === 'no_about'
                ? 'bg-[var(--ink-field)] text-[var(--ink-field-text)]'
                : 'bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--ink)]'
            "
            @click="completenessFilter = 'no_about'"
          >
            无简介 ({{ profileAuditCounts.noAbout }})
          </button>
        </div>
        <button
          v-if="profileAuditCounts.healthyIncomplete > 0"
          type="button"
          class="cursor-pointer font-semibold text-[var(--accent)] hover:underline"
          title="一键勾选所有健康可用的资料残缺号，并自动开启右侧需补全模块"
          @click="selectHealthyIncompleteAccounts"
        >
          一键勾选补全 ({{ profileAuditCounts.healthyIncomplete }})
        </button>
      </div>

      <div class="mt-3 max-h-[560px] flex-1 space-y-1.5 overflow-y-auto pr-1">
        <div
          v-if="filteredAccounts.length === 0"
          class="flex flex-col items-center justify-center gap-2 py-12 text-center text-xs text-[var(--muted)]"
        >
          <span>
            {{
              store.accounts.length === 0
                ? '暂无可选账号，请先在「账号管理」导入'
                : `未找到匹配「${search.trim()}」的账号`
            }}
          </span>
          <button v-if="search.trim()" type="button" class="btn btn-xs" @click="search = ''">
            清空搜索
          </button>
        </div>
        <label
          v-for="a in filteredAccounts"
          :key="a.id"
          class="flex cursor-pointer items-center justify-between rounded-[6px] px-3 py-2.5 text-xs transition-colors"
          :class="[
            selectedIds.has(a.id)
              ? 'bg-[var(--accent-soft)]'
              : 'bg-[var(--surface-alt)] hover:bg-[var(--surface-hover)]',
            isAccountUnavailable(a.status) && !selectedIds.has(a.id) ? 'opacity-55' : '',
          ]"
          :title="isAccountUnavailable(a.status) ? `${a.status}账号建议先修复或体检后再修改资料` : undefined"
        >
          <div class="flex min-w-0 items-center gap-2.5">
            <input type="checkbox" :checked="selectedIds.has(a.id)" @change="toggle(a.id)" />
            <div class="min-w-0">
              <div class="truncate font-semibold text-[var(--ink)]">{{ accountLabel(a) }}</div>
              <div class="mt-0.5 flex flex-wrap items-center gap-1 text-[var(--muted)]">
                <span>{{ a.name || '未读姓名' }} · <span class="mono">{{ a.username ? '@' + a.username : '无用户名' }}</span></span>
                <span
                  v-if="!(a.about || '').trim()"
                  class="rounded bg-amber-500/15 px-1 text-[10px] font-medium text-amber-800 dark:text-amber-300"
                >
                  缺简介
                </span>
              </div>
              <div v-if="candidates[a.id]" class="mono mt-0.5 text-[var(--accent)]">
                候选：@{{ candidates[a.id] }}
                <span
                  v-if="checkResults[a.id] && checkResults[a.id].username === candidates[a.id]"
                  class="ml-1 font-sans font-semibold"
                  :class="checkResults[a.id].ok ? 'text-emerald-700 dark:text-emerald-400' : 'text-rose-600 dark:text-rose-400'"
                >
                  ({{ checkResults[a.id].ok ? '可用' : checkResults[a.id].note }})
                </span>
              </div>
            </div>
          </div>
          <span class="badge shrink-0" :class="statusBadgeClass(a.status)">{{ a.status }}</span>
        </label>
      </div>
    </div>

    <!-- Right: Modification Fields with Anti-Homogeneity Random Pools -->
    <div class="space-y-2 xl:col-span-7">
      <div class="card space-y-3 p-5">
        <div class="flex flex-wrap items-center justify-between gap-2">
          <div>
            <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">配置资料修改方案（支持防同质化随机资料库）</h3>
            <p class="mt-0.5 text-xs text-[var(--muted)]">可统一修改，也可开启多行姓名库、简介库与多头像图库随机分发给每个账号。</p>
          </div>
          <div class="flex flex-wrap items-center gap-2">
            <button
              type="button"
              class="btn btn-xs"
              :class="aiPersonaOpen ? 'btn-primary' : ''"
              @click="aiPersonaOpen = !aiPersonaOpen"
            >
              <Sparkles class="h-3.5 w-3.5" />
              AI 批量生成人设池
            </button>
            <div class="relative">
              <button
                type="button"
                class="btn btn-xs"
                @click.stop="showPersonaMenu = !showPersonaMenu"
              >
                <Download class="h-3 w-3" />
                <span>人设池</span>
                <ChevronDown class="h-3 w-3 opacity-65" />
              </button>
              <div v-if="showPersonaMenu" class="fixed inset-0 z-20" @click="showPersonaMenu = false"></div>
              <div
                v-if="showPersonaMenu"
                class="absolute right-0 z-30 mt-1 w-40 overflow-hidden rounded-[9px] border border-[var(--line)] bg-[var(--surface)] p-1 text-xs shadow-lg"
              >
                <button
                  type="button"
                  class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                  @click="showPersonaMenu = false; exportPersonaPoolJson()"
                >
                  <Download class="h-3.5 w-3.5 text-[var(--muted)]" />
                  <span>导出人设池 JSON</span>
                </button>
                <button
                  type="button"
                  class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                  @click="showPersonaMenu = false; personaPoolImportInput?.click()"
                >
                  <Upload class="h-3.5 w-3.5 text-[var(--muted)]" />
                  <span>导入人设池 JSON</span>
                </button>
              </div>
            </div>
            <input
              ref="personaPoolImportInput"
              type="file"
              accept="application/json,.json"
              class="hidden"
              @change="handleImportPersonaPoolJson"
            />
            <label class="flex cursor-pointer items-center gap-1.5 rounded-[5px] bg-[var(--surface-alt)] px-2.5 py-1.5 text-xs font-medium text-[var(--ink-secondary)]">
              <input type="checkbox" v-model="randomizeOrder" />
              <Shuffle class="h-3.5 w-3.5 text-[var(--accent)]" />
              <span>随机分配</span>
            </label>
          </div>
        </div>

        <!-- AI 批量人设生成器 -->
        <div
          v-if="aiPersonaOpen"
          class="space-y-2.5 rounded-[6px] border border-[var(--accent)]/25 bg-[var(--accent-soft)]/45 p-3.5 text-xs"
        >
          <div class="flex flex-wrap items-center justify-between gap-2">
            <div class="flex items-center gap-1.5 font-semibold text-[var(--ink)]">
              <Sparkles class="h-3.5 w-3.5 text-[var(--accent)]" />
              <span>AI 拟真人设池生成器</span>
              <span class="font-normal text-[11px] text-[var(--muted)]">自动生成差异化姓名 + ≤70 字简介并填入下方资料库</span>
            </div>
            <button type="button" class="btn btn-ghost btn-xs" @click="aiPersonaOpen = false">
              <X class="h-3.5 w-3.5" />
            </button>
          </div>
          <div class="flex flex-wrap items-center gap-1.5">
            <span class="text-[11px] text-[var(--muted)]">快捷风格：</span>
            <button
              v-for="p in AI_PERSONA_PRESETS"
              :key="p.label"
              type="button"
              class="rounded-[4px] border border-[var(--line)] bg-[var(--surface)] px-2 py-0.5 text-[11px] text-[var(--ink-secondary)] hover:border-[var(--accent)] hover:text-[var(--accent)]"
              @click="aiPersonaStyle = p.style; aiPersonaLang = p.lang"
            >
              {{ p.label }}
            </button>
          </div>
          <div class="grid grid-cols-1 gap-2 sm:grid-cols-12">
            <div class="sm:col-span-5">
              <label class="mb-1 block text-[11px] text-[var(--muted)]">人设风格 / 行业</label>
              <input v-model="aiPersonaStyle" class="input !py-1.5 text-xs" placeholder="如：海外商务 / Web3 社区 / 真实日常" />
            </div>
            <div class="sm:col-span-4">
              <label class="mb-1 block text-[11px] text-[var(--muted)]">语言与地区风格</label>
              <input v-model="aiPersonaLang" class="input !py-1.5 text-xs" placeholder="如：英文 / 东南亚 / 简体中文" />
            </div>
            <div class="sm:col-span-3">
              <label class="mb-1 block text-[11px] text-[var(--muted)]">生成数量 (1–30)</label>
              <input
                v-model.number="aiPersonaCount"
                type="number"
                min="1"
                max="30"
                class="input !py-1.5 text-xs tabular-nums"
              />
            </div>
          </div>
          <div class="flex flex-wrap items-center gap-2">
            <input
              v-model="aiPersonaInstruction"
              class="input min-w-[200px] flex-1 !py-1.5 text-xs"
              placeholder="可选补充要求，如：偏年轻化、带少量职场/生活 emoji、禁止出现币圈词…"
            />
            <div class="segmented">
              <button
                type="button"
                class="segmented-btn !py-1 !text-[11px]"
                :class="aiPersonaMode === 'append' ? 'segmented-btn-active' : ''"
                @click="aiPersonaMode = 'append'"
              >
                追加
              </button>
              <button
                type="button"
                class="segmented-btn !py-1 !text-[11px]"
                :class="aiPersonaMode === 'replace' ? 'segmented-btn-active' : ''"
                @click="aiPersonaMode = 'replace'"
              >
                覆盖
              </button>
            </div>
            <button
              type="button"
              class="btn btn-primary btn-xs"
              :disabled="aiPersonaBusy"
              @click="runGenerateAiPersonas"
            >
              <Sparkles class="h-3.5 w-3.5" :class="aiPersonaBusy ? 'animate-spin' : ''" />
              {{ aiPersonaBusy ? 'AI 生成中…' : `生成 ${aiPersonaCount} 组人设` }}
            </button>
          </div>
        </div>

        <!-- Name -->
        <div
          class="rounded-[6px] p-4 transition-colors"
          :class="enableName ? 'bg-[var(--accent-soft)]/55' : 'bg-[var(--surface-alt)]'"
        >
          <div class="flex flex-wrap items-center justify-between gap-2">
            <label class="flex cursor-pointer items-center gap-2 text-[13.5px] font-semibold text-[var(--ink)]">
              <input type="checkbox" v-model="enableName" />
              修改姓名
            </label>
            <div v-if="enableName" class="segmented">
              <button
                type="button"
                class="segmented-btn !py-0.5 !text-[11px]"
                :class="!namePoolMode ? 'segmented-btn-active' : ''"
                @click="namePoolMode = false"
              >
                统一姓名 / Spintax
              </button>
              <button
                type="button"
                class="segmented-btn !py-0.5 !text-[11px]"
                :class="namePoolMode ? 'segmented-btn-active' : ''"
                @click="namePoolMode = true"
              >
                多行姓名库分发
              </button>
            </div>
          </div>
          <div v-if="enableName && !namePoolMode" class="mt-3 grid grid-cols-1 gap-2.5 sm:grid-cols-2">
            <input v-model="firstName" class="input" placeholder="名字（支持 {Alex|Eric|Leo} 随机）" />
            <input v-model="lastName" class="input" placeholder="姓氏（选填，留空清除原姓氏）" />
          </div>
          <div v-else-if="enableName" class="mt-3 space-y-1.5">
            <div class="flex flex-wrap items-center justify-between gap-2 text-[11px] text-[var(--muted)]">
              <span>
                已录入 <strong class="tabular-nums text-[var(--ink)]">{{ namePoolCount }}</strong> 条姓名素材（支持「名 | 姓」格式）
                <span v-if="namePoolDuplicateCount > 0" class="ml-1 font-medium text-amber-600 dark:text-amber-400">
                  · 重复 {{ namePoolDuplicateCount }} 条
                </span>
              </span>
              <div class="flex items-center gap-1.5">
                <button
                  v-if="namePoolDuplicateCount > 0"
                  type="button"
                  class="btn btn-xs text-[var(--accent)]"
                  @click="dedupPoolText('name')"
                >
                  一键去重
                </button>
                <label class="btn btn-xs cursor-pointer">
                  <Upload class="h-3 w-3" />
                  载入 TXT
                  <input type="file" accept=".txt,.csv,text/plain" class="hidden" @change="(e) => onLoadPoolFile('name', e)" />
                </label>
                <button v-if="namePoolText.trim()" type="button" class="btn btn-ghost btn-xs" @click="clearPoolText('name')">清空</button>
              </div>
            </div>
            <textarea
              v-model="namePoolText"
              rows="3"
              class="textarea text-xs"
              placeholder="每行一个姓名，可用 | 分隔名与姓：&#10;Alex | Chen&#10;Sophia | Lin&#10;Daniel&#10;Elena | Wang"
            ></textarea>
          </div>
        </div>

        <!-- Bio -->
        <div
          class="rounded-[6px] p-4 transition-colors"
          :class="enableAbout ? 'bg-[var(--accent-soft)]/55' : 'bg-[var(--surface-alt)]'"
        >
          <div class="flex flex-wrap items-center justify-between gap-2">
            <label class="flex cursor-pointer items-center gap-2 text-[13.5px] font-semibold text-[var(--ink)]">
              <input type="checkbox" v-model="enableAbout" />
              修改简介（Bio）
            </label>
            <div v-if="enableAbout" class="segmented">
              <button
                type="button"
                class="segmented-btn !py-0.5 !text-[11px]"
                :class="!aboutPoolMode ? 'segmented-btn-active' : ''"
                @click="aboutPoolMode = false"
              >
                统一简介 / Spintax
              </button>
              <button
                type="button"
                class="segmented-btn !py-0.5 !text-[11px]"
                :class="aboutPoolMode ? 'segmented-btn-active' : ''"
                @click="aboutPoolMode = true"
              >
                多行简介库分发
              </button>
            </div>
          </div>
          <div v-if="enableAbout && !aboutPoolMode" class="mt-3 space-y-1">
            <textarea
              v-model="about"
              rows="2"
              class="textarea"
              placeholder="输入统一简介（支持 {词A|词B} 随机）；留空表示清空简介（普通号限 70 字）"
            ></textarea>
            <div class="flex items-center justify-between text-[11px] tabular-nums">
              <span class="text-[var(--muted)]">含 Spintax 模板时按展开后实际字数计算</span>
              <span
                :class="
                  aboutCharCount > 140
                    ? 'font-semibold text-rose-600 dark:text-rose-400'
                    : aboutCharCount > 70
                      ? 'font-medium text-amber-600 dark:text-amber-400'
                      : 'text-[var(--muted)]'
                "
              >
                {{ aboutCharCount }} / 70 字（大会员 140 · 模板上限 200）
              </span>
            </div>
          </div>
          <div v-else-if="enableAbout" class="mt-3 space-y-1.5">
            <div class="flex flex-wrap items-center justify-between gap-2 text-[11px] text-[var(--muted)]">
              <span>
                已录入 <strong class="tabular-nums text-[var(--ink)]">{{ aboutPoolCount }}</strong> 条简介素材（普通号每条建议 ≤ 70 字）
                <span
                  v-if="aboutPoolOver200Count > 0"
                  class="ml-1 font-semibold text-rose-600 dark:text-rose-400"
                >
                  · 其中 {{ aboutPoolOver200Count }} 条超过 200 字提交上限
                </span>
                <span
                  v-else-if="aboutPoolOver70Count > 0"
                  class="ml-1 font-medium text-amber-600 dark:text-amber-400"
                >
                  · 其中 {{ aboutPoolOver70Count }} 条超过 70 字
                </span>
                <span
                  v-if="aboutPoolDuplicateCount > 0"
                  class="ml-1 font-medium text-amber-600 dark:text-amber-400"
                >
                  · 重复 {{ aboutPoolDuplicateCount }} 条
                </span>
              </span>
              <div class="flex flex-wrap items-center gap-1.5">
                <button
                  v-if="aboutPoolDuplicateCount > 0"
                  type="button"
                  class="btn btn-xs text-[var(--accent)]"
                  @click="dedupPoolText('about')"
                >
                  一键去重
                </button>
                <button
                  v-if="aboutPoolOver70Count > 0"
                  type="button"
                  class="btn btn-xs text-amber-700 dark:text-amber-300"
                  title="将所有超过 70 字的简介裁剪至普通号可安全提交的 70 字以内"
                  @click="trimAboutPoolTo70"
                >
                  裁剪 ≤70 字
                </button>
                <label class="btn btn-xs cursor-pointer">
                  <Upload class="h-3 w-3" />
                  载入 TXT
                  <input type="file" accept=".txt,.csv,text/plain" class="hidden" @change="(e) => onLoadPoolFile('about', e)" />
                </label>
                <button v-if="aboutPoolText.trim()" type="button" class="btn btn-ghost btn-xs" @click="clearPoolText('about')">清空</button>
              </div>
            </div>
            <textarea
              v-model="aboutPoolText"
              rows="3"
              class="textarea text-xs"
              placeholder="每行一条独立简介，自动分配给不同账号防关联：&#10;Digital nomad & crypto builder&#10;Web3 product researcher&#10;Coffee, travel, and open source"
            ></textarea>
          </div>
        </div>

        <!-- Multi-Avatar Gallery Pool -->
        <div
          class="rounded-[6px] p-4 transition-colors"
          :class="enableAvatar ? 'bg-[var(--accent-soft)]/55' : 'bg-[var(--surface-alt)]'"
        >
          <label class="flex cursor-pointer items-center gap-2 text-[13.5px] font-semibold text-[var(--ink)]">
            <input type="checkbox" v-model="enableAvatar" />
            修改头像（支持上传多张头像图库随机分发）
          </label>
          <div v-if="enableAvatar" class="mt-3 space-y-2.5">
            <label
              class="flex cursor-pointer items-start gap-2 rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface)] px-3 py-2 text-xs text-[var(--ink-secondary)]"
            >
              <input type="checkbox" v-model="clearOldAvatars" class="mt-0.5" />
              <div>
                <div class="font-medium text-[var(--ink)]">先清理账号全部历史旧头像（防回收号/二手号头像历史穿帮）</div>
                <div class="mt-0.5 text-[11px] text-[var(--muted)]">
                  自动删除当前账号头像相册中的全部旧图后再上传新头像；不上传新图时也可单独用于清空账号头像。
                </div>
              </div>
            </label>
            <div class="flex flex-wrap items-center gap-2.5">
              <div
                v-for="(av, idx) in uploadedAvatars"
                :key="av.path"
                class="relative h-16 w-16 shrink-0 overflow-hidden rounded-[6px] bg-[var(--surface)]"
              >
                <img :src="av.preview" alt="头像预览" class="h-full w-full object-cover" />
                <button
                  type="button"
                  class="absolute right-0.5 top-0.5 inline-flex h-4 w-4 items-center justify-center rounded bg-black/65 text-white"
                  @click="uploadedAvatars.splice(idx, 1)"
                >
                  <X class="h-2.5 w-2.5" />
                </button>
              </div>
              <label class="dropzone flex min-w-[200px] flex-1 cursor-pointer flex-col justify-center px-4 py-3.5">
                <span class="flex items-center gap-1.5 text-xs font-medium text-[var(--ink-secondary)]">
                  <ImagePlus class="h-4 w-4 text-[var(--muted)]" />
                  {{ uploadingAvatar ? '正在上传并居中裁切…' : '选择单张或多张头像（PNG / JPG / WebP）' }}
                </span>
                <span class="mt-0.5 text-[11px] text-[var(--muted)]">
                  已传 {{ uploadedAvatars.length }} 张 · 自动居中裁切为正方形 JPEG，多图按账号自动分发
                </span>
                <input type="file" multiple accept="image/*" class="hidden" :disabled="uploadingAvatar" @change="onUploadAvatars" />
              </label>
            </div>

            <!-- 内置精工 3D 工作室头像素材包（点击即可一键装入分发池，省去外部找图） -->
            <div class="rounded-[7px] border border-[var(--line-subtle)] bg-[var(--surface)] p-2.5">
              <div class="mb-2 flex flex-wrap items-center justify-between gap-2">
                <span class="text-[11px] font-medium text-[var(--ink-secondary)]">
                  内置精工 3D 工作室头像库（点击单张加入或一键全套导入）
                </span>
                <button
                  type="button"
                  class="btn btn-xs"
                  :disabled="uploadingAvatar"
                  @click="importBuiltinAvatarPresets(BUILTIN_PROFILE_AVATAR_PRESETS)"
                >
                  <Sparkles class="h-3 w-3 text-[var(--accent)]" />
                  一键导入全部 {{ BUILTIN_PROFILE_AVATAR_PRESETS.length }} 张
                </button>
              </div>
              <div class="flex flex-wrap gap-2">
                <button
                  v-for="preset in BUILTIN_PROFILE_AVATAR_PRESETS"
                  :key="preset.id"
                  type="button"
                  class="group flex flex-col items-center gap-1 rounded-[7px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-1.5 transition hover:border-[var(--accent)] disabled:opacity-50"
                  :disabled="uploadingAvatar"
                  :title="`点击将「${preset.label}」加入本次头像分发池`"
                  @click="importBuiltinAvatarPresets([preset])"
                >
                  <img
                    :src="preset.url"
                    :alt="preset.label"
                    draggable="false"
                    class="h-11 w-11 rounded-[6px] object-cover ring-1 ring-black/8 transition-transform group-hover:scale-105 dark:ring-white/10"
                  />
                  <span class="max-w-[68px] truncate text-[10px] text-[var(--muted)] group-hover:text-[var(--ink)]">
                    {{ preset.label.split(' · ')[0] }}
                  </span>
                </button>
              </div>
            </div>
          </div>
        </div>

        <!-- Username -->
        <div
          class="rounded-[6px] p-4 transition-colors"
          :class="enableUsername ? 'bg-[var(--accent-soft)]/55' : 'bg-[var(--surface-alt)]'"
        >
          <label class="flex cursor-pointer items-center gap-2 text-[13.5px] font-semibold text-[var(--ink)]">
            <input type="checkbox" v-model="enableUsername" />
            用户名 · 批量随机生成
          </label>
          <div v-if="enableUsername" class="mt-3 space-y-3">
            <div class="grid grid-cols-1 gap-2.5 sm:grid-cols-3">
              <div>
                <label class="mb-1 block text-xs text-[var(--muted)]">固定前缀（纯字母）</label>
                <input v-model="prefix" class="input mono" placeholder="abc" @input="usernameRuleTouched = true" />
              </div>
              <div>
                <label class="mb-1 block text-xs text-[var(--muted)]">总长度（5–32）</label>
                <input
                  v-model.number="length"
                  type="number"
                  min="5"
                  max="32"
                  class="input tabular-nums"
                  @input="usernameRuleTouched = true"
                />
              </div>
              <div>
                <label class="mb-1 block text-xs text-[var(--muted)]">随机字符池</label>
                <AppSelect
                  v-model="suffixMode"
                  :options="[
                    { value: 'digits', label: '纯数字后缀' },
                    { value: 'alnum', label: '字母 + 数字' },
                  ]"
                  @update:model-value="usernameRuleTouched = true"
                />
              </div>
            </div>
            <div class="flex flex-wrap items-center justify-between gap-2 text-xs">
              <span class="text-[var(--muted)]">
                生成示例：<code class="mono font-semibold text-[var(--ink)]">{{ exampleUsername }}</code>
              </span>
              <button class="btn btn-sm" :disabled="generating" @click="generateAndCheck">
                <Sparkles class="h-3.5 w-3.5" />
                {{ generating ? '生成检测中…' : '生成并在线检测可用性' }}
              </button>
            </div>
          </div>
        </div>

        <div class="flex flex-wrap items-end justify-between gap-3 border-t border-[var(--line-subtle)] pt-3">
          <div class="flex flex-wrap items-center gap-3">
            <label class="flex items-center gap-1.5 text-xs text-[var(--ink-secondary)]">
              <span class="shrink-0">任务名称</span>
              <input
                v-model="taskName"
                class="input !w-44"
                maxlength="80"
                placeholder="选填，如：新号换装批1"
              />
            </label>
            <label class="flex items-center gap-1.5 text-xs text-[var(--ink-secondary)]">
              <span class="shrink-0">账号间隔</span>
              <input
                v-model.number="intervalSecs"
                type="number"
                min="0"
                max="86400"
                class="input tabular-nums !w-20"
                @input="intervalTouched = true"
              />
              <span>秒</span>
            </label>
          </div>
          <div class="flex flex-wrap items-center gap-2">
            <span v-if="profileEstimateLabel" class="badge badge-gray tabular-nums">
              {{ profileEstimateLabel }}
            </span>
            <button
              v-if="selectedIds.size > 0 && (enableName || enableAbout || enableAvatar || enableUsername)"
              type="button"
              class="btn btn-sm"
              @click="showAllocationPreview = !showAllocationPreview"
            >
              {{ showAllocationPreview ? '收起改前预览' : `预览逐号分配 (${Math.min(selectedIds.size, 12)})` }}
            </button>
            <button class="btn btn-primary" :disabled="selectedIds.size === 0 || applying || uploadingAvatar || generating" @click="startApply">
              {{ applying ? '提交中…' : `开始批量修改资料（${selectedIds.size} 个账号）` }}
            </button>
          </div>
        </div>

        <!-- 改前逐号分配预览表（确认不刷错主力号） -->
        <div
          v-if="showAllocationPreview && profileAllocationPreview.length > 0"
          class="space-y-2 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3 text-xs"
        >
          <div class="flex flex-wrap items-center justify-between gap-2">
            <span class="font-semibold text-[var(--ink)]">
              改前逐号分配预演（展示前 {{ profileAllocationPreview.length }} / {{ selectedIds.size }} 个已选账号）
            </span>
            <span class="text-[11px] text-[var(--muted)]">
              {{ randomizeOrder ? '当前为随机乱序模式，运行期按池随机抽取' : '当前为顺序轮询模式，按下列对应项执行' }}
            </span>
          </div>
          <div class="max-h-56 overflow-auto rounded border border-[var(--line-subtle)] bg-[var(--surface)]">
            <table class="w-full text-left text-[11.5px]">
              <thead class="bg-[var(--surface-alt)] text-[11px] text-[var(--muted)]">
                <tr>
                  <th class="px-2.5 py-1.5">目标账号</th>
                  <th v-if="enableName" class="px-2.5 py-1.5">新姓名</th>
                  <th v-if="enableAbout" class="px-2.5 py-1.5">新简介</th>
                  <th v-if="enableAvatar" class="px-2.5 py-1.5">新头像</th>
                  <th v-if="enableUsername" class="px-2.5 py-1.5">新用户名</th>
                </tr>
              </thead>
              <tbody class="divide-y divide-[var(--line-subtle)]">
                <tr v-for="row in profileAllocationPreview" :key="row.account.id">
                  <td class="px-2.5 py-1.5 font-medium text-[var(--ink)]">
                    {{ accountLabel(row.account) }}
                  </td>
                  <td v-if="enableName" class="max-w-[160px] truncate px-2.5 py-1.5 text-[var(--ink-secondary)]">
                    {{ row.nextName }}
                  </td>
                  <td
                    v-if="enableAbout"
                    class="max-w-[220px] truncate px-2.5 py-1.5"
                    :class="row.aboutOver70 ? 'text-amber-700 dark:text-amber-300' : 'text-[var(--ink-secondary)]'"
                    :title="row.aboutOver70 ? '超过普通账号 70 字符上限（仅 Premium 支持 140 字符）' : row.nextAbout"
                  >
                    {{ row.nextAbout }}
                  </td>
                  <td v-if="enableAvatar" class="px-2.5 py-1.5">
                    <div class="flex items-center gap-1.5">
                      <img
                        v-if="row.nextAvatarPreview"
                        :src="row.nextAvatarPreview"
                        alt=""
                        class="h-5 w-5 rounded object-cover"
                      />
                      <span class="text-[var(--muted)]">{{ row.nextAvatarLabel }}</span>
                    </div>
                  </td>
                  <td v-if="enableUsername" class="mono px-2.5 py-1.5 text-[var(--accent)]">
                    {{ row.nextUsername }}
                  </td>
                </tr>
              </tbody>
            </table>
          </div>
        </div>
      </div>

      <!-- Recent Profile Tasks -->
      <div class="card overflow-hidden">
        <div class="flex items-center justify-between border-b border-[var(--line-subtle)] px-5 py-3">
          <h4 class="text-[13.5px] font-semibold text-[var(--ink)]">
            近期资料与用户名检测任务
            <span class="ml-1 text-xs font-normal text-[var(--muted)] tabular-nums">({{ profileTasks.length }})</span>
          </h4>
        </div>
        <div class="divide-y divide-[var(--line-subtle)] text-xs">
          <div v-if="profileTasks.length === 0" class="py-8 text-center text-[var(--muted)]">暂无记录</div>
          <div
            v-for="t in profileTasks"
            :key="t.id"
            class="flex flex-wrap items-center justify-between gap-3 px-5 py-2.5 hover:bg-[var(--surface-alt)]"
          >
            <div class="min-w-0 flex-1">
              <div class="flex flex-wrap items-center gap-2">
                <span class="truncate font-medium text-[var(--ink)]">{{ t.name }}</span>
                <span class="badge" :class="statusBadgeClass(t.status)">{{ t.status }}</span>
                <span class="tabular-nums text-[11px] text-[var(--muted)]">
                  成功 <strong class="text-emerald-600 dark:text-emerald-400">{{ t.succeeded }}</strong> / 失败
                  <strong class="text-rose-600 dark:text-rose-400">{{ t.failed }}</strong> / 共 {{ t.total }}
                </span>
              </div>
              <div class="mt-0.5 truncate text-[var(--muted)]">
                {{ t.summary }}
                <span v-if="t.countdown" class="tabular-nums ml-1 font-medium text-[var(--accent)]">· {{ t.countdown }}</span>
              </div>
            </div>
            <div class="flex shrink-0 flex-wrap items-center gap-1.5">
              <button class="btn btn-xs" @click="store.detailTaskId = t.id">明细</button>
              <button
                class="btn btn-xs"
                :disabled="Boolean(taskActionBusyId)"
                title="复用该任务全部配置发起新批次"
                @click="cloneProfileTask(t.id)"
              >
                <Copy class="h-3 w-3" />
                克隆
              </button>
              <button
                v-if="canRetryFailedTask(t)"
                class="btn btn-xs"
                :disabled="Boolean(taskActionBusyId)"
                title="仅重跑明确失败的账号"
                @click="retryFailedProfileTask(t.id)"
              >
                <RotateCcw class="h-3 w-3" />
                重跑失败
              </button>
              <button
                v-if="isTaskRunning(t.status)"
                class="btn btn-danger btn-xs"
                :disabled="Boolean(taskActionBusyId)"
                @click="stopProfileTask(t.id)"
              >
                <Square class="h-3 w-3" />
                停止
              </button>
              <button
                v-else-if="canResumeTask(t)"
                class="btn btn-primary btn-xs"
                :disabled="Boolean(taskActionBusyId)"
                @click="resumeProfileTask(t.id)"
              >
                <Play class="h-3 w-3" />
                恢复
              </button>
              <button
                v-if="!isTaskRunning(t.status)"
                class="btn btn-ghost btn-xs"
                :disabled="Boolean(taskActionBusyId)"
                title="删除任务记录"
                @click="deleteProfileTask(t.id)"
              >
                <Trash2 class="h-3 w-3" />
              </button>
            </div>
          </div>
        </div>
      </div>
    </div>
  </div>
</template>
