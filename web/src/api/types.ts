/**
 * 前后端共享接口类型定义（与 Rust 后端 `src/models.rs` 及各 API 响应结构保持一致）。
 *
 * 按业务域依次包含：
 * - 代理与账号模型（AccountConnection / AccountRecord / JoinedGroupInfo）
 * - 群发与任务队列模型（BroadcastTarget / BroadcastContent / TaskRecord / TaskItemRecord）
 * - 运维与系统配置（AppSettings / TargetPreset / ScheduledJob / DedupEntry / StorageUsageStats）
 * - 账号安全与数据库检测（ActiveDeviceInfo / TwoFaStatus / MysqlTestResult / BackupRestoreReport）
 * - 消息历史与首页聚合（DialogSummary / ChatMessageItem / MessagesPage / DashboardData）
 */

export type ProxyType = 'socks5' | 'http'
export type ConnectionMode = 'global' | 'direct' | 'proxy'

export interface AccountConnection {
  mode: ConnectionMode
  proxy_type: ProxyType
  addr: string
  port: number
  username: string
  password: string
  password_required: boolean
}

export interface AccountRecord {
  id: string
  session_path: string
  json_path: string
  phone: string
  fingerprint: string
  name: string
  username: string
  status: string
  about: string | null
  restriction_status: string
  restriction_checked_at: string
  restriction_note: string
  restriction_raw: string
  restriction_until?: string
  connection: AccountConnection
  remark: string
  tags: string[]
  is_master: boolean
  warmup_runs?: number
  created_at: string
  updated_at: string
}

export interface JoinedGroupInfo {
  id: number
  access_hash: string | null
  peer_kind: string
  title: string
  username: string
  link: string
  group_type: string
  participants_count: number | null
  role: string
  archived: boolean
  is_creator: boolean
  is_broadcast: boolean
  is_forum?: boolean
  can_post: boolean
}

export interface ForumTopicInfo {
  id: number
  title: string
  closed: boolean
  pinned: boolean
  hidden: boolean
  icon_color: number
  unread_count: number
}

export interface GroupCoverageAccount {
  account_id: string
  account_label: string
  phone: string
  status: string
  can_post: boolean
  is_creator: boolean
  access_hash: string | null
  write_blocked_reason?: string
}

export interface GroupDirectoryEntry {
  group_id: number
  peer_kind: string
  title: string
  username: string
  link: string
  group_type: string
  participants_count: number | null
  is_broadcast: boolean
  is_forum?: boolean
  can_post_any: boolean
  covered_accounts: GroupCoverageAccount[]
  sent_ok: number
  sent_fail: number
  success_rate_pct: number | null
  tags: string[]
  note: string
}

export interface BroadcastTarget {
  account_id: string
  account_label: string
  group_id: number
  group_title: string
  group_type: string
  access_hash: string | null
  peer_kind: string
  topic_id?: number | null
}

export interface BroadcastPollConfig {
  question: string
  options: string[]
  public_voters?: boolean
  multiple_choice?: boolean
  quiz?: boolean
  correct_option?: number | null
  solution?: string
}

export interface BroadcastContent {
  kind: 'text' | 'photo' | 'document' | 'forward' | 'poll'
  text: string
  image_path?: string | null
  image_paths?: string[]
  file_path?: string | null
  file_name?: string
  link: string
  parse_mode?: 'plain' | 'markdown' | 'html'
  drop_author?: boolean
  no_webpage?: boolean
  silent?: boolean
  send_as_album?: boolean
  spoiler?: boolean
  poll?: BroadcastPollConfig | null
}

export type TaskKind =
  | 'login_check'
  | 'restriction_check'
  | 'username_check'
  | 'profile_edit'
  | 'join_groups'
  | 'leave_groups'
  | 'mute_archive'
  | 'broadcast'
  | 'direct_batch'
  | 'direct_watch'
  | 'direct_keyword'
  | 'direct_list'
  | 'auto_reply'
  | 'warmup'
  | 'proxy_check'
  | 'security_harden'
  | 'channel_relay'
  | 'invite_group'
  | 'post_engage'
  | 'spam_appeal'
  | 'clean_dialogs'
  | 'sync_groups'
  | 'role_engage'
  | 'role_digest'
  | 'phone_resolve'

export interface TaskRecord {
  id: string
  name: string
  kind: TaskKind
  status: string
  created_at: string
  updated_at: string
  hold_until: number
  summary: string
  countdown: string
  total: number
  processed: number
  succeeded: number
  failed: number
  skipped: number
  config: Record<string, any>
  stats: Record<string, any>
}

export interface TaskItemRecord {
  task_id: string
  item_key: string
  seq: number
  account_label: string
  target_label: string
  state: string
  note: string
  updated_at: string
}

export interface LogEntry {
  id: string
  time: string
  phone: string
  op: string
  state: string
  note: string
  operator?: string
}

export interface AppSettings {
  proxy_mode: 'direct' | 'proxy'
  proxy_type: ProxyType
  proxy_host: string
  proxy_port: number
  proxy_user: string
  proxy_pass: string
  save_proxy_password: boolean
  account_interval: number
  group_interval: number
  group_interval_max?: number | null
  send_interval: number
  send_interval_max?: number | null
  send_rounds: number
  round_interval: number
  broadcast_auto_leave: boolean
  username_prefix: string
  username_length: number
  username_suffix: 'digits' | 'alnum'
  archive_exclusions: string[]
  notify_enabled?: boolean
  notify_webhook_url?: string
  notify_tg_bot_token?: string
  notify_tg_chat_id?: string
  notify_events?: string[]
  media_cache_max_mb?: number
  media_cache_max_days?: number
  auto_resume_resident_tasks?: boolean
  auto_backup_enabled?: boolean
  auto_backup_time?: string
  auto_backup_keep?: number
  translate_enabled?: boolean
  translate_provider?: 'openai' | 'deepl' | string
  translate_api_url?: string
  translate_api_key?: string
  translate_model?: string
  translate_default_target?: string
  global_daily_direct_limit?: number
  global_daily_broadcast_limit?: number
  global_daily_join_limit?: number
  global_daily_invite_limit?: number
  new_account_protect_days?: number
  new_account_quota_percent?: number
  auto_nurture_enabled?: boolean
  auto_nurture_tag?: string
  auto_nurture_graduate_days?: number
  auto_nurture_graduate_tag?: string
  auto_nurture_channels?: string[]
  auto_nurture_daily_time?: string
  proxy_auto_patrol_enabled?: boolean
  proxy_patrol_interval_mins?: number
  proxy_auto_failover_enabled?: boolean
  proxy_failover_threshold?: number
  daily_digest_enabled?: boolean
  daily_digest_time?: string
  event_webhook_url?: string
  event_webhook_secret?: string
  event_webhook_events?: string[]
}

export interface LocalBackupInfo {
  filename: string
  size_bytes: number
  created_at: string
}

export interface PendingAutoDeleteItem {
  account_id: string
  account_label: string
  group_id: number
  group_title: string
  msg_id: number
  delay_secs: number
  delete_at_ts: number
  delete_at: string
  remaining_secs: number
  retries: number
}

export interface TargetPreset {
  id: string
  name: string
  targets: BroadcastTarget[]
  created_at: string
  updated_at: string
}

export interface ScheduledJob {
  id: string
  name: string
  job_type:
    | 'broadcast'
    | 'login_check'
    | 'restriction_check'
    | 'warmup'
    | 'join_groups'
    | 'proxy_check'
    | 'lead_followup'
    | 'sync_groups'
    | 'bot_broadcast'
    | 'bot_sync'
  schedule_kind: 'once' | 'daily'
  run_at: string
  daily_time: string
  enabled: boolean
  payload: Record<string, any>
  last_run_at: string
  last_status: string
  next_run_at?: string
  consecutive_failures?: number
  created_at: string
  updated_at: string
}

export interface DedupEntry {
  user_id: number
  status: string
  sender_id: number
  updated: string
  username?: string
  name?: string
  crm_tag?: string
  crm_status?: string
}

export interface DailyStatPoint {
  date: string
  total: number
  succeeded: number
  failed: number
}

export interface AccountStatRow {
  phone: string
  total: number
  succeeded: number
  failed: number
}

export interface ActiveDeviceInfo {
  hash: string
  current: boolean
  official_app: boolean
  device_model: string
  platform: string
  system_version: string
  app_name: string
  app_version: string
  ip: string
  country: string
  region: string
  date_created: string
  date_active: string
}

export interface WebAuthorizationInfo {
  hash: string
  bot_id: number
  bot_name: string
  bot_username: string
  domain: string
  browser: string
  platform: string
  ip: string
  region: string
  date_created: string
  date_active: string
}

export interface TwoFaStatus {
  has_password: boolean
  has_recovery: boolean
  hint: string
  email_unconfirmed_pattern: string
  pending_reset_date?: number | null
  pending_reset_at?: string
  login_email_pattern?: string
  has_secure_values?: boolean
}

export interface BlockedPeerItem {
  peer_id: number
  access_hash: string | null
  peer_kind: 'user' | 'channel' | 'chat' | string
  name: string
  username: string
  phone: string
  is_bot: boolean
  blocked_at: string
  blocked_ts: number
}

export interface GroupFullTelemetry {
  about: string
  participants_count: number | null
  online_count: number | null
  admins_count: number | null
  banned_count: number | null
  kicked_count: number | null
  slowmode_seconds: number | null
  requests_pending: number | null
  linked_chat_id: number | null
  antispam: boolean
  participants_hidden: boolean
  noforwards: boolean
  hidden_prehistory: boolean
  forum?: boolean
  signatures?: boolean
  join_to_send?: boolean
  join_request?: boolean
  boosts_applied: number | null
  send_paid_messages_stars: number | null
  exported_invite_link: string | null
  boost_level?: number | null
  boosts_total?: number | null
  next_level_boosts?: number | null
  premium_audience_pct?: number | null
  boost_url?: string | null
}

export interface GroupStatMetricItem {
  key: string
  label: string
  current: number
  previous: number
  delta: number
  delta_pct: number | null
}

export interface GroupStatPostItem {
  msg_id: number
  views: number
  forwards: number
  reactions: number
}

export interface GroupStatTopPosterItem {
  user_id: number
  name: string
  username: string
  messages: number
  avg_chars: number
}

export interface GroupNativeStats {
  kind: 'broadcast' | 'megagroup' | string
  period_start: string
  period_end: string
  metrics: GroupStatMetricItem[]
  enabled_notifications_pct: number | null
  recent_posts: GroupStatPostItem[]
  top_posters: GroupStatTopPosterItem[]
}

export interface SupergroupMemberRow {
  user_id: number
  access_hash: string | null
  name: string
  username: string
  phone: string
  role: 'creator' | 'admin' | 'kicked' | 'banned' | string
  rank: string
  until_date: number | null
  until_label: string
  is_bot: boolean
}

export interface JoinRequestItem {
  user_id: number
  access_hash: string | null
  name: string
  username: string
  about: string
  is_premium: boolean
  is_scam: boolean
  is_fake: boolean
  via_chatlist: boolean
  requested_at: string
  requested_ts: number
}

export interface AdminLogEventItem {
  id: string
  date: string
  date_ts: number
  actor_id: number
  actor_name: string
  actor_username: string
  action_kind: string
  summary: string
}

export interface AccountPrivacySnapshot {
  phone_number: string
  chat_invite: string
  last_seen: string
  forwards: string
  profile_photo: string
  archive_and_mute_new_noncontact_peers?: boolean
  hide_read_marks?: boolean
  new_noncontact_peers_require_premium?: boolean
  default_history_ttl_days?: number
  account_ttl_days?: number
  sensitive_enabled?: boolean
  sensitive_can_change?: boolean
  contact_signup_silent?: boolean
  noncontact_peers_paid_stars?: number
}

export interface DialogMediaCounts {
  photo_video: number
  document: number
  url: number
  voice: number
  poll: number
  pinned: number
}

export interface AccountContactItem {
  user_id: number
  access_hash: string | null
  name: string
  username: string
  phone: string
  is_mutual: boolean
  is_premium: boolean
  is_bot: boolean
  last_seen_label: string
}

export interface AccountBirthdayInfo {
  day: number
  month: number
  year?: number | null
}

export interface AccountLiveProfile {
  user_id: number
  first_name: string
  last_name: string
  username: string
  phone: string
  about: string
  is_premium: boolean
  is_verified: boolean
  is_scam: boolean
  is_fake: boolean
  read_dates_private: boolean
  contact_require_premium: boolean
  ttl_period_days: number | null
  personal_channel_id: number | null
  personal_channel_title: string
  personal_channel_username: string
  birthday?: AccountBirthdayInfo | null
  stars_balance?: number | null
  stars_active_subscriptions?: number | null
}

export interface StorageUsageStats {
  media_cache_files: number
  media_cache_bytes: number
  uploads_files: number
  uploads_bytes: number
  db_bytes: number
  total_bytes: number
}

export interface DiagnosticCheckItem {
  key: string
  title: string
  level: 'ok' | 'warn' | 'error' | string
  summary: string
  suggestion: string
  action_tab: string
  action_label: string
}

export interface SystemDiagnosticsReport {
  score: number
  overall: 'healthy' | 'degraded' | 'critical' | string
  ok_count: number
  warn_count: number
  error_count: number
  checked_at: string
  checks: DiagnosticCheckItem[]
}

export interface SystemMetricsSnapshot {
  version: string
  uptime_seconds: number
  db_backend: string
  accounts_total: number
  accounts_valid: number
  accounts_restricted: number
  accounts_frozen?: number
  accounts_invalid: number
  tasks_running: number
  tasks_total: number
  schedules_enabled: number
  pool_connections: number
  pool_active_leases: number
  proxies_total: number
  proxies_ok: number
  proxies_failed: number
  leads_total: number
  leads_replied: number
  leads_converted: number
  dedup_sent: number
  dedup_pending: number
  due_follow_ups?: number
  pending_auto_deletes?: number
  auto_reply_rules_enabled?: number
  kb_entries_enabled?: number
  relay_presets_total?: number
  group_annotations_total?: number
  auto_reply_hits_total?: number
  auto_reply_ai_hits_total?: number
  auto_reply_group_hits_total?: number
  warmup_warmed_accounts?: number
  warmup_runs_total?: number
  bots_total?: number
  bots_online?: number
  bots_polling?: number
  bots_webhook_hosted?: number
  bots_high_churn?: number
  bot_subscribers_total?: number
  bot_unique_active_subscribers?: number
  pending_bot_auto_deletes?: number
  bot_inbox_unread_total?: number
  account_roles_total?: number
  account_roles_scheduled?: number
  role_pending_drafts_total?: number
  auto_reply_unmatched_queries_total?: number
  relay_broken_sources_total?: number
  accounts_quota_exhausted?: number
  leads_cooling_hot?: number
  write_blocked_pairs_total?: number
  write_blocked_groups_total?: number
  schedules_circuit_broken?: number
  standby_pools_depleted?: number
  role_membership_gaps_total?: number
  degraded_role_sources_total?: number
  omni_inboxes_total?: number
  omni_inboxes_error?: number
  omni_open_conversations?: number
  omni_unassigned_conversations?: number
  omni_unread_messages?: number
  phone_resolve_checked_total?: number
  phone_resolve_matched_total?: number
  webhook_recent_ok: number
  webhook_recent_failed: number
}

export interface BatchProxyResultRow {
  account_id: string
  phone: string
  label: string
  connection: string
  ok: boolean
  latency_ms: number
  message: string
}

export interface MessageTemplate {
  id: string
  name: string
  category: 'all' | 'broadcast' | 'direct'
  content: string
  created_at: string
  updated_at: string
}

export interface ProxyTestResult {
  ok: boolean
  latency_ms: number
  target: string
  message: string
}

export interface MysqlTestResult {
  ok: boolean
  latency_ms: number
  server_version: string
  database: string
  message: string
}

export interface SqliteMigrationReport {
  settings: number
  accounts: number
  joined_groups_caches: number
  templates: number
  target_presets: number
  scheduled_jobs: number
  auto_reply_rules?: number
  panel_users?: number
  tasks: number
  task_items: number
  dedup_entries: number
  logs: number
  lead_pool?: number
  dialog_notes?: number
  proxy_pool?: number
  knowledge_base?: number
  api_keys?: number
  relay_presets?: number
  group_annotations?: number
  daily_quotas?: number
  auto_reply_cooldowns?: number
  pending_auto_deletes?: number
  pending_bot_auto_deletes?: number
  managed_bots?: number
  bot_subscribers?: number
  account_roles?: number
  role_digest_drafts?: number
  bot_chat_messages?: number
  lead_timeline_events?: number
}

export interface BackupRestoreReport {
  source_format: string
  settings: number
  templates: number
  target_presets: number
  scheduled_jobs: number
  auto_reply_rules?: number
  panel_users?: number
  dedup_entries: number
  daily_quotas?: number
  lead_pool?: number
  dialog_notes?: number
  proxy_pool?: number
  knowledge_base?: number
  api_keys?: number
  relay_presets?: number
  group_annotations?: number
  pending_auto_deletes?: number
  pending_bot_auto_deletes?: number
  managed_bots?: number
  bot_subscribers?: number
  account_roles?: number
  role_digest_drafts?: number
  bot_chat_messages?: number
  lead_timeline_events?: number
}

export interface DbCompactReport {
  backend: string
  before_bytes: number
  after_bytes: number
  reclaimed_bytes: number
  freelist_pages_before: number
  freelist_pages_after: number
  tables_optimized: number
  message: string
}

export interface BackupInspectReport {
  source_format: string
  exported_at: string
  file_count: number
  total_uncompressed_bytes: number
  has_settings: boolean
  accounts: number
  templates: number
  target_presets: number
  relay_presets: number
  group_annotations: number
  scheduled_jobs: number
  auto_reply_rules: number
  knowledge_base: number
  api_keys: number
  panel_users: number
  dedup_entries: number
  daily_quotas: number
  lead_pool: number
  dialog_notes: number
  proxy_pool: number
  pending_auto_deletes: number
  pending_bot_auto_deletes?: number
  managed_bots?: number
  bot_subscribers?: number
  account_roles?: number
  role_digest_drafts?: number
  bot_chat_messages?: number
  lead_timeline_events?: number
}

export interface DialogFolderInfo {
  id: number
  title: string
  emoticon: string
  is_chatlist: boolean
  contacts: boolean
  non_contacts: boolean
  groups: boolean
  broadcasts: boolean
  bots: boolean
  exclude_muted: boolean
  exclude_read: boolean
  exclude_archived: boolean
  include_peer_ids: number[]
  exclude_peer_ids: number[]
  pinned_peer_ids: number[]
}

export interface GlobalSearchHit {
  msg_id: number
  dialog_id: number
  access_hash: string | null
  dialog_type: 'private' | 'group' | 'channel' | 'bot'
  peer_kind: 'user' | 'chat' | 'channel'
  dialog_title: string
  dialog_username: string
  sender_name: string
  outgoing: boolean
  text: string
  date: string
  date_ts: number
}

export interface DialogSummary {
  dialog_id: number
  access_hash: string | null
  dialog_type: 'private' | 'group' | 'channel' | 'bot'
  peer_kind: string
  title: string
  username: string
  phone: string
  is_bot: boolean
  is_official: boolean
  is_self: boolean
  unread_count: number
  pinned: boolean
  archived: boolean
  can_send: boolean
  last_message_id: number
  last_message_text: string
  last_message_time: string
  last_message_ts: number
}

export interface ChatMessageReaction {
  emoji: string
  count: number
  chosen: boolean
}

export interface MessagePollOption {
  option_b64: string
  text: string
  voters: number
  chosen: boolean
  correct: boolean
}

export interface MessagePollInfo {
  question: string
  closed: boolean
  quiz: boolean
  multiple_choice: boolean
  public_voters: boolean
  total_voters: number
  solution: string
  options: MessagePollOption[]
}

export interface ChatMessageItem {
  id: number
  date_ts: number
  date: string
  outgoing: boolean
  sender_id: number | null
  sender_name: string
  sender_username: string
  text: string
  media_type: string
  media_label: string
  media_filename: string
  has_image_preview: boolean
  has_video_preview: boolean
  has_audio_preview: boolean
  has_downloadable_media: boolean
  reply_to_id: number | null
  forwarded_from: string
  edited: boolean
  views: number | null
  pinned?: boolean
  reactions?: ChatMessageReaction[]
  poll?: MessagePollInfo | null
  replies_count?: number
  has_comments?: boolean
}

export interface PostCommentItem {
  id: number
  date_ts: number
  date: string
  outgoing: boolean
  sender_id: number | null
  sender_name: string
  sender_username: string
  text: string
  media_label: string
  reply_to_id: number | null
}

export interface PostCommentsThread {
  discussion_dialog_id: number
  discussion_access_hash: string | null
  discussion_title: string
  root_msg_id: number
  total_count: number
  comments: PostCommentItem[]
}

export interface MessagesPage {
  messages: ChatMessageItem[]
  oldest_id: number | null
  newest_id: number | null
  has_more: boolean
}

export interface ScheduledMessageItem {
  id: number
  date_ts: number
  date: string
  text: string
  media_label: string
}

export type UserRole = 'admin' | 'operator' | 'support'

export interface PanelUser {
  id: string
  username: string
  role: UserRole
  enabled: boolean
  remark: string
  allowed_tags?: string[]
  created_at: string
  updated_at: string
}

export interface InboxAgentInfo {
  username: string
  role: UserRole
  role_label: string
  allowed_tags?: string[]
}

export interface AutoReplyRule {
  id: string
  name: string
  enabled: boolean
  priority: number
  match_mode: 'contains' | 'regex' | 'any'
  keywords: string[]
  exclude_keywords: string[]
  reply_text: string
  parse_mode?: 'plain' | 'markdown' | 'html'
  image_path?: string | null
  file_path?: string | null
  no_webpage?: boolean
  notify_on_hit: boolean
  cooldown_minutes: number
  ai_enabled?: boolean
  ai_prompt?: string
  auto_lead_tag?: string
  auto_lead_status?: '' | 'contacted' | 'replied' | 'converted'
  auto_assign_to?: string
  scene?: 'all' | 'dm' | 'group'
  account_tags?: string[]
  kb_categories?: string[]
  hit_count?: number
  ai_hit_count?: number
  group_hit_count?: number
  last_hit_at?: string
  created_at: string
  updated_at: string
}

export interface LinkPrecheckItem {
  link: string
  label: string
  target_kind: 'public' | 'invite' | 'folder'
  status: 'ok' | 'already_joined' | 'approval_required' | 'paid' | 'invalid' | 'error'
  entity_type: string
  title: string
  participants_count: number | null
  request_needed: boolean
  is_broadcast: boolean
  is_forum?: boolean
  note: string
}

export interface LinkPrecheckResponse {
  account_id: string
  account_label: string
  total: number
  valid_count: number
  invalid_count: number
  channel_count: number
  approval_count: number
  items: LinkPrecheckItem[]
}

export interface ScrapedLead {
  user_id: number
  access_hash: string | null
  username: string
  name: string
  phone: string
  is_admin: boolean
  source: 'member' | 'active_sender'
  last_seen_label?: string
  is_premium?: boolean
  source_group?: string
}

export interface ScrapeStats {
  scanned: number
  kept: number
  filtered_bot: number
  filtered_admin: number
  filtered_no_username: number
  filtered_dedup: number
  filtered_inactive?: number
  filtered_non_premium?: number
}

export type LeadCrmStatus = 'new' | 'contacted' | 'replied' | 'converted' | 'ignored'

export interface LeadPoolEntry {
  user_id: number
  username: string
  name: string
  phone: string
  source_group: string
  source: string
  last_seen_label: string
  is_premium: boolean
  tag: string
  status: LeadCrmStatus
  note: string
  follow_up_count?: number
  last_contacted_at?: string
  last_variant?: string
  intent_score?: number
  timeline_count?: number
  recent_timeline?: LeadTimelineEvent[]
  created_at: string
  updated_at: string
}

export interface LeadTimelineEvent {
  id: string
  user_id: number
  event_type: string
  title: string
  detail: string
  actor: string
  created_at: string
}

export interface LeadTimelineResponse {
  user_id: number
  lead: LeadPoolEntry
  intent_score: number
  is_blacklisted: boolean
  events: LeadTimelineEvent[]
}

export interface LeadFunnelStats {
  total: number
  new_count: number
  contacted: number
  replied: number
  converted: number
  ignored: number
  reply_rate_pct: number
  conversion_rate_pct: number
}

export interface DialogNoteRecord {
  account_id: string
  dialog_id: number
  assignee: string
  note: string
  status: 'open' | 'following' | 'resolved'
  follow_up_at?: string
  updated_at: string
}

export interface ProxyPoolItem {
  id: string
  name: string
  proxy_type: ProxyType
  addr: string
  port: number
  username: string
  has_auth: boolean
  status: 'untested' | 'ok' | 'failed'
  latency_ms: number
  last_checked_at: string
  last_error: string
  note: string
  bound_accounts: number
  endpoint: string
  created_at: string
  updated_at: string
}

export interface UnifiedInboxItem {
  account_id: string
  account_phone: string
  account_label: string
  dialog_id: number
  access_hash: string | null
  dialog_type: 'private' | 'group' | 'channel' | 'bot'
  peer_kind: string
  title: string
  username: string
  is_official: boolean
  unread_count: number
  archived?: boolean
  can_send: boolean
  last_message_id: number
  last_message_text: string
  last_message_time: string
  last_message_ts: number
  otp_code: string | null
}

export interface OpBreakdownRow {
  category: string
  total: number
  succeeded: number
  failed: number
}

export interface TagHealthRow {
  tag: string
  total: number
  valid: number
  restricted: number
}

export interface DeadGroupDiagnostic {
  group_id: number | null
  group_title: string
  fail_count: number
  last_error: string
  last_failed_at: string
  in_presets: number
}

export interface AccountDailyQuotaSummary {
  account_id: string
  phone: string
  label: string
  direct_sent: number
  broadcast_sent: number
  group_joins: number
  group_invites?: number
  direct_limit?: number
  broadcast_limit?: number
  join_limit?: number
  invite_limit?: number
  is_new_protected?: boolean
}

export interface KnowledgeBaseEntry {
  id: string
  title: string
  category: string
  keywords: string[]
  content: string
  always_include: boolean
  enabled: boolean
  priority: number
  created_at: string
  updated_at: string
}

export interface ApiKeyRecord {
  id: string
  name: string
  key_prefix: string
  role: UserRole
  allowed_tags: string[]
  enabled: boolean
  last_used_at: string
  created_at: string
}

export interface TextReplacementRule {
  find: string
  replace: string
  is_regex?: boolean
}

export interface RelayPreset {
  id: string
  name: string
  sources: BroadcastTarget[]
  targets: BroadcastTarget[]
  poll_interval_secs: number
  send_interval: number
  send_interval_max?: number | null
  include_keywords: string[]
  exclude_keywords: string[]
  replacements: TextReplacementRule[]
  strip_links: boolean
  prepend_header?: string
  append_footer: string
  drop_author: boolean
  ai_rewrite: boolean
  ai_prompt: string
  no_webpage: boolean
  silent: boolean
  active_start?: string | null
  active_end?: string | null
  standby_tag?: string
  backfill_count?: number
  skip_forwarded?: boolean
  skip_media_only?: boolean
  require_media?: boolean
  dedup_window_mins?: number
  min_text_len?: number
  publish_bot_id?: string
  publish_bot_targets?: string[]
  publish_bot_buttons?: BotInlineButton[][]
  publish_bot_protect_content?: boolean
  publish_bot_pin_after_send?: boolean
  publish_bot_auto_delete_after_mins?: number
  created_at: string
  updated_at: string
}

export interface WebhookDeliveryRecord {
  id: string
  time: string
  event: string
  url: string
  ok: boolean
  http_status: number | null
  latency_ms: number
  error: string
  data: Record<string, any>
  replayed?: boolean
}

export interface InboxSummaryResult {
  summary: string
  intent_level: 'high' | 'medium' | 'low'
  suggested_status: LeadCrmStatus
  suggested_tags: string[]
  next_action: string
  model: string
}

export interface SourceRoiRow {
  source_group: string
  total: number
  contacted: number
  replied: number
  converted: number
  reply_rate_pct: number
  conversion_rate_pct: number
}

export interface VariantRoiRow {
  variant: string
  contacted: number
  replied: number
  converted: number
  reply_rate_pct: number
  conversion_rate_pct: number
}

export interface OperatorWorkloadRow {
  operator: string
  replies: number
  claimed_dialogs: number
  total_ops: number
}

export interface FailureReasonRow {
  reason: string
  count: number
  pct: number
}

export interface ProxyOverloadRow {
  endpoint: string
  bound_accounts: number
  account_labels: string[]
  pool_status: string
}

export interface DashboardData {
  version: string
  days?: number
  accounts_total: number
  accounts_valid: number
  accounts_restricted: number
  accounts_invalid?: number
  accounts_frozen?: number
  tasks_total: number
  tasks_running: number
  tasks_recoverable: number
  schedules_active: number
  auto_reply_rules_active?: number
  dedup_sent: number
  dedup_pending: number
  daily_stats: DailyStatPoint[]
  account_stats: AccountStatRow[]
  op_breakdown?: OpBreakdownRow[]
  tag_health?: TagHealthRow[]
  today_direct_by_account?: Record<string, number>
  today_quotas?: AccountDailyQuotaSummary[]
  dead_groups?: DeadGroupDiagnostic[]
  source_roi?: SourceRoiRow[]
  variant_roi?: VariantRoiRow[]
  operator_workload?: OperatorWorkloadRow[]
  failure_reasons?: FailureReasonRow[]
  proxy_overloads?: ProxyOverloadRow[]
  lead_funnel?: LeadFunnelStats | null
  due_follow_ups?: number
  proxy_pool_summary?: {
    total: number
    ok: number
    failed: number
    untested: number
  } | null
  top_auto_reply_rules?: {
    id: string
    name: string
    enabled: boolean
    hit_count: number
    ai_hit_count: number
    group_hit_count: number
    last_hit_at: string
  }[]
  bots_summary?: {
    total: number
    online: number
    error_bots?: number
    polling: number
    webhook_hosted?: number
    subscribers: number
    active_subscribers?: number
    blocked_subscribers?: number
    total_received?: number
    total_sent?: number
    inbox_unread_count?: number
    top_bots?: {
      id: string
      label: string
      username: string
      status: string
      mode: 'polling' | 'webhook' | 'idle'
      active_subscribers: number
      blocked_subscribers: number
      received_count: number
      sent_count: number
    }[]
  } | null
  warmup_summary?: {
    warmed_accounts: number
    total_accounts: number
    total_runs: number
    top_accounts: {
      id: string
      label: string
      phone: string
      runs: number
      tags: string[]
    }[]
  } | null
  omni_summary?: {
    inboxes_total: number
    inboxes_active: number
    inboxes_error: number
    open_conversations: number
    pending_conversations: number
    snoozed_conversations: number
    unassigned_conversations: number
    sla_overdue_conversations?: number
    unread_messages: number
    avg_csat: number | null
    csat_count: number
    contacts_total: number
    channels: {
      channel_type: OmniChannelType | string
      label: string
      inboxes: number
      open: number
      unread: number
    }[]
  } | null
  phone_resolve_summary?: {
    tasks_count: number
    total_checked: number
    matched: number
    with_username: number
    popular_contacts: number
  } | null
  data_dir: string
  db_backend?: 'sqlite' | 'mysql'
  db_label?: string
  has_local_sqlite?: boolean
  is_default_password: boolean
}

export interface BotCommandItem {
  command: string
  description: string
}

export interface BotInlineButton {
  text: string
  url: string
  callback_data: string
  web_app_url?: string
  copy_text?: string
}

export type BotAutoReplyMatchType =
  | 'command'
  | 'callback'
  | 'contains'
  | 'exact'
  | 'regex'
  | 'fallback'

export interface BotAutoReplyRule {
  id: string
  match_type: BotAutoReplyMatchType
  pattern: string
  reply_text: string
  photo_url?: string
  auto_tag?: string
  react_emoji?: string
  parse_mode: 'html' | 'markdown' | 'plain'
  inline_buttons: BotInlineButton[][]
  reply_keyboard?: string[][]
  chat_scope?: 'all' | 'private' | 'group' | string
  cooldown_secs?: number
  reply_to_trigger?: boolean
  auto_delete_after_mins?: number
  edit_in_place?: boolean
  callback_toast?: string
  message_effect_id?: string
  enabled: boolean
  hit_count: number
}

export type BotCommandScope =
  | 'default'
  | 'all_private_chats'
  | 'all_group_chats'
  | 'all_chat_administrators'

export interface BotInlineArticle {
  id: string
  title: string
  description: string
  keywords: string
  message_text: string
  parse_mode: 'html' | 'markdown' | 'plain'
  thumb_url: string
  inline_buttons: BotInlineButton[][]
  enabled: boolean
}

export interface BotInlineQueryPreviewItem {
  id: string
  title: string
  description: string
  rendered_text: string
  parse_mode: string
  thumb_url: string
  inline_buttons: BotInlineButton[][]
  score: number
}

export interface ManagedBotView {
  id: string
  token_masked: string
  has_token: boolean
  bot_user_id: number
  username: string
  name: string
  short_description: string
  description: string
  can_join_groups: boolean
  can_read_all_group_messages: boolean
  supports_inline_queries: boolean
  webhook_url: string
  has_webhook_secret?: boolean
  webhook_pending_count: number
  webhook_last_error: string
  polling_enabled: boolean
  polling_running: boolean
  last_update_id: number
  commands: BotCommandItem[]
  auto_replies: BotAutoReplyRule[]
  ai_fallback_enabled: boolean
  ai_prompt: string
  kb_categories: string[]
  auto_approve_join_requests: boolean
  join_request_welcome_text: string
  join_request_welcome_photo_url?: string
  join_request_welcome_buttons: BotInlineButton[][]
  join_request_auto_crm: boolean
  group_welcome_enabled: boolean
  group_welcome_text: string
  group_welcome_photo_url?: string
  group_welcome_buttons: BotInlineButton[][]
  group_welcome_auto_delete_mins?: number
  group_delete_service_messages?: boolean
  inline_articles: BotInlineArticle[]
  group_antispam_enabled: boolean
  group_antispam_block_links: boolean
  group_antispam_whitelist_domains?: string[]
  group_antispam_block_forwards: boolean
  group_antispam_keywords: string[]
  group_antispam_action: 'delete' | 'delete_mute_1h' | 'delete_mute_24h' | 'delete_ban' | string
  group_antispam_warn_text: string
  group_antispam_warn_auto_delete_mins?: number
  group_antiflood_max_msgs?: number
  group_captcha_enabled?: boolean
  group_captcha_timeout_mins?: number
  group_captcha_prompt?: string
  force_sub_enabled: boolean
  force_sub_chat_id: string
  force_sub_invite_url: string
  force_sub_prompt: string
  stars_fulfillment_text?: string
  stars_fulfillment_buttons?: BotInlineButton[][]
  stars_auto_crm?: boolean
  admin_forward_chat_id?: string
  admin_forward_mode?: 'off' | 'unmatched' | 'all' | string
  persistent_keyboard?: string[][]
  persistent_keyboard_placeholder?: string
  channel_auto_buttons_enabled?: boolean
  channel_auto_buttons?: BotInlineButton[][]
  channel_auto_react_emoji?: string
  duty_active_start?: string
  duty_active_end?: string
  off_hours_reply_text?: string
  off_hours_cooldown_mins?: number
  status: string
  last_error: string
  tags: string[]
  remark: string
  total_sent: number
  total_received: number
  subscriber_count: number
  active_subscriber_count: number
  created_at: string
  updated_at: string
}

export interface BotSubscriberRecord {
  bot_id: string
  chat_id: number
  chat_type: 'private' | 'group' | 'supergroup' | 'channel' | string
  title: string
  username: string
  last_text: string
  start_param?: string
  tags?: string[]
  note?: string
  blocked: boolean
  first_seen_at: string
  last_seen_at: string
}

export interface BotCampaignStat {
  campaign: string
  total: number
  active: number
  blocked: number
  retention_pct: number
  last_seen_at: string
}

export interface BotMenuButtonConfig {
  kind: 'default' | 'commands' | 'web_app' | string
  text: string
  web_app_url: string
}

export interface BotDefaultAdminRights {
  for_channels: boolean
  is_anonymous: boolean
  can_manage_chat: boolean
  can_delete_messages: boolean
  can_manage_video_chats: boolean
  can_restrict_members: boolean
  can_promote_members: boolean
  can_change_info: boolean
  can_invite_users: boolean
  can_post_messages: boolean
  can_edit_messages: boolean
  can_pin_messages: boolean
  can_manage_topics: boolean
}

export interface BotAntispamEvalOutcome {
  triggered: boolean
  reason: string
  action: string
  action_label: string
  rendered_warning: string
}

export interface BotActivityEvent {
  id: string
  bot_id: string
  direction: 'in' | 'out' | string
  kind: 'message' | 'callback' | 'reply' | 'ai_reply' | 'manual' | 'join_request' | 'inline_query' | 'relay' | 'antispam' | 'force_sub' | 'payment' | string
  chat_id: number
  message_id?: number
  thread_id?: number
  group_chat_id?: number
  sender_user_id?: number
  business_connection_id?: string
  chat_type: string
  sender_name: string
  username: string
  text: string
  note: string
  created_at: string
}

export interface BotStarTransactionItem {
  id: string
  direction: 'in' | 'out' | string
  amount: number
  date_ts: number
  date: string
  user_id?: number
  peer_label: string
  username: string
  invoice_payload: string
}

export interface BotStarsLedgerSummary {
  net_stars: number
  total_received_stars: number
  total_outgoing_stars: number
  transaction_count: number
  transactions: BotStarTransactionItem[]
}

export interface BotWebhookProbeResult {
  url: string
  reachable: boolean
  status_code: number
  latency_ms: number
  secret_sent: boolean
  self_hosted_probe: boolean
  secret_verified: boolean
  response_preview: string
  message: string
}

export interface BotDailyGrowthPoint {
  date: string
  new_subscribers: number
  new_private: number
  new_groups: number
}

export interface BotRulePerformanceItem {
  id: string
  match_type: string
  pattern: string
  auto_tag: string
  enabled: boolean
  hit_count: number
  share_pct: number
}

export interface BotTagDistributionItem {
  tag: string
  total: number
  active: number
  share_pct: number
}

export interface BotMatrixRankItem {
  bot_id: string
  name: string
  username: string
  status: string
  mode: 'polling' | 'webhook' | 'idle' | string
  tags: string[]
  total_subscribers: number
  active_subscribers: number
  blocked_subscribers: number
  retention_pct: number
  new_7d: number
  total_received: number
  total_sent: number
  total_rule_hits: number
  warning: string
}

export interface BotMatrixOverlapCustomer {
  chat_id: number
  title: string
  username: string
  bot_count: number
  bot_ids: string[]
  bot_names: string[]
  last_seen_at: string
}

export interface BotMatrixAnalyticsReport {
  total_bots: number
  active_bots: number
  total_subscribers: number
  active_subscribers: number
  blocked_subscribers: number
  avg_retention_pct: number
  new_7d_total: number
  total_received: number
  total_sent: number
  total_rule_hits: number
  high_churn_bots: number
  unique_subscribers?: number
  unique_active_subscribers?: number
  overlapping_subscribers?: number
  overlap_rate_pct?: number
  top_overlapping_customers?: BotMatrixOverlapCustomer[]
  ranking: BotMatrixRankItem[]
}

export interface BotChatRightsSnapshot {
  status: string
  is_admin: boolean
  can_delete_messages: boolean
  can_restrict_members: boolean
  can_pin_messages: boolean
  can_invite_users: boolean
  can_post_messages: boolean
  can_manage_chat: boolean
}

export interface BotAnalyticsSummary {
  bot_id: string
  total_subscribers: number
  active_subscribers: number
  blocked_subscribers: number
  retention_pct: number
  private_active: number
  group_active: number
  channel_active: number
  tagged_subscribers: number
  total_received: number
  total_sent: number
  total_rule_hits: number
  daily_growth_14d: BotDailyGrowthPoint[]
  top_rules: BotRulePerformanceItem[]
  top_tags: BotTagDistributionItem[]
  top_campaigns: BotCampaignStat[]
}

export interface GlobalBotActivityEvent extends BotActivityEvent {
  bot_name: string
  bot_username: string
  bot_label: string
}

export interface PendingBotAutoDeleteItem {
  bot_id: string
  chat_target: string
  message_id: number
  delete_at_ts: number
  delete_at: string
  remaining_secs: number
  retry_count: number
}

export interface MatrixBroadcastBotReport {
  bot_id: string
  bot_label: string
  total: number
  sent: number
  failed: number
  blocked_newly: number
  dedup_skipped?: number
  errors: string[]
}

export interface BotChatAdminItem {
  user_id: number
  name: string
  username: string
  is_bot: boolean
  status: 'creator' | 'administrator' | string
  custom_title: string
  is_anonymous: boolean
  can_promote_members: boolean
  can_delete_messages: boolean
  can_restrict_members: boolean
  can_change_info: boolean
  can_invite_users: boolean
  can_post_messages: boolean
  can_pin_messages: boolean
}

export interface BotChatActionOutcome {
  action:
    | 'member_count'
    | 'create_invite'
    | 'create_subscription_invite'
    | 'revoke_invite'
    | 'delete_photo'
    | 'create_forum_topic'
    | 'close_forum_topic'
    | 'reopen_forum_topic'
    | 'delete_forum_topic'
    | 'leave'
    | 'refresh'
    | 'check_rights'
    | string
  chat_id: number
  member_count?: number | null
  invite_link?: string | null
  subscription_price?: number | null
  subscription_period?: number | null
  forum_topic_id?: number | null
  forum_target?: string | null
  left?: boolean | null
  subscriber?: BotSubscriberRecord | null
  rights?: BotChatRightsSnapshot | null
  admins?: BotChatAdminItem[] | null
  message: string
}

export interface BotRuleTestOutcome {
  matched: boolean
  rule_index?: number | null
  rule_id?: string | null
  match_type?: string | null
  pattern?: string | null
  parse_mode?: string | null
  photo_url?: string
  rendered_reply: string
  inline_buttons: BotInlineButton[][]
  would_trigger_ai_fallback: boolean
  note: string
}

export interface MatrixBotSubscriberHit extends BotSubscriberRecord {
  bot_name: string
  bot_username: string
  bot_label: string
}

export interface MatrixBotSubscriberSearchResponse {
  ok: boolean
  total_matched: number
  active_matched: number
  blocked_matched: number
  unique_chats: number
  bots_matched: number
  returned: number
  items: MatrixBotSubscriberHit[]
}

export type AccountRoleType = 'inviter' | 'engager' | 'collector'

export interface AccountRoleBadge {
  id: string
  name: string
  role_type: AccountRoleType | string
  enabled: boolean
}

export interface AccountRoleProfile {
  id: string
  name: string
  role_type: AccountRoleType | string
  enabled: boolean
  account_ids: string[]
  persona_prompt: string
  target_groups: BroadcastTarget[]
  remark: string
  standby_tag?: string
  schedule_enabled: boolean
  schedule_time: string
  schedule_jitter_mins?: number
  schedule_weekdays?: number[]
  active_start: string
  active_end: string
  // Inviter
  invite_group_link: string
  invite_targets: string[]
  invite_lead_tag: string
  invite_lead_statuses?: string[]
  invite_skip_already_invited?: boolean
  invite_mark_lead_tag?: string
  invite_multi_group_mode?: 'round_robin' | 'spread' | 'first' | string
  invite_group_cursor?: number
  invite_daily_limit: number
  invite_interval_secs: number
  invite_standby_tag: string
  invite_fallback_dm_text?: string
  // Engager
  engage_use_ai: boolean
  engage_reply_to_recent: boolean
  engage_persona_pool?: string[]
  engage_duo_mode?: boolean
  engage_skip_if_self_last_n?: number
  engage_skip_if_recent_busy_mins?: number
  engage_min_silent_mins?: number
  engage_scripts: string[]
  engage_reaction_emojis: string[]
  engage_reaction_probability: number
  engage_messages_per_run: number
  engage_interval_min: number
  engage_interval_max: number
  engage_context_messages: number
  // Collector
  collector_rss_urls: string[]
  collector_web_urls: string[]
  collector_tg_channels: string[]
  collector_hotlist_platforms?: string[]
  collector_hotlist_api_url?: string
  collector_search_queries?: string[]
  collector_search_engine?: 'google_news' | 'bing_news' | 'tavily' | 'serper' | string
  collector_search_api_key?: string
  collector_report_mode?: 'incremental' | 'current' | 'daily' | string
  collector_filter_method?: 'keyword' | 'ai' | 'hybrid' | string
  collector_ai_interests?: string
  collector_ai_min_score?: number
  collector_keyword_rules?: string
  collector_display_mode?: 'keyword' | 'platform' | string
  collector_show_new_section?: boolean
  collector_standalone_platforms?: string[]
  collector_standalone_top_n?: number
  collector_keywords: string[]
  collector_exclude_keywords?: string[]
  collector_rank_threshold?: number
  collector_weight_rank?: number
  collector_weight_frequency?: number
  collector_weight_hotness?: number
  collector_lookback_hours: number
  collector_max_items: number
  collector_use_ai: boolean
  collector_ai_analysis_mode?: 'digest' | 'sentiment' | 'trend' | 'translate_zh' | string
  collector_digest_prompt: string
  collector_header_title: string
  collector_parse_mode: 'html' | 'markdown' | 'plain' | string
  collector_silent: boolean
  collector_no_webpage: boolean
  collector_pin_after_send: boolean
  collector_review_mode?: boolean
  collector_notify_webhook?: boolean
  collector_notify_bot_id?: string
  collector_notify_omni_inbox_ids?: string[]
  collector_cover_image_url?: string
  collector_followup_role_id?: string
  collector_followup_delay_secs?: number
  collector_review_timeout_mins?: number
  collector_review_timeout_action?: 'publish' | 'discard' | string
  // Runtime stats
  last_run_at: string
  last_run_slot: string
  last_status: string
  total_runs: number
  created_at: string
  updated_at: string
}

export interface SaveAccountRolePayload {
  id?: string
  name: string
  role_type: AccountRoleType | string
  enabled?: boolean
  account_ids: string[]
  persona_prompt?: string
  target_groups?: BroadcastTarget[]
  remark?: string
  standby_tag?: string
  schedule_enabled?: boolean
  schedule_time?: string
  schedule_jitter_mins?: number
  schedule_weekdays?: number[]
  active_start?: string
  active_end?: string
  invite_group_link?: string
  invite_targets?: string[]
  invite_lead_tag?: string
  invite_lead_statuses?: string[]
  invite_skip_already_invited?: boolean
  invite_mark_lead_tag?: string
  invite_multi_group_mode?: string
  invite_daily_limit?: number
  invite_interval_secs?: number
  invite_standby_tag?: string
  invite_fallback_dm_text?: string
  engage_use_ai?: boolean
  engage_reply_to_recent?: boolean
  engage_persona_pool?: string[]
  engage_duo_mode?: boolean
  engage_skip_if_self_last_n?: number
  engage_skip_if_recent_busy_mins?: number
  engage_min_silent_mins?: number
  engage_scripts?: string[]
  engage_reaction_emojis?: string[]
  engage_reaction_probability?: number
  engage_messages_per_run?: number
  engage_interval_min?: number
  engage_interval_max?: number
  engage_context_messages?: number
  collector_rss_urls?: string[]
  collector_web_urls?: string[]
  collector_tg_channels?: string[]
  collector_hotlist_platforms?: string[]
  collector_hotlist_api_url?: string
  collector_search_queries?: string[]
  collector_search_engine?: string
  collector_search_api_key?: string
  collector_report_mode?: string
  collector_filter_method?: string
  collector_ai_interests?: string
  collector_ai_min_score?: number
  collector_keyword_rules?: string
  collector_display_mode?: string
  collector_show_new_section?: boolean
  collector_standalone_platforms?: string[]
  collector_standalone_top_n?: number
  collector_keywords?: string[]
  collector_exclude_keywords?: string[]
  collector_rank_threshold?: number
  collector_weight_rank?: number
  collector_weight_frequency?: number
  collector_weight_hotness?: number
  collector_lookback_hours?: number
  collector_max_items?: number
  collector_use_ai?: boolean
  collector_ai_analysis_mode?: string
  collector_digest_prompt?: string
  collector_header_title?: string
  collector_parse_mode?: string
  collector_silent?: boolean
  collector_no_webpage?: boolean
  collector_pin_after_send?: boolean
  collector_review_mode?: boolean
  collector_notify_webhook?: boolean
  collector_notify_bot_id?: string
  collector_notify_omni_inbox_ids?: string[]
  collector_cover_image_url?: string
  collector_followup_role_id?: string
  collector_followup_delay_secs?: number
  collector_review_timeout_mins?: number
  collector_review_timeout_action?: 'publish' | 'discard' | string
}

export interface BotChatMessageRecord {
  id: string
  bot_id: string
  chat_id: number
  chat_title: string
  username: string
  direction: 'in' | 'out' | string
  sender_name: string
  kind: string
  text: string
  media_label: string
  tg_message_id?: number | null
  read: boolean
  created_at: string
}

export interface BotChatThreadSummary {
  bot_id: string
  bot_name: string
  bot_username: string
  chat_id: number
  chat_title: string
  username: string
  chat_type: string
  tags: string[]
  blocked: boolean
  unread_count: number
  last_message: string
  last_direction: string
  last_at: string
  message_count: number
}

export interface BotInboxThreadsResponse {
  threads: BotChatThreadSummary[]
  total_threads: number
  total_unread: number
}

export interface CustomerCrossAccountTouchpoint {
  account_id: string
  account_label: string
  status: 'open' | 'following' | 'resolved' | string
  assignee: string
  follow_up_at: string
  note_preview: string
  updated_at: string
}

export interface CustomerCrossBotTouchpoint {
  bot_id: string
  bot_name: string
  bot_username: string
  unread_count: number
  message_count: number
  last_active_at: string
  blocked: boolean
  tags: string[]
}

export interface CustomerCrossTouchpoints {
  other_accounts: CustomerCrossAccountTouchpoint[]
  other_bots: CustomerCrossBotTouchpoint[]
  dm_dedup_status?: 'sent' | 'reserved' | 'blacklisted' | string | null
  total_collisions: number
}

export interface BotInboxMessagesResponse {
  bot_id: string
  chat_id: number
  messages: BotChatMessageRecord[]
  subscriber?: BotSubscriberRecord | null
  crm_lead?: LeadPoolEntry | null
  cross_touchpoints?: CustomerCrossTouchpoints | null
}

export interface NurtureRunResult {
  ok: boolean
  nurture_tag: string
  graduate_tag: string
  graduate_days: number
  graduated_count: number
  graduated_ids: string[]
  remaining_nurture_count: number
  stage_channels: number
  stage_react_prob: number
  warmup_task_id?: string | null
}

export interface ProxyBatchRiskRow {
  group_label: string
  proxy_count: number
  failed_proxies: number
  bound_accounts: number
  healthy_accounts: number
  restricted_accounts: number
  dead_accounts: number
  risk_rate_pct: number
}

export interface TagSurvivalRow {
  tag: string
  total_accounts: number
  healthy_accounts: number
  restricted_accounts: number
  dead_accounts: number
  survival_rate_pct: number
  avg_age_days: number
}

export interface RiskAttributionReport {
  days: number
  generated_at: string
  total_accounts: number
  healthy_accounts: number
  restricted_accounts: number
  dead_accounts: number
  overall_survival_pct: number
  proxy_batch_risk: ProxyBatchRiskRow[]
  tag_survival_risk: TagSurvivalRow[]
  channel_summary: Record<string, any>
}

export interface RoleDigestDraft {
  id: string
  role_id: string
  role_name: string
  digest_text: string
  parse_mode: string
  item_count: number
  used_ai: boolean
  warnings: string[]
  target_groups: BroadcastTarget[]
  sent_fingerprints: string[]
  status: 'pending' | 'published' | 'discarded' | string
  created_at: string
  published_at: string
  auto_action_at?: string
}

export interface RoleSourceHealthRecord {
  source_key: string
  source_kind: 'rss' | 'web' | 'telegram' | string
  consecutive_failures: number
  last_ok_at: string
  last_error_at: string
  last_error: string
  last_item_count: number
}

export interface AccountRoleConflict {
  account_id: string
  account_label: string
  severity: 'high' | 'medium' | string
  role_names: string[]
  role_types: string[]
  reason: string
}

export interface RolePerRoleAnalytics7d {
  runs_7d: number
  succeeded_7d: number
  failed_7d: number
  skipped_7d: number
  success_rate_pct: number
}

export interface RoleMatrixAnalytics7d {
  total_runs: number
  total_succeeded: number
  total_failed: number
  success_rate_pct: number
  per_role: Record<string, RolePerRoleAnalytics7d>
}

export interface AccountRolesSummary {
  total: number
  inviter: number
  engager: number
  collector: number
  scheduled: number
}

export interface HotlistPlatformMeta {
  id: string
  label: string
  category: string
}

export interface RoleOmniNotifyInboxOption {
  id: string
  name: string
  channel_type: string
  channel_label: string
}

export interface AccountRolesListResponse {
  roles: AccountRoleProfile[]
  running_role_ids: string[]
  account_roles_map: Record<string, AccountRoleBadge[]>
  invite_ledger_counts?: Record<string, number>
  digest_seen_counts?: Record<string, number>
  engage_memory_counts?: Record<string, number>
  engage_write_blocks?: Record<string, RoleEngageWriteBlock[]>
  membership_gaps?: Record<string, RoleMembershipGap[]>
  conflicts?: AccountRoleConflict[]
  source_health_map?: Record<string, RoleSourceHealthRecord[]>
  drafts?: RoleDigestDraft[]
  pending_drafts_count?: number
  hotlist_catalog?: HotlistPlatformMeta[]
  omni_notify_inboxes?: RoleOmniNotifyInboxOption[]
  analytics_7d?: RoleMatrixAnalytics7d
  summary: AccountRolesSummary
}

export interface CollectedInfoItem {
  source_kind: 'rss' | 'web' | 'telegram' | 'hotlist' | 'search' | string
  source_label: string
  title: string
  summary: string
  url: string
  published_at: string
  published_ts: number
  topic_group?: string
  rank?: number | null
  prev_rank?: number | null
  rank_delta?: number | null
  first_seen_at?: string
  appearances?: number
  hot_value?: string
  hot_score?: number
  cross_source_count?: number
  is_new?: boolean
  is_top_rank?: boolean
  ai_relevance_score?: number | null
  ai_reason?: string
  is_standalone?: boolean
}

export interface RoleDigestPreviewResult {
  ok: boolean
  report_mode?: string
  filter_method?: string
  display_mode?: string
  show_new_section?: boolean
  ai_analysis_mode?: string
  item_count: number
  new_item_count?: number
  already_sent_count?: number
  already_sent_indices?: number[]
  seen_history_count?: number
  items: CollectedInfoItem[]
  standalone_items?: CollectedInfoItem[]
  digest_text: string
  used_ai: boolean
  ai_note?: string | null
  warnings: string[]
}

export interface RoleIntelArchiveEntry {
  id: string
  role_id: string
  role_name: string
  date: string
  fingerprint: string
  source_kind: string
  source_label: string
  topic_group?: string
  title: string
  summary?: string
  url?: string
  best_rank?: number | null
  last_rank?: number | null
  rank_delta?: number | null
  hot_value?: string
  hot_score?: number
  cross_source_count?: number
  appearances?: number
  ai_relevance_score?: number | null
  first_seen_at?: string
  last_seen_at?: string
}

export interface RoleIntelDailyBucket {
  date: string
  short_date: string
  count: number
  best_rank?: number | null
  avg_score: number
  max_score: number
}

export interface RoleIntelTrendAnalytics {
  days: number
  total_entries: number
  active_days: number
  lifecycle: string
  peak_date: string
  peak_count: number
  best_rank?: number | null
  summary_text: string
  daily_series: RoleIntelDailyBucket[]
  top_platforms: Array<{ label: string; count: number }>
  top_topics: Array<{ topic: string; count: number }>
}

export interface RoleIntelSearchResponse {
  ok: boolean
  days: number
  count: number
  trend: RoleIntelTrendAnalytics
  entries: RoleIntelArchiveEntry[]
  available_topics: string[]
}

export interface RoleIntelSummarizeResponse {
  ok: boolean
  days: number
  source_count: number
  used_ai: boolean
  ai_note?: string | null
  trend: RoleIntelTrendAnalytics
  report_text: string
  saved_draft_id?: string | null
}

export interface RoleEngagePreviewResult {
  ok: boolean
  reply_text: string
  used_ai: boolean
  ai_note?: string | null
  fallback_sample?: string | null
  sample_emoji?: string | null
  script_pool_total?: number
  group_pool_status?: RoleEngageGroupPoolStatus[]
}

export type RoleTimelineSlotState = 'done' | 'due' | 'pending' | 'missed' | 'blocked'

export interface RoleTimelineSlot {
  role_id: string
  role_name: string
  role_type: AccountRoleType | string
  date: string
  slot_hm: string
  eff_hm: string
  offset_mins: number
  state: RoleTimelineSlotState
  account_ids: string[]
  report_mode_override?: string | null
  ai_analysis_mode_override?: string | null
}

export interface RoleTimelineCollision {
  date: string
  role_a_id: string
  role_a_name: string
  eff_hm_a: string
  role_b_id: string
  role_b_name: string
  eff_hm_b: string
  gap_mins: number
  shared_account_ids: string[]
  shared_account_labels: string[]
}

export interface RoleTimelineScheduleJob {
  id: string
  name: string
  job_type: string
  next_run_at: string
  offset_mins: number
  account_ids: string[]
}

export interface RoleScheduleTimelineResponse {
  now: string
  slots: RoleTimelineSlot[]
  schedule_jobs?: RoleTimelineScheduleJob[]
  collisions: RoleTimelineCollision[]
  summary: {
    done: number
    due: number
    pending: number
    missed: number
    blocked: number
    collisions: number
  }
}

export interface RoleMembershipGap {
  account_id: string
  account_label: string
  group_id: number
  group_title: string
  username: string
}

export interface RoleEngageWriteBlock {
  account_id: string
  account_label: string
  group_id: number
  group_title: string
  reason: string
  blocked_at: string
}

export interface RoleEngageGroupPoolStatus {
  group_id: number
  group_title: string
  memory_lines: number
  fresh_scripts: number
}

export interface AutoReplyUnmatchedEntry {
  norm_key: string
  sample_text: string
  hit_count: number
  scene: string
  last_sender: string
  last_account_id: string
  last_account_label: string
  first_seen_at: string
  last_seen_at: string
}

export interface AutoReplyUnmatchedListResponse {
  items: AutoReplyUnmatchedEntry[]
  total_items: number
  total_hits: number
}

export interface BroadcastPrecheckIssue {
  index: number
  account_id: string
  account_label: string
  group_id: number
  group_title: string
  severity: 'error' | 'warn' | string
  code:
    | 'dead_account'
    | 'restricted_account'
    | 'quota_exhausted'
    | 'write_blocked'
    | 'cannot_post'
    | 'not_in_group'
    | 'duplicate_group'
    | string
  reason: string
}

export interface BroadcastPrecheckResult {
  ok: boolean
  total_targets: number
  healthy_ready: number
  blocking_count: number
  warning_count: number
  duplicate_collisions: number
  clean_indices: number[]
  issues: BroadcastPrecheckIssue[]
}

export interface DirectListPrecheckIssue {
  raw: string
  code: 'invalid' | 'duplicate' | 'blacklisted' | 'already_sent' | 'crm_completed' | string
  reason: string
}

export interface DirectListPrecheckResult {
  ok: boolean
  total_lines: number
  valid_unique: number
  invalid_count: number
  duplicate_count: number
  blacklisted_count: number
  already_sent_count: number
  crm_completed_count: number
  active_claimed_count?: number
  own_account_count?: number
  clean_count: number
  clean_targets: string[]
  sender_healthy_count: number
  sender_restricted_count?: number
  sender_unlimited: boolean
  sender_remaining_quota: number | null
  issues: DirectListPrecheckIssue[]
}

export type AiPolishStyle = 'professional' | 'persuasive' | 'concise' | 'polite_decline'

export interface RelaySourceHealthItem {
  source_key: string
  group_id: number
  topic_id?: number | null
  group_title: string
  account_id: string
  account_label: string
  relayed_count: number
  skipped_count: number
  consecutive_errors: number
  last_post_at: string
  last_checked_at: string
  last_error: string
  silent_hours?: number | null
}

export interface RelaySourceHealthResponse {
  ok: boolean
  total_sources: number
  error_sources: number
  silent_24h_sources: number
  items: RelaySourceHealthItem[]
}

// ======================== 全渠道社媒与统一收件箱（Chatwoot 架构） ========================

export type OmniChannelType =
  | 'whatsapp'
  | 'facebook'
  | 'instagram'
  | 'line'
  | 'tiktok'
  | 'twitter'
  | 'wecom'
  | 'qq_official'
  | 'qq_onebot'
  | 'web_widget'
  | 'custom_api'

export interface OmniInboxConfigView {
  phone_number_id: string
  page_id: string
  ig_account_id: string
  business_id: string
  account_id: string
  has_access_token: boolean
  has_app_secret: boolean
  has_verify_token: boolean
  verify_token_hint: string
  corp_id: string
  agent_id: string
  has_encoding_aes_key: boolean
  open_kfid: string
  webhook_url: string
  api_base: string
  widget_token: string
  widget_accent_color: string
  widget_title: string
  widget_welcome_text: string
  widget_allowed_origins: string[]
  sandbox: boolean
}

export interface OmniInboxView {
  id: string
  name: string
  channel_type: OmniChannelType
  channel_label: string
  enabled: boolean
  config: OmniInboxConfigView
  tags: string[]
  greeting_enabled: boolean
  greeting_message: string
  working_hours_enabled: boolean
  working_hours_start: string
  working_hours_end: string
  out_of_office_message: string
  auto_assign_mode: 'none' | 'round_robin' | 'specific' | string
  auto_assign_agent: string
  ai_auto_reply_enabled: boolean
  ai_prompt: string
  kb_categories: string[]
  ai_cooldown_secs: number
  status: string
  last_error: string
  last_event_at: string
  total_received: number
  total_sent: number
  webhook_path: string
  open_conversations: number
  unread_messages: number
  created_at: string
  updated_at: string
}

export interface OmniContact {
  id: string
  name: string
  email: string
  phone: string
  avatar_url: string
  company: string
  tags: string[]
  note: string
  custom_attributes: Record<string, string>
  crm_status: 'new' | 'contacted' | 'replied' | 'converted' | 'ignored' | string
  created_at: string
  updated_at: string
}

export interface OmniContactInbox {
  id: string
  contact_id: string
  inbox_id: string
  channel_type: OmniChannelType
  source_id: string
  handle: string
  created_at: string
  updated_at: string
}

export interface OmniConversation {
  id: string
  inbox_id: string
  channel_type: OmniChannelType
  contact_id: string
  contact_inbox_id: string
  source_id: string
  status: 'open' | 'pending' | 'snoozed' | 'resolved' | string
  priority: 'none' | 'low' | 'medium' | 'high' | 'urgent' | string
  assignee: string
  labels: string[]
  unread_count: number
  snooze_until: string
  first_reply_at: string
  last_incoming_at: string
  last_message_at: string
  last_message_preview: string
  last_ai_replied_at: number
  csat_rating?: number | null
  csat_feedback: string
  created_at: string
  updated_at: string
}

export interface OmniConversationRow extends OmniConversation {
  inbox_name: string
  channel_label: string
  contact_name: string
  contact_phone: string
  contact_email: string
  contact_crm_status: string
  contact_tags: string[]
}

export interface OmniConversationsSummary {
  total_unread: number
  open_count: number
  pending_count: number
  snoozed_count: number
  resolved_count: number
  mine_count: number
  unassigned_count: number
}

export interface OmniAttachment {
  kind: 'image' | 'video' | 'audio' | 'file' | 'location' | string
  url: string
  name: string
  mime_type: string
}

export interface OmniMessage {
  id: string
  conversation_id: string
  inbox_id: string
  message_type: 'incoming' | 'outgoing' | 'private_note' | 'activity' | string
  sender_type: 'contact' | 'agent' | 'bot' | 'system' | string
  sender_name: string
  content: string
  attachments: OmniAttachment[]
  external_msg_id: string
  delivery_status: 'sent' | 'delivered' | 'failed' | 'local' | string
  error_message: string
  created_at: string
}

export interface OmniMacroAction {
  kind:
    | 'send_message'
    | 'add_private_note'
    | 'add_label'
    | 'remove_label'
    | 'set_status'
    | 'set_priority'
    | 'assign_agent'
    | 'snooze_mins'
    | 'set_crm_status'
    | string
  value: string
}

export interface OmniMacro {
  id: string
  name: string
  description: string
  visibility: 'global' | 'personal' | string
  created_by: string
  actions: OmniMacroAction[]
  created_at: string
  updated_at: string
}

export interface OmniAiSummaryResult {
  ok: boolean
  summary: string
  intent_level: 'high' | 'medium' | 'low' | string
  suggested_status: string
  suggested_tags: string[]
  next_action: string
  model: string
  note_saved: boolean
}

export interface PhoneResolveResultRecord {
  phone: string
  status: 'matched' | 'not_found' | 'failed' | string
  user_id: number | null
  access_hash: string | null
  username: string
  name: string
  is_premium: boolean
  last_seen_label: string
  popular_importers?: number
  resolved_by_account_id: string
  resolved_by_account_label: string
  note: string
  resolved_at: string
}

export interface PhoneResolvePrecheckResult {
  ok: boolean
  total_lines: number
  valid_unique: number
  duplicate_count: number
  invalid_count: number
  already_in_crm_count?: number
  already_resolved_count?: number
  blacklisted_count?: number
  invalid_samples: Array<{ raw: string; reason: string }>
  clean_phones: string[]
  fresh_phones?: string[]
  non_blacklisted_phones?: string[]
}

export interface PhoneResolveResultsResponse {
  ok: boolean
  task_id: string
  task_name: string
  task_status: string
  summary: {
    total: number
    matched: number
    with_username: number
    uid_only: number
    not_found: number
    popular_not_found?: number
    failed: number
  }
  results: PhoneResolveResultRecord[]
}

export interface InviteTargetsPrecheckResult {
  ok: boolean
  total_lines: number
  valid_unique: number
  usernames: number
  phones: number
  uids: number
  uids_with_hash: number
  duplicates: number
  invalid_count: number
  already_in_crm_count?: number
  blacklisted_count?: number
  ignored_crm_count?: number
  invalid_samples: Array<{ raw: string; reason: string }>
  clean_targets: string[]
  clean_targets_safe?: string[]
}



