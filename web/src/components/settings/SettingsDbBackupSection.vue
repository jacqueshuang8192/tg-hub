<script setup lang="ts">
/**
 * 系统设置右侧栏：MySQL/MariaDB 连通与 SQLite 迁移 + 磁盘缓存维护、ZIP 整库备份与每日本地滚动快照。
 *
 * 绑定外层 `draft` 对象中的缓存上限、保留天数、重启续跑与自动备份策略，随「保存全部设置」一并持久化。
 */
import { computed, onBeforeUnmount, onMounted, ref } from 'vue'
import {
  Activity,
  ArrowRightLeft,
  CheckCircle2,
  Copy,
  Database,
  Download,
  Eye,
  HardDrive,
  ShieldAlert,
  Sparkles,
  Trash2,
  Upload,
  X,
} from 'lucide-vue-next'
import {
  api,
  type AppSettings,
  type BackupInspectReport,
  type LocalBackupInfo,
  type MysqlTestResult,
  type StorageUsageStats,
} from '../../api/client'
import { downloadAuthenticatedFile } from '../../api/http'
import { askConfirm, refreshAll, store, toast } from '../../stores/app'

defineProps<{
  draft: AppSettings
}>()

const emit = defineEmits<{
  (e: 'restored'): void
}>()

const storageStats = ref<StorageUsageStats | null>(null)
const localBackups = ref<LocalBackupInfo[]>([])
const selectedBackupNames = ref<Set<string>>(new Set())
const batchDeletingBackups = ref(false)
const runningLocalBackup = ref(false)
const busyBackupName = ref('')
const inspectingBackupName = ref('')
const inspectedBackup = ref<{ filename: string; report: BackupInspectReport } | null>(null)
const cleaningCache = ref(false)
const compactingDb = ref(false)
const downloadingBackup = ref(false)
const downloadingLocalName = ref('')
const restoringBackup = ref(false)
const restoreInputRef = ref<HTMLInputElement | null>(null)

// MySQL connectivity tester & SQLite migration state
const mysqlInputMode = ref<'fields' | 'dsn'>('fields')
const mysqlHost = ref('127.0.0.1')
const mysqlPort = ref(3306)
const mysqlUser = ref('tgpanel')
const mysqlPass = ref('')
const mysqlDb = ref('tg_panel')
const mysqlDsn = ref('')
const testingMysql = ref(false)
const mysqlTestResult = ref<MysqlTestResult | null>(null)
const migratingSqlite = ref(false)
let mysqlTestSeq = 0
let inspectBackupSeq = 0
let isUnmounted = false

onBeforeUnmount(() => {
  isUnmounted = true
  mysqlTestSeq += 1
  inspectBackupSeq += 1
})

function switchMysqlInputMode(next: 'fields' | 'dsn') {
  if (mysqlInputMode.value === next) return
  mysqlTestSeq += 1
  testingMysql.value = false
  mysqlInputMode.value = next
  mysqlTestResult.value = null
}

const isBackupMutationBusy = computed(
  () =>
    runningLocalBackup.value ||
    Boolean(busyBackupName.value) ||
    Boolean(inspectingBackupName.value) ||
    restoringBackup.value ||
    batchDeletingBackups.value,
)

const isMysqlBackend = computed(() => store.dashboard?.db_backend === 'mysql')

function formatBytes(bytes: number): string {
  if (bytes >= 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`
  if (bytes >= 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MB`
  if (bytes >= 1024) return `${Math.round(bytes / 1024)} KB`
  return `${bytes} B`
}

async function loadStorageStats() {
  try {
    const stats = await api.getStorageStats()
    if (!isUnmounted) storageStats.value = stats
  } catch {
    // ignore
  }
}

async function loadLocalBackups() {
  try {
    const list = await api.listLocalBackups()
    if (isUnmounted) return
    localBackups.value = list
    const valid = new Set(localBackups.value.map((b) => b.filename))
    const next = new Set(Array.from(selectedBackupNames.value).filter((n) => valid.has(n)))
    if (next.size !== selectedBackupNames.value.size) selectedBackupNames.value = next
    if (inspectedBackup.value && !valid.has(inspectedBackup.value.filename)) {
      inspectedBackup.value = null
    }
  } catch {
    // ignore
  }
}

const allBackupsSelected = computed(
  () =>
    localBackups.value.length > 0 &&
    localBackups.value.every((b) => selectedBackupNames.value.has(b.filename)),
)

function toggleBackupSelect(filename: string) {
  const next = new Set(selectedBackupNames.value)
  if (next.has(filename)) next.delete(filename)
  else next.add(filename)
  selectedBackupNames.value = next
}

function toggleSelectAllBackups() {
  if (allBackupsSelected.value) {
    selectedBackupNames.value = new Set()
  } else {
    selectedBackupNames.value = new Set(localBackups.value.map((b) => b.filename))
  }
}

async function batchDeleteSelectedBackups() {
  if (isBackupMutationBusy.value || selectedBackupNames.value.size === 0) return
  const filenames = Array.from(selectedBackupNames.value)
  batchDeletingBackups.value = true
  try {
    const ok = await askConfirm({
      title: `批量删除 ${filenames.length} 份本地快照`,
      message: `确定永久删除已勾选的 ${filenames.length} 份服务端本地快照 ZIP？删除后不可恢复。`,
      confirmText: '确认批量删除',
      danger: true,
    })
    if (!ok || isUnmounted) return
    const res = await api.batchDeleteLocalBackups(filenames)
    if (isUnmounted) return
    if (inspectedBackup.value && filenames.includes(inspectedBackup.value.filename)) {
      inspectedBackup.value = null
    }
    selectedBackupNames.value = new Set()
    toast(
      res.skipped > 0
        ? `已批量删除 ${res.deleted} 份快照（跳过 ${res.skipped} 份不存在文件）`
        : `已批量删除 ${res.deleted} 份本地快照`,
      'success',
    )
    await Promise.all([loadLocalBackups(), loadStorageStats()])
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '批量删除快照失败', 'error')
  } finally {
    if (!isUnmounted) batchDeletingBackups.value = false
  }
}

onMounted(() => {
  if (store.role === 'admin') {
    loadStorageStats()
    loadLocalBackups()
  }
})

async function createLocalBackupNow() {
  if (isBackupMutationBusy.value) return
  runningLocalBackup.value = true
  try {
    const res = await api.runLocalBackup()
    if (isUnmounted) return
    toast(
      `已生成服务端快照 ${res.filename}（${formatBytes(res.size_bytes)}${res.pruned_count > 0 ? `，清理 ${res.pruned_count} 份旧备份` : ''}）`,
      'success',
    )
    await Promise.all([loadLocalBackups(), loadStorageStats()])
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '生成本地快照失败', 'error')
  } finally {
    if (!isUnmounted) runningLocalBackup.value = false
  }
}

async function downloadLocalBackupFile(filename: string) {
  if (downloadingLocalName.value) return
  downloadingLocalName.value = filename
  try {
    const res = await downloadAuthenticatedFile(
      `/api/system/backups/${encodeURIComponent(filename)}`,
      filename,
    )
    if (!isUnmounted) toast(`已下载本地快照 ${res.filename}`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '下载本地快照失败', 'error')
  } finally {
    if (!isUnmounted) downloadingLocalName.value = ''
  }
}

function formatInspectSummary(r: BackupInspectReport): string {
  const fmt = r.source_format === 'json_snapshot' ? 'MySQL JSON 快照' : 'SQLite 备份'
  const parts: string[] = [
    r.has_settings ? '全局设置' : '',
    r.templates > 0 ? `模板 ${r.templates}` : '',
    r.target_presets > 0 ? `目标组 ${r.target_presets}` : '',
    r.relay_presets > 0 ? `搬运预设 ${r.relay_presets}` : '',
    r.group_annotations > 0 ? `群标注 ${r.group_annotations}` : '',
    r.scheduled_jobs > 0 ? `定时计划 ${r.scheduled_jobs}` : '',
    r.auto_reply_rules > 0 ? `自动回复 ${r.auto_reply_rules}` : '',
    r.knowledge_base > 0 ? `知识库 ${r.knowledge_base}` : '',
    r.lead_pool > 0 ? `线索池 ${r.lead_pool}` : '',
    r.dialog_notes > 0 ? `会话备注 ${r.dialog_notes}` : '',
    r.proxy_pool > 0 ? `代理池 ${r.proxy_pool}` : '',
    r.dedup_entries > 0 ? `防重记录 ${r.dedup_entries}` : '',
    r.panel_users > 0 ? `子账号 ${r.panel_users}` : '',
    r.api_keys > 0 ? `API Key ${r.api_keys}` : '',
    r.pending_auto_deletes > 0 ? `待自毁 ${r.pending_auto_deletes}` : '',
    (r.pending_bot_auto_deletes || 0) > 0 ? `Bot 待自毁 ${r.pending_bot_auto_deletes}` : '',
    (r.managed_bots || 0) > 0 ? `托管 Bot ${r.managed_bots}` : '',
    (r.bot_subscribers || 0) > 0 ? `Bot 订阅者 ${r.bot_subscribers}` : '',
    (r.bot_chat_messages || 0) > 0 ? `Bot 客服消息 ${r.bot_chat_messages}` : '',
    (r.account_roles || 0) > 0 ? `账号角色 ${r.account_roles}` : '',
    (r.role_digest_drafts || 0) > 0 ? `日报草稿 ${r.role_digest_drafts}` : '',
    (r.lead_timeline_events || 0) > 0 ? `跟进轨迹 ${r.lead_timeline_events}` : '',
  ].filter(Boolean)
  const ts = r.exported_at ? ` · 导出于 ${r.exported_at}` : ''
  const detail = parts.length > 0 ? parts.join('、') : '仅基础空库结构'
  return `${fmt}${ts}（${detail}）`
}

async function inspectLocalBackupFile(filename: string) {
  if (isBackupMutationBusy.value) return
  if (inspectedBackup.value?.filename === filename) {
    inspectedBackup.value = null
    return
  }
  const seq = ++inspectBackupSeq
  inspectingBackupName.value = filename
  try {
    const report = await api.inspectLocalBackup(filename)
    if (isUnmounted || seq !== inspectBackupSeq) return
    inspectedBackup.value = { filename, report }
  } catch (e: any) {
    if (!isUnmounted && seq === inspectBackupSeq) {
      toast(e?.message || '预检本地快照失败', 'error')
    }
  } finally {
    if (seq === inspectBackupSeq) inspectingBackupName.value = ''
  }
}

async function runCompactDb() {
  if (compactingDb.value || isBackupMutationBusy.value) return
  compactingDb.value = true
  try {
    const res = await api.compactStorageDb()
    if (isUnmounted) return
    storageStats.value = res.stats
    toast(res.report.message || '数据库压缩整理完成', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '数据库整理失败', 'error')
  } finally {
    if (!isUnmounted) compactingDb.value = false
  }
}

async function restoreLocalBackupFile(filename: string) {
  if (isBackupMutationBusy.value || compactingDb.value) return
  busyBackupName.value = filename
  try {
    let previewNote = ''
    if (inspectedBackup.value?.filename === filename) {
      previewNote = `\n预检内容：${formatInspectSummary(inspectedBackup.value.report)}`
    } else {
      const seq = ++inspectBackupSeq
      inspectingBackupName.value = filename
      try {
        const rep = await api.inspectLocalBackup(filename)
        if (isUnmounted || seq !== inspectBackupSeq) return
        inspectedBackup.value = { filename, report: rep }
        previewNote = `\n预检内容：${formatInspectSummary(rep)}`
      } catch (e: any) {
        if (!isUnmounted) toast(e?.message || '快照校验未通过，已取消恢复', 'error')
        return
      } finally {
        if (!isUnmounted && seq === inspectBackupSeq) inspectingBackupName.value = ''
      }
    }
    const ok = await askConfirm({
      title: '从本地快照恢复数据',
      message: `确定从服务端备份「${filename}」恢复配置与业务数据？不会删除现有账号文件。${previewNote}`,
      confirmText: '确认恢复',
    })
    if (!ok || isUnmounted) return
    const res = await api.restoreLocalBackup(filename)
    if (isUnmounted) return
    toast(res.message || '恢复完成', 'success')
    await refreshAll()
    await loadStorageStats()
    if (!isUnmounted) emit('restored')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '恢复失败', 'error')
  } finally {
    if (!isUnmounted) busyBackupName.value = ''
  }
}

async function deleteLocalBackupFile(filename: string) {
  if (isBackupMutationBusy.value) return
  busyBackupName.value = filename
  try {
    const ok = await askConfirm({
      title: '删除本地备份快照',
      message: `确定永久删除服务端备份文件「${filename}」？`,
      confirmText: '确认删除',
      danger: true,
    })
    if (!ok || isUnmounted) return
    await api.deleteLocalBackup(filename)
    if (isUnmounted) return
    if (inspectedBackup.value?.filename === filename) {
      inspectedBackup.value = null
    }
    if (selectedBackupNames.value.has(filename)) {
      const next = new Set(selectedBackupNames.value)
      next.delete(filename)
      selectedBackupNames.value = next
    }
    toast('已删除本地备份快照', 'success')
    await Promise.all([loadLocalBackups(), loadStorageStats()])
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '删除失败', 'error')
  } finally {
    if (!isUnmounted) busyBackupName.value = ''
  }
}

async function runCleanStorage(clearAllMedia: boolean, clearUnusedUploads = false) {
  if (cleaningCache.value) return
  cleaningCache.value = true
  try {
    if (clearUnusedUploads) {
      const ok = await askConfirm({
        title: '清理闲置上传素材',
        message:
          '将扫描并清理 data/uploads 中已无任何任务、定时计划或自动回复规则引用的闲置图片/附件；仍在使用的素材会自动受保护不被删除。确认清理？',
        confirmText: '确认清理闲置素材',
      })
      if (!ok || isUnmounted) return
    } else if (clearAllMedia) {
      const ok = await askConfirm({
        title: '清空全部媒体缓存',
        message: '清空 data/media_cache 下的全部历史图片与媒体缓存？下次查看图片时会重新从 Telegram 下载，不会影响账号或聊天记录。',
        confirmText: '确认清空',
      })
      if (!ok || isUnmounted) return
    }
    const res = await api.cleanStorage(clearAllMedia, clearUnusedUploads)
    if (isUnmounted) return
    storageStats.value = res.stats
    toast(`清理完成：释放 ${res.removed_files} 个文件（${formatBytes(res.freed_bytes)}）`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '清理失败', 'error')
  } finally {
    if (!isUnmounted) cleaningCache.value = false
  }
}

async function downloadBackup() {
  if (downloadingBackup.value) return
  downloadingBackup.value = true
  try {
    const res = await downloadAuthenticatedFile(
      '/api/system/backup',
      `tg-panel-backup-${Date.now()}.zip`,
    )
    if (!isUnmounted) toast(`已导出整库备份 ${res.filename}`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '下载整库备份失败', 'error')
  } finally {
    if (!isUnmounted) downloadingBackup.value = false
  }
}

function triggerRestoreUpload() {
  if (isBackupMutationBusy.value || compactingDb.value) return
  restoreInputRef.value?.click()
}

async function onRestoreFileSelected(e: Event) {
  const input = e.target as HTMLInputElement
  const file = input.files?.[0]
  input.value = ''
  if (!file || isBackupMutationBusy.value || compactingDb.value) return
  if (file.size > 128 * 1024 * 1024) {
    return toast('备份 ZIP 文件不能超过 128 MB', 'error')
  }
  restoringBackup.value = true
  try {
    let previewSummary = ''
    try {
      const inspected = await api.inspectBackupZip(file)
      if (isUnmounted) return
      previewSummary = `\n预检内容：${formatInspectSummary(inspected)}`
    } catch (err: any) {
      if (!isUnmounted) toast(err?.message || '备份 ZIP 校验失败，已中止恢复', 'error')
      return
    }
    const ok = await askConfirm({
      title: '上传备份 ZIP 恢复配置与数据',
      message: `将从「${file.name}」恢复配置与业务数据（不影响现有账号文件与运行中任务）。${previewSummary}\n确认开始恢复？`,
      confirmText: '开始恢复',
    })
    if (!ok || isUnmounted) return
    const res = await api.restoreBackupZip(file)
    if (isUnmounted) return
    toast(res.message || '恢复完成', 'success')
    await refreshAll()
    await loadStorageStats()
    if (!isUnmounted) emit('restored')
  } catch (err: any) {
    if (!isUnmounted) toast(err?.message || '恢复备份失败', 'error')
  } finally {
    if (!isUnmounted) restoringBackup.value = false
  }
}

function isInvalidMysqlHost(host: string): boolean {
  return /[\s@/?#]/.test(host)
}

function parsedMysqlPort(): number | null {
  const port = Number(mysqlPort.value)
  if (!Number.isInteger(port) || port < 1 || port > 65535) return null
  return port
}

function buildMysqlEnvString(): string {
  if (mysqlInputMode.value === 'dsn') {
    return mysqlDsn.value.trim()
  }
  const host = mysqlHost.value.trim() || '127.0.0.1'
  if (isInvalidMysqlHost(host)) return ''
  const port = parsedMysqlPort()
  if (port === null) return ''
  const user = encodeURIComponent(mysqlUser.value.trim() || 'root')
  const pass = mysqlPass.value ? `:${encodeURIComponent(mysqlPass.value)}` : ''
  const db = mysqlDb.value.trim().replace(/^\/+/, '')
  const hostFmt = host.includes(':') && !host.startsWith('[') ? `[${host}]` : host
  return db ? `mysql://${user}${pass}@${hostFmt}:${port}/${db}` : `mysql://${user}${pass}@${hostFmt}:${port}`
}

async function runMysqlTest() {
  if (testingMysql.value) return
  if (mysqlInputMode.value === 'dsn' && !mysqlDsn.value.trim()) {
    return toast('请先输入 MySQL / MariaDB 连接地址（DSN）', 'error')
  }
  if (mysqlInputMode.value === 'fields' && !mysqlHost.value.trim()) {
    return toast('请先填写 MySQL 主机地址', 'error')
  }
  if (mysqlInputMode.value === 'fields' && isInvalidMysqlHost(mysqlHost.value.trim())) {
    return toast('MySQL 主机地址不能包含空白或 @/?# 特殊字符', 'error')
  }
  if (mysqlInputMode.value === 'fields' && parsedMysqlPort() === null) {
    return toast('MySQL 端口需为 1–65535 之间的整数', 'error')
  }
  const seq = ++mysqlTestSeq
  testingMysql.value = true
  mysqlTestResult.value = null
  try {
    const res =
      mysqlInputMode.value === 'dsn'
        ? await api.testMysql({ dsn: mysqlDsn.value.trim() })
        : await api.testMysql({
            host: mysqlHost.value.trim(),
            port: parsedMysqlPort() || 3306,
            user: mysqlUser.value.trim(),
            password: mysqlPass.value,
            database: mysqlDb.value.trim(),
          })
    if (!isUnmounted && seq === mysqlTestSeq) mysqlTestResult.value = res
  } catch (e: any) {
    if (!isUnmounted && seq === mysqlTestSeq) {
      mysqlTestResult.value = {
        ok: false,
        latency_ms: 0,
        server_version: '',
        database: '',
        message: e?.message || 'MySQL 连通测试失败',
      }
    }
  } finally {
    if (!isUnmounted && seq === mysqlTestSeq) testingMysql.value = false
  }
}

async function copyMysqlEnv() {
  if (mysqlInputMode.value === 'fields' && isInvalidMysqlHost(mysqlHost.value.trim())) {
    return toast('MySQL 主机地址不能包含空白或 @/?# 特殊字符', 'error')
  }
  const url = buildMysqlEnvString()
  if (!url) return toast('请先填写 MySQL 连接信息', 'error')
  try {
    await navigator.clipboard.writeText(`DATABASE_URL=${url}`)
    toast('已复制 DATABASE_URL 环境变量配置到剪贴板', 'success')
  } catch {
    toast('复制失败，请手动复制连接地址', 'error')
  }
}

async function copyCreateDbSql() {
  let rawDb = mysqlDb.value.trim()
  if (mysqlInputMode.value === 'dsn' && mysqlDsn.value.trim()) {
    rawDb = ''
    try {
      const parsed = new URL(mysqlDsn.value.trim())
      const seg = parsed.pathname.replace(/^\/+/, '').split('/')[0] || ''
      if (seg) {
        try {
          rawDb = decodeURIComponent(seg)
        } catch {
          rawDb = seg
        }
      }
    } catch {
      rawDb = ''
    }
  }
  const db = rawDb.replace(/[^a-zA-Z0-9_]/g, '') || 'tg_panel'
  const sql = `CREATE DATABASE IF NOT EXISTS \`${db}\` CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci;`
  try {
    await navigator.clipboard.writeText(sql)
    toast('已复制建库 SQL 到剪贴板', 'success')
  } catch {
    toast('复制失败，请手动创建 utf8mb4 数据库', 'error')
  }
}

async function runSqliteMigration() {
  if (migratingSqlite.value) return
  migratingSqlite.value = true
  try {
    const ok = await askConfirm({
      title: '从本地 SQLite 导入到当前 MySQL',
      message:
        '将只读读取数据目录中现有的 SQLite 数据库与日志文件，并幂等写入当前连接的 MySQL（已存在的防重与日志会自动去重，不会删除本地 SQLite 文件）。确认继续？',
      confirmText: '开始导入',
    })
    if (!ok || isUnmounted) return
    const res = await api.migrateFromSqlite()
    if (isUnmounted) return
    toast(res.message || '迁移完成', 'success')
    await refreshAll()
    await loadStorageStats()
    if (!isUnmounted) emit('restored')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '迁移失败', 'error')
  } finally {
    if (!isUnmounted) migratingSqlite.value = false
  }
}
</script>

<template>
  <div class="space-y-2">
    <!-- MySQL / MariaDB Database Support -->
    <div class="card min-w-0 space-y-3.5 overflow-hidden p-5">
      <div class="flex items-start justify-between gap-2">
        <div class="flex min-w-0 flex-1 items-start gap-2.5">
          <div class="flex h-8 w-8 shrink-0 items-center justify-center rounded-[6px] bg-[var(--ink-field)] text-[var(--ink-field-text)]">
            <Database class="h-4 w-4" />
          </div>
          <div class="min-w-0 flex-1">
            <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">MySQL / MariaDB 数据库支持</h3>
            <p class="mt-0.5 truncate text-xs text-[var(--muted)]" :title="store.dashboard?.db_label || 'SQLite'">
              当前存储：{{ store.dashboard?.db_label || 'SQLite（内置）' }}
            </p>
          </div>
        </div>
        <span v-if="isMysqlBackend" class="badge badge-green shrink-0">MySQL 运行中</span>
        <span v-else class="badge badge-gray shrink-0">SQLite 默认</span>
      </div>

      <div class="flex flex-wrap items-center justify-between gap-2">
        <div class="segmented">
          <button
            type="button"
            class="segmented-btn"
            :class="{ 'segmented-btn-active': mysqlInputMode === 'fields' }"
            @click="switchMysqlInputMode('fields')"
          >
            分项参数
          </button>
          <button
            type="button"
            class="segmented-btn"
            :class="{ 'segmented-btn-active': mysqlInputMode === 'dsn' }"
            @click="switchMysqlInputMode('dsn')"
          >
            完整 DSN
          </button>
        </div>
        <div class="flex flex-wrap items-center gap-1.5">
          <button type="button" class="btn btn-xs" title="复制 utf8mb4 建库语句" @click="copyCreateDbSql">
            建库 SQL
          </button>
          <button type="button" class="btn btn-xs" @click="copyMysqlEnv">
            <Copy class="h-3 w-3" />
            复制 DSN
          </button>
          <button
            type="button"
            class="btn btn-primary btn-xs"
            :disabled="testingMysql"
            @click="runMysqlTest"
          >
            <Activity class="h-3 w-3" :class="{ 'animate-pulse': testingMysql }" />
            {{ testingMysql ? '测试中…' : '测试连通性' }}
          </button>
        </div>
      </div>

      <div v-if="mysqlInputMode === 'fields'" class="surface-muted grid grid-cols-2 gap-2.5 p-3">
        <div>
          <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">主机地址</label>
          <input v-model="mysqlHost" class="input mono text-xs" placeholder="127.0.0.1" />
        </div>
        <div>
          <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">端口</label>
          <input v-model.number="mysqlPort" type="number" min="1" max="65535" class="input tabular-nums text-xs" />
        </div>
        <div>
          <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">用户名</label>
          <input v-model="mysqlUser" class="input mono text-xs" placeholder="tgpanel" />
        </div>
        <form @submit.prevent>
          <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">密码</label>
          <input v-model="mysqlPass" type="password" autocomplete="new-password" class="input text-xs" placeholder="数据库密码" />
        </form>
        <div class="col-span-2">
          <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">数据库名（需预先建库）</label>
          <input v-model="mysqlDb" class="input mono text-xs" placeholder="tg_panel" />
        </div>
      </div>
      <div v-else class="surface-muted p-3">
        <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">MySQL / MariaDB 连接地址</label>
        <input
          v-model="mysqlDsn"
          class="input mono text-xs"
          placeholder="mysql://tgpanel:password@127.0.0.1:3306/tg_panel"
        />
      </div>

      <div
        v-if="mysqlTestResult"
        class="flex items-center justify-between gap-2.5 rounded-[6px] px-3 py-2 text-xs"
        :class="
          mysqlTestResult.ok
            ? 'bg-[#dcf2e7] text-[#0a6b48] dark:bg-emerald-500/15 dark:text-emerald-200'
            : 'bg-[#fae2e4] text-[#b4222f] dark:bg-rose-500/15 dark:text-rose-200'
        "
      >
        <div class="flex items-center gap-2 min-w-0">
          <CheckCircle2 v-if="mysqlTestResult.ok" class="h-4 w-4 shrink-0 text-emerald-600 dark:text-emerald-400" />
          <ShieldAlert v-else class="h-4 w-4 shrink-0 text-rose-600 dark:text-rose-400" />
          <span class="break-all">{{ mysqlTestResult.message }}</span>
        </div>
        <span v-if="mysqlTestResult.latency_ms > 0" class="mono tabular-nums shrink-0 font-semibold">
          {{ mysqlTestResult.latency_ms }} ms
        </span>
      </div>

      <div
        v-if="isMysqlBackend && store.dashboard?.has_local_sqlite"
        class="flex flex-wrap items-center justify-between gap-2 rounded-[6px] bg-[var(--accent-soft)] px-3 py-2.5 text-xs"
      >
        <span class="text-[var(--ink)]">检测到数据目录存在旧版 SQLite 数据，可一键无损迁移到当前 MySQL。</span>
        <button
          type="button"
          class="btn btn-primary btn-xs shrink-0"
          :disabled="migratingSqlite"
          @click="runSqliteMigration"
        >
          <ArrowRightLeft class="h-3 w-3" />
          {{ migratingSqlite ? '导入中…' : '从 SQLite 一键导入' }}
        </button>
      </div>

      <p v-else class="text-[11.5px] leading-relaxed text-[var(--muted)]">
        在 1Panel 编排环境变量或 <code class="mono text-[var(--ink-secondary)]">.env</code> 中设置
        <code class="mono text-[var(--ink-secondary)]">MYSQL_HOST / MYSQL_USER / MYSQL_PASSWORD / MYSQL_DATABASE</code>
        （或 <code class="mono text-[var(--ink-secondary)]">DATABASE_URL=mysql://...</code>），重启容器即可自动建表并切换到自建 MySQL。
      </p>
    </div>

    <!-- Storage Cache Maintenance & Full Database Backup -->
    <div class="card min-w-0 space-y-3.5 p-5">
      <div class="flex flex-wrap items-start justify-between gap-2">
        <div class="flex min-w-0 flex-1 items-start gap-2.5">
          <div class="flex h-8 w-8 shrink-0 items-center justify-center rounded-[6px] bg-[var(--ink-field)] text-[var(--ink-field-text)]">
            <HardDrive class="h-4 w-4" />
          </div>
          <div class="min-w-0 flex-1">
            <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">磁盘缓存维护与整库备份</h3>
            <p class="mt-0.5 text-xs text-[var(--muted)]">
              支持下载 {{ isMysqlBackend ? 'MySQL 全量快照' : 'SQLite 数据库' }}备份，或上传备份 ZIP 跨库恢复设置、模板、计划与防重账本。
            </p>
          </div>
        </div>
        <div class="flex shrink-0 items-center gap-1.5">
          <input
            ref="restoreInputRef"
            type="file"
            accept=".zip"
            class="hidden"
            @change="onRestoreFileSelected"
          />
          <button
            class="btn btn-xs"
            :disabled="isBackupMutationBusy || compactingDb"
            title="上传本系统导出的 SQLite 或 MySQL 备份 ZIP 进行一键恢复"
            @click="triggerRestoreUpload"
          >
            <Upload class="h-3 w-3" />
            {{ restoringBackup ? '恢复中…' : '上传恢复' }}
          </button>
          <button class="btn btn-primary btn-xs" :disabled="downloadingBackup" @click="downloadBackup">
            <Download class="h-3 w-3" />
            {{ downloadingBackup ? '打包中…' : '下载备份' }}
          </button>
        </div>
      </div>

      <div v-if="storageStats" class="surface-muted grid grid-cols-3 gap-2 p-3 text-center text-xs">
        <div>
          <div class="text-[11px] text-[var(--muted)]">媒体缓存</div>
          <div class="tabular-nums mt-0.5 font-semibold text-[var(--ink)]">
            {{ formatBytes(storageStats.media_cache_bytes) }}
          </div>
          <div class="tabular-nums text-[10.5px] text-[var(--muted)]">{{ storageStats.media_cache_files }} 文件</div>
        </div>
        <div>
          <div class="text-[11px] text-[var(--muted)]">上传资源</div>
          <div class="tabular-nums mt-0.5 font-semibold text-[var(--ink)]">
            {{ formatBytes(storageStats.uploads_bytes) }}
          </div>
          <div class="tabular-nums text-[10.5px] text-[var(--muted)]">{{ storageStats.uploads_files }} 文件</div>
        </div>
        <div>
          <div class="text-[11px] text-[var(--muted)]">数据库与日志</div>
          <div class="tabular-nums mt-0.5 font-semibold text-[var(--ink)]">
            {{ formatBytes(storageStats.db_bytes) }}
          </div>
          <div class="tabular-nums text-[10.5px] text-[var(--muted)]">
            {{ isMysqlBackend ? 'MySQL InnoDB' : 'SQLite + JSONL' }}
          </div>
        </div>
      </div>

      <div class="grid grid-cols-2 gap-3">
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">缓存上限（MB）</label>
          <input v-model.number="draft.media_cache_max_mb" type="number" min="20" max="51200" class="input tabular-nums" />
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">自动保留天数</label>
          <input v-model.number="draft.media_cache_max_days" type="number" min="1" max="365" class="input tabular-nums" />
        </div>
      </div>

      <!-- 7x24 高可用：容器重启自动续跑 & 每日滚动本地快照 -->
      <div class="surface-muted space-y-3 rounded-[6px] p-3 text-xs">
        <label class="flex cursor-pointer items-center justify-between gap-2">
          <div>
            <div class="font-semibold text-[var(--ink)]">容器重启 / 镜像升级自动续跑常驻任务</div>
            <div class="text-[11px] text-[var(--muted)]">
              优雅停机时自动登记运行中的私聊自动回复、群监控私信及无限循环群发，重启后 4 秒错峰恢复并告警
            </div>
          </div>
          <input v-model="draft.auto_resume_resident_tasks" type="checkbox" class="rounded" />
        </label>
        <div class="border-t border-[var(--line-subtle)] pt-2.5">
          <div class="flex flex-wrap items-center justify-between gap-2">
            <label class="flex cursor-pointer items-center gap-2 font-semibold text-[var(--ink)]">
              <input v-model="draft.auto_backup_enabled" type="checkbox" class="rounded" />
              开启每日本地滚动自动备份
            </label>
            <button
              type="button"
              class="btn btn-xs"
              :disabled="isBackupMutationBusy"
              @click="createLocalBackupNow"
            >
              {{ runningLocalBackup ? '生成中…' : '立即生成服务端快照' }}
            </button>
          </div>
          <div class="mt-2 grid grid-cols-2 gap-2.5">
            <div>
              <label class="mb-1 block text-[11px] text-[var(--muted)]">每日自动备份时刻</label>
              <input v-model="draft.auto_backup_time" type="time" class="input !h-8 !bg-[var(--surface)] text-xs" />
            </div>
            <div>
              <label class="mb-1 block text-[11px] text-[var(--muted)]">最多保留份数（1–30）</label>
              <input
                v-model.number="draft.auto_backup_keep"
                type="number"
                min="1"
                max="30"
                class="input !h-8 !bg-[var(--surface)] text-xs tabular-nums"
              />
            </div>
          </div>
          <div v-if="localBackups.length > 0" class="mt-2.5 space-y-1.5 border-t border-[var(--line-subtle)] pt-2">
            <div class="flex flex-wrap items-center justify-between gap-2">
              <label class="flex cursor-pointer items-center gap-1.5 text-[11px] font-medium text-[var(--muted)]">
                <input
                  type="checkbox"
                  :checked="allBackupsSelected"
                  @change="toggleSelectAllBackups"
                />
                <span>服务端本地快照（DATA_DIR/backups · {{ localBackups.length }} 份）</span>
              </label>
              <button
                v-if="selectedBackupNames.size > 0"
                type="button"
                class="btn btn-danger btn-xs"
                :disabled="isBackupMutationBusy"
                @click="batchDeleteSelectedBackups"
              >
                <Trash2 class="h-3 w-3" />
                {{ batchDeletingBackups ? '删除中…' : `批量删除 (${selectedBackupNames.size})` }}
              </button>
            </div>
            <div
              v-for="bak in localBackups"
              :key="bak.filename"
              class="flex flex-wrap items-center justify-between gap-2 rounded bg-[var(--surface)] px-2.5 py-1.5 text-[11.5px]"
            >
              <div class="flex min-w-0 flex-1 items-center gap-2">
                <input
                  type="checkbox"
                  class="shrink-0"
                  :checked="selectedBackupNames.has(bak.filename)"
                  @change="toggleBackupSelect(bak.filename)"
                />
                <div class="min-w-0 flex-1">
                  <div class="mono truncate font-medium text-[var(--ink)]">{{ bak.filename }}</div>
                  <div class="tabular-nums text-[10.5px] text-[var(--muted)]">
                    {{ bak.created_at }} · {{ formatBytes(bak.size_bytes) }}
                  </div>
                </div>
              </div>
              <div class="flex shrink-0 items-center gap-1">
                <button
                  type="button"
                  class="btn btn-xs"
                  :disabled="isBackupMutationBusy"
                  title="只读预检该快照内含数据条数"
                  @click="inspectLocalBackupFile(bak.filename)"
                >
                  <Eye class="h-3 w-3" />
                  {{ inspectingBackupName === bak.filename ? '检中…' : inspectedBackup?.filename === bak.filename ? '收起' : '预检' }}
                </button>
                <button
                  type="button"
                  class="btn btn-xs"
                  :disabled="Boolean(downloadingLocalName)"
                  @click="downloadLocalBackupFile(bak.filename)"
                >
                  {{ downloadingLocalName === bak.filename ? '下载中…' : '下载' }}
                </button>
                <button
                  type="button"
                  class="btn btn-xs"
                  :disabled="isBackupMutationBusy || compactingDb"
                  @click="restoreLocalBackupFile(bak.filename)"
                >
                  {{ busyBackupName === bak.filename ? '恢复中…' : '恢复' }}
                </button>
                <button
                  type="button"
                  class="btn btn-danger btn-xs"
                  :disabled="isBackupMutationBusy"
                  @click="deleteLocalBackupFile(bak.filename)"
                >
                  删
                </button>
              </div>
            </div>
            <div
              v-if="inspectedBackup"
              class="rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface)] p-2.5 text-[11px]"
            >
              <div class="flex items-center justify-between gap-2">
                <div class="flex min-w-0 items-center gap-1.5 font-semibold text-[var(--ink)]">
                  <span class="badge badge-blue">
                    {{ inspectedBackup.report.source_format === 'json_snapshot' ? 'MySQL 快照' : 'SQLite 备份' }}
                  </span>
                  <span class="mono truncate">{{ inspectedBackup.filename }}</span>
                </div>
                <button
                  type="button"
                  class="rounded p-0.5 text-[var(--muted)] hover:bg-[var(--surface-alt)] hover:text-[var(--ink)]"
                  title="关闭预检结果"
                  @click="inspectedBackup = null"
                >
                  <X class="h-3.5 w-3.5" />
                </button>
              </div>
              <div class="mt-1.5 leading-relaxed text-[var(--ink-secondary)]">
                {{ formatInspectSummary(inspectedBackup.report) }}
              </div>
              <div class="mt-1 tabular-nums text-[10.5px] text-[var(--muted)]">
                归档内文件 {{ inspectedBackup.report.file_count }} 个 · 解压体积
                {{ formatBytes(inspectedBackup.report.total_uncompressed_bytes) }} · 含账号记录
                {{ inspectedBackup.report.accounts }} 条（恢复不覆盖现有协议号文件）
              </div>
            </div>
          </div>
        </div>
      </div>

      <div class="flex flex-wrap items-center justify-end gap-2">
        <button
          type="button"
          class="btn btn-xs"
          :disabled="compactingDb || isBackupMutationBusy"
          :title="isMysqlBackend ? '对核心表执行 ANALYZE TABLE 刷新索引统计信息' : '执行 WAL 截断、VACUUM 碎片压缩与查询优化'"
          @click="runCompactDb"
        >
          <Sparkles class="h-3 w-3" :class="{ 'animate-pulse': compactingDb }" />
          {{ compactingDb ? '整理中…' : isMysqlBackend ? '优化索引统计' : '压缩整理数据库' }}
        </button>
        <button class="btn btn-xs" :disabled="cleaningCache" @click="runCleanStorage(false, false)">
          按策略清理过期缓存
        </button>
        <button
          class="btn btn-xs"
          :disabled="cleaningCache"
          title="清理 data/uploads 中已无任何任务/定时计划/自动回复规则引用的闲置图片与附件"
          @click="runCleanStorage(false, true)"
        >
          清理闲置上传素材
        </button>
        <button class="btn btn-danger btn-xs" :disabled="cleaningCache" @click="runCleanStorage(true, false)">
          <Trash2 class="h-3 w-3" />
          清空全部媒体缓存
        </button>
      </div>
    </div>
  </div>
</template>
