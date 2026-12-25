use crate::crypto_backup::{
  decrypt_backup_envelope, encrypt_backup_payload, extract_email_hint_from_cookies,
  format_cookies_export, is_muse_allowed_cookie_domain, iso8601_utc, normalize_account_proxy,
  parse_cookie_input, parse_legacy_chrome_export, parse_plain_cookie_backup,
  pull_encrypted_webdav, push_encrypted_webdav, summarize_cookie_expiry, test_proxy_connection,
  test_webdav_connection, utc_date_stamp, PLAIN_BACKUP_MAX_BYTES,
};
use crate::group_engine::{
  build_group_member_prompt, build_review_stage_instruction, evaluate_account_quota,
  execute_local_cli_turn, execute_openai_api_turn, execute_plugin_webhook, parse_at_mentions,
  parse_skill_markdown, scan_local_skills_directory, serialize_skill_markdown,
  slugify_skill_name, summarize_latest_round, validate_custom_plugin_manifest, AccountQuotaEval,
  EligibleMember,
};
use crate::models::{
  blank_group_chat_attachment_paths, ensure_builtin_plugins, generate_random_hex,
  generate_relay_e2ee_key, load_store_with_health, merge_site_adapters, now_ms,
  prepare_team_attachment_dir, remove_validated_team_attachment, resolve_adapter_for_host,
  save_store_atomic_result, store_backup_path, validate_team_room_for_attachments,
  validated_team_attachment_path, write_new_private_file, AccountBotState,
  AccountPageError, AutoApproveLogEntry, BackupPayload, CookieSpec, DownloadItemRecord, ExternalAgentRecord,
  GroupChatMessage, GroupChatRecord, GroupMemberRole, GroupSharedSkill, ManagerSnapshot, MemberKey,
  PlainCookieBackup, PlainCookieBackupAccount,
  MuseAccountRecord, MuseStoreFile, PluginSlashCommand, QuickPromptRecord, QuotaDetail, RelayState,
  SiteAdapterConfig, SiteAdaptersSnapshot, SkillRecord, SyncImportSummary, TeamAttachment,
  LastBlockedNavigation, StoreHealth, TeamMemberProfile, TeamReaction, TeamTask, TeamTaskActivity, UpdateState, WebDavConfig,
};
use crate::muse_scripts;
use crate::team_engine::{
  apply_team_actions, apply_team_reactions, build_team_prompt, default_team_profiles,
  member_display_name, parse_team_reply, TeamTurnBudget, TEAM_COLORS,
};
use crate::updater::{download_and_install_verified, fetch_latest_github_release, VerifiedUpdate};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tauri::{AppHandle, LogicalPosition, LogicalSize, Manager};
use tokio::sync::Mutex;
use url::Url;

const SIDEBAR_WIDTH: f64 = 284.0;
const TOP_BAR_HEIGHT: f64 = 44.0;
const ACCOUNT_SUBBAR_HEIGHT: f64 = 78.0;
const SPLIT_HEADER_HEIGHT: f64 = 32.0;
const SPLIT_DIVIDER_WIDTH: f64 = 6.0;
const MAX_WARM_VIEWS: usize = 8;
const AUTO_ROUTE_COOLDOWN_MS: i64 = 45_000;

/// Methods allowed while the store is in recovery/read-only mode
/// (Batch 1 revision item 3). Conservative allowlist, audited against
/// every dispatch/relay arm: snapshot and reads, ephemeral window /
/// navigation state that is never persisted, external-open of an
/// already-validated target, and pure probes/checks with no store
/// write, no persist, and no network write. Everything else is a
/// mutation for this gate — including look-alikes that secretly
/// write: `selectAccount` (persists last-active), `setUiLanguage`
/// (persists settings), `refreshAccountQuota` (probe rewrites
/// account fields), `scanLocalSkillsFolder` (imports),
/// `testWebDav` (persists the WebDAV config before probing),
/// `freeBackgroundMemory`/`cancelDownload` (destructive ephemeral
/// state), exports (file writes, secret reads), and unknown methods.
fn is_read_only_dispatch_method(method: &str) -> bool {
  matches!(
    method,
    // Snapshot / reads.
    "getSnapshot"
      | "scanScheduledTasks"
      | "readActiveMuseLatestReply"
      | "readAccountLatestReply"
      // Ephemeral window/navigation state only; never persisted.
      // selectGroupChat/selectTeam only move the active pointer,
      // unlike selectAccount which persists last-active.
      | "setSection"
      | "setModalOpen"
      | "setSidebarCollapsed"
      | "startWindowDrag"
      | "toggleWindowZoom"
      | "setMiniMode"
      | "setSplitView"
      | "setActiveMuseZoom"
      | "selectGroupChat"
      | "selectTeam"
      // Viewing the already-open account page / opening externally.
      | "reloadActiveMuse"
      | "navigateActiveMuse"
      | "copyActiveMuseUrl"
      | "openExternalUrl"
      | "openBlockedNavigation"
      | "revealDownload"
      // Pure checks/probes: no store write, persist, or network write.
      // (testWebDav is excluded: it persists its config first.)
      | "checkForUpdates"
      | "testProxy"
      | "testRelayEndpoint"
      // Relay reads (handle_relay_rpc shares this gate so the mobile
      // lane cannot mutate around the desktop lock).
      | "relay.snapshot"
      | "relay.getChat"
      | "relay.loadEarlierChat"
      | "relay.listThreads"
      | "relay.listSpaces"
      | "relay.getGroup"
  )
}

/// Pure gate logic, testable without Tauri: outside recovery
/// read-only everything is allowed (unknown methods still fail in
/// the match below); inside it only the allowlist passes. Keyed on
/// both signals so an inconsistent health record fails closed,
/// while `save_error` (can_persist=true) still allows retrying.
fn dispatch_allowed_for_store_health(health: &StoreHealth, method: &str) -> bool {
  if health.can_persist && health.status != "recovery_read_only" {
    return true;
  }
  is_read_only_dispatch_method(method)
}

fn read_only_dispatch_error(method: &str) -> String {
  format!(
    "Mode pemulihan hanya-baca aktif: {method} ditolak agar data lama tidak tertimpa."
  )
}

struct WarmEntry {
  account_id: String,
  webview_label: String,
  ready: bool,
  is_foreground: bool,
  last_used_ms: i64,
}

struct InnerState {
  user_data_dir: PathBuf,
  store_path: PathBuf,
  skills_dir: PathBuf,
  store: MuseStoreFile,
  active_section: String,
  active_account_id: Option<String>,
  active_group_id: Option<String>,
  modal_open: bool,
  sidebar_collapsed: bool,
  mini_mode: bool,
  pre_mini_size: Option<(f64, f64)>,
  split_secondary_account_id: Option<String>,
  split_ratio: f64,
  active_zoom: HashMap<String, f64>,
  notice: Option<String>,
  update_state: UpdateState,
  verified_update: Option<VerifiedUpdate>,
  store_health: StoreHealth,
  last_blocked: Option<crate::batch1::BlockedNavigation>,
  warm_pool: HashMap<String, WarmEntry>,
  account_errors: HashMap<String, String>,
  // Plain-text upstream error page retries per account: (attempts, last attempt ms).
  upstream_retries: HashMap<String, (u32, i64)>,
  account_bot_states: HashMap<String, String>,
  syncing_account_ids: HashSet<String>,
  typed_email_hints: HashMap<String, String>,
  busy_members: HashSet<String>,
  in_flight_group_counts: HashMap<String, usize>,
  active_member_turns: HashSet<String>,
  cooldown_until_ms: HashMap<String, i64>,
  last_assigned_ms: HashMap<String, i64>,
  sticky_channel_account: HashMap<String, MemberKey>,
  group_context_synced: HashMap<String, String>,
  downloads: Vec<DownloadItemRecord>,
  pending_dl_by_url: HashMap<String, VecDeque<(String, PathBuf)>>,
  relay_state: RelayState,
}

pub struct AppManager {
  inner: Mutex<InnerState>,
}

impl AppManager {
  pub fn new(app_version: &str) -> Self {
    let base = dirs::data_dir()
      .unwrap_or_else(|| PathBuf::from("."))
      .join("MuseSwitcher");
    let skills_dir = base.join("skills");
    let _ = fs::create_dir_all(&skills_dir);
    // Batch 1: data dir 0700, store/.bak 0600 including legacy files.
    let _ = crate::batch1::ensure_private_dir(&base);
    let store_path = base.join("muse-switcher-store.json");
    let (store, store_health) = load_store_with_health(&store_path);
    let _ = crate::batch1::harden_store_permissions(
      &base,
      &store_path,
      &store_backup_path(&store_path),
    );
    let active_account_id = store
      .last_active_account_id
      .clone()
      .filter(|id| store.accounts.iter().any(|a| &a.id == id))
      .or_else(|| store.accounts.first().map(|a| a.id.clone()));
    let active_group_id = store.group_chats.first().map(|g| g.id.clone());

    Self {
      inner: Mutex::new(InnerState {
        user_data_dir: base,
        store_path,
        skills_dir,
        store,
        active_section: "accounts".into(),
        active_account_id,
        active_group_id,
        modal_open: false,
        sidebar_collapsed: false,
        mini_mode: false,
        pre_mini_size: None,
        split_secondary_account_id: None,
        split_ratio: 0.5,
        active_zoom: HashMap::new(),
        notice: None,
        update_state: UpdateState::initial(app_version),
        verified_update: None,
        store_health,
        last_blocked: None,
        warm_pool: HashMap::new(),
        account_errors: HashMap::new(),
        upstream_retries: HashMap::new(),
        account_bot_states: HashMap::new(),
        syncing_account_ids: HashSet::new(),
        typed_email_hints: HashMap::new(),
        busy_members: HashSet::new(),
        in_flight_group_counts: HashMap::new(),
        active_member_turns: HashSet::new(),
        cooldown_until_ms: HashMap::new(),
        last_assigned_ms: HashMap::new(),
        sticky_channel_account: HashMap::new(),
        group_context_synced: HashMap::new(),
        downloads: Vec::new(),
        pending_dl_by_url: HashMap::new(),
        relay_state: RelayState::idle(17420),
      }),
    }
  }

  pub async fn minimize_to_tray_enabled(&self) -> bool {
    self.inner.lock().await.store.settings.minimize_to_tray
  }

  pub async fn ui_language(&self) -> String {
    self.inner.lock().await.store.settings.ui_language.clone()
  }

  fn make_snapshot_locked(st: &InnerState) -> ManagerSnapshot {
    let adapters = merge_site_adapters(&st.store.site_adapter_overrides);
    let ov_json = if st.store.site_adapter_overrides.is_empty() {
      String::new()
    } else {
      serde_json::to_string_pretty(&st.store.site_adapter_overrides).unwrap_or_default()
    };
    ManagerSnapshot {
      platform: if cfg!(windows) {
        "win32"
      } else if cfg!(target_os = "linux") {
        "linux"
      } else {
        "darwin"
      }
      .into(),
      app_version: st.update_state.current_version.clone(),
      active_section: st.active_section.clone(),
      accounts: st.store.accounts.clone(),
      active_account_id: st.active_account_id.clone(),
      warm_account_ids: st
        .warm_pool
        .iter()
        .filter(|(k, e)| e.ready || Some((*k).clone()) == st.active_account_id)
        .map(|(k, _)| k.clone())
        .collect(),
      account_errors: st
        .account_errors
        .iter()
        .map(|(k, v)| AccountPageError {
          account_id: k.clone(),
          message: v.clone(),
        })
        .collect(),
      account_bot_states: st
        .account_bot_states
        .iter()
        .map(|(k, v)| AccountBotState {
          account_id: k.clone(),
          status: v.clone(),
        })
        .collect(),
      syncing_account_ids: st.syncing_account_ids.iter().cloned().collect(),
      group_chats: {
        // Attachment paths are local to this device; the renderer
        // snapshot must not carry them. Image previews travel inline.
        let mut chats = st.store.group_chats.clone();
        blank_group_chat_attachment_paths(&mut chats);
        chats
      },
      active_group_id: st.active_group_id.clone(),
      external_agents: st.store.external_agents.clone(),
      skills: st.store.skills.clone(),
      plugins: st.store.plugins.clone(),
      quick_prompts: st.store.quick_prompts.clone(),
      site_adapters: SiteAdaptersSnapshot {
        adapters,
        has_overrides: !st.store.site_adapter_overrides.is_empty(),
        override_json: ov_json,
      },
      settings: st.store.settings.clone(),
      global_shortcut_active: false,
      global_shortcut_error: None,
      notice: st.notice.clone(),
      user_data_dir: st.user_data_dir.to_string_lossy().to_string(),
      skills_dir: st.skills_dir.to_string_lossy().to_string(),
      update_state: st.update_state.clone(),
      downloads: st.downloads.clone(),
      relay_state: st.relay_state.clone(),
      auto_approve_log: st.store.auto_approve_log.clone(),
      store_health: st.store_health.clone(),
      last_blocked_navigation: st.last_blocked.as_ref().map(|b| LastBlockedNavigation {
        id: b.id.clone(),
        host: b.host.clone(),
        scheme: b.scheme.clone(),
        can_open_external: b.can_open_external,
        at_ms: b.at_ms,
      }),
    }
  }

  fn emit_snapshot_value(app: &AppHandle, snap: &ManagerSnapshot) {
    if let Some(mgr_wv) = app.get_webview("manager") {
      if let Ok(json) = serde_json::to_string(snap) {
        let js = format!("window.__museOnSnapshot && window.__museOnSnapshot({json});");
        let _ = mgr_wv.eval(&js);
      }
    }
  }

  async fn emit_snapshot(&self, app: &AppHandle) -> ManagerSnapshot {
    let snap = {
      let st = self.inner.lock().await;
      Self::make_snapshot_locked(&st)
    };
    Self::emit_snapshot_value(app, &snap);
    snap
  }

  async fn persist_and_emit(&self, app: &AppHandle) -> ManagerSnapshot {
    let snap = {
      let mut st = self.inner.lock().await;
      if st.store_health.can_persist {
        match save_store_atomic_result(&st.store, &st.store_path) {
          Ok(()) => {
            if st.store_health.status == "save_error" {
              st.store_health = StoreHealth::ok();
            }
          }
          Err(_) => {
            st.store_health = StoreHealth::save_error();
          }
        }
      }
      // Recovery/read-only: refuse to persist so old data is never
      // overwritten by in-memory defaults (Batch 1).
      Self::make_snapshot_locked(&st)
    };
    Self::emit_snapshot_value(app, &snap);
    snap
  }

  fn stage_bounds_for_window(app: &AppHandle, sidebar_collapsed: bool, mini_mode: bool) -> (f64, f64, f64, f64) {
    let (win_w, win_h) = app
      .get_window("main")
      .and_then(|w| {
        let sz = w.inner_size().ok()?;
        let sf = w.scale_factor().ok().unwrap_or(1.0).max(0.5);
        Some(((sz.width as f64) / sf, (sz.height as f64) / sf))
      })
      .unwrap_or((1360.0, 880.0));
    let left_w = if sidebar_collapsed || mini_mode { 0.0 } else { SIDEBAR_WIDTH };
    let top_inset = if mini_mode { TOP_BAR_HEIGHT } else { TOP_BAR_HEIGHT + ACCOUNT_SUBBAR_HEIGHT };
    let w = (win_w - left_w).max(200.0);
    let h = (win_h - top_inset).max(200.0);
    (left_w, top_inset, w, h)
  }

  fn apply_layout_locked(app: &AppHandle, st: &mut InnerState) {
    let (win_w, win_h) = app
      .get_window("main")
      .and_then(|w| {
        let sz = w.inner_size().ok()?;
        let sf = w.scale_factor().ok().unwrap_or(1.0).max(0.5);
        Some(((sz.width as f64) / sf, (sz.height as f64) / sf))
      })
      .unwrap_or((1360.0, 880.0));

    if let Some(mgr_wv) = app.get_webview("manager") {
      let _ = mgr_wv.set_bounds(tauri::Rect {
        position: LogicalPosition::new(0.0, 0.0).into(),
        size: LogicalSize::new(win_w, win_h).into(),
      });
    }

    let show_stage =
      st.active_section == "accounts" && !st.modal_open && st.active_account_id.is_some();
    let (left_w, top_inset, stage_w, stage_h) =
      Self::stage_bounds_for_window(app, st.sidebar_collapsed, st.mini_mode);
    let split_active = show_stage
      && !st.mini_mode
      && st.split_secondary_account_id.as_deref().is_some_and(|sid| {
        st.active_account_id.as_deref() != Some(sid)
          && st.store.accounts.iter().any(|a| a.id == sid)
      });

    let (pane_top, pane_h, left_pane_w, right_pane_x, right_pane_w) = if split_active {
      let pt = top_inset + SPLIT_HEADER_HEIGHT;
      let ph = (stage_h - SPLIT_HEADER_HEIGHT).max(160.0);
      let usable_w = (stage_w - SPLIT_DIVIDER_WIDTH).max(240.0);
      let lw = (usable_w * st.split_ratio.clamp(0.28, 0.72)).round();
      let rw = (usable_w - lw).max(120.0);
      (pt, ph, lw, left_w + lw + SPLIT_DIVIDER_WIDTH, rw)
    } else {
      (top_inset, stage_h, stage_w, left_w, stage_w)
    };

    for (acc_id, entry) in st.warm_pool.iter_mut() {
      let is_primary = show_stage && st.active_account_id.as_deref() == Some(acc_id.as_str());
      let is_secondary =
        split_active && st.split_secondary_account_id.as_deref() == Some(acc_id.as_str());
      let should_show = is_primary || is_secondary;
      let Some(wv) = app.get_webview(&entry.webview_label) else {
        continue;
      };
      let was_fg = entry.is_foreground;
      if was_fg != should_show {
        // The watcher may open the Approvals panel only in a view the
        // user is not looking at; keep that flag exact on transitions.
        let _ = Self::guarded_eval(&wv, if should_show {
          "window.__museAutoApproveBackground = false;"
        } else {
          "window.__museAutoApproveBackground = true;"
        });
      }
      if should_show {
        let became_fg = !entry.is_foreground;
        let (bx, bw) = if is_secondary {
          (right_pane_x, right_pane_w)
        } else {
          (left_w, left_pane_w)
        };
        let _ = wv.set_bounds(tauri::Rect {
          position: LogicalPosition::new(bx, pane_top).into(),
          size: LogicalSize::new(bw, pane_h).into(),
        });
        let _ = wv.show();
        entry.is_foreground = true;
        let _ = Self::guarded_eval(&wv, "window.__museSetBgSuspended && window.__museSetBgSuspended(false);");
        if became_fg && entry.ready {
          let _ = Self::guarded_eval(&wv, muse_scripts::FOREGROUND_RESUME_REFLOW_JS);
        }
      } else {
        entry.is_foreground = false;
        let _ = wv.hide();
        let is_group_working = st.busy_members.contains(&format!("muse:{acc_id}"));
        // Auto-approve accounts are never hibernated: their page must
        // keep receiving approval cards while hidden (the native 5s
        // scan drives the watcher even if page timers are throttled).
        let is_auto_approve = st
          .store
          .accounts
          .iter()
          .find(|a| &a.id == acc_id)
          .map(|a| a.auto_approve_on())
          .unwrap_or(false);
        if is_auto_approve {
          let _ = Self::guarded_eval(&wv, "window.__museSetBgSuspended && window.__museSetBgSuspended(false);");
        } else if !is_group_working && st.store.settings.pause_background_connections {
          let _ = Self::guarded_eval(&wv, "window.__museSetBgSuspended && window.__museSetBgSuspended(true);");
        }
      }
    }
  }

  pub async fn recompute_bounds(&self, app: &AppHandle) {
    let mut st = self.inner.lock().await;
    Self::apply_layout_locked(app, &mut st);
  }

  /// Batch 1 anti-race host check before any account-webview eval:
  /// current URL must classify as the muse.ai zone, and the script
  /// itself re-checks location.hostname before running.
  fn guarded_eval(wv: &tauri::Webview, js: &str) {
    let allowed = wv
      .url()
      .map(|u| crate::batch1::eval_allowed(&u))
      .unwrap_or(false);
    if allowed {
      let _ = wv.eval(&crate::batch1::eval_guard_js(js));
    }
  }

  async fn eval_json(wv: &tauri::Webview, js: &str) -> Option<Value> {
    if !wv.url().map(|u| crate::batch1::eval_allowed(&u)).unwrap_or(false) {
      return None;
    }
    let js = &crate::batch1::eval_guard_value_js(js);
    let (tx, rx) = tokio::sync::oneshot::channel::<String>();
    let cell = Arc::new(std::sync::Mutex::new(Some(tx)));
    let inner = Arc::clone(&cell);
    wv.eval_with_callback(js, move |raw| {
      if let Some(sender) = inner.lock().unwrap().take() {
        let _ = sender.send(raw);
      }
    })
    .ok()?;
    let raw = tokio::time::timeout(Duration::from_millis(5000), rx)
      .await
      .ok()?
      .ok()?;
    if let Ok(inner_str) = serde_json::from_str::<String>(&raw) {
      if let Ok(v) = serde_json::from_str::<Value>(&inner_str) {
        return Some(v);
      }
    }
    serde_json::from_str::<Value>(&raw).ok()
  }

  fn unique_downloads_dest(suggested: &str) -> PathBuf {
    let dl_dir = dirs::download_dir().unwrap_or_else(|| std::env::temp_dir());
    let _ = fs::create_dir_all(&dl_dir);
    let clean: String = suggested
      .trim()
      .chars()
      .map(|c| match c {
        '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
        _ => c,
      })
      .collect();
    let safe = if clean.is_empty() {
      format!("muse-file-{}", now_ms())
    } else {
      clean
    };
    let mut candidate = dl_dir.join(&safe);
    if !candidate.exists() {
      return candidate;
    }
    let stem = candidate
      .file_stem()
      .and_then(|s| s.to_str())
      .unwrap_or("muse-file")
      .to_string();
    let ext = candidate
      .extension()
      .and_then(|s| s.to_str())
      .map(|s| s.to_string());
    for n in 1..999 {
      let name = match &ext {
        Some(e) => format!("{stem} ({n}).{e}"),
        None => format!("{stem} ({n})"),
      };
      candidate = dl_dir.join(name);
      if !candidate.exists() {
        return candidate;
      }
    }
    candidate
  }

  fn normalized_proxy_key(acc: &MuseAccountRecord) -> String {
    acc
      .proxy_url
      .as_deref()
      .unwrap_or("")
      .trim()
      .to_lowercase()
  }

  fn effective_warm_limit(st: &InnerState) -> usize {
    if st.store.settings.isolate_same_proxy_keep_alive {
      return 1;
    }
    st.store.settings.same_proxy_warm_limit.clamp(1, MAX_WARM_VIEWS as i32) as usize
  }

  fn reclaim_idle_background_views_locked(
    app: &AppHandle,
    st: &mut InnerState,
    force_all: bool,
  ) -> usize {
    if !force_all && !st.store.settings.pause_background_connections {
      return 0;
    }
    let now = now_ms();
    let threshold_ms: i64 = if force_all { 0 } else { 4 * 60 * 1000 };
    let to_evict: Vec<String> = st
      .warm_pool
      .iter()
      .filter(|(acc_id, entry)| {
        if st.active_account_id.as_deref() == Some(acc_id.as_str()) {
          return false;
        }
        if st.split_secondary_account_id.as_deref() == Some(acc_id.as_str()) {
          return false;
        }
        // Fork: auto-approve (Filtered/Full) accounts are never evicted —
        // their hidden view is the watcher; evicting it would silently
        // stop approvals until the rotation tick re-creates it.
        if st
          .store
          .accounts
          .iter()
          .find(|a| a.id.as_str() == acc_id.as_str())
          .map(|a| a.auto_approve_on())
          .unwrap_or(false)
        {
          return false;
        }
        if entry.is_foreground {
          return false;
        }
        if st.busy_members.contains(&format!("muse:{acc_id}")) {
          return false;
        }
        if st.syncing_account_ids.contains(*acc_id) {
          return false;
        }
        if !force_all {
          if let Some(bot) = st.account_bot_states.get(*acc_id) {
            if bot == "working" || bot == "needs_auth" {
              return false;
            }
          }
        }
        force_all || (now - entry.last_used_ms >= threshold_ms)
      })
      .map(|(k, _)| k.clone())
      .collect();
    let count = to_evict.len();
    for id in to_evict {
      if let Some(rem) = st.warm_pool.remove(&id) {
        if let Some(wv) = app.get_webview(&rem.webview_label) {
          let _ = wv.close();
        }
      }
    }
    count
  }

  fn release_same_proxy_peers_locked(
    app: &AppHandle,
    st: &mut InnerState,
    target_id: &str,
    reserving: bool,
  ) {
    let Some(target) = st.store.accounts.iter().find(|a| a.id == target_id).cloned() else {
      return;
    };
    let limit = Self::effective_warm_limit(st);
    let tp = Self::normalized_proxy_key(&target);
    let extra = if reserving && !st.warm_pool.contains_key(target_id) {
      1
    } else {
      0
    };
    loop {
      let same_group: Vec<String> = st
        .warm_pool
        .keys()
        .filter(|id| {
          st.store
            .accounts
            .iter()
            .find(|a| &a.id == *id)
            .map(Self::normalized_proxy_key)
            .unwrap_or_default()
            == tp
        })
        .cloned()
        .collect();
      if same_group.len() + extra <= limit {
        break;
      }
      // Auto-approve accounts are evicted last: they must stay
      // watched. They can still be rotated out when every peer is
      // auto-approve (same-network limit), which the 45s rotation
      // then cycles.
      let victim = same_group
        .into_iter()
        .filter(|id| {
          id != target_id
            && st.active_account_id.as_deref() != Some(id.as_str())
            && !st.busy_members.contains(&format!("muse:{id}"))
        })
        .min_by_key(|id| {
          let on = st
            .store
            .accounts
            .iter()
            .find(|a| &a.id == id)
            .map(|a| a.auto_approve_on())
            .unwrap_or(false);
          (
            if on { 1 } else { 0 },
            st.warm_pool.get(id).map(|e| e.last_used_ms).unwrap_or(0),
          )
        });
      let Some(vid) = victim else { break };
      if let Some(removed) = st.warm_pool.remove(&vid) {
        if let Some(wv) = app.get_webview(&removed.webview_label) {
          let _ = wv.close();
        }
      }
    }
  }

  async fn ensure_account_view(
    self: &Arc<Self>,
    app: &AppHandle,
    account_id: &str,
    foreground: bool,
  ) -> Result<String, String> {
    let (existing_label, acc, profile_dir, sidebar_collapsed, mini_mode) = {
      let mut st = self.inner.lock().await;
      let acc = st
        .store
        .accounts
        .iter()
        .find(|a| a.id == account_id)
        .cloned()
        .ok_or_else(|| "账号不存在".to_string())?;
      if let Some(entry) = st.warm_pool.get_mut(account_id) {
        entry.last_used_ms = now_ms();
        let lbl = entry.webview_label.clone();
        if foreground {
          Self::apply_layout_locked(app, &mut st);
        }
        return Ok(lbl);
      }
      Self::release_same_proxy_peers_locked(app, &mut st, account_id, true);
      while st.warm_pool.len() >= MAX_WARM_VIEWS {
        let victim = st
          .warm_pool
          .iter()
          .filter(|(k, _)| {
            k.as_str() != account_id
              && st.active_account_id.as_deref() != Some(k.as_str())
              && st.split_secondary_account_id.as_deref() != Some(k.as_str())
              && !st.busy_members.contains(&format!("muse:{k}"))
          })
          .min_by_key(|(k, e)| {
            let on = st
              .store
              .accounts
              .iter()
              .find(|a| a.id.as_str() == k.as_str())
              .map(|a| a.auto_approve_on())
              .unwrap_or(false);
            (if on { 1 } else { 0 }, e.last_used_ms)
          })
          .map(|(k, _)| k.clone());
        let Some(vid) = victim else { break };
        if let Some(rem) = st.warm_pool.remove(&vid) {
          if let Some(wv) = app.get_webview(&rem.webview_label) {
            let _ = wv.close();
          }
        }
      }
      let profiles_root = st.user_data_dir.join("profiles");
      let _ = fs::create_dir_all(&profiles_root);
      let _ = crate::batch1::ensure_private_dir(&profiles_root);
      let prof = crate::batch1::profile_dir_under(&st.user_data_dir, &acc.id)?;
      let _ = fs::create_dir_all(&prof);
      let _ = crate::batch1::ensure_private_dir(&prof);
      (None::<String>, acc, prof, st.sidebar_collapsed, st.mini_mode)
    };
    let _ = existing_label;

    let label = format!("acc-{}", acc.id);
    let main_win = app
      .get_window("main")
      .ok_or_else(|| "主窗口不存在".to_string())?;
    let (left_w, top_inset, stage_w, stage_h) =
      Self::stage_bounds_for_window(app, sidebar_collapsed, mini_mode);

    let url = Url::parse("https://muse.ai/").unwrap();
    let mut builder = tauri::webview::WebviewBuilder::new(
      label.clone(),
      tauri::WebviewUrl::External(url),
    )
    .data_directory(profile_dir)
    .focused(foreground)
    .initialization_script(muse_scripts::BACKGROUND_RAF_INIT_JS)
    .initialization_script(muse_scripts::BACKGROUND_SUSPEND_INIT_JS)
    .initialization_script(muse_scripts::NET_HOOK_INIT_JS)
    .initialization_script(muse_scripts::RUNTIME_INIT_JS);

    if let Some(tz) = acc.timezone.as_deref().filter(|s| !s.trim().is_empty()) {
      builder = builder.initialization_script(&muse_scripts::timezone_override_js(tz));
    }
    if let Some(px) = acc.proxy_url.as_deref().filter(|s| !s.trim().is_empty()) {
      if let Ok(parsed_px) = Url::parse(px) {
        builder = builder.proxy_url(parsed_px);
      }
    }

    // Batch 1 three-zone exact-host navigation policy. muse.ai and
    // auth.muse.ai stay in the webview (eval only on muse.ai, guarded
    // separately); everything else is blocked here, recorded as
    // lastBlockedNavigation, and may be opened externally by explicit
    // renderer dispatch. Dangerous schemes can never open externally.
    let mgr_nav = Arc::clone(self);
    let app_nav = app.clone();
    builder = builder.on_navigation(move |url| {
      if crate::batch1::navigation_allowed_in_webview(&url) {
        return true;
      }
      let blocked = crate::batch1::make_blocked_navigation(&url, now_ms());
      let mgr_c = Arc::clone(&mgr_nav);
      let app_c = app_nav.clone();
      tauri::async_runtime::spawn(async move {
        {
          let mut st = mgr_c.inner.lock().await;
          st.notice = Some(format!(
            "Navigasi ke {} diblokir demi keamanan.",
            if blocked.host.is_empty() { "situs lain" } else { blocked.host.as_str() }
          ));
          st.last_blocked = Some(blocked);
        }
        mgr_c.emit_snapshot(&app_c).await;
      });
      false
    });
    let mgr_new = Arc::clone(self);
    let app_new = app.clone();
    builder = builder.on_new_window(move |url, _features| {
      if crate::batch1::navigation_allowed_in_webview(&url) {
        return tauri::webview::NewWindowResponse::Allow;
      }
      let blocked = crate::batch1::make_blocked_navigation(&url, now_ms());
      let mgr_c = Arc::clone(&mgr_new);
      let app_c = app_new.clone();
      tauri::async_runtime::spawn(async move {
        {
          let mut st = mgr_c.inner.lock().await;
          st.notice = Some(format!(
            "Navigasi ke {} diblokir demi keamanan.",
            if blocked.host.is_empty() { "situs lain" } else { blocked.host.as_str() }
          ));
          st.last_blocked = Some(blocked);
        }
        mgr_c.emit_snapshot(&app_c).await;
      });
      tauri::webview::NewWindowResponse::Deny
    });

    let mgr_dl = Arc::clone(self);
    let app_dl = app.clone();
    builder = builder.on_download(move |_wv, event| {
      mgr_dl.handle_download_event(&app_dl, event)
    });

    let mgr_load = Arc::clone(self);
    let app_load = app.clone();
    let acc_id_load = acc.id.clone();
    builder = builder.on_page_load(move |_wv, payload| {
      if matches!(payload.event(), tauri::webview::PageLoadEvent::Finished) {
        let mgr_c = Arc::clone(&mgr_load);
        let app_c = app_load.clone();
        let aid = acc_id_load.clone();
        tauri::async_runtime::spawn(async move {
          {
            let mut st = mgr_c.inner.lock().await;
            if let Some(e) = st.warm_pool.get_mut(&aid) {
              e.ready = true;
            }
          }
          mgr_c.sync_plugins_to_account(&app_c, &aid).await;
          mgr_c.probe_account_view(&app_c, &aid).await;
        });
      }
    });

    let wv = main_win
      .add_child(
        builder,
        LogicalPosition::new(left_w, top_inset),
        LogicalSize::new(stage_w, stage_h),
      )
      .map_err(|e| format!("创建账号视图失败：{e}"))?;

    if !foreground {
      let _ = wv.hide();
    }

    {
      let mut st = self.inner.lock().await;
      st.warm_pool.insert(
        acc.id.clone(),
        WarmEntry {
          account_id: acc.id.clone(),
          webview_label: label.clone(),
          ready: false,
          is_foreground: foreground,
          last_used_ms: now_ms(),
        },
      );
      Self::apply_layout_locked(app, &mut st);
    }
    self.emit_snapshot(app).await;
    Ok(label)
  }

  fn handle_download_event(
    self: &Arc<Self>,
    app: &AppHandle,
    event: tauri::webview::DownloadEvent<'_>,
  ) -> bool {
    match event {
      tauri::webview::DownloadEvent::Requested { url, destination } => {
        let suggested = destination
          .file_name()
          .and_then(|n| n.to_str())
          .map(|s| s.to_string())
          .or_else(|| {
            url
              .path_segments()
              .and_then(|s| s.last())
              .filter(|s| !s.is_empty())
              .map(|s| s.to_string())
          })
          .unwrap_or_else(|| format!("muse-file-{}", now_ms()));
        let dest = Self::unique_downloads_dest(&suggested);
        *destination = dest.clone();
        let dl_id = uuid::Uuid::new_v4().to_string();
        let url_key = url.as_str().to_string();
        let fname = dest
          .file_name()
          .and_then(|n| n.to_str())
          .unwrap_or("file")
          .to_string();
        let path_str = dest.to_string_lossy().to_string();

        let mgr = Arc::clone(self);
        let app_c = app.clone();
        tauri::async_runtime::spawn(async move {
          {
            let mut st = mgr.inner.lock().await;
            st.pending_dl_by_url
              .entry(url_key)
              .or_default()
              .push_back((dl_id.clone(), dest.clone()));
            st.downloads.insert(
              0,
              DownloadItemRecord {
                id: dl_id.clone(),
                filename: fname,
                path: path_str,
                received_bytes: 0,
                total_bytes: 0,
                status: "downloading".into(),
                error: None,
                updated_at_ms: now_ms(),
              },
            );
            if st.downloads.len() > 12 {
              st.downloads.truncate(12);
            }
          }
          mgr.emit_snapshot(&app_c).await;
          // Poll on-disk file growth every 180ms while downloading so Telegram-style pill updates live!
          loop {
            tokio::time::sleep(Duration::from_millis(180)).await;
            let mut changed = false;
            let still_active = {
              let mut st = mgr.inner.lock().await;
              if let Some(item) = st.downloads.iter_mut().find(|d| d.id == dl_id) {
                if item.status != "downloading" {
                  false
                } else {
                  if let Ok(meta) = fs::metadata(&item.path) {
                    let sz = meta.len() as i64;
                    if sz != item.received_bytes {
                      item.received_bytes = sz;
                      item.updated_at_ms = now_ms();
                      changed = true;
                    }
                  }
                  true
                }
              } else {
                false
              }
            };
            if changed {
              mgr.emit_snapshot(&app_c).await;
            }
            if !still_active {
              break;
            }
          }
        });
        true
      }
      tauri::webview::DownloadEvent::Finished { url, path, success } => {
        let url_key = url.as_str().to_string();
        let mgr = Arc::clone(self);
        let app_c = app.clone();
        tauri::async_runtime::spawn(async move {
          {
            let mut st = mgr.inner.lock().await;
            let popped = st
              .pending_dl_by_url
              .get_mut(&url_key)
              .and_then(VecDeque::pop_front);
            if let Some((dl_id, planned)) = popped {
              let final_path = path.unwrap_or(planned);
              let final_size = fs::metadata(&final_path).map(|m| m.len() as i64).unwrap_or(0);
              if let Some(item) = st.downloads.iter_mut().find(|d| d.id == dl_id) {
                item.path = final_path.to_string_lossy().to_string();
                if success {
                  item.status = "done".into();
                  item.received_bytes = final_size.max(item.received_bytes);
                  item.total_bytes = final_size.max(item.total_bytes);
                  item.error = None;
                } else if item.status != "canceled" {
                  item.status = "error".into();
                  item.error = Some("下载未完成".into());
                }
                item.updated_at_ms = now_ms();
              }
            }
          }
          mgr.emit_snapshot(&app_c).await;
        });
        true
      }
      _ => true,
    }
  }

  async fn sync_plugins_to_account(&self, app: &AppHandle, account_id: &str) {
    let (label, js) = {
      let st = self.inner.lock().await;
      let Some(entry) = st.warm_pool.get(account_id) else {
        return;
      };
      let auto_pl = st.store.plugins.iter().find(|p| p.id == "builtin-auto-approve");
      // Per-account opt-in only (v1.7.6): the flag follows THIS account.
      let auto_mode = st
        .store
        .accounts
        .iter()
        .find(|a| a.id == account_id)
        .map(|a| a.auto_approve_mode_effective())
        .unwrap_or("off");
      let auto_enabled = auto_mode != "off";
      let is_foreground = entry.is_foreground;
      let cooldown_ms = auto_pl
        .and_then(|p| p.config.get("cooldownMs"))
        .and_then(|v| v.as_i64())
        .unwrap_or(4000);
      let extra_danger = auto_pl
        .and_then(|p| p.config.get("extraDangerKeywords"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
      let slash_enabled = st
        .store
        .plugins
        .iter()
        .find(|p| p.id == "builtin-quick-skill-palette")
        .map(|p| p.enabled)
        .unwrap_or(true);
      let mut slash_items: Vec<PluginSlashCommand> = Vec::new();
      if slash_enabled {
        for sk in &st.store.skills {
          if sk.enabled && sk.scope != "group_chat" {
            slash_items.push(PluginSlashCommand {
              command: sk.slug.clone(),
              title: sk.name.clone(),
              description: sk.description.clone(),
              template: sk.content.clone(),
            });
          }
        }
        for pl in &st.store.plugins {
          if pl.enabled {
            if let Some(cmds) = &pl.slash_commands {
              slash_items.extend(cmds.clone());
            }
          }
        }
      }
      let css_blocks: String = st
        .store
        .plugins
        .iter()
        .filter(|p| p.enabled)
        .filter_map(|p| p.custom_css.as_deref())
        .filter(|c| !c.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n");
      let js = format!(
        "(() => {{ window.__museAutoApprove = {}; window.__museAutoApproveMode = {}; window.__museAutoApproveBackground = {}; window.__museAutoApproveCooldownMs = {}; window.__museAutoApproveExtraDanger = {}; window.__museSlashEnabled = {}; window.__museSlashItems = {}; let st = document.getElementById('__muse_plugin_css__'); if (!st) {{ st = document.createElement('style'); st.id = '__muse_plugin_css__'; (document.head || document.documentElement).appendChild(st); }} st.textContent = {}; }})();",
        if auto_enabled { "true" } else { "false" },
        serde_json::to_string(auto_mode).unwrap_or_else(|_| "\"off\"".into()),
        if is_foreground { "false" } else { "true" },
        cooldown_ms,
        serde_json::to_string(extra_danger).unwrap_or_else(|_| "\"\"".into()),
        if slash_enabled { "true" } else { "false" },
        serde_json::to_string(&slash_items).unwrap_or_else(|_| "[]".into()),
        serde_json::to_string(&css_blocks).unwrap_or_else(|_| "\"\"".into()),
      );
      (entry.webview_label.clone(), js)
    };
    if let Some(wv) = app.get_webview(&label) {
      let _ = Self::guarded_eval(&wv, &js);
    }
  }

  async fn sync_plugins_to_all(&self, app: &AppHandle) {
    let ids: Vec<String> = self.inner.lock().await.warm_pool.keys().cloned().collect();
    for id in ids {
      self.sync_plugins_to_account(app, &id).await;
    }
  }

  pub async fn probe_account_view(&self, app: &AppHandle, account_id: &str) {
    let label = {
      let st = self.inner.lock().await;
      match st.warm_pool.get(account_id) {
        Some(e) => e.webview_label.clone(),
        None => return,
      }
    };
    let Some(wv) = app.get_webview(&label) else {
      return;
    };
    let Some(obj) = Self::eval_json(&wv, muse_scripts::IDENTITY_PROBE_JS).await else {
      return;
    };

    let mut changed = false;
    let mut reload_upstream = false;
    {
      let mut st = self.inner.lock().await;
      let Some(idx) = st.store.accounts.iter().position(|a| a.id == account_id) else {
        return;
      };
      if let Some(typed) = obj.get("typed").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        st.typed_email_hints.insert(account_id.into(), typed.into());
      }
      if let Some(pe) = obj.get("pageError").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        if st.account_errors.get(account_id).map(String::as_str) != Some(pe) {
          st.account_errors.insert(account_id.into(), pe.into());
          changed = true;
        }
      } else if let Some(up) = obj
        .get("upstreamError")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
      {
        // The document loaded but its body is a plain-text server/proxy
        // error (e.g. an AsyncSocketException SSL timeout), so no
        // navigation error ever fired. Retry a few times with backoff;
        // the raw error stays visible on the account card either way.
        let now = now_ms();
        let (attempts, last_ms) = st
          .upstream_retries
          .get(account_id)
          .copied()
          .unwrap_or((0, 0));
        if upstream_retry_due(attempts, last_ms, now) {
          st.upstream_retries
            .insert(account_id.into(), (attempts + 1, now));
          reload_upstream = true;
        }
        let exhausted = attempts >= UPSTREAM_RETRY_MAX && !reload_upstream;
        let msg = if exhausted {
          format!("Muse 服务器暂时出错，自动重试后仍失败，请点刷新重试：{up}")
        } else {
          format!("Muse 服务器暂时出错，正在自动重试：{up}")
        };
        if st.account_errors.get(account_id).map(String::as_str) != Some(msg.as_str()) {
          st.account_errors.insert(account_id.into(), msg);
          changed = true;
        }
      } else if st.account_errors.remove(account_id).is_some() {
        changed = true;
      }
      // A page that reached sign-in or the app proves the upstream error
      // cleared; only then reset the retry budget. An empty probe during
      // reload must not reset it, or the retries would loop forever.
      let healthy = obj.get("auth").and_then(|v| v.as_bool()) == Some(true)
        || obj.get("loggedOut").and_then(|v| v.as_bool()) == Some(true);
      if healthy {
        st.upstream_retries.remove(account_id);
      }

      let bot_status = obj
        .get("botStatus")
        .and_then(|v| v.as_str())
        .unwrap_or("idle");
      if st.account_bot_states.get(account_id).map(String::as_str) != Some(bot_status) {
        st.account_bot_states.insert(account_id.into(), bot_status.into());
        changed = true;
      }

      if obj.get("loggedOut").and_then(|v| v.as_bool()) == Some(true) {
        if st.store.accounts[idx].auth_state != "logged_out" {
          st.store.accounts[idx].auth_state = "logged_out".into();
          changed = true;
        }
      } else if obj.get("auth").and_then(|v| v.as_bool()) == Some(true) {
        if st.store.accounts[idx].auth_state != "authenticated" {
          st.store.accounts[idx].auth_state = "authenticated".into();
          changed = true;
        }
      }

      let email_auth = obj.get("emailAuthoritative").and_then(|v| v.as_bool()) == Some(true);
      let typed = if obj.get("auth").and_then(|v| v.as_bool()) == Some(true) {
        st.typed_email_hints.get(account_id).cloned()
      } else {
        None
      };
      let detected_email = obj
        .get("email")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| typed.clone());
      if let Some(email) = detected_email {
        let is_authoritative = email_auth || (typed.as_deref() == Some(email.as_str()));
        let can_update = st.store.accounts[idx].email.is_none()
          || (is_authoritative && !st.store.accounts[idx].email_locked);
        if can_update && st.store.accounts[idx].email.as_deref() != Some(email.as_str()) {
          st.store.accounts[idx].email = Some(email.clone());
          if st.store.accounts[idx].auto_alias
            || st.store.accounts[idx].alias.starts_with("待登录账号")
            || st.store.accounts[idx].alias.starts_with("Muse 账号")
          {
            st.store.accounts[idx].alias = email;
            st.store.accounts[idx].auto_alias = true;
          }
          changed = true;
        }
      }

      if let Some(dn) = obj.get("displayName").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        if st.store.accounts[idx].display_name.as_deref() != Some(dn) {
          st.store.accounts[idx].display_name = Some(dn.into());
          changed = true;
        }
      }
      if let Some(av) = obj.get("avatar").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        if st.store.accounts[idx].avatar_url.as_deref() != Some(av) {
          st.store.accounts[idx].avatar_url = Some(av.into());
          changed = true;
        }
      }
      if let Some(qd_val) = obj.get("quotaDetail").filter(|v| !v.is_null()) {
        if let Ok(qd) = serde_json::from_value::<QuotaDetail>(qd_val.clone()) {
          if st.store.accounts[idx].quota_detail.as_ref() != Some(&qd) {
            st.store.accounts[idx].quota_text = obj
              .get("quotaText")
              .and_then(|v| v.as_str())
              .map(String::from)
              .or_else(|| Some(qd.plan_value.clone()));
            st.store.accounts[idx].quota_percent =
              obj.get("quotaPct").and_then(|v| v.as_i64()).map(|n| n as i32);
            st.store.accounts[idx].quota_detail = Some(qd);
            st.store.accounts[idx].last_synced_at_ms = Some(now_ms());
            changed = true;
          }
        }
      }
    }
    if changed {
      self.persist_and_emit(app).await;
    }
    if reload_upstream {
      let _ = Self::guarded_eval(&wv, "location.reload();");
    }
  }

  /// Drains the page-side auto-approve click queue into the audit log.
  /// Entries carry time + button label only; the account is added here.
  pub async fn drain_auto_approve_log(&self, app: &AppHandle, account_id: &str) {
    let label = {
      let st = self.inner.lock().await;
      let marked = st
        .store
        .accounts
        .iter()
        .find(|a| a.id == account_id)
        .map(|a| a.auto_approve_on())
        .unwrap_or(false);
      if !marked {
        return;
      }
      match st.warm_pool.get(account_id) {
        Some(e) if e.ready => e.webview_label.clone(),
        _ => return,
      }
    };
    let Some(wv) = app.get_webview(&label) else {
      return;
    };
    let js = "JSON.stringify((typeof window.__museAutoApproveDrainLog === 'function') ? window.__museAutoApproveDrainLog() : [])";
    let Some(val) = Self::eval_json(&wv, js).await else {
      return;
    };
    // eval_json returns the JS string value; it holds a JSON array.
    let items: Vec<Value> = match val.as_str() {
      Some(raw) => serde_json::from_str(raw).unwrap_or_default(),
      None => val.as_array().cloned().unwrap_or_default(),
    };
    if items.is_empty() {
      return;
    }
    {
      let mut st = self.inner.lock().await;
      let alias = st
        .store
        .accounts
        .iter()
        .find(|a| a.id == account_id)
        .map(|a| a.alias.clone())
        .unwrap_or_else(|| account_id.to_string());
      for item in &items {
        let at = item.get("at").and_then(|v| v.as_i64()).unwrap_or_else(now_ms);
        let lbl: String = item
          .get("label")
          .and_then(|v| v.as_str())
          .unwrap_or("Allow")
          .chars()
          .take(32)
          .collect();
        let mode = item
          .get("mode")
          .and_then(|v| v.as_str())
          .filter(|m| *m == "filtered" || *m == "full")
          .map(String::from);
        st.store.auto_approve_log.push(AutoApproveLogEntry {
          id: uuid::Uuid::new_v4().to_string(),
          account_id: account_id.to_string(),
          alias: alias.clone(),
          at_ms: at,
          label: lbl,
          mode,
        });
      }
      let len = st.store.auto_approve_log.len();
      if len > 100 {
        st.store.auto_approve_log.drain(0..len - 100);
      }
    }
    self.persist_and_emit(app).await;
  }

  pub async fn probe_background_bot_status(&self, app: &AppHandle, account_id: &str) {
    let label = {
      let st = self.inner.lock().await;
      match st.warm_pool.get(account_id) {
        Some(e) if e.ready => e.webview_label.clone(),
        _ => return,
      }
    };
    let Some(wv) = app.get_webview(&label) else {
      return;
    };
    let Some(val) = Self::eval_json(&wv, muse_scripts::LIGHT_BOT_STATUS_PROBE_JS).await else {
      return;
    };
    let Some(status) = val.as_str() else { return };
    let changed = {
      let mut st = self.inner.lock().await;
      if st.account_bot_states.get(account_id).map(String::as_str) != Some(status) {
        st.account_bot_states.insert(account_id.into(), status.into());
        true
      } else {
        false
      }
    };
    if changed {
      self.emit_snapshot(app).await;
    }
  }

  /// Keeps every auto-approve (Filtered/Full) account watched without
  /// the user opening its chat: cold ON accounts get a hidden warm
  /// view (never foreground, never navigating the user's page).
  /// Bounds are the existing ones — at most MAX_WARM_VIEWS (8) warm
  /// views total and the user's same-network prewarm limit — so when
  /// more ON accounts exist than fit, they rotate: each 45s tick
  /// (force_rotate) brings the next cold ON account in, evicting the
  /// least-recently-used peer. Within the bounds every ON account is
  /// watched continuously.
  pub async fn ensure_auto_approve_views(
    self: &Arc<Self>,
    app: &AppHandle,
    force_rotate: bool,
  ) {
    let on_ids: Vec<String> = {
      let st = self.inner.lock().await;
      st.store
        .accounts
        .iter()
        .filter(|a| a.auto_approve_on() && a.auth_state != "logged_out")
        .map(|a| a.id.clone())
        .collect()
    };
    if on_ids.is_empty() {
      return;
    }
    for id in &on_ids {
      let (is_warm, warm_on_before): (bool, Vec<String>) = {
        let st = self.inner.lock().await;
        (
          st.warm_pool.contains_key(id),
          on_ids
            .iter()
            .filter(|oid| st.warm_pool.contains_key(*oid))
            .cloned()
            .collect(),
        )
      };
      if is_warm {
        continue;
      }
      let _ = self.ensure_account_view(app, id, false).await;
      // If fitting this account rotated another ON account out, stop:
      // the rest are over the bound and take their turn on rotation
      // ticks instead of thrashing every view in one pass.
      let evicted_on = {
        let st = self.inner.lock().await;
        warm_on_before.iter().any(|oid| !st.warm_pool.contains_key(oid))
      };
      if evicted_on {
        break;
      }
      tokio::time::sleep(Duration::from_millis(600)).await;
    }
    if force_rotate {
      let next_cold = {
        let st = self.inner.lock().await;
        on_ids
          .iter()
          .find(|oid| !st.warm_pool.contains_key(*oid))
          .cloned()
      };
      if let Some(next) = next_cold {
        let _ = self.ensure_account_view(app, &next, false).await;
      }
    }
  }

  pub async fn run_startup_tasks(self: &Arc<Self>, app: &AppHandle) {
    let (active, relay_cfg) = {
      let st = self.inner.lock().await;
      (st.active_account_id.clone(), st.store.settings.relay.clone())
    };
    if let Some(aid) = active {
      let _ = self.ensure_account_view(app, &aid, true).await;
    }
    // Auto-approve accounts are watched from launch, chat opened or not.
    self.ensure_auto_approve_views(app, false).await;
    if relay_cfg.enabled {
      crate::relay::apply_relay_config(Arc::clone(self), app.clone(), relay_cfg);
    }

    // 5s live probe loop (foreground + lightweight background needs_auth check)
    let mgr_probe = Arc::clone(self);
    let app_probe = app.clone();
    tauri::async_runtime::spawn(async move {
      let mut tick: u64 = 0;
      loop {
        tokio::time::sleep(Duration::from_secs(5)).await;
        tick += 1;
        let (fg, bg_ids, scan_targets) = {
          let st = mgr_probe.inner.lock().await;
          let fg = st.active_account_id.clone();
          let bgs: Vec<String> = st
            .warm_pool
            .iter()
            .filter(|(k, e)| Some((*k).clone()) != fg && e.ready)
            .map(|(k, _)| k.clone())
            .collect();
          // (webview label, is_foreground) for ready auto-approve views
          let scans: Vec<(String, bool)> = st
            .warm_pool
            .iter()
            .filter(|(k, e)| {
              e.ready
                && st
                  .store
                  .accounts
                  .iter()
                  .find(|a| a.id.as_str() == k.as_str())
                  .map(|a| a.auto_approve_on())
                  .unwrap_or(false)
            })
            .map(|(_, e)| (e.webview_label.clone(), e.is_foreground))
            .collect();
          (fg, bgs, scans)
        };
        let mut drain_ids: Vec<String> = bg_ids.clone();
        if let Some(id) = fg {
          drain_ids.push(id.clone());
          mgr_probe.probe_account_view(&app_probe, &id).await;
        }
        for bg in bg_ids {
          mgr_probe.probe_background_bot_status(&app_probe, &bg).await;
        }
        // Drive the auto-approve scan natively every tick as well as
        // from the page interval, so a throttled hidden-view timer
        // can never leave a pending card unclicked. Background views
        // may open the Approvals panel; the visible page never does.
        for (label, is_fg) in scan_targets {
          if let Some(wv) = app_probe.get_webview(&label) {
            let _ = Self::guarded_eval(&wv, if is_fg {
              "window.__museAutoApproveBackground = false; window.__museScanAutoApprove && window.__museScanAutoApprove();"
            } else {
              "window.__museAutoApproveBackground = true; window.__museScanAutoApprove && window.__museScanAutoApprove();"
            });
          }
        }
        for id in drain_ids {
          mgr_probe.drain_auto_approve_log(&app_probe, &id).await;
        }
        // Rotate over-bound auto-approve accounts in every ~45s.
        if tick % 9 == 0 {
          mgr_probe.ensure_auto_approve_views(&app_probe, true).await;
        }
        let freed = {
          let mut st = mgr_probe.inner.lock().await;
          Self::reclaim_idle_background_views_locked(&app_probe, &mut st, false)
        };
        if freed > 0 {
          let _ = mgr_probe.emit_snapshot(&app_probe).await;
        }
      }
    });

    // Startup 3.5s silent update check + 30-minute background polling
    let mgr_upd = Arc::clone(self);
    let app_upd = app.clone();
    tauri::async_runtime::spawn(async move {
      tokio::time::sleep(Duration::from_millis(3500)).await;
      loop {
        let enabled = mgr_upd.inner.lock().await.store.settings.auto_check_updates;
        if enabled {
          let _ = mgr_upd.perform_update_check(&app_upd, true).await;
        }
        tokio::time::sleep(Duration::from_secs(1800)).await;
      }
    });
  }

  pub async fn perform_update_check(&self, app: &AppHandle, silent: bool) -> ManagerSnapshot {
    let ver = {
      let mut st = self.inner.lock().await;
      if st.update_state.status == "downloading" || st.update_state.status == "installing" {
        return Self::make_snapshot_locked(&st);
      }
      st.update_state.status = "checking".into();
      st.update_state.message_code = Some("update.checking".into());
      st.update_state.message = Some("Memeriksa versi terbaru…".into());
      st.update_state.current_version.clone()
    };
    self.emit_snapshot(app).await;
    let (res, verified) = fetch_latest_github_release(&ver).await;
    {
      let mut st = self.inner.lock().await;
      st.update_state = res.clone();
      st.verified_update = verified;
      if !silent {
        if res.has_update {
          st.notice = Some(format!(
            "发现新版本 v{}，点击右上角「更新」即可自动安装",
            res.latest_version.as_deref().unwrap_or("")
          ));
        } else if let Some(msg) = &res.message {
          st.notice = Some(msg.clone());
        }
      }
    }
    self.emit_snapshot(app).await
  }

  pub async fn dispatch(
    self: &Arc<Self>,
    app: &AppHandle,
    method: &str,
    args: Vec<Value>,
  ) -> Result<Value, String> {
    // Batch 1 revision item 3: backend read-only fence. The DOM lock
    // is only UX; in recovery/read-only mode every non-allowlisted
    // method is refused here before it can mutate or persist.
    {
      let health = self.inner.lock().await.store_health.clone();
      if !dispatch_allowed_for_store_health(&health, method) {
        return Err(read_only_dispatch_error(method));
      }
    }
    let arg0 = args.first().cloned().unwrap_or(Value::Null);
    let arg1 = args.get(1).cloned().unwrap_or(Value::Null);
    let arg2 = args.get(2).cloned().unwrap_or(Value::Null);

    match method {
      "getSnapshot" => {
        let st = self.inner.lock().await;
        Ok(serde_json::to_value(Self::make_snapshot_locked(&st)).unwrap_or(Value::Null))
      }

      "setSection" => {
        let sec = arg0.as_str().unwrap_or("accounts").to_string();
        let active_to_open = {
          let mut st = self.inner.lock().await;
          st.active_section = sec.clone();
          if sec == "accounts" {
            st.active_account_id.clone()
          } else {
            None
          }
        };
        if let Some(aid) = active_to_open {
          let _ = self.ensure_account_view(app, &aid, true).await;
        }
        {
          let mut st = self.inner.lock().await;
          Self::apply_layout_locked(app, &mut st);
        }
        Ok(serde_json::to_value(self.emit_snapshot(app).await).unwrap())
      }

      "setModalOpen" => {
        let open = arg0.as_bool().unwrap_or(false);
        {
          let mut st = self.inner.lock().await;
          st.modal_open = open;
          Self::apply_layout_locked(app, &mut st);
        }
        Ok(Value::Bool(true))
      }

      "setUiLanguage" => {
        let lang = arg0.as_str().unwrap_or("en-US").to_string();
        let lang = if ["zh-CN", "en-US", "id-ID"].contains(&lang.as_str()) { lang } else { "en-US".to_string() };
        {
          let mut st = self.inner.lock().await;
          st.store.settings.ui_language = lang.clone();
        }
        crate::set_tray_language(&lang);
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "setSidebarCollapsed" => {
        let collapsed = arg0.as_bool().unwrap_or(false);
        {
          let mut st = self.inner.lock().await;
          st.sidebar_collapsed = collapsed;
          Self::apply_layout_locked(app, &mut st);
        }
        Ok(Value::Bool(true))
      }

      "startWindowDrag" => {
        if let Some(win) = app.get_window("main") {
          let _ = win.start_dragging();
        }
        Ok(Value::Bool(true))
      }

      "toggleWindowZoom" => {
        if let Some(win) = app.get_window("main") {
          if win.is_maximized().unwrap_or(false) {
            let _ = win.unmaximize();
          } else {
            let _ = win.maximize();
          }
        }
        Ok(Value::Bool(true))
      }

      "setMiniMode" => {
        let next = arg0.as_bool().unwrap_or(false);
        let mut st = self.inner.lock().await;
        if next != st.mini_mode {
          st.mini_mode = next;
          if let Some(win) = app.get_window("main") {
            if next {
              if let (Ok(sz), Ok(sf)) = (win.inner_size(), win.scale_factor()) {
                let sf = sf.max(0.5);
                st.pre_mini_size = Some(((sz.width as f64) / sf, (sz.height as f64) / sf));
              }
              let _ = win.unmaximize();
              let _ = win.set_min_size(Some(tauri::Size::Logical(LogicalSize::new(360.0, 500.0))));
              let _ = win.set_size(tauri::Size::Logical(LogicalSize::new(420.0, 680.0)));
              let _ = win.set_always_on_top(true);
            } else {
              let _ = win.set_always_on_top(false);
              let _ = win.set_min_size(Some(tauri::Size::Logical(LogicalSize::new(980.0, 640.0))));
              let (rw, rh) = st.pre_mini_size.unwrap_or((1360.0, 880.0));
              let _ = win.set_size(tauri::Size::Logical(LogicalSize::new(rw, rh)));
            }
          }
          Self::apply_layout_locked(app, &mut st);
        }
        Ok(json!({ "mini": st.mini_mode }))
      }

      "setSplitView" => {
        let raw_id = arg0.as_str().unwrap_or("").trim().to_string();
        let raw_ratio = arg1.as_f64().unwrap_or(-1.0);
        let ensure_id: Option<String> = {
          let mut st = self.inner.lock().await;
          if raw_ratio > 0.0 {
            st.split_ratio = raw_ratio.clamp(0.28, 0.72);
          }
          if raw_id.is_empty() {
            st.split_secondary_account_id = None;
            None
          } else if st.store.accounts.iter().any(|a| a.id == raw_id)
            && st.active_account_id.as_deref() != Some(raw_id.as_str())
          {
            st.split_secondary_account_id = Some(raw_id.clone());
            Some(raw_id)
          } else {
            None
          }
        };
        if let Some(sec_id) = ensure_id {
          let _ = self.ensure_account_view(app, &sec_id, true).await;
        }
        let mut st = self.inner.lock().await;
        Self::apply_layout_locked(app, &mut st);
        Ok(json!({
          "secondaryAccountId": st.split_secondary_account_id,
          "ratio": st.split_ratio
        }))
      }

      "setActiveMuseZoom" => {
        let delta = arg0.as_f64().unwrap_or(0.0);
        let (acc_id, next_zoom) = {
          let mut st = self.inner.lock().await;
          let Some(id) = st.active_account_id.clone() else {
            return Ok(json!({ "zoomPercent": 100 }));
          };
          let cur = st.active_zoom.get(&id).copied().unwrap_or(1.0);
          let next = if delta == 0.0 { 1.0 } else { (cur + delta).clamp(0.6, 1.8) };
          st.active_zoom.insert(id.clone(), next);
          (id, next)
        };
        if let Some(wv) = self.active_muse_webview(app).await {
          let _ = Self::guarded_eval(&wv, &format!("document.documentElement.style.zoom = '{next_zoom:.2}';"));
        }
        let _ = acc_id;
        Ok(json!({ "zoomPercent": (next_zoom * 100.0).round() as i64 }))
      }

      "freeBackgroundMemory" => {
        let (freed, warm_count) = {
          let mut st = self.inner.lock().await;
          let f = Self::reclaim_idle_background_views_locked(app, &mut st, true);
          (f, st.warm_pool.len())
        };
        if freed > 0 {
          let _ = self.emit_snapshot(app).await;
        }
        Ok(json!({ "freed": freed, "warmCount": warm_count }))
      }

      "scanScheduledTasks" => {
        let targets: Vec<(String, String, String)> = {
          let st = self.inner.lock().await;
          st.store
            .accounts
            .iter()
            .filter_map(|acc| {
              let entry = st.warm_pool.get(&acc.id)?;
              if !entry.ready {
                return None;
              }
              Some((acc.id.clone(), acc.alias.clone(), entry.webview_label.clone()))
            })
            .collect()
        };
        let mut results: Vec<Value> = Vec::new();
        for (acc_id, alias, label) in targets {
          let Some(wv) = app.get_webview(&label) else { continue };
          let val = Self::eval_json(&wv, muse_scripts::SCAN_SCHEDULED_TASKS_JS)
            .await
            .unwrap_or(Value::Null);
          let Some(arr) = val.get("tasks").and_then(|v| v.as_array()) else { continue };
          for (idx, item) in arr.iter().enumerate() {
            results.push(json!({
              "id": format!("{acc_id}_{idx}"),
              "accountId": acc_id,
              "accountAlias": alias,
              "title": item.get("title").and_then(|v| v.as_str()).unwrap_or(""),
              "schedule": item.get("schedule").and_then(|v| v.as_str()).unwrap_or(""),
              "status": item.get("status").and_then(|v| v.as_str()).unwrap_or(""),
            }));
          }
        }
        Ok(Value::Array(results))
      }

      "createAccount" => {
        let raw_alias = arg0.get("alias").and_then(|v| v.as_str()).unwrap_or("").trim();
        let note = arg0.get("note").and_then(|v| v.as_str()).unwrap_or("").chars().take(120).collect::<String>();
        let proxy_url = normalize_account_proxy(arg0.get("proxyUrl").and_then(|v| v.as_str()))?;
        let timezone = arg0
          .get("timezone")
          .and_then(|v| v.as_str())
          .map(str::trim)
          .filter(|s| !s.is_empty())
          .map(String::from);
        let tags: Vec<String> = arg0
          .get("tags")
          .and_then(|v| v.as_array())
          .map(|arr| arr.iter().filter_map(|x| x.as_str().map(|s| s.trim().to_string())).filter(|s| !s.is_empty()).collect())
          .unwrap_or_default();
        let pinned = arg0.get("pinned").and_then(|v| v.as_bool()).unwrap_or(false);
        let auto_approve = arg0.get("autoApprove").and_then(|v| v.as_bool()).unwrap_or(false);
        let auto_approve_mode = match arg0.get("autoApproveMode").and_then(|v| v.as_str()) {
          Some("filtered") => "filtered".to_string(),
          Some("full") => "full".to_string(),
          Some(_) => "off".to_string(),
          None => {
            if auto_approve {
              "filtered".into()
            } else {
              "off".into()
            }
          }
        };
        let ck_raw = arg0.get("cookieText").and_then(|v| v.as_str()).unwrap_or("").trim();
        let cookies = if ck_raw.is_empty() { vec![] } else { parse_cookie_input(ck_raw)? };
        let email_hint = if cookies.is_empty() { None } else { extract_email_hint_from_cookies(&cookies) };
        let (exp_ms, sess_only) = summarize_cookie_expiry(&cookies);

        let id = uuid::Uuid::new_v4().to_string();
        let new_id = {
          let mut st = self.inner.lock().await;
          let count = st.store.accounts.len() + 1;
          let alias = if !raw_alias.is_empty() {
            raw_alias.chars().take(48).collect()
          } else if let Some(em) = &email_hint {
            em.clone()
          } else if cookies.is_empty() {
            format!("待登录账号 {count}")
          } else {
            format!("Muse 账号 {count}")
          };
          st.store.accounts.push(MuseAccountRecord {
            id: id.clone(),
            alias,
            email: email_hint,
            display_name: None,
            note,
            created_at_ms: now_ms(),
            auto_alias: raw_alias.is_empty(),
            proxy_url,
            timezone,
            avatar_url: None,
            quota_text: None,
            quota_percent: None,
            quota_detail: None,
            auth_state: if cookies.is_empty() { "unknown".into() } else { "authenticated".into() },
            cookie_expires_at_ms: exp_ms,
            cookie_session_only: sess_only,
            last_synced_at_ms: None,
            pinned,
            tags,
            email_locked: false,
            auto_approve: auto_approve_mode != "off",
            auto_approve_mode,
          });
          st.active_account_id = Some(id.clone());
          st.store.last_active_account_id = Some(id.clone());
          st.active_section = "accounts".into();
          st.notice = Some("已创建独立隔离 Muse 账号容器".into());
          id
        };
        let _ = self.ensure_account_view(app, &new_id, true).await;
        if !cookies.is_empty() {
          self.inject_cookies_via_js(app, &new_id, &cookies).await;
        }
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "selectAccount" => {
        let id = arg0.as_str().ok_or("缺少账号 ID")?.to_string();
        {
          let mut st = self.inner.lock().await;
          if !st.store.accounts.iter().any(|a| a.id == id) {
            return Err("账号不存在".into());
          }
          let prev_active = st.active_account_id.clone();
          if st.split_secondary_account_id.as_deref() == Some(id.as_str()) {
            st.split_secondary_account_id = prev_active.filter(|p| p != &id);
          }
          st.active_account_id = Some(id.clone());
          st.store.last_active_account_id = Some(id.clone());
          st.active_section = "accounts".into();
        }
        let _ = self.ensure_account_view(app, &id, true).await;
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "updateAccount" => {
        let id = arg0.get("accountId").and_then(|v| v.as_str()).ok_or("缺少 accountId")?.to_string();
        let mut needs_recreate = false;
        let mut imported_cookies: Vec<CookieSpec> = vec![];
        {
          let mut st = self.inner.lock().await;
          let idx = st.store.accounts.iter().position(|a| a.id == id).ok_or("账号不存在")?;
          if let Some(a) = arg0.get("alias").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
            let next: String = a.chars().take(48).collect();
            if next != st.store.accounts[idx].alias && !next.starts_with("待登录账号") {
              st.store.accounts[idx].alias = next;
              st.store.accounts[idx].auto_alias = false;
            }
          }
          if let Some(n) = arg0.get("note").and_then(|v| v.as_str()) {
            st.store.accounts[idx].note = n.chars().take(120).collect();
          }
          if arg0.get("email").is_some() {
            let raw_em = arg0.get("email").and_then(|v| v.as_str()).unwrap_or("").trim().to_lowercase();
            if raw_em.is_empty() {
              st.store.accounts[idx].email = None;
              st.store.accounts[idx].email_locked = false;
            } else if st.store.accounts[idx].email.as_deref() != Some(raw_em.as_str()) {
              st.store.accounts[idx].email = Some(raw_em.chars().take(120).collect());
              st.store.accounts[idx].email_locked = true;
            }
          }
          if let Some(tags_arr) = arg0.get("tags").and_then(|v| v.as_array()) {
            st.store.accounts[idx].tags = tags_arr
              .iter()
              .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
              .filter(|s| !s.is_empty())
              .collect();
          }
          if let Some(pin) = arg0.get("pinned").and_then(|v| v.as_bool()) {
            st.store.accounts[idx].pinned = pin;
          }
          if let Some(mode) = arg0.get("autoApproveMode").and_then(|v| v.as_str()) {
            let mode = mode.to_string();
            st.store.accounts[idx].set_auto_approve_mode(&mode);
          } else if let Some(aa) = arg0.get("autoApprove").and_then(|v| v.as_bool()) {
            if !aa {
              st.store.accounts[idx].set_auto_approve_mode("off");
            } else if !st.store.accounts[idx].auto_approve_on() {
              st.store.accounts[idx].set_auto_approve_mode("filtered");
            }
          }
          if arg0.get("proxyUrl").is_some() {
            let np = normalize_account_proxy(arg0.get("proxyUrl").and_then(|v| v.as_str()))?;
            if st.store.accounts[idx].proxy_url != np {
              st.store.accounts[idx].proxy_url = np;
              needs_recreate = true;
            }
          }
          if arg0.get("timezone").is_some() {
            let ntz = arg0
              .get("timezone")
              .and_then(|v| v.as_str())
              .map(str::trim)
              .filter(|s| !s.is_empty())
              .map(String::from);
            if st.store.accounts[idx].timezone != ntz {
              st.store.accounts[idx].timezone = ntz;
              needs_recreate = true;
            }
          }
          if let Some(ck) = arg0.get("cookieText").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
            let parsed = parse_cookie_input(ck)?;
            let (exp, sess) = summarize_cookie_expiry(&parsed);
            st.store.accounts[idx].cookie_expires_at_ms = exp;
            st.store.accounts[idx].cookie_session_only = sess;
            st.store.accounts[idx].auth_state = "authenticated".into();
            st.store.accounts[idx].set_auto_approve_mode("off");
            if st.store.accounts[idx].email.is_none() {
              st.store.accounts[idx].email = extract_email_hint_from_cookies(&parsed);
            }
            imported_cookies = parsed;
          }
          if needs_recreate {
            if let Some(rem) = st.warm_pool.remove(&id) {
              if let Some(wv) = app.get_webview(&rem.webview_label) {
                let _ = wv.close();
              }
            }
          }
          st.notice = Some("已保存账号配置".into());
        }
        if needs_recreate || !imported_cookies.is_empty() {
          let is_fg = self.inner.lock().await.active_account_id.as_deref() == Some(id.as_str());
          let _ = self.ensure_account_view(app, &id, is_fg).await;
          if !imported_cookies.is_empty() {
            self.inject_cookies_via_js(app, &id, &imported_cookies).await;
          }
        }
        self.sync_plugins_to_account(app, &id).await;
        // Turning auto-approve on starts watching immediately, even
        // if this account's chat has never been opened.
        let is_on = self
          .inner
          .lock()
          .await
          .store
          .accounts
          .iter()
          .find(|a| a.id == id)
          .map(|a| a.auto_approve_on())
          .unwrap_or(false);
        if is_on {
          self.ensure_auto_approve_views(app, false).await;
          self.sync_plugins_to_account(app, &id).await;
        }
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "togglePinAccount" => {
        let id = arg0.as_str().ok_or("缺少账号 ID")?;
        {
          let mut st = self.inner.lock().await;
          if let Some(a) = st.store.accounts.iter_mut().find(|a| a.id == id) {
            a.pinned = !a.pinned;
          }
        }
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "deleteAccount" => {
        let id = arg0.as_str().ok_or("缺少账号 ID")?.to_string();
        let prof_dir = {
          let mut st = self.inner.lock().await;
          if let Some(rem) = st.warm_pool.remove(&id) {
            if let Some(wv) = app.get_webview(&rem.webview_label) {
              let _ = wv.close();
            }
          }
          st.store.accounts.retain(|a| a.id != id);
          for g in &mut st.store.group_chats {
            g.members.retain(|m| !(m.kind == "muse" && m.id == id));
          }
          if st.split_secondary_account_id.as_deref() == Some(id.as_str()) {
            st.split_secondary_account_id = None;
          }
          if st.active_account_id.as_deref() == Some(id.as_str()) {
            st.active_account_id = st.store.accounts.first().map(|a| a.id.clone());
            st.store.last_active_account_id = st.active_account_id.clone();
          }
          st.account_errors.remove(&id);
          st.account_bot_states.remove(&id);
          st.notice = Some("已删除账号及其隔离数据目录".into());
          crate::batch1::profile_dir_under(&st.user_data_dir, &id)
        };
        // Batch 1: only remove a canonical profile dir under profiles/
        // for a strict UUID account id; anything else is refused.
        if let Ok(prof_dir) = prof_dir {
          let _ = fs::remove_dir_all(prof_dir);
        }
        {
          let mut st = self.inner.lock().await;
          Self::apply_layout_locked(app, &mut st);
        }
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "reorderAccounts" => {
        if let Some(ids) = arg0.as_array() {
          let order: Vec<String> = ids.iter().filter_map(|v| v.as_str().map(String::from)).collect();
          let mut st = self.inner.lock().await;
          let mut map: HashMap<String, MuseAccountRecord> = st
            .store
            .accounts
            .drain(..)
            .map(|a| (a.id.clone(), a))
            .collect();
          for id in order {
            if let Some(a) = map.remove(&id) {
              st.store.accounts.push(a);
            }
          }
          for (_, rem) in map {
            st.store.accounts.push(rem);
          }
        }
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "clearAccountSession" => {
        let id = arg0.as_str().ok_or("缺少账号 ID")?.to_string();
        let prof_dir = {
          let mut st = self.inner.lock().await;
          if let Some(rem) = st.warm_pool.remove(&id) {
            if let Some(wv) = app.get_webview(&rem.webview_label) {
              let _ = wv.close();
            }
          }
          if let Some(a) = st.store.accounts.iter_mut().find(|a| a.id == id) {
            a.email = None;
            a.email_locked = false;
            a.avatar_url = None;
            a.quota_text = None;
            a.quota_percent = None;
            a.quota_detail = None;
            a.auth_state = "logged_out".into();
            a.set_auto_approve_mode("off");
            a.cookie_expires_at_ms = None;
            a.cookie_session_only = false;
          }
          st.notice = Some("已清理该账号会话，请重新登录".into());
          crate::batch1::profile_dir_under(&st.user_data_dir, &id)
        };
        if let Ok(prof_dir) = prof_dir {
          let _ = fs::remove_dir_all(&prof_dir);
        }
        let is_fg = self.inner.lock().await.active_account_id.as_deref() == Some(id.as_str());
        let _ = self.ensure_account_view(app, &id, is_fg).await;
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "refreshAccountQuota" => {
        let target_id = arg0.as_str().filter(|s| !s.is_empty()).map(String::from);
        let ids: Vec<String> = {
          let st = self.inner.lock().await;
          if let Some(t) = target_id {
            vec![t]
          } else {
            st.warm_pool.keys().cloned().collect()
          }
        };
        for id in ids {
          if let Some(lbl) = self.inner.lock().await.warm_pool.get(&id).map(|e| e.webview_label.clone()) {
            if let Some(wv) = app.get_webview(&lbl) {
              let _ = Self::guarded_eval(&wv, "window.__museRefreshBackendQuota && window.__museRefreshBackendQuota(true);");
            }
          }
          tokio::time::sleep(Duration::from_millis(400)).await;
          self.probe_account_view(app, &id).await;
        }
        Ok(serde_json::to_value(self.emit_snapshot(app).await).unwrap())
      }

      "copyAccountCookies" => {
        let id = arg0.as_str().ok_or("缺少账号 ID")?;
        let fmt = arg1.as_str().unwrap_or("netscape");
        let label = self.ensure_account_view(app, id, false).await?;
        let mut specs: Vec<CookieSpec> = Vec::new();
        if let Some(wv) = app.get_webview(&label) {
          if let Some(val) = Self::eval_json(&wv, "JSON.stringify(document.cookie || '')").await {
            if let Some(raw) = val.as_str() {
              if let Ok(parsed) = parse_cookie_input(raw) {
                specs = parsed;
              }
            }
          }
        }
        let formatted = format_cookies_export(&specs, fmt);
        if let Ok(mut cb) = arboard::Clipboard::new() {
          let _ = cb.set_text(formatted);
        }
        {
          let mut st = self.inner.lock().await;
          st.notice = Some(format!("已复制 {} 条 Cookie（{fmt}）", specs.len()));
        }
        self.emit_snapshot(app).await;
        Ok(json!({ "count": specs.len(), "format": fmt }))
      }

      "testProxy" => {
        let raw = arg0.as_str().unwrap_or("");
        let res = test_proxy_connection(raw).await;
        Ok(serde_json::to_value(res).unwrap())
      }

      "reloadActiveMuse" => {
        if let Some(wv) = self.active_muse_webview(app).await {
          let _ = Self::guarded_eval(&wv, "location.reload();");
        }
        Ok(Value::Bool(true))
      }

      "navigateActiveMuse" => {
        let action = arg0.as_str().unwrap_or("home");
        if let Some(wv) = self.active_muse_webview(app).await {
          match action {
            "back" => { let _ = Self::guarded_eval(&wv, "history.back();"); }
            "forward" => { let _ = Self::guarded_eval(&wv, "history.forward();"); }
            _ => { let _ = Self::guarded_eval(&wv, "location.href = 'https://muse.ai/';"); }
          }
        }
        Ok(Value::Bool(true))
      }

      "copyActiveMuseUrl" => {
        let url_str = self
          .active_muse_webview(app)
          .await
          .and_then(|wv| wv.url().ok())
          .map(|u| u.to_string())
          .unwrap_or_else(|| "https://muse.ai/".into());
        if let Ok(mut cb) = arboard::Clipboard::new() {
          let _ = cb.set_text(url_str.clone());
        }
        {
          let mut st = self.inner.lock().await;
          st.notice = Some("已复制当前 Muse 页面链接".into());
        }
        self.emit_snapshot(app).await;
        Ok(json!({ "url": url_str }))
      }

      "switchToBestQuotaAccount" => {
        let best_id = {
          let st = self.inner.lock().await;
          self.pick_best_quota_locked(&st, st.active_account_id.as_deref())
        };
        let Some(target) = best_id else {
          return Err("暂无其他可用账号".into());
        };
        {
          let mut st = self.inner.lock().await;
          st.active_account_id = Some(target.clone());
          st.store.last_active_account_id = Some(target.clone());
          st.active_section = "accounts".into();
          st.notice = Some("已自动切换到额度最充裕的账号".into());
        }
        let _ = self.ensure_account_view(app, &target, true).await;
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "continueConversationOnBestAccount" => {
        let mut excerpt = String::new();
        if let Some(wv) = self.active_muse_webview(app).await {
          if let Some(val) = Self::eval_json(&wv, muse_scripts::EXPORT_CONVERSATION_JS).await {
            if let Some(msgs) = val.get("messages").and_then(|m| m.as_array()) {
              let recent: Vec<String> = msgs
                .iter()
                .rev()
                .take(8)
                .rev()
                .filter_map(|m| {
                  let role = m.get("role").and_then(|r| r.as_str()).unwrap_or("消息");
                  let txt = m.get("text").and_then(|t| t.as_str()).unwrap_or("");
                  if txt.is_empty() { None } else { Some(format!("【{role}】{}", txt.chars().take(600).collect::<String>())) }
                })
                .collect();
              excerpt = recent.join("\n\n");
            }
          }
        }
        let best_id = {
          let st = self.inner.lock().await;
          self.pick_best_quota_locked(&st, st.active_account_id.as_deref())
        }
        .ok_or("暂无其他可用账号可接力续聊")?;
        let handoff = format!(
          "请承接以下上文继续帮我处理（这是刚从另一个 Muse 账号交接过来的对话上下文）：\n\n{excerpt}\n\n请简要确认已理解上下文，然后等待我的下一步指令。"
        );
        if let Ok(mut cb) = arboard::Clipboard::new() {
          let _ = cb.set_text(handoff.clone());
        }
        {
          let mut st = self.inner.lock().await;
          st.active_account_id = Some(best_id.clone());
          st.store.last_active_account_id = Some(best_id.clone());
          st.active_section = "accounts".into();
          st.notice = Some("已切换至最充裕账号并填入交接上下文".into());
        }
        let lbl = self.ensure_account_view(app, &best_id, true).await?;
        tokio::time::sleep(Duration::from_millis(600)).await;
        if let Some(wv) = app.get_webview(&lbl) {
          let _ = Self::guarded_eval(&wv, &muse_scripts::build_inject_composer_js(&handoff, false));
        }
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "upsertQuickPrompt" => {
        let id = arg0.get("id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(String::from);
        let label = arg0.get("label").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        let content = arg0.get("content").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        if label.is_empty() || content.is_empty() {
          return Err("标题和内容不能为空".into());
        }
        {
          let mut st = self.inner.lock().await;
          if let Some(eid) = id {
            if let Some(p) = st.store.quick_prompts.iter_mut().find(|x| x.id == eid) {
              p.label = label;
              p.content = content;
            }
          } else {
            st.store.quick_prompts.push(QuickPromptRecord {
              id: uuid::Uuid::new_v4().to_string(),
              label,
              content,
            });
          }
          st.notice = Some("已保存常用指令".into());
        }
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "deleteQuickPrompt" => {
        let id = arg0.as_str().ok_or("缺少指令 ID")?;
        {
          let mut st = self.inner.lock().await;
          st.store.quick_prompts.retain(|p| p.id != id);
          st.notice = Some("已删除常用指令".into());
        }
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "openMetaAccountCenter" => {
        let id = arg0.as_str().ok_or("缺少账号 ID")?.to_string();
        {
          let mut st = self.inner.lock().await;
          if let Some(a) = st.store.accounts.iter_mut().find(|a| a.id == id) {
            a.email_locked = false;
          }
          st.active_account_id = Some(id.clone());
          st.active_section = "accounts".into();
          st.notice = Some("已打开 Meta 账户中心（将自动同步真实登录邮箱）".into());
        }
        let lbl = self.ensure_account_view(app, &id, true).await?;
        if let Some(wv) = app.get_webview(&lbl) {
          let _ = Self::guarded_eval(&wv, "location.href = 'https://accountscenter.meta.com/';");
        }
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "openMuseSpaces" => {
        let id = arg0.as_str().ok_or("缺少账号 ID")?.to_string();
        {
          let mut st = self.inner.lock().await;
          st.active_account_id = Some(id.clone());
          st.active_section = "accounts".into();
        }
        let lbl = self.ensure_account_view(app, &id, true).await?;
        if let Some(wv) = app.get_webview(&lbl) {
          let _ = Self::guarded_eval(&wv, "location.href = 'https://muse.ai/spaces';");
        }
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "openExternalUrl" => {
        if let Some(u) = arg0.as_str().filter(|s| {
          let lower = s.trim().to_ascii_lowercase();
          lower.starts_with("https://") || lower.starts_with("http://") || lower.starts_with("mailto:")
        }) {
          let _ = open::that(u.trim());
        }
        Ok(Value::Bool(true))
      }

      "revealDownload" => {
        let p = arg0.as_str().unwrap_or("").trim();
        if !p.is_empty() && PathBuf::from(p).exists() {
          #[cfg(windows)]
          {
            let _ = std::process::Command::new("explorer")
              .arg(format!("/select,{p}"))
              .spawn();
          }
          #[cfg(not(windows))]
          {
            let _ = open::that(PathBuf::from(p).parent().unwrap_or(std::path::Path::new(".")));
          }
        } else {
          let dl = dirs::download_dir().unwrap_or_else(|| PathBuf::from("."));
          let _ = open::that(dl);
        }
        Ok(Value::Bool(true))
      }

      "cancelDownload" => {
        let id = arg0.as_str().unwrap_or("");
        {
          let mut st = self.inner.lock().await;
          if let Some(d) = st.downloads.iter_mut().find(|x| x.id == id) {
            d.status = "canceled".into();
            d.updated_at_ms = now_ms();
          }
        }
        Ok(serde_json::to_value(self.emit_snapshot(app).await).unwrap())
      }

      "clearFinishedDownloads" => {
        {
          let mut st = self.inner.lock().await;
          st.downloads.retain(|d| d.status == "downloading");
        }
        Ok(serde_json::to_value(self.emit_snapshot(app).await).unwrap())
      }

      "updateRelayConfig" => {
        let cfg = {
          let mut st = self.inner.lock().await;
          if let Some(en) = arg0.get("enabled").and_then(|v| v.as_bool()) {
            st.store.settings.relay.enabled = en;
          }
          if let Some(p) = arg0.get("port").and_then(|v| v.as_u64()) {
            if (1024..=65535).contains(&p) {
              st.store.settings.relay.port = p as u16;
            }
          }
          if let Some(u) = arg0.get("relayUrl").and_then(|v| v.as_str()) {
            let trimmed = u.trim();
            if trimmed.is_empty() {
              st.store.settings.relay.relay_url.clear();
            } else if let Some((ws_base, _)) = crate::relay::normalize_relay_base_url(trimmed) {
              st.store.settings.relay.relay_url = ws_base;
            } else {
              st.store.settings.relay.relay_url = trimmed.to_string();
            }
          }
          if let Some(m) = arg0.get("mobileBaseUrl").and_then(|v| v.as_str()) {
            let trimmed = m.trim();
            st.store.settings.relay.mobile_base_url = if trimmed.is_empty() {
              "https://wisnurafi.github.io/muse-switcher/mobile/".into()
            } else {
              trimmed.to_string()
            };
          }
          st.notice = Some(if st.store.settings.relay.enabled {
            "已开启手机互联（Muse Relay）".into()
          } else {
            "已关闭手机互联".into()
          });
          st.store.settings.relay.clone()
        };
        crate::relay::apply_relay_config(Arc::clone(self), app.clone(), cfg);
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "testRelayEndpoint" => {
        let raw_url = arg0
          .as_str()
          .map(|s| s.trim().to_string())
          .filter(|s| !s.is_empty())
          .unwrap_or_else(|| {
            // fallback handled below if empty
            String::new()
          });
        let target = if raw_url.is_empty() {
          self.inner.lock().await.store.settings.relay.relay_url.clone()
        } else {
          raw_url
        };
        Ok(crate::relay::test_relay_endpoint(&target).await)
      }

      "resetRelaySecrets" => {
        let cfg = {
          let mut st = self.inner.lock().await;
          st.store.settings.relay.token = generate_random_hex(16);
          st.store.settings.relay.room_id = generate_random_hex(12);
          st.store.settings.relay.e2ee_key = generate_relay_e2ee_key();
          st.notice = Some("已重置配对密钥，旧设备需重新扫码配对".into());
          st.store.settings.relay.clone()
        };
        crate::relay::apply_relay_config(Arc::clone(self), app.clone(), cfg);
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "injectTextToActiveMuse" => {
        let text = arg0.as_str().unwrap_or("");
        let auto_sub = arg1.as_bool().unwrap_or(false);
        let Some(wv) = self.active_muse_webview(app).await else {
          return Ok(json!({ "ok": false, "error": "当前未选中 Muse 账号" }));
        };
        let js = muse_scripts::build_inject_composer_js(text, auto_sub);
        let res = Self::eval_json(&wv, &js)
          .await
          .unwrap_or_else(|| json!({ "ok": false, "error": "Injection failed" }));
        Ok(res)
      }

      "injectTextToAccount" => {
        let target_id = arg0.as_str().unwrap_or("").trim().to_string();
        let text = arg1.as_str().unwrap_or("");
        let auto_sub = arg2.as_bool().unwrap_or(false);
        if target_id.is_empty() {
          return Ok(json!({ "ok": false, "error": "Missing target account ID" }));
        }
        let is_fg = {
          let st = self.inner.lock().await;
          st.active_account_id.as_deref() == Some(target_id.as_str())
            || st.split_secondary_account_id.as_deref() == Some(target_id.as_str())
        };
        let _ = self.ensure_account_view(app, &target_id, is_fg).await;
        let label_opt = {
          let st = self.inner.lock().await;
          st.warm_pool.get(&target_id).map(|e| e.webview_label.clone())
        };
        let Some(label) = label_opt else {
          return Ok(json!({ "ok": false, "error": "Account container not ready" }));
        };
        let Some(wv) = app.get_webview(&label) else {
          return Ok(json!({ "ok": false, "error": "Account view unavailable" }));
        };
        let js = muse_scripts::build_inject_composer_js(text, auto_sub);
        let res = Self::eval_json(&wv, &js)
          .await
          .unwrap_or_else(|| json!({ "ok": false, "error": "Injection failed" }));
        Ok(res)
      }

      "readActiveMuseLatestReply" => {
        let active_id = { self.inner.lock().await.active_account_id.clone() };
        let Some(wv) = self.active_muse_webview(app).await else {
          return Ok(json!({ "ok": false, "text": "", "error": "当前未选中 Muse 账号" }));
        };
        let val = Self::eval_json(&wv, muse_scripts::RELAY_READ_CHAT_JS)
          .await
          .unwrap_or(Value::Null);
        let msgs = val.get("messages").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        let latest = msgs
          .iter()
          .rev()
          .find(|m| m.get("role").and_then(|v| v.as_str()) == Some("assistant"))
          .or_else(|| msgs.last());
        let text = latest
          .and_then(|m| m.get("content").and_then(|v| v.as_str()))
          .unwrap_or("")
          .trim()
          .to_string();
        Ok(json!({ "ok": !text.is_empty(), "text": text, "accountId": active_id }))
      }

      "readAccountLatestReply" => {
        let account_id = arg0.as_str().unwrap_or("").to_string();
        if account_id.is_empty() {
          return Ok(json!({ "ok": false, "text": "", "error": "Missing account ID" }));
        }
        let is_fg = {
          let st = self.inner.lock().await;
          st.active_account_id.as_deref() == Some(account_id.as_str())
        };
        let _ = self.ensure_account_view(app, &account_id, is_fg).await;
        let label_opt = {
          let st = self.inner.lock().await;
          st.warm_pool.get(&account_id).map(|e| e.webview_label.clone())
        };
        let Some(label) = label_opt else {
          return Ok(json!({ "ok": false, "text": "", "error": "Account container not ready" }));
        };
        let Some(wv) = app.get_webview(&label) else {
          return Ok(json!({ "ok": false, "text": "", "error": "Account view unavailable" }));
        };
        let val = Self::eval_json(&wv, muse_scripts::RELAY_READ_CHAT_JS)
          .await
          .unwrap_or(Value::Null);
        let msgs = val.get("messages").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        let latest = msgs
          .iter()
          .rev()
          .find(|m| m.get("role").and_then(|v| v.as_str()) == Some("assistant"));
        let text = latest
          .and_then(|m| m.get("content").and_then(|v| v.as_str()))
          .unwrap_or("")
          .trim()
          .to_string();
        Ok(json!({ "ok": !text.is_empty(), "text": text, "accountId": account_id }))
      }

      "exportActiveConversation" => {
        let Some(wv) = self.active_muse_webview(app).await else {
          return Err("请先打开一个 Muse 账号会话".into());
        };
        let val = Self::eval_json(&wv, muse_scripts::EXPORT_CONVERSATION_JS)
          .await
          .unwrap_or(Value::Null);
        let msgs = val.get("messages").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        if msgs.is_empty() {
          return Err("当前页面未检测到可导出的对话消息".into());
        }
        let mut md = format!("# Muse 对话导出\n\n");
        for m in &msgs {
          let role = m.get("role").and_then(|v| v.as_str()).unwrap_or("消息");
          let txt = m.get("text").and_then(|v| v.as_str()).unwrap_or("");
          md.push_str(&format!("## {role}\n\n{txt}\n\n"));
        }
        if let Some(save_path) = rfd::FileDialog::new()
          .set_file_name("muse-conversation.md")
          .add_filter("Markdown", &["md"])
          .save_file()
        {
          fs::write(&save_path, md).map_err(|e| format!("保存失败：{e}"))?;
          {
            let mut st = self.inner.lock().await;
            st.notice = Some(format!("已导出 {} 条对话", msgs.len()));
          }
          self.emit_snapshot(app).await;
          return Ok(json!({ "savedPath": save_path.to_string_lossy(), "messageCount": msgs.len() }));
        }
        Ok(json!({ "savedPath": Value::Null, "messageCount": msgs.len() }))
      }

      // ---- Group Chat ----
      "selectGroupChat" => {
        let gid = arg0.as_str().map(String::from);
        {
          let mut st = self.inner.lock().await;
          st.active_group_id = gid;
          st.active_section = "groups".into();
          Self::apply_layout_locked(app, &mut st);
        }
        Ok(serde_json::to_value(self.emit_snapshot(app).await).unwrap())
      }

      "createGroupChat" => {
        let name = arg0.as_str().unwrap_or("").trim().to_string();
        let members: Vec<MemberKey> = serde_json::from_value(arg1).unwrap_or_default();
        if name.is_empty() || members.is_empty() {
          return Err("群聊名称和成员不能为空".into());
        }
        {
          let mut st = self.inner.lock().await;
          let gid = uuid::Uuid::new_v4().to_string();
          st.store.group_chats.insert(
            0,
            GroupChatRecord {
              id: gid.clone(),
              name,
              members,
              created_at_ms: now_ms(),
              messages: vec![],
              shared_context: String::new(),
              shared_skills: vec![],
              member_roles: vec![],
              workflow_mode: "parallel".into(),
              max_relay_hops: 2,
              thread_bindings: HashMap::new(),
              orchestrator: None,
              member_profiles: vec![],
              tasks: vec![],
              task_activity: vec![],
            },
          );
          st.active_group_id = Some(gid);
          st.active_section = "groups".into();
          Self::apply_layout_locked(app, &mut st);
        }
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "updateGroupChat" => {
        let gid = arg0.as_str().ok_or("缺少群聊 ID")?;
        let name = arg1.as_str().unwrap_or("").trim().to_string();
        let members: Vec<MemberKey> = serde_json::from_value(arg2).unwrap_or_default();
        {
          let mut st = self.inner.lock().await;
          let g = st.store.group_chats.iter_mut().find(|x| x.id == gid).ok_or("群聊不存在")?;
          if !name.is_empty() { g.name = name; }
          if !members.is_empty() { g.members = members; }
        }
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "deleteGroupChat" => {
        let gid = arg0.as_str().ok_or("缺少群聊 ID")?.to_string();
        let (user_data_dir, attachment_paths) = {
          let mut st = self.inner.lock().await;
          let paths = st.store.group_chats.iter()
            .find(|g| g.id == gid)
            .map(|g| g.messages.iter().flat_map(|m| m.attachments.iter().map(|a| a.path.clone())).collect::<Vec<_>>())
            .unwrap_or_default();
          st.store.group_chats.retain(|g| g.id != gid);
          if st.active_group_id.as_deref() == Some(gid.as_str()) {
            st.active_group_id = st.store.group_chats.first().map(|g| g.id.clone());
          }
          (st.user_data_dir.clone(), paths)
        };
        for path in attachment_paths {
          remove_validated_team_attachment(&user_data_dir, &gid, &path);
        }
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "updateGroupKnowledge" => {
        let gid = arg0.get("groupId").and_then(|v| v.as_str()).ok_or("缺少 groupId")?;
        let ctx = arg0.get("sharedContext").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let skills: Vec<GroupSharedSkill> = serde_json::from_value(arg0.get("sharedSkills").cloned().unwrap_or(json!([]))).unwrap_or_default();
        let roles: Vec<GroupMemberRole> = serde_json::from_value(arg0.get("memberRoles").cloned().unwrap_or(json!([]))).unwrap_or_default();
        {
          let mut st = self.inner.lock().await;
          let g = st.store.group_chats.iter_mut().find(|x| x.id == gid).ok_or("群聊不存在")?;
          g.shared_context = ctx;
          g.shared_skills = skills;
          g.member_roles = roles;
        }
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "appendGroupSharedContext" => {
        let gid = arg0.as_str().ok_or("缺少群聊 ID")?;
        let snippet = arg1.as_str().unwrap_or("").trim();
        if !snippet.is_empty() {
          let mut st = self.inner.lock().await;
          if let Some(g) = st.store.group_chats.iter_mut().find(|x| x.id == gid) {
            if !g.shared_context.trim().is_empty() {
              g.shared_context.push_str("\n\n");
            }
            g.shared_context.push_str(snippet);
          }
        }
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "pinLatestRoundConclusion" => {
        let gid = arg0.as_str().ok_or("缺少群聊 ID")?;
        {
          let mut st = self.inner.lock().await;
          let g = st.store.group_chats.iter_mut().find(|x| x.id == gid).ok_or("群聊不存在")?;
          let summary = summarize_latest_round(g).ok_or("当前没有可沉淀的完整回复")?;
          if !g.shared_context.trim().is_empty() {
            g.shared_context.push_str("\n\n");
          }
          g.shared_context.push_str(&summary);
          st.notice = Some("已将本轮结论沉淀至群聊共享上下文".into());
        }
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "updateGroupWorkflow" => {
        let gid = arg0.as_str().ok_or("缺少群聊 ID")?;
        let mode = arg1.as_str().unwrap_or("parallel").to_string();
        let hops = arg2.as_i64().unwrap_or(2).clamp(1, 5) as i32;
        {
          let mut st = self.inner.lock().await;
          let g = st.store.group_chats.iter_mut().find(|x| x.id == gid).ok_or("群聊不存在")?;
          g.workflow_mode = mode;
          g.max_relay_hops = hops;
        }
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "startGroupNewTopic" => {
        let gid = arg0.as_str().ok_or("缺少群聊 ID")?.to_string();
        let keep_ctx = arg1.as_bool().unwrap_or(true);
        let (user_data_dir, attachment_paths) = {
          let mut st = self.inner.lock().await;
          let user_data_dir = st.user_data_dir.clone();
          let g = st.store.group_chats.iter_mut().find(|x| x.id == gid).ok_or("群聊不存在")?;
          let paths = g.messages.iter()
            .flat_map(|m| m.attachments.iter().map(|a| a.path.clone()))
            .collect::<Vec<_>>();
          g.messages.clear();
          g.thread_bindings.clear();
          if !keep_ctx {
            g.shared_context.clear();
          }
          st.group_context_synced.retain(|k, _| !k.starts_with(&format!("{gid}|")));
          (user_data_dir, paths)
        };
        for path in attachment_paths {
          remove_validated_team_attachment(&user_data_dir, &gid, &path);
        }
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "sendGroupMessage" => {
        let gid = arg0.get("groupId").and_then(|v| v.as_str()).ok_or("缺少 groupId")?.to_string();
        let content = arg0.get("content").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        let targets: Option<Vec<MemberKey>> = arg0.get("targetMembers").and_then(|v| serde_json::from_value(v.clone()).ok());
        let auto_ch: Option<Vec<String>> = arg0.get("autoChannels").and_then(|v| serde_json::from_value(v.clone()).ok());
        let snap = self.send_group_message(app, gid, content, targets, auto_ch).await?;
        Ok(serde_json::to_value(snap).unwrap())
      }

      "retryGroupMessage" => {
        let gid = arg0.as_str().ok_or("缺少 groupId")?.to_string();
        let mid = arg1.as_str().ok_or("缺少 messageId")?.to_string();
        let snap = self.retry_group_message(app, gid, mid).await?;
        Ok(serde_json::to_value(snap).unwrap())
      }


      // ---- Team room ----
      "selectTeam" => {
        let team_id = arg0.as_str().map(String::from);
        {
          let mut st = self.inner.lock().await;
          st.active_group_id = team_id;
          st.active_section = "team".into();
          Self::apply_layout_locked(app, &mut st);
        }
        Ok(serde_json::to_value(self.emit_snapshot(app).await).unwrap())
      }

      "createTeam" => {
        let name = arg0.get("name").and_then(Value::as_str).unwrap_or("").trim().to_string();
        let members: Vec<MemberKey> = serde_json::from_value(arg0.get("members").cloned().unwrap_or(json!([]))).unwrap_or_default();
        let orchestrator: Option<MemberKey> = serde_json::from_value(arg0.get("orchestrator").cloned().unwrap_or(Value::Null)).ok().flatten();
        if name.is_empty() || members.is_empty() {
          return Err("Team name and members are required".into());
        }
        let orchestrator = orchestrator
          .filter(|key| key.kind == "muse" && members.contains(key))
          .or_else(|| members.iter().find(|key| key.kind == "muse").cloned())
          .ok_or("Choose a Muse account as orchestrator")?;
        let mut st = self.inner.lock().await;
        Self::validate_team_members_locked(&st, &members)?;
        let names: HashMap<String, String> = members
          .iter()
          .map(|key| (key.key_id(), Self::member_base_name_locked(&st, key)))
          .collect();
        let profiles = default_team_profiles(&members, &|key| {
          names.get(&key.key_id()).cloned().unwrap_or_else(|| "Agent".into())
        });
        let team_id = uuid::Uuid::new_v4().to_string();
        st.store.group_chats.insert(0, GroupChatRecord {
          id: team_id.clone(),
          name,
          members: members.clone(),
          created_at_ms: now_ms(),
          messages: vec![],
          shared_context: String::new(),
          shared_skills: vec![],
          member_roles: vec![],
          workflow_mode: "room".into(),
          max_relay_hops: 8,
          thread_bindings: HashMap::new(),
          orchestrator: Some(orchestrator),
          member_profiles: profiles,
          tasks: vec![],
          task_activity: vec![],
        });
        st.active_group_id = Some(team_id);
        st.active_section = "team".into();
        Self::apply_layout_locked(app, &mut st);
        drop(st);
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "updateTeam" => {
        let team_id = arg0.get("teamId").and_then(Value::as_str).ok_or("Missing teamId")?.to_string();
        let name = arg0.get("name").and_then(Value::as_str).unwrap_or("").trim().to_string();
        let members: Vec<MemberKey> = serde_json::from_value(arg0.get("members").cloned().unwrap_or(json!([]))).unwrap_or_default();
        let orchestrator: Option<MemberKey> = serde_json::from_value(arg0.get("orchestrator").cloned().unwrap_or(Value::Null)).ok().flatten();
        let mut profiles: Vec<TeamMemberProfile> = serde_json::from_value(arg0.get("memberProfiles").cloned().unwrap_or(json!([]))).unwrap_or_default();
        if members.is_empty() {
          return Err("A team needs at least one member".into());
        }
        let orchestrator = orchestrator
          .filter(|key| key.kind == "muse" && members.contains(key))
          .or_else(|| members.iter().find(|key| key.kind == "muse").cloned())
          .ok_or("Choose a Muse account as orchestrator")?;
        let mut st = self.inner.lock().await;
        Self::validate_team_members_locked(&st, &members)?;
        let base_names: HashMap<String, String> = members
          .iter()
          .map(|key| (key.key_id(), Self::member_base_name_locked(&st, key)))
          .collect();
        profiles.retain(|profile| members.contains(&profile.member));
        for (idx, member) in members.iter().enumerate() {
          if !profiles.iter().any(|profile| &profile.member == member) {
            profiles.push(TeamMemberProfile {
              member: member.clone(),
              display_name: base_names.get(&member.key_id()).cloned().unwrap_or_else(|| "Agent".into()),
              role: String::new(),
              description: String::new(),
              color: TEAM_COLORS[idx % TEAM_COLORS.len()].into(),
            });
          }
        }
        for profile in &mut profiles {
          profile.display_name = profile.display_name.trim().chars().take(60).collect();
          if profile.display_name.is_empty() {
            profile.display_name = base_names.get(&profile.member.key_id()).cloned().unwrap_or_else(|| "Agent".into());
          }
          profile.role = profile.role.trim().chars().take(120).collect();
          profile.description = profile.description.trim().chars().take(1000).collect();
          let color = profile.color.trim();
          let valid_color = color.len() == 7
            && color.starts_with('#')
            && color[1..].chars().all(|c| c.is_ascii_hexdigit());
          if !valid_color {
            profile.color = "#2563eb".into();
          }
        }
        let team = st.store.group_chats.iter_mut().find(|g| g.id == team_id && g.workflow_mode == "room").ok_or("Team not found")?;
        if !name.is_empty() {
          team.name = name;
        }
        team.members = members;
        team.orchestrator = Some(orchestrator);
        team.member_profiles = profiles;
        team.member_roles = team.member_profiles.iter().map(|profile| GroupMemberRole {
          member: profile.member.clone(),
          role: profile.role.clone(),
        }).collect();
        drop(st);
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "deleteTeam" => {
        let team_id = arg0.as_str().ok_or("Missing team id")?.to_string();
        let (user_data_dir, attachment_paths) = {
          let mut st = self.inner.lock().await;
          let paths = st.store.group_chats.iter()
            .find(|g| g.id == team_id && g.workflow_mode == "room")
            .map(|team| team.messages.iter().flat_map(|m| m.attachments.iter().map(|a| a.path.clone())).collect::<Vec<_>>())
            .unwrap_or_default();
          st.store.group_chats.retain(|g| !(g.id == team_id && g.workflow_mode == "room"));
          if st.active_group_id.as_deref() == Some(team_id.as_str()) {
            st.active_group_id = st.store.group_chats.iter().find(|g| g.workflow_mode == "room").map(|g| g.id.clone());
          }
          (st.user_data_dir.clone(), paths)
        };
        // Stored paths are untrusted: only a re-validated file inside
        // this team's attachment directory is ever removed.
        for path in attachment_paths {
          remove_validated_team_attachment(&user_data_dir, &team_id, &path);
        }
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "sendTeamMessage" => {
        let snap = self.send_team_message(app, arg0.clone()).await?;
        Ok(serde_json::to_value(snap).unwrap())
      }

      "deleteTeamMessage" => {
        let team_id = arg0.as_str().ok_or("Missing team id")?.to_string();
        let message_id = arg1.as_str().ok_or("Missing message id")?.to_string();
        let (user_data_dir, attachment_paths) = {
          let mut st = self.inner.lock().await;
          let user_data_dir = st.user_data_dir.clone();
          let team = st.store.group_chats.iter_mut().find(|g| g.id == team_id && g.workflow_mode == "room").ok_or("Team not found")?;
          let idx = team.messages.iter().position(|m| m.id == message_id && m.role == "user").ok_or("Only your own messages can be deleted")?;
          let removed = team.messages.remove(idx);
          (
            user_data_dir,
            removed.attachments.iter().map(|a| a.path.clone()).collect::<Vec<_>>(),
          )
        };
        for path in attachment_paths {
          remove_validated_team_attachment(&user_data_dir, &team_id, &path);
        }
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "toggleTeamReaction" => {
        let team_id = arg0.as_str().ok_or("Missing team id")?.to_string();
        let message_id = arg1.as_str().ok_or("Missing message id")?.to_string();
        let emoji = arg2.as_str().unwrap_or("").trim().to_string();
        if emoji.is_empty() || emoji.chars().count() > 8 {
          return Err("Choose a reaction".into());
        }
        {
          let mut st = self.inner.lock().await;
          let team = st.store.group_chats.iter_mut().find(|g| g.id == team_id && g.workflow_mode == "room").ok_or("Team not found")?;
          let message = team.messages.iter_mut().find(|m| m.id == message_id).ok_or("Message not found")?;
          if let Some(idx) = message.reactions.iter().position(|r| r.actor.is_none() && r.emoji == emoji) {
            message.reactions.remove(idx);
          } else {
            message.reactions.push(TeamReaction {
              emoji,
              actor: None,
              actor_name: "You".into(),
              created_at_ms: now_ms(),
            });
          }
        }
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "retryTeamMessage" => {
        let team_id = arg0.as_str().ok_or("Missing team id")?.to_string();
        let message_id = arg1.as_str().ok_or("Missing message id")?.to_string();
        let snap = self.retry_team_message(app, team_id, message_id).await?;
        Ok(serde_json::to_value(snap).unwrap())
      }

      "createTeamTask" => {
        let team_id = arg0.get("teamId").and_then(Value::as_str).ok_or("Missing teamId")?.to_string();
        let title = arg0.get("title").and_then(Value::as_str).unwrap_or("").trim().to_string();
        if title.is_empty() {
          return Err("Task title is required".into());
        }
        let owner: Option<MemberKey> = serde_json::from_value(arg0.get("owner").cloned().unwrap_or(Value::Null)).ok().flatten();
        let now = now_ms();
        let status = Self::clean_task_status(arg0.get("status").and_then(Value::as_str)).unwrap_or_else(|| "backlog".into());
        let task = TeamTask {
          id: uuid::Uuid::new_v4().to_string(),
          title: title.clone(),
          description: arg0.get("description").and_then(Value::as_str).unwrap_or("").trim().to_string(),
          completed_at_ms: (status == "done").then_some(now),
          status,
          owner,
          created_by: None,
          created_by_name: "You".into(),
          priority: Self::clean_task_priority(arg0.get("priority").and_then(Value::as_str)).unwrap_or_else(|| "normal".into()),
          project_tag: arg0.get("projectTag").and_then(Value::as_str).map(str::trim).filter(|tag| !tag.is_empty()).map(String::from),
          created_at_ms: now,
          updated_at_ms: now,
        };
        {
          let mut st = self.inner.lock().await;
          let team = st.store.group_chats.iter_mut().find(|g| g.id == team_id && g.workflow_mode == "room").ok_or("Team not found")?;
          if let Some(owner) = &task.owner {
            if !team.members.contains(owner) {
              return Err("Task owner is not in this team".into());
            }
          }
          let task_id = task.id.clone();
          team.tasks.push(task);
          team.task_activity.push(TeamTaskActivity {
            id: uuid::Uuid::new_v4().to_string(),
            task_id,
            r#type: "created".into(),
            actor: None,
            actor_name: "You".into(),
            summary: format!("Created task \"{title}\""),
            created_at_ms: now,
          });
        }
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "updateTeamTask" => {
        let team_id = arg0.get("teamId").and_then(Value::as_str).ok_or("Missing teamId")?.to_string();
        let task_id = arg0.get("taskId").and_then(Value::as_str).ok_or("Missing taskId")?.to_string();
        let now = now_ms();
        {
          let mut st = self.inner.lock().await;
          let team = st.store.group_chats.iter_mut().find(|g| g.id == team_id && g.workflow_mode == "room").ok_or("Team not found")?;
          let members = team.members.clone();
          let task = team.tasks.iter_mut().find(|t| t.id == task_id).ok_or("Task not found")?;
          if let Some(title) = arg0.get("title").and_then(Value::as_str) {
            let title = title.trim();
            if title.is_empty() {
              return Err("Task title is required".into());
            }
            task.title = title.to_string();
          }
          if let Some(description) = arg0.get("description").and_then(Value::as_str) {
            task.description = description.trim().to_string();
          }
          if arg0.get("owner").is_some() {
            let owner: Option<MemberKey> = serde_json::from_value(arg0.get("owner").cloned().unwrap_or(Value::Null)).ok().flatten();
            if let Some(owner) = &owner {
              if !members.contains(owner) {
                return Err("Task owner is not in this team".into());
              }
            }
            task.owner = owner;
          }
          if let Some(status) = Self::clean_task_status(arg0.get("status").and_then(Value::as_str)) {
            task.completed_at_ms = (status == "done").then_some(now);
            task.status = status;
          }
          if let Some(priority) = Self::clean_task_priority(arg0.get("priority").and_then(Value::as_str)) {
            task.priority = priority;
          }
          if arg0.get("projectTag").is_some() {
            task.project_tag = arg0.get("projectTag").and_then(Value::as_str).map(str::trim).filter(|tag| !tag.is_empty()).map(String::from);
          }
          task.updated_at_ms = now;
          let title = task.title.clone();
          team.task_activity.push(TeamTaskActivity {
            id: uuid::Uuid::new_v4().to_string(),
            task_id: task_id.clone(),
            r#type: "updated".into(),
            actor: None,
            actor_name: "You".into(),
            summary: format!("Updated task \"{title}\""),
            created_at_ms: now,
          });
        }
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "deleteTeamTask" => {
        let team_id = arg0.as_str().ok_or("Missing team id")?.to_string();
        let task_id = arg1.as_str().ok_or("Missing task id")?.to_string();
        {
          let mut st = self.inner.lock().await;
          let team = st.store.group_chats.iter_mut().find(|g| g.id == team_id && g.workflow_mode == "room").ok_or("Team not found")?;
          team.tasks.retain(|task| task.id != task_id);
          team.task_activity.retain(|activity| activity.task_id != task_id);
        }
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "answerTeamTask" => {
        let team_id = arg0.get("teamId").and_then(Value::as_str).ok_or("Missing teamId")?.to_string();
        let task_id = arg0.get("taskId").and_then(Value::as_str).ok_or("Missing taskId")?.to_string();
        let answer = arg0.get("answer").and_then(Value::as_str).unwrap_or("").trim().to_string();
        if answer.is_empty() {
          return Err("Write an answer first".into());
        }
        let (owner_name, title) = {
          let mut st = self.inner.lock().await;
          let team_clone = st.store.group_chats.iter().find(|g| g.id == team_id && g.workflow_mode == "room").cloned().ok_or("Team not found")?;
          let eligible = Self::team_eligible_locked(&st, &team_clone);
          let team = st.store.group_chats.iter_mut().find(|g| g.id == team_id).unwrap();
          let task = team.tasks.iter_mut().find(|t| t.id == task_id).ok_or("Task not found")?;
          task.status = "in_progress".into();
          task.updated_at_ms = now_ms();
          let title = task.title.clone();
          let owner = task.owner.clone().or_else(|| team.orchestrator.clone());
          let owner_name = owner.as_ref()
            .and_then(|key| eligible.iter().find(|m| &m.key == key))
            .map(|m| member_display_name(&team_clone, m))
            .unwrap_or_else(|| "team".into());
          team.task_activity.push(TeamTaskActivity {
            id: uuid::Uuid::new_v4().to_string(),
            task_id: task_id.clone(),
            r#type: "answered".into(),
            actor: None,
            actor_name: "You".into(),
            summary: answer.clone(),
            created_at_ms: now_ms(),
          });
          (owner_name, title)
        };
        let payload = json!({
          "teamId": team_id,
          "content": format!("@{owner_name} Decision for task \"{title}\": {answer}"),
          "mentions": [],
          "attachments": [],
        });
        let snap = self.send_team_message(app, payload).await?;
        Ok(serde_json::to_value(snap).unwrap())
      }

      // ---- External Agents ----
      "upsertExternalAgent" => {
        let id = arg0.get("id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(String::from);
        let kind = arg0.get("kind").and_then(|v| v.as_str()).unwrap_or("openai_api").to_string();
        let name = arg0.get("name").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        if name.is_empty() { return Err("名称不能为空".into()); }
        let rec = ExternalAgentRecord {
          id: id.clone().unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
          kind,
          name,
          created_at_ms: now_ms(),
          base_url: arg0.get("baseUrl").and_then(|v| v.as_str()).map(String::from),
          api_key: arg0.get("apiKey").and_then(|v| v.as_str()).map(String::from),
          model: arg0.get("model").and_then(|v| v.as_str()).map(String::from),
          command: arg0.get("command").and_then(|v| v.as_str()).map(String::from),
          args: arg0.get("args").and_then(|v| serde_json::from_value(v.clone()).ok()).unwrap_or_default(),
          workdir: arg0.get("workdir").and_then(|v| v.as_str()).map(String::from),
        };
        {
          let mut st = self.inner.lock().await;
          if let Some(idx) = st.store.external_agents.iter().position(|e| e.id == rec.id) {
            st.store.external_agents[idx] = rec;
          } else {
            st.store.external_agents.insert(0, rec);
          }
        }
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "deleteExternalAgent" => {
        let id = arg0.as_str().ok_or("缺少外部成员 ID")?;
        {
          let mut st = self.inner.lock().await;
          st.store.external_agents.retain(|e| e.id != id);
          for g in &mut st.store.group_chats {
            g.members.retain(|m| m.id != id);
          }
        }
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      // ---- Skills & Plugins ----
      "upsertSkill" => {
        let id = arg0.get("id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(String::from);
        let name = arg0.get("name").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        if name.is_empty() { return Err("Skill 名称不能为空".into()); }
        let raw_slug = arg0.get("slug").and_then(|v| v.as_str()).unwrap_or("").trim();
        let slug = if raw_slug.is_empty() { slugify_skill_name(&name) } else { slugify_skill_name(raw_slug) };
        let rec = SkillRecord {
          id: id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
          name,
          slug,
          description: arg0.get("description").and_then(|v| v.as_str()).unwrap_or("").to_string(),
          category: arg0.get("category").and_then(|v| v.as_str()).unwrap_or("自定义").to_string(),
          content: arg0.get("content").and_then(|v| v.as_str()).unwrap_or("").to_string(),
          enabled: arg0.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true),
          scope: arg0.get("scope").and_then(|v| v.as_str()).unwrap_or("global").to_string(),
          source_path: None,
          plugin_id: None,
          updated_at_ms: now_ms(),
        };
        {
          let mut st = self.inner.lock().await;
          if let Some(idx) = st.store.skills.iter().position(|s| s.id == rec.id) {
            st.store.skills[idx] = rec;
          } else {
            st.store.skills.insert(0, rec);
          }
        }
        self.sync_plugins_to_all(app).await;
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "toggleSkill" => {
        let id = arg0.as_str().ok_or("缺少 Skill ID")?;
        let en = arg1.as_bool().unwrap_or(true);
        {
          let mut st = self.inner.lock().await;
          if let Some(s) = st.store.skills.iter_mut().find(|x| x.id == id) {
            s.enabled = en;
          }
        }
        self.sync_plugins_to_all(app).await;
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "deleteSkill" => {
        let id = arg0.as_str().ok_or("缺少 Skill ID")?;
        {
          let mut st = self.inner.lock().await;
          st.store.skills.retain(|s| s.id != id);
        }
        self.sync_plugins_to_all(app).await;
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "importSkillMarkdownFiles" => {
        let mut imported = 0usize;
        if let Some(files) = rfd::FileDialog::new()
          .add_filter("Markdown", &["md", "markdown"])
          .pick_files()
        {
          let mut st = self.inner.lock().await;
          for f in files {
            if let Ok(raw) = fs::read_to_string(&f) {
              let fb = f.file_stem().and_then(|s| s.to_str()).unwrap_or("skill");
              let rec = parse_skill_markdown(&raw, fb, Some(f.to_string_lossy().to_string()));
              if let Some(idx) = st.store.skills.iter().position(|s| s.slug == rec.slug) {
                st.store.skills[idx] = rec;
              } else {
                st.store.skills.insert(0, rec);
              }
              imported += 1;
            }
          }
          st.notice = Some(format!("已导入 {imported} 个 SKILL.md"));
        }
        self.sync_plugins_to_all(app).await;
        let snap = self.persist_and_emit(app).await;
        Ok(json!({ "snapshot": snap, "imported": imported }))
      }

      "scanLocalSkillsFolder" => {
        let target_dir = arg0
          .as_str()
          .filter(|s| !s.is_empty())
          .map(PathBuf::from)
          .or_else(|| rfd::FileDialog::new().pick_folder());
        let Some(dir) = target_dir else {
          let snap = self.emit_snapshot(app).await;
          return Ok(json!({ "snapshot": snap, "imported": 0, "dirPath": Value::Null }));
        };
        let found = scan_local_skills_directory(&dir);
        let count = found.len();
        {
          let mut st = self.inner.lock().await;
          for rec in found {
            if let Some(idx) = st.store.skills.iter().position(|s| s.slug == rec.slug) {
              st.store.skills[idx] = rec;
            } else {
              st.store.skills.insert(0, rec);
            }
          }
          st.store.settings.skills_watch_dir = dir.to_string_lossy().to_string();
          st.notice = Some(format!("已从目录扫描导入 {count} 个 Skill"));
        }
        self.sync_plugins_to_all(app).await;
        let snap = self.persist_and_emit(app).await;
        Ok(json!({ "snapshot": snap, "imported": count, "dirPath": dir.to_string_lossy() }))
      }

      "exportSkillMarkdown" => {
        let id = arg0.as_str().ok_or("缺少 Skill ID")?;
        let sk = self
          .inner
          .lock()
          .await
          .store
          .skills
          .iter()
          .find(|s| s.id == id)
          .cloned()
          .ok_or("技能不存在")?;
        if let Some(path) = rfd::FileDialog::new()
          .set_file_name(&format!("{}-SKILL.md", sk.slug))
          .save_file()
        {
          fs::write(&path, serialize_skill_markdown(&sk)).map_err(|e| e.to_string())?;
          return Ok(json!({ "savedPath": path.to_string_lossy() }));
        }
        Ok(json!({ "savedPath": Value::Null }))
      }

      "attachSkillToGroup" => {
        let sid = arg0.as_str().ok_or("缺少 skillId")?;
        let gid = arg1.as_str().ok_or("缺少 groupId")?;
        {
          let mut st = self.inner.lock().await;
          let sk = st.store.skills.iter().find(|s| s.id == sid).cloned().ok_or("技能不存在")?;
          let g = st.store.group_chats.iter_mut().find(|x| x.id == gid).ok_or("群聊不存在")?;
          if let Some(existing) = g.shared_skills.iter_mut().find(|x| x.name == sk.name) {
            existing.content = sk.content;
            existing.enabled = true;
          } else {
            g.shared_skills.push(GroupSharedSkill {
              id: uuid::Uuid::new_v4().to_string(),
              name: sk.name.clone(),
              description: sk.description,
              content: sk.content,
              enabled: true,
              global_skill_id: Some(sk.id),
            });
          }
          st.notice = Some(format!("已将「{}」挂载到群聊", sk.name));
        }
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "togglePlugin" => {
        let pid = arg0.as_str().ok_or("缺少 pluginId")?;
        let en = arg1.as_bool().unwrap_or(true);
        {
          let mut st = self.inner.lock().await;
          {
            let pl = st.store.plugins.iter_mut().find(|p| p.id == pid).ok_or("插件不存在")?;
            // Auto-approve is per-account opt-in; this toggle enables nothing.
            pl.enabled = if pid == "builtin-auto-approve" { false } else { en };
          }
          if pid == "builtin-auto-approve" {
            st.store.settings.auto_approve = false;
          }
          for sk in &mut st.store.skills {
            if sk.plugin_id.as_deref() == Some(pid) {
              sk.enabled = en;
            }
          }
        }
        self.sync_plugins_to_all(app).await;
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "updatePluginConfig" => {
        let pid = arg0.as_str().ok_or("缺少 pluginId")?;
        {
          let mut st = self.inner.lock().await;
          let pl = st.store.plugins.iter_mut().find(|p| p.id == pid).ok_or("插件不存在")?;
          if let Some(obj) = arg1.as_object() {
            for (k, v) in obj {
              pl.config.insert(k.clone(), v.clone());
            }
          }
          if let Some(css) = arg2.as_str() {
            pl.custom_css = Some(css.to_string());
          }
          if pid == "builtin-quota-keepalive" {
            if let Some(iv) = pl.config.get("intervalMins").and_then(|v| v.as_i64()) {
              st.store.settings.silent_sync_interval_mins = iv.clamp(0, 120) as i32;
            }
          }
        }
        self.sync_plugins_to_all(app).await;
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "installCustomPlugin" => {
        let raw = arg0.as_str().unwrap_or("");
        let pl = validate_custom_plugin_manifest(raw)?;
        {
          let mut st = self.inner.lock().await;
          if let Some(idx) = st.store.plugins.iter().position(|p| p.id == pl.id) {
            st.store.plugins[idx] = pl.clone();
          } else {
            st.store.plugins.push(pl.clone());
          }
          if let Some(bundled) = &pl.bundled_skills {
            st.store.skills.retain(|s| s.plugin_id.as_deref() != Some(pl.id.as_str()));
            for bs in bundled {
              st.store.skills.insert(
                0,
                SkillRecord {
                  id: uuid::Uuid::new_v4().to_string(),
                  name: bs.name.clone(),
                  slug: bs.slug.clone().unwrap_or_else(|| slugify_skill_name(&bs.name)),
                  description: bs.description.clone(),
                  category: bs.category.clone().unwrap_or_else(|| pl.name.clone()),
                  content: bs.content.clone(),
                  enabled: pl.enabled,
                  scope: "global".into(),
                  source_path: None,
                  plugin_id: Some(pl.id.clone()),
                  updated_at_ms: now_ms(),
                },
              );
            }
          }
          st.notice = Some(format!("已安装插件「{}」", pl.name));
        }
        self.sync_plugins_to_all(app).await;
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "importPluginJsonFile" => {
        if let Some(path) = rfd::FileDialog::new().add_filter("JSON", &["json"]).pick_file() {
          let raw = fs::read_to_string(&path).map_err(|e| e.to_string())?;
          let pl = validate_custom_plugin_manifest(&raw)?;
          let snap = Box::pin(self.dispatch(app, "installCustomPlugin", vec![Value::String(raw)])).await?;
          return Ok(json!({ "snapshot": snap, "pluginName": pl.name }));
        }
        let snap = self.emit_snapshot(app).await;
        Ok(json!({ "snapshot": snap, "pluginName": Value::Null }))
      }

      "exportPluginJson" => {
        let pid = arg0.as_str().ok_or("缺少 pluginId")?;
        let pl = self.inner.lock().await.store.plugins.iter().find(|p| p.id == pid).cloned().ok_or("插件不存在")?;
        if let Some(path) = rfd::FileDialog::new().set_file_name(&format!("{}.muse-plugin.json", pl.id)).save_file() {
          fs::write(&path, serde_json::to_string_pretty(&pl).unwrap()).map_err(|e| e.to_string())?;
          return Ok(json!({ "savedPath": path.to_string_lossy() }));
        }
        Ok(json!({ "savedPath": Value::Null }))
      }

      "deletePlugin" => {
        let pid = arg0.as_str().ok_or("缺少 pluginId")?;
        {
          let mut st = self.inner.lock().await;
          let idx = st.store.plugins.iter().position(|p| p.id == pid).ok_or("插件不存在")?;
          if st.store.plugins[idx].builtin {
            return Err("内置插件不支持删除".into());
          }
          st.store.plugins.remove(idx);
          st.store.skills.retain(|s| s.plugin_id.as_deref() != Some(pid));
        }
        self.sync_plugins_to_all(app).await;
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "runPluginWebhook" => {
        let pid = arg0.as_str().ok_or("缺少 pluginId")?;
        let wid = arg1.as_str().ok_or("缺少 webhookId")?;
        let input = arg2.as_str().unwrap_or("");
        let (action, acc_name) = {
          let st = self.inner.lock().await;
          let pl = st.store.plugins.iter().find(|p| p.id == pid && p.enabled).ok_or("插件未启用")?;
          let act = pl
            .webhooks
            .as_ref()
            .and_then(|w| w.iter().find(|x| x.id == wid))
            .cloned()
            .ok_or("Webhook 不存在")?;
          let acc = st
            .store
            .accounts
            .iter()
            .find(|a| Some(a.id.as_str()) == st.active_account_id.as_deref())
            .map(|a| a.alias.clone())
            .unwrap_or_default();
          (act, acc)
        };
        let out = execute_plugin_webhook(&action, input, &acc_name, "https://muse.ai/").await?;
        if action.insert_mode.as_deref() == Some("copy") {
          if let Ok(mut cb) = arboard::Clipboard::new() {
            let _ = cb.set_text(out.clone());
          }
        }
        Ok(json!({ "output": out }))
      }

      // ---- Settings & Adapters ----
      "saveSiteAdapterOverrides" => {
        let raw = arg0.as_str().unwrap_or("").trim();
        let arr: Vec<SiteAdapterConfig> = if raw.is_empty() {
          vec![]
        } else {
          serde_json::from_str(raw).map_err(|_| "站点适配 JSON 格式无效".to_string())?
        };
        {
          let mut st = self.inner.lock().await;
          st.store.site_adapter_overrides = arr;
          st.notice = Some("已更新站点适配规则".into());
        }
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "resetSiteAdapterOverrides" => {
        {
          let mut st = self.inner.lock().await;
          st.store.site_adapter_overrides.clear();
          st.notice = Some("已恢复默认 Muse 站点适配规则".into());
        }
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "updateSettings" => {
        {
          let mut st = self.inner.lock().await;
          if let Some(t) = arg0.get("theme").and_then(|v| v.as_str()) {
            st.store.settings.theme = t.into();
          }
          if let Some(m) = arg0.get("minimizeToTray").and_then(|v| v.as_bool()) {
            st.store.settings.minimize_to_tray = m;
          }
          // Legacy global autoApprove is retired (per-account opt-in only).
          if arg0.get("autoApprove").is_some() {
            st.store.settings.auto_approve = false;
          }
          if let Some(lim) = arg0.get("sameProxyWarmLimit").and_then(|v| v.as_i64()) {
            let c = lim.clamp(1, MAX_WARM_VIEWS as i64) as i32;
            st.store.settings.same_proxy_warm_limit = c;
            st.store.settings.isolate_same_proxy_keep_alive = c <= 1;
          } else if let Some(iso) = arg0.get("isolateSameProxyKeepAlive").and_then(|v| v.as_bool()) {
            st.store.settings.isolate_same_proxy_keep_alive = iso;
            st.store.settings.same_proxy_warm_limit = if iso { 1 } else { st.store.settings.same_proxy_warm_limit.max(2) };
          }
          if let Some(pbg) = arg0.get("pauseBackgroundConnections").and_then(|v| v.as_bool()) {
            st.store.settings.pause_background_connections = pbg;
          }
          if let Some(dn) = arg0.get("desktopNotifications").and_then(|v| v.as_bool()) {
            st.store.settings.desktop_notifications = dn;
          }
          if let Some(iv) = arg0.get("silentSyncIntervalMins").and_then(|v| v.as_i64()) {
            st.store.settings.silent_sync_interval_mins = iv.clamp(0, 120) as i32;
          }
          if let Some(acu) = arg0.get("autoCheckUpdates").and_then(|v| v.as_bool()) {
            st.store.settings.auto_check_updates = acu;
          }
        }
        self.sync_plugins_to_all(app).await;
        Ok(serde_json::to_value(self.persist_and_emit(app).await).unwrap())
      }

      "checkForUpdates" => {
        let silent = arg0.as_bool().unwrap_or(false);
        Ok(serde_json::to_value(self.perform_update_check(app, silent).await).unwrap())
      }

      "installUpdate" => {
        // Batch 1 fail-closed: only a digest-verified asset may install.
        let (verified, data_dir, current_version) = {
          let mut st = self.inner.lock().await;
          let verified = st
            .verified_update
            .clone()
            .filter(|_| st.update_state.asset_available)
            .ok_or("Paket pembaruan belum terverifikasi. Periksa pembaruan lagi atau unduh manual dari GitHub.")?;
          st.update_state.status = "downloading".into();
          st.update_state.message_code = Some("update.downloading".into());
          st.update_state.progress = 0.05;
          st.update_state.message = Some("Mengunduh paket pembaruan…".into());
          (
            verified,
            st.user_data_dir.clone(),
            st.update_state.current_version.clone(),
          )
        };
        self.emit_snapshot(app).await;
        let mgr_prog = Arc::clone(self);
        let app_prog = app.clone();
        let res = download_and_install_verified(
          &data_dir,
          &verified,
          &current_version,
          move |prog, code, msg| {
            let m = Arc::clone(&mgr_prog);
            let a = app_prog.clone();
            tauri::async_runtime::spawn(async move {
              {
                let mut st = m.inner.lock().await;
                st.update_state.status = match code.as_str() {
                  "update.downloading" => "downloading".into(),
                  "update.verifying" => "verifying".into(),
                  "update.pkexecPrompt" => "pkexec_prompt".into(),
                  "update.installing" => "installing".into(),
                  "update.relaunching" => "relaunching".into(),
                  _ => st.update_state.status.clone(),
                };
                st.update_state.message_code = Some(code);
                st.update_state.progress = prog;
                st.update_state.message = Some(msg);
              }
              m.emit_snapshot(&a).await;
            });
          },
        )
        .await;
        match res {
          Ok(_) => {
            let snap = self.emit_snapshot(app).await;
            let app_exit = app.clone();
            tauri::async_runtime::spawn(async move {
              tokio::time::sleep(Duration::from_millis(800)).await;
              app_exit.exit(0);
            });
            Ok(serde_json::to_value(snap).unwrap())
          }
          Err(e) => {
            {
              let mut st = self.inner.lock().await;
              st.update_state.status = "error".into();
              st.update_state.message_code = Some(
                if e.contains("digestMismatch") {
                  "update.digestMismatch".into()
                } else {
                  "update.installFailed".into()
                },
              );
              st.update_state.message = Some(e.clone());
            }
            self.emit_snapshot(app).await;
            Err(e)
          }
        }
      }

      "openBlockedNavigation" => {
        // Batch 1: renderer sends only { id }; full URL never left the
        // backend. Stale id / dangerous scheme / host mismatch refused.
        let req_id = arg0
          .get("id")
          .and_then(|v| v.as_str())
          .unwrap_or("")
          .to_string();
        let url = {
          let st = self.inner.lock().await;
          let blocked = st
            .last_blocked
            .as_ref()
            .ok_or("Tidak ada navigasi terblokir.")?;
          crate::batch1::validate_open_blocked(blocked, &req_id)?
        };
        open::that(&url).map_err(|e| format!("Gagal membuka browser eksternal: {e}"))?;
        {
          let mut st = self.inner.lock().await;
          st.last_blocked = None;
        }
        Ok(serde_json::to_value(self.emit_snapshot(app).await).unwrap())
      }

      // ---- Backup & WebDAV ----
      "exportEncryptedBackup" => {
        let pass = arg0.as_str().unwrap_or("");
        let payload = self.build_backup_payload().await;
        let env = encrypt_backup_payload(&payload, pass)?;
        if let Some(path) = rfd::FileDialog::new()
          .set_file_name("muse-switcher-backup.musebackup")
          .save_file()
        {
          fs::write(&path, serde_json::to_string_pretty(&env).unwrap()).map_err(|e| e.to_string())?;
          {
            let mut st = self.inner.lock().await;
            st.notice = Some(format!("已加密导出 {} 个账号", env.summary.account_count));
          }
          self.emit_snapshot(app).await;
          return Ok(json!({
            "savedPath": path.to_string_lossy(),
            "accountCount": env.summary.account_count,
            "cookieAccountCount": env.summary.cookie_account_count
          }));
        }
        Ok(json!({ "savedPath": Value::Null, "accountCount": env.summary.account_count, "cookieAccountCount": env.summary.cookie_account_count }))
      }

      "importEncryptedBackup" => {
        let pass = arg0.as_str().unwrap_or("");
        if let Some(path) = rfd::FileDialog::new().pick_file() {
          let raw = fs::read(&path).map_err(|e| e.to_string())?;
          let payload = decrypt_backup_envelope(&raw, pass)?;
          let summary = self.merge_backup_payload(app, payload).await;
          let snap = self.persist_and_emit(app).await;
          return Ok(json!({ "snapshot": snap, "summary": summary }));
        }
        let snap = self.emit_snapshot(app).await;
        Ok(json!({ "snapshot": snap, "summary": Value::Null }))
      }

      "exportAllCookies" => {
        let accounts: Vec<(String, String, Option<String>)> = {
          let st = self.inner.lock().await;
          st.store
            .accounts
            .iter()
            .map(|a| (a.id.clone(), a.alias.clone(), a.email.clone()))
            .collect()
        };
        let mut entries: Vec<PlainCookieBackupAccount> = Vec::new();
        let mut total_cookies = 0usize;
        for (id, alias, email) in &accounts {
          // Native cookie store, httpOnly included, like macOS. A
          // failure aborts the export instead of writing a file that
          // silently misses an account's cookies.
          let cookies = self.read_account_cookies(app, id).await.map_err(|_| {
            format!("Could not read cookies for account \"{alias}\"; export cancelled")
          })?;
          total_cookies += cookies.len();
          entries.push(PlainCookieBackupAccount {
            name: alias.clone(),
            email: email.clone(),
            cookies,
          });
        }
        let now = now_ms();
        let backup = PlainCookieBackup {
          app: "Muse Switcher".into(),
          version: 1,
          exported_at: iso8601_utc(now),
          accounts: entries,
        };
        let file_name = format!("muse-switcher-cookies-{}.json", utc_date_stamp(now));
        if let Some(path) = rfd::FileDialog::new()
          .set_file_name(&file_name)
          .add_filter("JSON", &["json"])
          .save_file()
        {
          let body = serde_json::to_string_pretty(&backup)
            .map_err(|_| "Could not build the cookies backup".to_string())?;
          write_private_file(&path, body.as_bytes())
            .map_err(|e| format!("Could not save the cookies backup: {e}"))?;
          {
            let mut st = self.inner.lock().await;
            st.notice = Some(format!(
              "Exported {total_cookies} cookies from {} accounts",
              backup.accounts.len()
            ));
          }
          self.emit_snapshot(app).await;
          return Ok(json!({
            "savedPath": path.to_string_lossy(),
            "accountCount": backup.accounts.len(),
            "cookieCount": total_cookies
          }));
        }
        Ok(json!({
          "savedPath": Value::Null,
          "accountCount": backup.accounts.len(),
          "cookieCount": total_cookies
        }))
      }

      "importPlainBackup" => {
        if let Some(path) = rfd::FileDialog::new().add_filter("JSON", &["json"]).pick_file() {
          let meta = fs::metadata(&path).map_err(|e| e.to_string())?;
          if meta.len() > PLAIN_BACKUP_MAX_BYTES as u64 {
            return Err("Backup file is too large".into());
          }
          let raw = fs::read(&path).map_err(|e| e.to_string())?;
          let backup = parse_plain_cookie_backup(&raw)?;
          let mut added: Vec<(String, Vec<CookieSpec>)> = Vec::new();
          let mut skipped = 0usize;
          {
            let mut st = self.inner.lock().await;
            let mut known_aliases: HashSet<String> = st
              .store
              .accounts
              .iter()
              .map(|a| a.alias.trim().to_lowercase())
              .collect();
            let mut known_emails: HashSet<String> = st
              .store
              .accounts
              .iter()
              .filter_map(|a| a.email.as_ref().map(|e| e.trim().to_lowercase()))
              .collect();
            for item in backup.accounts {
              let alias_key = item.name.trim().to_lowercase();
              let email = item
                .email
                .clone()
                .or_else(|| extract_email_hint_from_cookies(&item.cookies));
              let email_key = email.as_ref().map(|e| e.trim().to_lowercase());
              let duplicate = known_aliases.contains(&alias_key)
                || email_key.as_ref().is_some_and(|e| known_emails.contains(e));
              if duplicate {
                skipped += 1;
                continue;
              }
              known_aliases.insert(alias_key);
              if let Some(e) = &email_key {
                known_emails.insert(e.clone());
              }
              let (exp, sess) = summarize_cookie_expiry(&item.cookies);
              let id = uuid::Uuid::new_v4().to_string();
              st.store.accounts.push(MuseAccountRecord {
                id: id.clone(),
                alias: item.name,
                email,
                display_name: None,
                note: String::new(),
                created_at_ms: now_ms(),
                auto_alias: false,
                proxy_url: None,
                timezone: None,
                avatar_url: None,
                quota_text: None,
                quota_percent: None,
                quota_detail: None,
                auth_state: if item.cookies.is_empty() {
                  "unknown".into()
                } else {
                  "authenticated".into()
                },
                cookie_expires_at_ms: exp,
                cookie_session_only: sess,
                last_synced_at_ms: None,
                pinned: false,
                tags: vec![],
                email_locked: false,
                auto_approve: false,
                auto_approve_mode: "off".into(),
              });
              added.push((id, item.cookies));
            }
            if st.active_account_id.is_none() {
              st.active_account_id = st.store.accounts.first().map(|a| a.id.clone());
              st.store.last_active_account_id = st.active_account_id.clone();
            }
          }
          let added_count = added.len();
          let mut cookie_count = 0usize;
          for (id, cookies) in &added {
            if !cookies.is_empty() {
              cookie_count += self.write_account_cookies(app, id, cookies).await;
            }
          }
          {
            let mut st = self.inner.lock().await;
            st.notice = Some(if skipped > 0 {
              format!(
                "Imported {added_count} account(s) with {cookie_count} cookies, skipped {skipped} duplicate(s)"
              )
            } else {
              format!("Imported {added_count} account(s) with {cookie_count} cookies")
            });
          }
          let snap = self.persist_and_emit(app).await;
          return Ok(json!({
            "snapshot": snap,
            "summary": {
              "addedAccounts": added_count,
              "cookieCount": cookie_count,
              "skippedDuplicates": skipped
            }
          }));
        }
        let snap = self.emit_snapshot(app).await;
        Ok(json!({ "snapshot": snap, "summary": Value::Null }))
      }

      "importLegacyChromeExport" => {
        if let Some(path) = rfd::FileDialog::new().add_filter("JSON", &["json"]).pick_file() {
          let meta = fs::metadata(&path).map_err(|e| e.to_string())?;
          if meta.len() > PLAIN_BACKUP_MAX_BYTES as u64 {
            return Err("Legacy backup file is too large".into());
          }
          let raw = fs::read(&path).map_err(|e| e.to_string())?;
          let accounts = parse_legacy_chrome_export(&raw)?;
          // Same duplicate guard as the plain backup import, so
          // re-importing the same file does not clone accounts.
          let mut added: Vec<(String, Vec<CookieSpec>)> = Vec::new();
          let mut skipped = 0usize;
          let lang;
          {
            let mut st = self.inner.lock().await;
            lang = st.store.settings.ui_language.clone();
            let mut known_aliases: HashSet<String> = st
              .store
              .accounts
              .iter()
              .map(|a| a.alias.trim().to_lowercase())
              .collect();
            let mut known_emails: HashSet<String> = st
              .store
              .accounts
              .iter()
              .filter_map(|a| a.email.as_ref().map(|e| e.trim().to_lowercase()))
              .collect();
            for item in accounts {
              let email = extract_email_hint_from_cookies(&item.cookies);
              let alias_key = item.alias.trim().to_lowercase();
              let email_key = email.as_ref().map(|e| e.trim().to_lowercase());
              let duplicate = known_aliases.contains(&alias_key)
                || email_key.as_ref().is_some_and(|e| known_emails.contains(e));
              if duplicate {
                skipped += 1;
                continue;
              }
              known_aliases.insert(alias_key);
              if let Some(e) = &email_key {
                known_emails.insert(e.clone());
              }
              let (exp, sess) = summarize_cookie_expiry(&item.cookies);
              let id = uuid::Uuid::new_v4().to_string();
              st.store.accounts.push(MuseAccountRecord {
                id: id.clone(),
                alias: item.alias,
                email,
                display_name: None,
                note: item.note,
                created_at_ms: item.saved_at,
                auto_alias: false,
                proxy_url: None,
                timezone: None,
                avatar_url: None,
                quota_text: None,
                quota_percent: None,
                quota_detail: None,
                auth_state: if item.cookies.is_empty() {
                  "unknown".into()
                } else {
                  "authenticated".into()
                },
                cookie_expires_at_ms: exp,
                cookie_session_only: sess,
                last_synced_at_ms: None,
                pinned: false,
                tags: vec![],
                email_locked: false,
                auto_approve: false,
                auto_approve_mode: "off".into(),
              });
              added.push((id, item.cookies));
            }
            if st.active_account_id.is_none() {
              st.active_account_id = st.store.accounts.first().map(|a| a.id.clone());
              st.store.last_active_account_id = st.active_account_id.clone();
            }
          }
          // Cookies land in each account's native store (httpOnly
          // included), never in the store file or a log line.
          let added_count = added.len();
          let mut cookie_count = 0usize;
          let mut unwritten: Vec<String> = Vec::new();
          for (id, cookies) in &added {
            if cookies.is_empty() {
              continue;
            }
            let written = self.write_account_cookies(app, id, cookies).await;
            cookie_count += written;
            if written == 0 {
              unwritten.push(id.clone());
            }
          }
          {
            let mut st = self.inner.lock().await;
            // Do not claim a signed-in account whose cookies never landed.
            for acc in st.store.accounts.iter_mut() {
              if unwritten.contains(&acc.id) {
                acc.auth_state = "unknown".into();
              }
            }
            st.notice = Some(legacy_import_notice(&lang, added_count, cookie_count, skipped));
          }
          let snap = self.persist_and_emit(app).await;
          return Ok(json!({ "snapshot": snap, "imported": added_count }));
        }
        let snap = self.emit_snapshot(app).await;
        Ok(json!({ "snapshot": snap, "imported": 0 }))
      }

      "testWebDav" => {
        let cfg: WebDavConfig = serde_json::from_value(arg0).map_err(|_| "WebDAV 配置无效")?;
        {
          let mut st = self.inner.lock().await;
          st.store.settings.webdav = cfg.clone();
          if st.store_health.can_persist { let _ = save_store_atomic_result(&st.store, &st.store_path); }
        }
        Ok(serde_json::to_value(test_webdav_connection(&cfg).await?).unwrap())
      }

      "pushWebDav" => {
        let cfg: WebDavConfig = serde_json::from_value(arg0).map_err(|_| "WebDAV 配置无效")?;
        let pass = arg1.as_str().unwrap_or("");
        {
          let mut st = self.inner.lock().await;
          st.store.settings.webdav = cfg.clone();
          if st.store_health.can_persist { let _ = save_store_atomic_result(&st.store, &st.store_path); }
        }
        let payload = self.build_backup_payload().await;
        let res = push_encrypted_webdav(&cfg, &payload, pass).await?;
        {
          let mut st = self.inner.lock().await;
          st.notice = Some(format!("已加密上传 {} 个账号至 WebDAV", res.account_count));
        }
        self.emit_snapshot(app).await;
        Ok(serde_json::to_value(res).unwrap())
      }

      "pullWebDav" => {
        let cfg: WebDavConfig = serde_json::from_value(arg0).map_err(|_| "WebDAV 配置无效")?;
        let pass = arg1.as_str().unwrap_or("");
        {
          let mut st = self.inner.lock().await;
          st.store.settings.webdav = cfg.clone();
          if st.store_health.can_persist { let _ = save_store_atomic_result(&st.store, &st.store_path); }
        }
        let payload = pull_encrypted_webdav(&cfg, pass).await?;
        let summary = self.merge_backup_payload(app, payload).await;
        let snap = self.persist_and_emit(app).await;
        Ok(json!({ "snapshot": snap, "summary": summary }))
      }

      _ => Err(format!("未知方法: {method}")),
    }
  }

  async fn active_muse_webview(&self, app: &AppHandle) -> Option<tauri::Webview> {
    let label = {
      let st = self.inner.lock().await;
      let id = st.active_account_id.as_ref()?;
      st.warm_pool.get(id)?.webview_label.clone()
    };
    app.get_webview(&label)
  }

  async fn read_account_cookies(
    self: &Arc<Self>,
    app: &AppHandle,
    account_id: &str,
  ) -> Result<Vec<CookieSpec>, String> {
    let label = self.ensure_account_view(app, account_id, false).await?;
    let wv = app
      .get_webview(&label)
      .ok_or_else(|| "account view is not available".to_string())?;
    let native = wv
      .cookies()
      .map_err(|_| "cookie store is not available".to_string())?;
    Ok(
      native
        .iter()
        .filter(|c| is_muse_allowed_cookie_domain(c.domain().unwrap_or("")))
        .map(cookie_spec_from_native)
        .collect(),
    )
  }

  async fn write_account_cookies(
    self: &Arc<Self>,
    app: &AppHandle,
    account_id: &str,
    cookies: &[CookieSpec],
  ) -> usize {
    let Ok(label) = self.ensure_account_view(app, account_id, false).await else {
      return 0;
    };
    let Some(wv) = app.get_webview(&label) else {
      return 0;
    };
    let mut queued = 0usize;
    for spec in cookies {
      if wv.set_cookie(native_cookie_from_spec(spec)).is_ok() {
        queued += 1;
      }
    }
    // set_cookie is fire-and-forget on the main thread; read the store
    // back (queued after the writes) so the count is what landed.
    let written = match wv.cookies() {
      Ok(stored) => cookies
        .iter()
        .filter(|spec| {
          stored.iter().any(|c| {
            c.name() == spec.name
              && c.domain().unwrap_or("").trim_start_matches('.')
                == spec.domain.trim_start_matches('.')
          })
        })
        .count(),
      Err(_) => queued,
    };
    if written > 0 {
      // The view started loading before the cookies landed.
      let _ = Self::guarded_eval(&wv, "location.reload();");
    }
    written
  }

  async fn inject_cookies_via_js(&self, app: &AppHandle, account_id: &str, cookies: &[CookieSpec]) {
    let label = {
      let st = self.inner.lock().await;
      match st.warm_pool.get(account_id) {
        Some(e) => e.webview_label.clone(),
        None => return,
      }
    };
    if let Some(wv) = app.get_webview(&label) {
      let mut stmts = String::new();
      for c in cookies {
        if !c.http_only && is_muse_allowed_cookie_domain(&c.domain) {
          let line = format!("{}={}; path={}; secure", c.name, c.value, c.path);
          if let Ok(js_str) = serde_json::to_string(&line) {
            stmts.push_str(&format!("try{{document.cookie={js_str};}}catch(_){{}}"));
          }
        }
      }
      if !stmts.is_empty() {
        let _ = Self::guarded_eval(&wv, &format!("(() => {{{stmts}}})();"));
      }
    }
  }

  fn pick_best_quota_locked(&self, st: &InnerState, excluding: Option<&str>) -> Option<String> {
    let mut cands: Vec<(MuseAccountRecord, AccountQuotaEval)> = st
      .store
      .accounts
      .iter()
      .filter(|a| {
        Some(a.id.as_str()) != excluding
          && a.auth_state != "logged_out"
          && !st.account_errors.contains_key(&a.id)
      })
      .map(|a| (a.clone(), evaluate_account_quota(a)))
      .collect();
    cands.sort_by_key(|(_, e)| (e.tier, e.effective_used_percent));
    cands.first().map(|(a, _)| a.id.clone())
  }

  async fn build_backup_payload(&self) -> BackupPayload {
    let st = self.inner.lock().await;
    // Auto-approve is a local per-device opt-in: never carried by a
    // backup/sync payload.
    let mut accounts = st.store.accounts.clone();
    for acc in &mut accounts {
      acc.set_auto_approve_mode("off");
    }
    // Attachment paths are local to this device; a backup/WebDAV
    // payload must never carry them to another machine (previews
    // travel inline instead).
    let mut group_chats = st.store.group_chats.clone();
    blank_group_chat_attachment_paths(&mut group_chats);
    BackupPayload {
      version: 1,
      exported_at_ms: now_ms(),
      accounts,
      account_cookies: HashMap::new(),
      group_chats,
      external_agents: st.store.external_agents.clone(),
      skills: st.store.skills.clone(),
      plugins: st.store.plugins.clone(),
      site_adapter_overrides: st.store.site_adapter_overrides.clone(),
    }
  }

  async fn merge_backup_payload(&self, app: &AppHandle, mut payload: BackupPayload) -> SyncImportSummary {
    // Imported attachment paths are foreign local paths: blank them
    // unconditionally so they can never aim a later read/delete at
    // a file on this device.
    blank_group_chat_attachment_paths(&mut payload.group_chats);
    let mut s = SyncImportSummary {
      added_accounts: 0,
      updated_accounts: 0,
      imported_cookie_accounts: 0,
      merged_groups: 0,
      merged_external_agents: 0,
      merged_skills: 0,
      merged_plugins: 0,
    };
    {
      let mut st = self.inner.lock().await;
      for acc in payload.accounts {
        if let Some(ex) = st.store.accounts.iter_mut().find(|a| a.id == acc.id) {
          if ex.email.is_none() { ex.email = acc.email; }
          if ex.proxy_url.is_none() { ex.proxy_url = acc.proxy_url; }
          if ex.timezone.is_none() { ex.timezone = acc.timezone; }
          s.updated_accounts += 1;
        } else {
          let mut incoming = acc;
          incoming.set_auto_approve_mode("off");
          st.store.accounts.push(incoming);
          s.added_accounts += 1;
        }
      }
      for e in payload.external_agents {
        if !st.store.external_agents.iter().any(|x| x.id == e.id) {
          st.store.external_agents.push(e);
          s.merged_external_agents += 1;
        }
      }
      for g in payload.group_chats {
        if !st.store.group_chats.iter().any(|x| x.id == g.id) {
          st.store.group_chats.push(g);
          s.merged_groups += 1;
        }
      }
      for sk in payload.skills {
        if !st.store.skills.iter().any(|x| x.slug == sk.slug) {
          st.store.skills.push(sk);
          s.merged_skills += 1;
        }
      }
      for pl in payload.plugins {
        if !pl.builtin && !st.store.plugins.iter().any(|x| x.id == pl.id) {
          st.store.plugins.push(pl);
          s.merged_plugins += 1;
        }
      }
      st.store.plugins = ensure_builtin_plugins(st.store.plugins.clone());
      if st.active_account_id.is_none() {
        st.active_account_id = st.store.accounts.first().map(|a| a.id.clone());
      }
    }
    self.sync_plugins_to_all(app).await;
    s
  }

  // ---- Group Chat Engine ----
  fn eligible_members_locked(st: &InnerState, group: &GroupChatRecord) -> Vec<EligibleMember> {
    let mut out = Vec::new();
    for m in &group.members {
      if m.kind == "muse" {
        if let Some(acc) = st.store.accounts.iter().find(|a| a.id == m.id) {
          if acc.auth_state != "logged_out" && !st.account_errors.contains_key(&acc.id) {
            out.push(EligibleMember {
              key: m.clone(),
              alias: acc.alias.clone(),
            });
          }
        }
      } else if let Some(ext) = st.store.external_agents.iter().find(|e| e.id == m.id) {
        out.push(EligibleMember {
          key: m.clone(),
          alias: ext.name.clone(),
        });
      }
    }
    out
  }

  fn pick_auto_channel_locked(
    st: &InnerState,
    group: &GroupChatRecord,
    channel: &str,
    eligible: &[EligibleMember],
    excluded: &[MemberKey],
  ) -> Result<EligibleMember, String> {
    let now = now_ms();
    let mut usable: Vec<(EligibleMember, bool, bool, AccountQuotaEval, i64)> = Vec::new();
    for m in eligible.iter().filter(|m| m.key.kind == channel && !excluded.contains(&m.key)) {
      let ev = if m.key.kind == "muse" {
        let Some(acc) = st.store.accounts.iter().find(|a| a.id == m.key.id) else { continue };
        evaluate_account_quota(acc)
      } else {
        AccountQuotaEval { depleted: false, sticky_ok: true, tier: 3, effective_used_percent: 50 }
      };
      if ev.depleted { continue; }
      let k = m.key.key_id();
      usable.push((
        m.clone(),
        st.cooldown_until_ms.get(&k).copied().unwrap_or(0) > now,
        st.busy_members.contains(&k),
        ev,
        st.last_assigned_ms.get(&k).copied().unwrap_or(0),
      ));
    }
    if usable.is_empty() {
      return Err(format!("渠道「{channel}」下暂无可用成员"));
    }
    let sticky_k = format!("{}:{channel}", group.id);
    if let Some(sk) = st.sticky_channel_account.get(&sticky_k) {
      if let Some(hit) = usable.iter().find(|u| &u.0.key == sk && !u.1 && !u.2 && u.3.sticky_ok) {
        return Ok(hit.0.clone());
      }
    }
    usable.sort_by_key(|u| (u.1, u.2, u.3.tier, u.3.effective_used_percent, u.4));
    Ok(usable[0].0.clone())
  }


  fn member_base_name_locked(st: &InnerState, key: &MemberKey) -> String {
    if key.kind == "muse" {
      st.store
        .accounts
        .iter()
        .find(|account| account.id == key.id)
        .map(|account| account.alias.clone())
        .unwrap_or_else(|| "Muse".into())
    } else {
      st.store
        .external_agents
        .iter()
        .find(|agent| agent.id == key.id)
        .map(|agent| agent.name.clone())
        .unwrap_or_else(|| "Agent".into())
    }
  }

  fn validate_team_members_locked(st: &InnerState, members: &[MemberKey]) -> Result<(), String> {
    for member in members {
      let exists = if member.kind == "muse" {
        st.store.accounts.iter().any(|account| account.id == member.id)
      } else {
        st.store.external_agents.iter().any(|agent| agent.id == member.id)
      };
      if !exists {
        return Err("One selected team member no longer exists".into());
      }
    }
    Ok(())
  }

  fn team_eligible_locked(st: &InnerState, team: &GroupChatRecord) -> Vec<EligibleMember> {
    Self::eligible_members_locked(st, team)
      .into_iter()
      .map(|member| EligibleMember {
        alias: member_display_name(team, &member),
        key: member.key,
      })
      .collect()
  }

  fn clean_task_status(value: Option<&str>) -> Option<String> {
    match value.unwrap_or("") {
      "backlog" | "in_progress" | "waiting_user" | "review" | "done" | "cancelled" => {
        Some(value.unwrap().to_string())
      }
      _ => None,
    }
  }

  fn clean_task_priority(value: Option<&str>) -> Option<String> {
    match value.unwrap_or("") {
      "low" | "normal" | "high" => Some(value.unwrap().to_string()),
      _ => None,
    }
  }

  async fn store_team_attachments(
    &self,
    team_id: &str,
    raw: &[Value],
  ) -> Result<Vec<TeamAttachment>, String> {
    use base64::Engine;
    if raw.len() > 10 {
      return Err("Attach at most 10 files at once".into());
    }
    // Batch 1 revision item 1: validate the team (strict canonical
    // UUID + existing workflow "room") BEFORE writing anything, so a
    // traversal or unknown team id creates no directory or file.
    {
      let st = self.inner.lock().await;
      validate_team_room_for_attachments(&st.store.group_chats, team_id)?;
    }
    // Decode and size-check every attachment before touching disk,
    // so a bad item cannot leave a partial batch behind.
    let mut decoded: Vec<(String, String, Vec<u8>)> = Vec::new();
    let mut total = 0usize;
    for item in raw {
      let name = item.get("name").and_then(Value::as_str).unwrap_or("attachment").trim();
      let safe_name: String = name
        .chars()
        .map(|c| match c {
          '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
          c if c.is_control() => '_',
          _ => c,
        })
        .take(140)
        .collect();
      // Trailing dots/spaces are stripped by some filesystems; drop
      // them here so the stored path is the path actually created.
      let safe_name = safe_name.trim_end_matches(['.', ' ']).to_string();
      let safe_name = if safe_name.is_empty() { "attachment".into() } else { safe_name };
      let mime_type = item
        .get("mimeType")
        .and_then(Value::as_str)
        .unwrap_or("application/octet-stream")
        .to_string();
      let encoded = item.get("dataBase64").and_then(Value::as_str).unwrap_or("");
      let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| format!("Attachment {safe_name} could not be read"))?;
      if bytes.len() > 20 * 1024 * 1024 {
        return Err(format!("{safe_name} is larger than 20 MB"));
      }
      total += bytes.len();
      if total > 50 * 1024 * 1024 {
        return Err("Attachments are larger than 50 MB in total".into());
      }
      decoded.push((safe_name, mime_type, bytes));
    }
    if decoded.is_empty() {
      return Ok(Vec::new());
    }
    // Re-validate under the lock and prepare the canonical private
    // directory (0700 both levels, symlink components refused).
    let (user_data_dir, dir) = {
      let st = self.inner.lock().await;
      let dir =
        prepare_team_attachment_dir(&st.user_data_dir, &st.store.group_chats, team_id)?;
      (st.user_data_dir.clone(), dir)
    };
    let mut out: Vec<TeamAttachment> = Vec::new();
    for (safe_name, mime_type, bytes) in decoded {
      let id = uuid::Uuid::new_v4().to_string();
      let path = dir.join(format!("{id}-{safe_name}"));
      // create_new + 0600: a pre-planted file/symlink is never
      // followed or truncated.
      if let Err(e) = write_new_private_file(&path, &bytes) {
        // Roll back this batch's already-written files through the
        // same validated removal as deleteTeam.
        for written in &out {
          remove_validated_team_attachment(&user_data_dir, team_id, &written.path);
        }
        return Err(format!("Attachment could not be saved: {e}"));
      }
      let preview_data_url = if mime_type.starts_with("image/") && bytes.len() <= 1024 * 1024 {
        Some(format!(
          "data:{mime_type};base64,{}",
          base64::engine::general_purpose::STANDARD.encode(&bytes)
        ))
      } else {
        None
      };
      out.push(TeamAttachment {
        id,
        name: safe_name,
        mime_type,
        size_bytes: bytes.len() as i64,
        path: path.to_string_lossy().to_string(),
        preview_data_url,
      });
    }
    Ok(out)
  }

  async fn send_team_message(
    self: &Arc<Self>,
    app: &AppHandle,
    payload: Value,
  ) -> Result<ManagerSnapshot, String> {
    let team_id = payload
      .get("teamId")
      .and_then(Value::as_str)
      .ok_or("Missing teamId")?
      .to_string();
    let content = payload
      .get("content")
      .and_then(Value::as_str)
      .unwrap_or("")
      .trim()
      .to_string();
    let explicit_mentions: Vec<MemberKey> =
      serde_json::from_value(payload.get("mentions").cloned().unwrap_or(json!([])))
        .unwrap_or_default();
    let reply_to_id = payload
      .get("replyToId")
      .and_then(Value::as_str)
      .filter(|id| !id.is_empty())
      .map(String::from);
    let raw_attachments = payload
      .get("attachments")
      .and_then(Value::as_array)
      .cloned()
      .unwrap_or_default();
    if content.is_empty() && raw_attachments.is_empty() {
      return Err("Write a message or attach a file first".into());
    }
    // Validate team + room + an eligible member before any
    // attachment file is written (store_team_attachments re-checks
    // the team itself before preparing the directory).
    {
      let st = self.inner.lock().await;
      validate_team_room_for_attachments(&st.store.group_chats, &team_id)?;
      let team = st
        .store
        .group_chats
        .iter()
        .find(|g| g.id == team_id && g.workflow_mode == "room")
        .ok_or("Team not found")?;
      if Self::team_eligible_locked(&st, team).is_empty() {
        return Err("No team member is available right now".into());
      }
    }
    let attachments = self.store_team_attachments(&team_id, &raw_attachments).await?;

    let (jobs, trigger_id) = {
      let mut st = self.inner.lock().await;
      let team_idx = st
        .store
        .group_chats
        .iter()
        .position(|g| g.id == team_id && g.workflow_mode == "room")
        .ok_or("Team not found")?;
      let team_clone = st.store.group_chats[team_idx].clone();
      let eligible = Self::team_eligible_locked(&st, &team_clone);
      if eligible.is_empty() {
        return Err("No team member is available right now".into());
      }
      let parsed = parse_at_mentions(&content, &eligible);
      let mut targets: Vec<EligibleMember> = Vec::new();
      if parsed.mention_all {
        targets = eligible.clone();
      } else {
        let wanted = if !explicit_mentions.is_empty() {
          explicit_mentions
        } else {
          parsed.keys
        };
        for key in wanted {
          if let Some(member) = eligible.iter().find(|m| m.key == key) {
            if !targets.iter().any(|target| target.key == key) {
              targets.push(member.clone());
            }
          }
        }
        if targets.is_empty() {
          let orchestrator = team_clone
            .orchestrator
            .as_ref()
            .and_then(|key| eligible.iter().find(|m| &m.key == key))
            .cloned()
            .unwrap_or_else(|| eligible[0].clone());
          targets.push(orchestrator);
        }
      }

      let trigger_id = uuid::Uuid::new_v4().to_string();
      let target_keys: Vec<MemberKey> = targets.iter().map(|m| m.key.clone()).collect();
      st.store.group_chats[team_idx].messages.push(GroupChatMessage {
        id: trigger_id.clone(),
        role: "user".into(),
        sender: None,
        sender_name: "You".into(),
        content: content.clone(),
        created_at_ms: now_ms(),
        status: "done".into(),
        targets: target_keys.clone(),
        error: None,
        stage_label: None,
        hop_depth: 0,
        auto_routed_channel: None,
        reply_to_id,
        mentions: target_keys,
        reactions: vec![],
        attachments: attachments.clone(),
      });

      let mut jobs = Vec::new();
      for member in targets {
        let message_id = uuid::Uuid::new_v4().to_string();
        st.store.group_chats[team_idx].messages.push(GroupChatMessage {
          id: message_id.clone(),
          role: "assistant".into(),
          sender: Some(member.key.clone()),
          sender_name: member.alias.clone(),
          content: String::new(),
          created_at_ms: now_ms(),
          status: "queued".into(),
          targets: vec![],
          error: None,
          stage_label: None,
          hop_depth: 0,
          auto_routed_channel: None,
          reply_to_id: Some(trigger_id.clone()),
          mentions: vec![],
          reactions: vec![],
          attachments: vec![],
        });
        jobs.push((member, message_id, 0));
      }
      (jobs, trigger_id)
    };

    let snap = self.persist_and_emit(app).await;
    let mgr = Arc::clone(self);
    let app_clone = app.clone();
    tauri::async_runtime::spawn(async move {
      mgr
        .run_team_queue(&app_clone, &team_id, &trigger_id, jobs, attachments)
        .await;
    });
    Ok(snap)
  }

  async fn retry_team_message(
    self: &Arc<Self>,
    app: &AppHandle,
    team_id: String,
    message_id: String,
  ) -> Result<ManagerSnapshot, String> {
    let (member, trigger_id, attachments) = {
      let mut st = self.inner.lock().await;
      let team_idx = st
        .store
        .group_chats
        .iter()
        .position(|g| g.id == team_id && g.workflow_mode == "room")
        .ok_or("Team not found")?;
      let team_clone = st.store.group_chats[team_idx].clone();
      let eligible = Self::team_eligible_locked(&st, &team_clone);
      let message = st.store.group_chats[team_idx]
        .messages
        .iter_mut()
        .find(|m| m.id == message_id && m.role == "assistant")
        .ok_or("Message cannot be retried")?;
      let sender = message.sender.clone().ok_or("Message has no sender")?;
      let member = eligible
        .iter()
        .find(|m| m.key == sender)
        .cloned()
        .ok_or("That team member is not available")?;
      let trigger_id = message
        .reply_to_id
        .clone()
        .or_else(|| {
          team_clone
            .messages
            .iter()
            .rev()
            .find(|m| m.role == "user")
            .map(|m| m.id.clone())
        })
        .ok_or("Original message not found")?;
      let attachments = team_clone
        .messages
        .iter()
        .find(|m| m.id == trigger_id)
        .map(|m| m.attachments.clone())
        .unwrap_or_default();
      message.status = "queued".into();
      message.content.clear();
      message.error = None;
      (member, trigger_id, attachments)
    };
    let snap = self.persist_and_emit(app).await;
    let mgr = Arc::clone(self);
    let app_clone = app.clone();
    tauri::async_runtime::spawn(async move {
      mgr
        .run_team_queue(
          &app_clone,
          &team_id,
          &trigger_id,
          vec![(member, message_id, 0)],
          attachments,
        )
        .await;
    });
    Ok(snap)
  }

  async fn run_team_queue(
    self: &Arc<Self>,
    app: &AppHandle,
    team_id: &str,
    trigger_id: &str,
    initial_jobs: Vec<(EligibleMember, String, i32)>,
    attachments: Vec<TeamAttachment>,
  ) {
    let mut queue: VecDeque<(EligibleMember, String, i32)> = initial_jobs.into();
    // Budget per user-triggered chain (a new user message spawns a
    // fresh queue, resetting it). Progress refills it; repeats and a
    // hard ceiling stop loops. See TeamTurnBudget.
    let member_count = {
      let st = self.inner.lock().await;
      st.store
        .group_chats
        .iter()
        .find(|g| g.id == team_id)
        .map(|g| g.members.len())
        .unwrap_or(queue.len())
    };
    let mut budget = TeamTurnBudget::new(member_count);

    while let Some((member, message_id, hop_depth)) = queue.pop_front() {
      if let Err(reason) = budget.take(&member.key.key_id()) {
        self
          .update_msg(
            app,
            team_id,
            &message_id,
            Some("error"),
            None,
            Some(Some(reason)),
            true,
          )
          .await;
        continue;
      }

      let prompt = {
        let st = self.inner.lock().await;
        let Some(team) = st
          .store
          .group_chats
          .iter()
          .find(|g| g.id == team_id && g.workflow_mode == "room")
        else {
          return;
        };
        let eligible = Self::team_eligible_locked(&st, team);
        let base = build_team_prompt(team, &member, &eligible, trigger_id);
        format!("{base}\n[turn:{}]", &uuid::Uuid::new_v4().simple().to_string()[..8])
      };
      let trigger_text = {
        let st = self.inner.lock().await;
        st.store
          .group_chats
          .iter()
          .find(|g| g.id == team_id)
          .and_then(|team| team.messages.iter().find(|m| m.id == trigger_id))
          .map(|m| m.content.clone())
          .unwrap_or_default()
      };

      let Some((actual_member, raw_reply)) = self
        .run_member_turn_with_options(
          app,
          team_id,
          member.clone(),
          &message_id,
          &trigger_text,
          None,
          hop_depth,
          None,
          Some(&prompt),
          &attachments,
        )
        .await
      else {
        continue;
      };

      let parsed = parse_team_reply(&raw_reply);
      let visible = if parsed.visible.trim().is_empty() {
        "Done.".to_string()
      } else {
        parsed.visible.clone()
      };
      // A verbatim repeat is a loop, not progress: keep the reply in
      // the room but do not queue its mentions again.
      let fresh_reply = budget.record_reply(&actual_member.key.key_id(), &visible);
      let mentioned = {
        let mut st = self.inner.lock().await;
        let Some(team_idx) = st
          .store
          .group_chats
          .iter()
          .position(|g| g.id == team_id && g.workflow_mode == "room")
        else {
          return;
        };
        let team_clone = st.store.group_chats[team_idx].clone();
        let eligible = Self::team_eligible_locked(&st, &team_clone);
        let actor_name = member_display_name(&team_clone, &actual_member);
        {
          let team = &mut st.store.group_chats[team_idx];
          if let Some(message) = team.messages.iter_mut().find(|m| m.id == message_id) {
            message.content = visible.clone();
            message.status = "done".into();
            message.error = None;
          }
          apply_team_actions(
            team,
            &eligible,
            &actual_member.key,
            &actor_name,
            &parsed.actions,
            now_ms(),
          );
          apply_team_reactions(
            team,
            &actual_member.key,
            &actor_name,
            &parsed.reactions,
            now_ms(),
          );
        }
        let mentions = crate::team_engine::parse_team_mentions(&visible, &eligible);
        let mut next = Vec::new();
        if mentions.mention_all {
          next = eligible
            .iter()
            .filter(|m| m.key != actual_member.key)
            .cloned()
            .collect();
        } else {
          for key in mentions.keys {
            if key == actual_member.key {
              continue;
            }
            if let Some(next_member) = eligible.iter().find(|m| m.key == key) {
              if !next.iter().any(|m: &EligibleMember| m.key == key) {
                next.push(next_member.clone());
              }
            }
          }
        }
        if let Some(message) = st.store.group_chats[team_idx]
          .messages
          .iter_mut()
          .find(|m| m.id == message_id)
        {
          message.mentions = next.iter().map(|m| m.key.clone()).collect();
        }
        next
      };
      self.persist_and_emit(app).await;

      if !fresh_reply {
        continue;
      }
      for next_member in mentioned {
        let next_message_id = uuid::Uuid::new_v4().to_string();
        {
          let mut st = self.inner.lock().await;
          if let Some(team) = st
            .store
            .group_chats
            .iter_mut()
            .find(|g| g.id == team_id && g.workflow_mode == "room")
          {
            team.messages.push(GroupChatMessage {
              id: next_message_id.clone(),
              role: "assistant".into(),
              sender: Some(next_member.key.clone()),
              sender_name: next_member.alias.clone(),
              content: String::new(),
              created_at_ms: now_ms(),
              status: "queued".into(),
              targets: vec![],
              error: None,
              stage_label: None,
              hop_depth: hop_depth + 1,
              auto_routed_channel: None,
              reply_to_id: Some(message_id.clone()),
              mentions: vec![],
              reactions: vec![],
              attachments: vec![],
            });
          }
        }
        queue.push_back((next_member, next_message_id, hop_depth + 1));
      }
      if !queue.is_empty() {
        self.persist_and_emit(app).await;
      }
    }
  }

  async fn send_group_message(
    self: &Arc<Self>,
    app: &AppHandle,
    group_id: String,
    content: String,
    target_members: Option<Vec<MemberKey>>,
    auto_channels: Option<Vec<String>>,
  ) -> Result<ManagerSnapshot, String> {
    if content.is_empty() {
      return Err("发送内容不能为空".into());
    }
    let (workflow_mode, jobs) = {
      let mut st = self.inner.lock().await;
      let g_idx = st.store.group_chats.iter().position(|g| g.id == group_id).ok_or("未找到群聊")?;
      let g_clone = st.store.group_chats[g_idx].clone();
      let eligible = Self::eligible_members_locked(&st, &g_clone);
      if eligible.is_empty() {
        return Err("当前群聊没有可用的在线成员".into());
      }
      let parsed = parse_at_mentions(&content, &eligible);
      let mut dispatch_list: Vec<(EligibleMember, Option<String>)> = Vec::new();
      if parsed.mention_all {
        dispatch_list = eligible.iter().cloned().map(|m| (m, None)).collect();
      } else {
        let explicit = if !parsed.keys.is_empty() { parsed.keys } else { target_members.unwrap_or_default() };
        for k in explicit {
          if let Some(hit) = eligible.iter().find(|m| m.key == k) {
            if !dispatch_list.iter().any(|(d, _)| d.key == k) {
              dispatch_list.push((hit.clone(), None));
            }
          }
        }
        let mut all_ch = auto_channels.unwrap_or_default();
        for ch in parsed.channels {
          if !all_ch.contains(&ch) { all_ch.push(ch); }
        }
        for ch in all_ch {
          if !dispatch_list.iter().any(|(d, _)| d.key.kind == ch) {
            let excl: Vec<MemberKey> = dispatch_list.iter().map(|(d, _)| d.key.clone()).collect();
            let picked = Self::pick_auto_channel_locked(&st, &g_clone, &ch, &eligible, &excl)?;
            st.last_assigned_ms.insert(picked.key.key_id(), now_ms());
            dispatch_list.push((picked, Some(ch)));
          }
        }
        if dispatch_list.is_empty() {
          dispatch_list = eligible.iter().cloned().map(|m| (m, None)).collect();
        }
      }

      let ts = now_ms();
      let targets: Vec<MemberKey> = dispatch_list.iter().map(|(m, _)| m.key.clone()).collect();
      st.store.group_chats[g_idx].messages.push(GroupChatMessage {
        id: uuid::Uuid::new_v4().to_string(),
        role: "user".into(),
        sender: None,
        sender_name: "我".into(),
        content: content.clone(),
        created_at_ms: ts,
        status: "done".into(),
        targets,
        error: None,
        stage_label: None,
        hop_depth: 0,
        auto_routed_channel: None,
        reply_to_id: None,
        mentions: vec![],
        reactions: vec![],
        attachments: vec![],
      });

      let total = dispatch_list.len();
      let mut jobs: Vec<(EligibleMember, String, Option<String>)> = Vec::new();
      for (idx, (m, auto_ch)) in dispatch_list.into_iter().enumerate() {
        let stage = if g_clone.workflow_mode == "review" && total >= 2 {
          if idx == 0 { Some("方案初稿".into()) }
          else if idx == total - 1 && total >= 3 { Some("综合定稿".into()) }
          else { Some("交叉评审".into()) }
        } else {
          None
        };
        let mid = uuid::Uuid::new_v4().to_string();
        st.store.group_chats[g_idx].messages.push(GroupChatMessage {
          id: mid.clone(),
          role: "assistant".into(),
          sender: Some(m.key.clone()),
          sender_name: m.alias.clone(),
          content: String::new(),
          created_at_ms: ts + (idx as i64) + 1,
          status: "queued".into(),
          targets: vec![],
          error: None,
          stage_label: stage,
          hop_depth: 0,
          auto_routed_channel: auto_ch.clone(),
          reply_to_id: None,
          mentions: vec![],
          reactions: vec![],
          attachments: vec![],
        });
        jobs.push((m, mid, auto_ch));
      }
      (g_clone.workflow_mode, jobs)
    };
    let snap = self.persist_and_emit(app).await;

    let mgr = Arc::clone(self);
    let app_c = app.clone();
    if workflow_mode == "review" && jobs.len() >= 2 {
      tauri::async_runtime::spawn(async move {
        mgr.run_review_pipeline(&app_c, &group_id, &content, jobs).await;
      });
    } else {
      for (member, msg_id, auto_ch) in jobs {
        let m_c = Arc::clone(&mgr);
        let a_c = app_c.clone();
        let gid_c = group_id.clone();
        let raw_c = content.clone();
        tauri::async_runtime::spawn(async move {
          let _ = m_c
            .run_member_turn_with_failover(&a_c, &gid_c, member, &msg_id, &raw_c, None, 0, auto_ch)
            .await;
        });
      }
    }
    Ok(snap)
  }

  async fn retry_group_message(
    self: &Arc<Self>,
    app: &AppHandle,
    group_id: String,
    message_id: String,
  ) -> Result<ManagerSnapshot, String> {
    let (member, raw_content, auto_ch) = {
      let mut st = self.inner.lock().await;
      let g_idx = st.store.group_chats.iter().position(|g| g.id == group_id).ok_or("未找到群聊")?;
      let m_idx = st.store.group_chats[g_idx]
        .messages
        .iter()
        .position(|m| m.id == message_id && m.role == "assistant")
        .ok_or("未找到可重试消息")?;
      let sender = st.store.group_chats[g_idx].messages[m_idx].sender.clone().ok_or("缺少发送者")?;
      let alias = st.store.group_chats[g_idx].messages[m_idx].sender_name.clone();
      let auto_ch = st.store.group_chats[g_idx].messages[m_idx].auto_routed_channel.clone();
      let user_content = st.store.group_chats[g_idx].messages[..m_idx]
        .iter()
        .rev()
        .find(|m| m.role == "user")
        .map(|m| m.content.clone())
        .unwrap_or_default();
      if user_content.is_empty() {
        return Err("缺少原始提问".into());
      }
      st.store.group_chats[g_idx].messages[m_idx].status = "queued".into();
      st.store.group_chats[g_idx].messages[m_idx].content.clear();
      st.store.group_chats[g_idx].messages[m_idx].error = None;
      (EligibleMember { key: sender, alias }, user_content, auto_ch)
    };
    let snap = self.persist_and_emit(app).await;
    let mgr = Arc::clone(self);
    let app_c = app.clone();
    tauri::async_runtime::spawn(async move {
      let _ = mgr
        .run_member_turn_with_failover(&app_c, &group_id, member, &message_id, &raw_content, None, 0, auto_ch)
        .await;
    });
    Ok(snap)
  }

  async fn update_msg(
    &self,
    app: &AppHandle,
    group_id: &str,
    msg_id: &str,
    status: Option<&str>,
    content: Option<String>,
    error: Option<Option<String>>,
    persist: bool,
  ) {
    {
      let mut st = self.inner.lock().await;
      if let Some(g) = st.store.group_chats.iter_mut().find(|g| g.id == group_id) {
        if let Some(m) = g.messages.iter_mut().find(|m| m.id == msg_id) {
          if let Some(s) = status { m.status = s.into(); }
          if let Some(c) = content { m.content = c; }
          if let Some(e) = error { m.error = e; }
        }
      }
    }
    if persist {
      self.persist_and_emit(app).await;
    } else {
      self.emit_snapshot(app).await;
    }
  }

  async fn run_review_pipeline(
    self: &Arc<Self>,
    app: &AppHandle,
    group_id: &str,
    raw_content: &str,
    jobs: Vec<(EligibleMember, String, Option<String>)>,
  ) {
    let draft_job = &jobs[0];
    let draft_instr = build_review_stage_instruction("draft", "", &draft_job.0.alias, &[]);
    let Some((draft_m, draft_reply)) = self
      .run_member_turn_with_failover(
        app,
        group_id,
        draft_job.0.clone(),
        &draft_job.1,
        raw_content,
        Some(&draft_instr),
        0,
        draft_job.2.clone(),
      )
      .await
    else {
      for rest in jobs.iter().skip(1) {
        self.update_msg(app, group_id, &rest.1, Some("error"), None, Some(Some("初稿失败，评审已跳过".into())), true).await;
      }
      return;
    };
    let has_synth = jobs.len() >= 3;
    let crit_slice = if has_synth { &jobs[1..jobs.len() - 1] } else { &jobs[1..] };
    let crit_instr = build_review_stage_instruction("critique", &draft_reply, &draft_m.alias, &[]);
    let mut critiques = Vec::new();
    for cj in crit_slice {
      if let Some((cm, cr)) = self
        .run_member_turn_with_failover(app, group_id, cj.0.clone(), &cj.1, raw_content, Some(&crit_instr), 0, cj.2.clone())
        .await
      {
        critiques.push((cm.alias, cr));
      }
    }
    if has_synth {
      if let Some(synth_job) = jobs.last() {
        let synth_instr = build_review_stage_instruction("synthesis", &draft_reply, &draft_m.alias, &critiques);
        let _ = self
          .run_member_turn_with_failover(app, group_id, synth_job.0.clone(), &synth_job.1, raw_content, Some(&synth_instr), 0, synth_job.2.clone())
          .await;
      }
    }
  }

  #[allow(clippy::too_many_arguments)]
  async fn run_member_turn_with_failover(
    self: &Arc<Self>,
    app: &AppHandle,
    group_id: &str,
    member: EligibleMember,
    msg_id: &str,
    raw_content: &str,
    stage_instr: Option<&str>,
    hop_depth: i32,
    auto_ch: Option<String>,
  ) -> Option<(EligibleMember, String)> {
    self
      .run_member_turn_with_options(
        app, group_id, member, msg_id, raw_content, stage_instr, hop_depth, auto_ch, None, &[],
      )
      .await
  }

  #[allow(clippy::too_many_arguments)]
  async fn run_member_turn_with_options(
    self: &Arc<Self>,
    app: &AppHandle,
    group_id: &str,
    member: EligibleMember,
    msg_id: &str,
    raw_content: &str,
    stage_instr: Option<&str>,
    hop_depth: i32,
    auto_ch: Option<String>,
    prompt_override: Option<&str>,
    attachments: &[TeamAttachment],
  ) -> Option<(EligibleMember, String)> {
    if let Some(reply) = self
      .run_single_member_turn(
        app,
        group_id,
        &member,
        msg_id,
        raw_content,
        stage_instr,
        hop_depth,
        prompt_override,
        attachments,
      )
      .await
    {
      let mut st = self.inner.lock().await;
      st.sticky_channel_account.insert(format!("{group_id}:{}", member.key.kind), member.key.clone());
      st.cooldown_until_ms.remove(&member.key.key_id());
      return Some((member, reply));
    }
    {
      let mut st = self.inner.lock().await;
      st.cooldown_until_ms.insert(member.key.key_id(), now_ms() + AUTO_ROUTE_COOLDOWN_MS);
    }
    let ch = auto_ch?;
    let next_m = {
      let mut st = self.inner.lock().await;
      let g = st.store.group_chats.iter().find(|g| g.id == group_id)?.clone();
      let eligible = Self::eligible_members_locked(&st, &g);
      let picked = Self::pick_auto_channel_locked(&st, &g, &ch, &eligible, &[member.key.clone()]).ok()?;
      st.last_assigned_ms.insert(picked.key.key_id(), now_ms());
      if let Some(gr) = st.store.group_chats.iter_mut().find(|g| g.id == group_id) {
        if let Some(m) = gr.messages.iter_mut().find(|m| m.id == msg_id) {
          m.sender = Some(picked.key.clone());
          m.sender_name = picked.alias.clone();
          m.status = "queued".into();
          m.content.clear();
          m.error = None;
        }
      }
      picked
    };
    self.persist_and_emit(app).await;
    if let Some(reply2) = self
      .run_single_member_turn(
        app,
        group_id,
        &next_m,
        msg_id,
        raw_content,
        stage_instr,
        hop_depth,
        prompt_override,
        attachments,
      )
      .await
    {
      return Some((next_m, reply2));
    }
    None
  }

  #[allow(clippy::too_many_arguments)]
  #[allow(clippy::too_many_arguments)]
  async fn run_single_member_turn(
    self: &Arc<Self>,
    app: &AppHandle,
    group_id: &str,
    member: &EligibleMember,
    msg_id: &str,
    raw_content: &str,
    stage_instr: Option<&str>,
    hop_depth: i32,
    prompt_override: Option<&str>,
    attachments: &[TeamAttachment],
  ) -> Option<String> {
    let busy_key = member.key.key_id();
    {
      let mut st = self.inner.lock().await;
      *st.in_flight_group_counts.entry(busy_key.clone()).or_insert(0) += 1;
      st.busy_members.insert(busy_key.clone());
    }
    loop {
      let acquired = {
        let mut st = self.inner.lock().await;
        if !st.active_member_turns.contains(&busy_key) {
          st.active_member_turns.insert(busy_key.clone());
          true
        } else {
          false
        }
      };
      if acquired { break; }
      tokio::time::sleep(Duration::from_millis(250)).await;
    }

    let result = self
      .execute_member_turn_inner(
        app,
        group_id,
        member,
        msg_id,
        raw_content,
        stage_instr,
        hop_depth,
        prompt_override,
        attachments,
      )
      .await;

    {
      let mut st = self.inner.lock().await;
      st.active_member_turns.remove(&busy_key);
      if let Some(c) = st.in_flight_group_counts.get_mut(&busy_key) {
        *c = c.saturating_sub(1);
        if *c == 0 {
          st.in_flight_group_counts.remove(&busy_key);
          st.busy_members.remove(&busy_key);
        }
      }
      Self::apply_layout_locked(app, &mut st);
    }
    result
  }

  #[allow(clippy::too_many_arguments)]
  #[allow(clippy::too_many_arguments)]
  async fn execute_member_turn_inner(
    self: &Arc<Self>,
    app: &AppHandle,
    group_id: &str,
    member: &EligibleMember,
    msg_id: &str,
    raw_content: &str,
    stage_instr: Option<&str>,
    hop_depth: i32,
    prompt_override: Option<&str>,
    attachments: &[TeamAttachment],
  ) -> Option<String> {
    let (prompts, fp, sync_key, ext_agent, adapter_overrides, user_data_dir) = {
      let st = self.inner.lock().await;
      let g = st.store.group_chats.iter().find(|g| g.id == group_id)?.clone();
      let eligible = Self::eligible_members_locked(&st, &g);
      let role = g.member_roles.iter().find(|r| r.member == member.key).map(|r| r.role.as_str()).unwrap_or("");
      let skills_fp = g.shared_skills.iter().filter(|s| s.enabled).map(|s| s.name.as_str()).collect::<Vec<_>>().join(",");
      let fp = format!("{}|{skills_fp}|{role}", g.shared_context);
      let sync_key = format!("{group_id}|{}", member.key.key_id());
      let include_k = member.key.kind != "muse" || st.group_context_synced.get(&sync_key).map(String::as_str) != Some(fp.as_str());
      let mut prompts = build_group_member_prompt(&g, &member.key, &member.alias, &eligible, raw_content, stage_instr, include_k, hop_depth);
      if let Some(prompt) = prompt_override {
        prompts.system_prompt = prompt.to_string();
        prompts.user_prompt = raw_content.to_string();
        prompts.combined_web_prompt = prompt.to_string();
      }
      let ext = st.store.external_agents.iter().find(|e| e.id == member.key.id).cloned();
      (
        prompts,
        fp,
        sync_key,
        ext,
        st.store.site_adapter_overrides.clone(),
        st.user_data_dir.clone(),
      )
    };

    self.update_msg(app, group_id, msg_id, Some("sending"), None, Some(None), false).await;

    if member.key.kind == "api" || member.key.kind == "cli" {
      let Some(ext) = ext_agent else {
        self.update_msg(app, group_id, msg_id, Some("error"), None, Some(Some("外部成员已被删除".into())), true).await;
        return None;
      };
      let mut attachment_text = String::new();
      for attachment in attachments {
        let is_text = attachment.mime_type.starts_with("text/")
          || attachment.name.ends_with(".md")
          || attachment.name.ends_with(".json")
          || attachment.name.ends_with(".csv");
        if is_text {
          // Re-validate before reading: a stored path must still be a
          // regular file inside this team's attachment directory, so
          // an imported/tampered path cannot exfiltrate a local file
          // to an external agent. Unvalidated attachments are skipped.
          let validated =
            validated_team_attachment_path(&user_data_dir, group_id, &attachment.path);
          if let Some(text) = validated.and_then(|p| fs::read_to_string(p).ok()) {
            attachment_text.push_str(&format!(
              "\n\n[Attachment: {}]\n{}",
              attachment.name,
              text.chars().take(30_000).collect::<String>()
            ));
          }
        }
      }
      let res = if ext.kind == "openai_api" {
        execute_openai_api_turn(
          &ext,
          &prompts.system_prompt,
          &format!("{}{attachment_text}", prompts.user_prompt),
          |_| {},
        )
        .await
      } else {
        execute_local_cli_turn(
          &ext,
          &format!("{}{attachment_text}", prompts.combined_web_prompt),
          |_| {},
        )
        .await
      };
      match res {
        Ok(reply) => {
          self.update_msg(app, group_id, msg_id, Some("done"), Some(reply.clone()), Some(None), true).await;
          return Some(reply);
        }
        Err(e) => {
          self.update_msg(app, group_id, msg_id, Some("error"), None, Some(Some(e)), true).await;
          return None;
        }
      }
    }

    let label = match self.ensure_account_view(app, &member.key.id, false).await {
      Ok(l) => l,
      Err(e) => {
        self.update_msg(app, group_id, msg_id, Some("error"), None, Some(Some(e)), true).await;
        return None;
      }
    };
    let Some(wv) = app.get_webview(&label) else { return None };
    let _ = Self::guarded_eval(&wv, "window.__museSetBgSuspended && window.__museSetBgSuspended(false);");
    for _ in 0..40 {
      if self.inner.lock().await.warm_pool.get(&member.key.id).map(|e| e.ready).unwrap_or(false) {
        break;
      }
      tokio::time::sleep(Duration::from_millis(350)).await;
    }

    let _ = Self::eval_json(&wv, muse_scripts::WAKE_GROUP_WEBVIEW_JS).await;
    tokio::time::sleep(Duration::from_millis(380)).await;
    let host = wv.url().ok().and_then(|u| u.host_str().map(String::from)).unwrap_or_else(|| "muse.ai".into());
    let adapter = resolve_adapter_for_host(&adapter_overrides, &host);
    if !attachments.is_empty() {
      use base64::Engine;
      let mut payload = Vec::new();
      for attachment in attachments {
        // Re-validate before reading (same fence as the external
        // path): only a regular file inside this team's attachment
        // directory may be uploaded to the Muse composer.
        let read_result = validated_team_attachment_path(
          &user_data_dir,
          group_id,
          &attachment.path,
        )
        .ok_or_else(|| "attachment path is not valid".to_string())
        .and_then(|p| fs::read(p).map_err(|e| e.to_string()));
        match read_result {
          Ok(bytes) => payload.push(json!({
            "name": attachment.name,
            "mimeType": attachment.mime_type,
            "dataBase64": base64::engine::general_purpose::STANDARD.encode(bytes),
          })),
          Err(error) => {
            self
              .update_msg(
                app,
                group_id,
                msg_id,
                Some("error"),
                None,
                Some(Some(format!("Attachment could not be read: {error}"))),
                true,
              )
              .await;
            return None;
          }
        }
      }
      let files_json = serde_json::to_string(&payload).unwrap_or_else(|_| "[]".into());
      let attach_js = muse_scripts::build_attach_files_js(&files_json);
      let attached = Self::eval_json(&wv, &attach_js).await;
      if attached
        .as_ref()
        .and_then(|value| value.get("ok"))
        .and_then(Value::as_bool)
        != Some(true)
      {
        let error = attached
          .as_ref()
          .and_then(|value| value.get("error"))
          .and_then(Value::as_str)
          .unwrap_or("The Muse composer did not accept the attachments")
          .to_string();
        self
          .update_msg(app, group_id, msg_id, Some("error"), None, Some(Some(error)), true)
          .await;
        return None;
      }
      tokio::time::sleep(Duration::from_millis(900)).await;
    }

    let job_id = format!("job_{}", &uuid::Uuid::new_v4().to_string()[..8]);
    let send_js = muse_scripts::build_group_send_js(&adapter, &job_id, &prompts.combined_web_prompt);

    let mut send_obj = Value::Null;
    for attempt in 0..20 {
      if let Some(v) = Self::eval_json(&wv, &send_js).await {
        let ok = v.get("ok").and_then(|b| b.as_bool()).unwrap_or(false);
        let st = v.get("status").and_then(|s| s.as_str()).unwrap_or("error").to_string();
        send_obj = v;
        if ok || (st != "no_composer" && st != "retry_soon") || attempt == 19 {
          break;
        }
      }
      tokio::time::sleep(Duration::from_millis(500)).await;
    }

    if send_obj.get("ok").and_then(|b| b.as_bool()) != Some(true) {
      let st = send_obj.get("status").and_then(|s| s.as_str()).unwrap_or("error");
      let final_st = if st == "needs_auth" || st == "logged_out" { "needs_auth" } else { "error" };
      let err = send_obj.get("error").and_then(|s| s.as_str()).unwrap_or("发送失败").to_string();
      self.update_msg(app, group_id, msg_id, Some(final_st), None, Some(Some(err)), true).await;
      return None;
    }

    {
      self.inner.lock().await.group_context_synced.insert(sync_key, fp);
    }
    self.update_msg(app, group_id, msg_id, Some("streaming"), Some(String::new()), Some(None), false).await;

    let poll_js = muse_scripts::build_group_poll_js(&adapter, &job_id, &member.alias);
    let mut last_real = String::new();
    let mut last_disp = String::new();
    let mut stall_wakes = 0usize;
    for poll_round in 0..400 {
      tokio::time::sleep(Duration::from_millis(450)).await;
      // A hidden account view can leave Muse's own send pending
      // ("Still Sending") until the workspace is opened by hand.
      // Re-wake the page periodically so the flush happens without
      // the user opening the account.
      if poll_round > 0 && poll_round % 20 == 0 {
        let _ = Self::guarded_eval(&wv, muse_scripts::WAKE_GROUP_WEBVIEW_JS);
        let _ = Self::guarded_eval(&wv, "window.__museSetBgSuspended && window.__museSetBgSuspended(false);");
      }
      let Some(p) = Self::eval_json(&wv, &poll_js).await else { continue };
      let state = p.get("state").and_then(|s| s.as_str()).unwrap_or("streaming");
      let transient = p.get("transient").and_then(|b| b.as_bool()).unwrap_or(false);
      let txt = p.get("text").and_then(|s| s.as_str()).unwrap_or("").trim().to_string();
      if state == "streaming" {
        if !transient && !txt.is_empty() {
          last_real = txt.clone();
          if txt != last_disp {
            last_disp = txt.clone();
            self.update_msg(app, group_id, msg_id, Some("streaming"), Some(txt), None, false).await;
          }
        } else if transient {
          // Progress placeholder only; the bubble keeps its Working state
          // instead of storing placeholder text as message content.
          last_disp = txt.clone();
        }
      } else if state == "stalled_retry" {
        // Muse still holds the send as pending. Wake the page the
        // way opening the workspace would, then keep polling the
        // same job instead of failing the turn.
        stall_wakes += 1;
        if stall_wakes > 6 {
          self
            .update_msg(
              app,
              group_id,
              msg_id,
              Some("error"),
              Some(last_real),
              Some(Some(
                "The account page kept the message pending (Still Sending). Open that account once, then retry.".into(),
              )),
              true,
            )
            .await;
          return None;
        }
        let _ = Self::guarded_eval(&wv, muse_scripts::WAKE_GROUP_WEBVIEW_JS);
        let _ = Self::guarded_eval(&wv, muse_scripts::FOREGROUND_RESUME_REFLOW_JS);
        tokio::time::sleep(Duration::from_millis(1200)).await;
        continue;
      } else if state == "done" {
        let final_txt = if !txt.is_empty() { txt } else { last_real };
        self.update_msg(app, group_id, msg_id, Some("done"), Some(final_txt.clone()), Some(None), true).await;
        return Some(final_txt);
      } else {
        let final_st = if state == "needs_auth" { "needs_auth" } else { "error" };
        let err = p
          .get("error")
          .and_then(|s| s.as_str())
          .filter(|e| !e.trim().is_empty())
          .unwrap_or("回复异常")
          .to_string();
        self.update_msg(app, group_id, msg_id, Some(final_st), Some(last_real), Some(Some(err)), true).await;
        return None;
      }
    }
    if !last_real.is_empty() {
      self.update_msg(app, group_id, msg_id, Some("done"), Some(last_real.clone()), Some(None), true).await;
      return Some(last_real);
    }
    self.update_msg(app, group_id, msg_id, Some("error"), Some(String::new()), Some(Some("等待回复超时".into())), true).await;
    None
  }

  pub async fn set_relay_state(&self, app: &AppHandle, next: RelayState) {
    {
      let mut st = self.inner.lock().await;
      st.relay_state = next;
    }
    self.emit_snapshot(app).await;
  }

  pub async fn update_relay_state<F>(&self, app: &AppHandle, f: F)
  where
    F: FnOnce(&mut RelayState),
  {
    {
      let mut st = self.inner.lock().await;
      f(&mut st.relay_state);
    }
    self.emit_snapshot(app).await;
  }

  pub async fn handle_relay_rpc(
    self: &Arc<Self>,
    app: &AppHandle,
    method: &str,
    params: Value,
  ) -> Result<Value, String> {
    // Same recovery/read-only fence as dispatch: relay mutations
    // (send/approve/switch/refresh) must not bypass it.
    {
      let health = self.inner.lock().await.store_health.clone();
      if !dispatch_allowed_for_store_health(&health, method) {
        return Err(read_only_dispatch_error(method));
      }
    }
    match method {
      "relay.snapshot" => {
        let st = self.inner.lock().await;
        let acc_list: Vec<Value> = st
          .store
          .accounts
          .iter()
          .map(|acc| {
            json!({
              "id": acc.id,
              "alias": acc.alias,
              "email": acc.email,
              "avatarUrl": acc.avatar_url,
              "authState": acc.auth_state,
              "botState": st.account_bot_states.get(&acc.id).cloned().unwrap_or_else(|| "idle".into()),
              "quotaText": acc.quota_text,
              "quotaPercent": acc.quota_percent,
              "quotaDetail": acc.quota_detail,
              "pinned": acc.pinned,
              "tags": acc.tags,
              "warm": st.warm_pool.get(&acc.id).map(|w| w.ready).unwrap_or(false),
            })
          })
          .collect();
        let grp_list: Vec<Value> = st
          .store
          .group_chats
          .iter()
          .map(|g| {
            let members: Vec<Value> = g
              .members
              .iter()
              .map(|m| {
                let name = if m.kind == "muse" {
                  st.store.accounts.iter().find(|a| a.id == m.id).map(|a| a.alias.clone()).unwrap_or_else(|| "Muse".into())
                } else {
                  st.store.external_agents.iter().find(|e| e.id == m.id).map(|e| e.name.clone()).unwrap_or_else(|| m.id.clone())
                };
                json!({ "kind": m.kind, "id": m.id, "name": name })
              })
              .collect();
            let last_preview: String = g
              .messages
              .last()
              .map(|m| m.content.trim().chars().take(80).collect())
              .unwrap_or_default();
            json!({
              "id": g.id,
              "name": g.name,
              "workflowMode": g.workflow_mode,
              "members": members,
              "messageCount": g.messages.len(),
              "lastPreview": last_preview,
            })
          })
          .collect();
        let qp_list: Vec<Value> = st
          .store
          .quick_prompts
          .iter()
          .map(|qp| json!({ "id": qp.id, "label": qp.label, "content": qp.content }))
          .collect();
        let host_name = std::env::var("COMPUTERNAME")
          .or_else(|_| std::env::var("HOSTNAME"))
          .unwrap_or_else(|_| "Windows PC".into());
        Ok(json!({
          "hostName": host_name,
          "platform": "win32",
          "appVersion": st.update_state.current_version,
          "activeAccountId": st.active_account_id,
          "accounts": acc_list,
          "groups": grp_list,
          "quickPrompts": qp_list,
          "ts": now_ms(),
        }))
      }

      "relay.getChat" => {
        let acc_id = params.get("accountId").and_then(|v| v.as_str()).ok_or("缺少 accountId")?;
        let label = self.ensure_account_view(app, acc_id, false).await?;
        for _ in 0..24 {
          let ready = self.inner.lock().await.warm_pool.get(acc_id).map(|e| e.ready).unwrap_or(false);
          if ready {
            break;
          }
          tokio::time::sleep(Duration::from_millis(250)).await;
        }
        let wv = app.get_webview(&label).ok_or("账号视图不可用")?;
        let _ = Self::guarded_eval(&wv, muse_scripts::WAKE_GROUP_WEBVIEW_JS);
        let mut obj = json!({});
        for attempt in 0..6 {
          obj = Self::eval_json(&wv, muse_scripts::RELAY_READ_CHAT_JS)
            .await
            .unwrap_or_else(|| json!({}));
          let has_msgs = obj.get("messages").and_then(|v| v.as_array()).map(|a| !a.is_empty()).unwrap_or(false);
          let has_comp = obj.get("hasComposer").and_then(|v| v.as_bool()).unwrap_or(false);
          let body_len = obj.get("bodyLen").and_then(|v| v.as_u64()).unwrap_or(0);
          if has_msgs || (has_comp && body_len >= 80 && attempt >= 2) {
            break;
          }
          if attempt < 5 {
            tokio::time::sleep(Duration::from_millis(450)).await;
          }
        }
        let bot_state = self
          .inner
          .lock()
          .await
          .account_bot_states
          .get(acc_id)
          .cloned()
          .unwrap_or_else(|| "idle".into());
        let url_str = wv.url().ok().map(|u| u.to_string()).unwrap_or_else(|| "https://muse.ai/".into());
        Ok(json!({
          "accountId": acc_id,
          "title": obj.get("title").and_then(|v| v.as_str()).unwrap_or("Muse"),
          "url": obj.get("url").and_then(|v| v.as_str()).unwrap_or(&url_str),
          "isGenerating": obj.get("isGenerating").and_then(|v| v.as_bool()).unwrap_or(bot_state == "working"),
          "hasPendingApproval": obj.get("hasPendingApproval").and_then(|v| v.as_bool()).unwrap_or(bot_state == "needs_auth"),
          "messages": obj.get("messages").cloned().unwrap_or_else(|| json!([])),
        }))
      }

      "relay.loadEarlierChat" => {
        let acc_id = params.get("accountId").and_then(|v| v.as_str()).ok_or("缺少 accountId")?;
        let label = self.ensure_account_view(app, acc_id, false).await?;
        let wv = app.get_webview(&label).ok_or("账号视图不可用")?;
        let _ = Self::guarded_eval(&wv, muse_scripts::WAKE_GROUP_WEBVIEW_JS);
        let _ = Self::eval_json(&wv, muse_scripts::RELAY_SCROLL_EARLIER_JS).await;
        tokio::time::sleep(Duration::from_millis(700)).await;
        let obj = Self::eval_json(&wv, muse_scripts::RELAY_READ_CHAT_JS)
          .await
          .unwrap_or_else(|| json!({}));
        let bot_state = self
          .inner
          .lock()
          .await
          .account_bot_states
          .get(acc_id)
          .cloned()
          .unwrap_or_else(|| "idle".into());
        let url_str = wv.url().ok().map(|u| u.to_string()).unwrap_or_else(|| "https://muse.ai/".into());
        Ok(json!({
          "accountId": acc_id,
          "title": obj.get("title").and_then(|v| v.as_str()).unwrap_or("Muse"),
          "url": obj.get("url").and_then(|v| v.as_str()).unwrap_or(&url_str),
          "isGenerating": obj.get("isGenerating").and_then(|v| v.as_bool()).unwrap_or(bot_state == "working"),
          "hasPendingApproval": obj.get("hasPendingApproval").and_then(|v| v.as_bool()).unwrap_or(bot_state == "needs_auth"),
          "messages": obj.get("messages").cloned().unwrap_or_else(|| json!([])),
        }))
      }

      "relay.sendChat" => {
        let acc_id = params.get("accountId").and_then(|v| v.as_str()).ok_or("缺少 accountId")?;
        let text = params.get("text").and_then(|v| v.as_str()).unwrap_or("").trim();
        if text.is_empty() {
          return Err("消息内容不能为空".into());
        }
        let label = self.ensure_account_view(app, acc_id, false).await?;
        let wv = app.get_webview(&label).ok_or("账号视图不可用")?;
        let _ = Self::guarded_eval(&wv, muse_scripts::WAKE_GROUP_WEBVIEW_JS);
        let overrides = self.inner.lock().await.store.site_adapter_overrides.clone();
        let host = wv.url().ok().and_then(|u| u.host_str().map(String::from)).unwrap_or_else(|| "muse.ai".into());
        let adapter = resolve_adapter_for_host(&overrides, &host);
        let job_id = format!("relay_{}", &uuid::Uuid::new_v4().to_string()[..8]);
        let send_js = muse_scripts::build_group_send_js(&adapter, &job_id, text);
        let mut ok_sent = false;
        let mut last_err = "发送失败，请确认账号已登录且页面加载完成".to_string();
        for attempt in 0..8 {
          if let Some(v) = Self::eval_json(&wv, &send_js).await {
            if v.get("ok").and_then(|b| b.as_bool()) == Some(true) {
              ok_sent = true;
              break;
            }
            let st = v.get("status").and_then(|s| s.as_str()).unwrap_or("");
            if let Some(e) = v.get("error").and_then(|s| s.as_str()) {
              last_err = e.to_string();
            }
            if st != "no_composer" && st != "retry_soon" {
              break;
            }
          }
          if attempt < 7 {
            tokio::time::sleep(Duration::from_millis(450)).await;
          }
        }
        if !ok_sent {
          return Err(last_err);
        }
        {
          self.inner.lock().await.account_bot_states.insert(acc_id.to_string(), "working".into());
        }
        self.emit_snapshot(app).await;
        Ok(json!({ "sent": true, "accountId": acc_id }))
      }

      "relay.newChat" => {
        let acc_id = params.get("accountId").and_then(|v| v.as_str()).ok_or("缺少 accountId")?;
        let label = self.ensure_account_view(app, acc_id, false).await?;
        if let Some(wv) = app.get_webview(&label) {
          let _ = wv.navigate(Url::parse("https://muse.ai/").unwrap());
        }
        Ok(json!({ "ok": true }))
      }

      "relay.listThreads" => {
        let acc_id = params.get("accountId").and_then(|v| v.as_str()).ok_or("缺少 accountId")?;
        let label = self.ensure_account_view(app, acc_id, false).await?;
        let wv = app.get_webview(&label).ok_or("账号视图不可用")?;
        let mut obj = Self::eval_json(&wv, muse_scripts::RELAY_LIST_THREADS_JS)
          .await
          .unwrap_or_else(|| json!({}));
        let need_open = obj
          .get("threads")
          .and_then(|v| v.as_array())
          .map(|a| a.is_empty() || (a.len() == 1 && a[0].get("isSideChat").and_then(|b| b.as_bool()) != Some(true)))
          .unwrap_or(true);
        if need_open {
          if let Some(op) = Self::eval_json(&wv, muse_scripts::RELAY_OPEN_SIDE_CHATS_JS).await {
            if op.get("clicked").and_then(|v| v.as_bool()) == Some(true) {
              tokio::time::sleep(Duration::from_millis(550)).await;
              if let Some(o2) = Self::eval_json(&wv, muse_scripts::RELAY_LIST_THREADS_JS).await {
                obj = o2;
              }
              if obj.get("threads").and_then(|v| v.as_array()).map(|a| a.is_empty()).unwrap_or(true) {
                tokio::time::sleep(Duration::from_millis(500)).await;
                if let Some(o3) = Self::eval_json(&wv, muse_scripts::RELAY_LIST_THREADS_JS).await {
                  obj = o3;
                }
              }
            }
          }
        }
        let url_str = wv.url().ok().map(|u| u.to_string()).unwrap_or_else(|| "https://muse.ai/".into());
        Ok(json!({
          "accountId": acc_id,
          "url": obj.get("url").and_then(|v| v.as_str()).unwrap_or(&url_str),
          "title": obj.get("title").and_then(|v| v.as_str()).unwrap_or("Muse"),
          "threads": obj.get("threads").cloned().unwrap_or_else(|| json!([])),
          "sideChats": obj.get("sideChats").cloned().unwrap_or_else(|| json!([])),
          "spaces": obj.get("spaces").cloned().unwrap_or_else(|| json!([])),
          "navTabs": obj.get("navTabs").cloned().unwrap_or_else(|| json!([])),
          "newSideChatLabel": obj.get("newSideChatLabel").and_then(|v| v.as_str()).unwrap_or(""),
          "newSpaceLabel": obj.get("newSpaceLabel").and_then(|v| v.as_str()).unwrap_or(""),
        }))
      }

      "relay.listSpaces" => {
        let acc_id = params.get("accountId").and_then(|v| v.as_str()).ok_or("缺少 accountId")?;
        let wv_label = self.ensure_account_view(app, acc_id, false).await?;
        let wv = app.get_webview(&wv_label).ok_or("账号视图不可用")?;
        let mut obj = Self::eval_json(&wv, muse_scripts::RELAY_LIST_THREADS_JS)
          .await
          .unwrap_or_else(|| json!({}));
        let mut empty_spaces = obj.get("spaces").and_then(|v| v.as_array()).map(|a| a.is_empty()).unwrap_or(true);
        if empty_spaces {
          let clicked_sp = Self::eval_json(&wv, muse_scripts::RELAY_OPEN_SPACES_JS)
            .await
            .and_then(|v| v.get("clicked").and_then(|b| b.as_bool()))
            .unwrap_or(false);
          if clicked_sp {
            tokio::time::sleep(Duration::from_millis(550)).await;
            if let Some(o2) = Self::eval_json(&wv, muse_scripts::RELAY_LIST_THREADS_JS).await {
              obj = o2;
              empty_spaces = obj.get("spaces").and_then(|v| v.as_array()).map(|a| a.is_empty()).unwrap_or(true);
            }
          }
        }
        if empty_spaces {
          let clicked_side = Self::eval_json(&wv, muse_scripts::RELAY_OPEN_SIDE_CHATS_JS)
            .await
            .and_then(|v| v.get("clicked").and_then(|b| b.as_bool()))
            .unwrap_or(false);
          if clicked_side {
            tokio::time::sleep(Duration::from_millis(550)).await;
            if let Some(o3) = Self::eval_json(&wv, muse_scripts::RELAY_LIST_THREADS_JS).await {
              obj = o3;
            }
          }
        }
        let view_obj = Self::eval_json(&wv, muse_scripts::RELAY_READ_SECTION_VIEW_JS)
          .await
          .unwrap_or_else(|| json!({}));
        let url_str = wv.url().ok().map(|u| u.to_string()).unwrap_or_else(|| "https://muse.ai/".into());
        Ok(json!({
          "accountId": acc_id,
          "title": obj.get("title").and_then(|v| v.as_str()).unwrap_or("空间"),
          "url": obj.get("url").and_then(|v| v.as_str()).unwrap_or(&url_str),
          "spaces": obj.get("spaces").cloned().unwrap_or_else(|| json!([])),
          "items": view_obj.get("items").cloned().unwrap_or_else(|| json!([])),
          "actions": view_obj.get("actions").cloned().unwrap_or_else(|| json!([])),
          "navTabs": obj.get("navTabs").cloned().or_else(|| view_obj.get("navTabs").cloned()).unwrap_or_else(|| json!([])),
          "newSpaceLabel": obj.get("newSpaceLabel").and_then(|v| v.as_str()).unwrap_or(""),
          "summaryText": view_obj.get("summaryText").and_then(|v| v.as_str()).unwrap_or(""),
          "hasIframe": view_obj.get("hasIframe").and_then(|v| v.as_bool()).unwrap_or(false),
        }))
      }

      "relay.openSpace" => {
        let acc_id = params.get("accountId").and_then(|v| v.as_str()).ok_or("缺少 accountId")?;
        let href = params.get("href").and_then(|v| v.as_str()).map(|s| s.trim()).filter(|s| !s.is_empty());
        let label_txt = params.get("label").and_then(|v| v.as_str()).map(|s| s.trim()).filter(|s| !s.is_empty());
        let wv_label = self.ensure_account_view(app, acc_id, false).await?;
        let wv = app.get_webview(&wv_label).ok_or("账号视图不可用")?;
        if href.is_some() || label_txt.is_some() {
          let click_js = muse_scripts::build_relay_click_item_js(href, label_txt);
          let mut ok_click = Self::eval_json(&wv, &click_js)
            .await
            .and_then(|v| v.get("ok").and_then(|b| b.as_bool()))
            .unwrap_or(false);
          if !ok_click {
            let clicked_sp = Self::eval_json(&wv, muse_scripts::RELAY_OPEN_SPACES_JS)
              .await
              .and_then(|v| v.get("clicked").and_then(|b| b.as_bool()))
              .unwrap_or(false);
            if !clicked_sp {
              let _ = Self::eval_json(&wv, muse_scripts::RELAY_OPEN_SIDE_CHATS_JS).await;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
            ok_click = Self::eval_json(&wv, &click_js)
              .await
              .and_then(|v| v.get("ok").and_then(|b| b.as_bool()))
              .unwrap_or(false);
          }
          if !ok_click {
            if let Some(h) = href {
              if let Ok(u) = Url::parse(h) {
                if let Some(host) = u.host_str() {
                  if host == "muse.ai" || host.ends_with(".muse.ai") {
                    let _ = wv.navigate(u);
                  }
                }
              }
            }
          }
          tokio::time::sleep(Duration::from_millis(700)).await;
        } else {
          tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let mut html_obj = json!({});
        for attempt in 0..8 {
          if let Some(o) = Self::eval_json(&wv, muse_scripts::RELAY_CAPTURE_SPACE_HTML_JS).await {
            html_obj = o;
            let tlen = html_obj.get("textLen").and_then(|v| v.as_u64()).unwrap_or(0);
            if tlen >= 25 && attempt >= 1 {
              break;
            }
          }
          if attempt < 7 {
            tokio::time::sleep(Duration::from_millis(450)).await;
          }
        }
        let view_obj = Self::eval_json(&wv, muse_scripts::RELAY_READ_SECTION_VIEW_JS)
          .await
          .unwrap_or_else(|| json!({}));
        let chat_obj = Self::eval_json(&wv, muse_scripts::RELAY_READ_CHAT_JS)
          .await
          .unwrap_or_else(|| json!({}));
        let url_str = wv.url().ok().map(|u| u.to_string()).unwrap_or_else(|| "https://muse.ai/".into());
        let title_str = label_txt
          .or_else(|| view_obj.get("title").and_then(|v| v.as_str()))
          .unwrap_or("空间");
        let summary_str = html_obj
          .get("summaryText")
          .and_then(|v| v.as_str())
          .filter(|s| !s.is_empty())
          .or_else(|| view_obj.get("summaryText").and_then(|v| v.as_str()))
          .unwrap_or("");
        Ok(json!({
          "accountId": acc_id,
          "title": title_str,
          "url": view_obj.get("url").and_then(|v| v.as_str()).unwrap_or(&url_str),
          "tabs": view_obj.get("tabs").cloned().unwrap_or_else(|| json!([])),
          "items": view_obj.get("items").cloned().unwrap_or_else(|| json!([])),
          "actions": view_obj.get("actions").cloned().unwrap_or_else(|| json!([])),
          "summaryText": summary_str,
          "spaceHtml": html_obj.get("html").and_then(|v| v.as_str()).unwrap_or(""),
          "spaceCss": html_obj.get("css").and_then(|v| v.as_str()).unwrap_or(""),
          "spaceLinks": html_obj.get("links").cloned().unwrap_or_else(|| json!([])),
          "spaceBaseUrl": html_obj.get("baseUrl").and_then(|v| v.as_str()).unwrap_or(&url_str),
          "spaceHtmlClass": html_obj.get("htmlClass").and_then(|v| v.as_str()).unwrap_or(""),
          "spaceHtmlTheme": html_obj.get("htmlTheme").and_then(|v| v.as_str()).unwrap_or(""),
          "spaceHtmlStyle": html_obj.get("htmlStyle").and_then(|v| v.as_str()).unwrap_or(""),
          "spaceIsFullDoc": html_obj.get("isFullDoc").and_then(|v| v.as_bool()).unwrap_or(false),
          "visibleTextLen": html_obj.get("visibleTextLen").and_then(|v| v.as_u64()).unwrap_or(0),
          "spaceBg": html_obj.get("bodyBg").and_then(|v| v.as_str()).unwrap_or(""),
          "spaceColor": html_obj.get("bodyColor").and_then(|v| v.as_str()).unwrap_or(""),
          "spaceSource": html_obj.get("sourceKind").and_then(|v| v.as_str()).unwrap_or("main"),
          "hasIframe": view_obj.get("hasIframe").and_then(|v| v.as_bool()).unwrap_or(false),
          "hasCrossOriginIframe": view_obj.get("hasCrossOriginIframe").and_then(|v| v.as_bool()).unwrap_or(false),
          "cropRect": view_obj.get("cropRect").cloned().unwrap_or(serde_json::Value::Null),
          "hasComposer": chat_obj.get("hasComposer").and_then(|v| v.as_bool()).unwrap_or(false),
          "isGenerating": chat_obj.get("isGenerating").and_then(|v| v.as_bool()).unwrap_or(false),
          "messages": chat_obj.get("messages").cloned().unwrap_or_else(|| json!([])),
        }))
      }

      "relay.interactSpace" => {
        let acc_id = params.get("accountId").and_then(|v| v.as_str()).ok_or("缺少 accountId")?;
        let action = params.get("action").and_then(|v| v.as_str()).unwrap_or("refresh").to_lowercase();
        let wv_label = self.ensure_account_view(app, acc_id, false).await?;
        let wv = app.get_webview(&wv_label).ok_or("账号视图不可用")?;
        let crop = params.get("cropRect");
        let cx = crop.and_then(|c| c.get("x")).and_then(|v| v.as_f64()).unwrap_or(0.0);
        let cy = crop.and_then(|c| c.get("y")).and_then(|v| v.as_f64()).unwrap_or(0.0);
        let cw = crop.and_then(|c| c.get("w")).and_then(|v| v.as_f64()).unwrap_or(900.0);
        let ch = crop.and_then(|c| c.get("h")).and_then(|v| v.as_f64()).unwrap_or(700.0);
        if action == "clickact" {
          let act_id = params.get("actId").and_then(|v| v.as_str()).unwrap_or("");
          let act_lbl = params.get("label").and_then(|v| v.as_str()).unwrap_or("");
          let js = muse_scripts::build_relay_click_act_js(act_id, act_lbl);
          let _ = Self::eval_json(&wv, &js).await;
          tokio::time::sleep(Duration::from_millis(600)).await;
        } else if action == "tap" {
          let rx = params.get("rx").and_then(|v| v.as_f64()).unwrap_or(0.5).clamp(0.0, 1.0);
          let ry = params.get("ry").and_then(|v| v.as_f64()).unwrap_or(0.5).clamp(0.0, 1.0);
          let js = muse_scripts::build_relay_tap_point_js(cx + rx * cw, cy + ry * ch);
          let _ = Self::eval_json(&wv, &js).await;
          tokio::time::sleep(Duration::from_millis(550)).await;
        } else if action == "scroll" {
          let dy = params.get("deltaY").and_then(|v| v.as_f64()).unwrap_or(420.0);
          let js = muse_scripts::build_relay_scroll_space_js(cx + cw * 0.5, cy + ch * 0.5, dy);
          let _ = Self::eval_json(&wv, &js).await;
          tokio::time::sleep(Duration::from_millis(350)).await;
        } else {
          tokio::time::sleep(Duration::from_millis(250)).await;
        }
        let html_obj = Self::eval_json(&wv, muse_scripts::RELAY_CAPTURE_SPACE_HTML_JS)
          .await
          .unwrap_or_else(|| json!({}));
        let view_obj = Self::eval_json(&wv, muse_scripts::RELAY_READ_SECTION_VIEW_JS)
          .await
          .unwrap_or_else(|| json!({}));
        let chat_obj = Self::eval_json(&wv, muse_scripts::RELAY_READ_CHAT_JS)
          .await
          .unwrap_or_else(|| json!({}));
        let url_str = wv.url().ok().map(|u| u.to_string()).unwrap_or_else(|| "https://muse.ai/".into());
        let title_str = params
          .get("title")
          .and_then(|v| v.as_str())
          .filter(|s| !s.trim().is_empty())
          .or_else(|| view_obj.get("title").and_then(|v| v.as_str()))
          .unwrap_or("空间");
        let summary_str = html_obj
          .get("summaryText")
          .and_then(|v| v.as_str())
          .filter(|s| !s.is_empty())
          .or_else(|| view_obj.get("summaryText").and_then(|v| v.as_str()))
          .unwrap_or("");
        Ok(json!({
          "accountId": acc_id,
          "title": title_str,
          "url": view_obj.get("url").and_then(|v| v.as_str()).unwrap_or(&url_str),
          "tabs": view_obj.get("tabs").cloned().unwrap_or_else(|| json!([])),
          "items": view_obj.get("items").cloned().unwrap_or_else(|| json!([])),
          "actions": view_obj.get("actions").cloned().unwrap_or_else(|| json!([])),
          "summaryText": summary_str,
          "spaceHtml": html_obj.get("html").and_then(|v| v.as_str()).unwrap_or(""),
          "spaceCss": html_obj.get("css").and_then(|v| v.as_str()).unwrap_or(""),
          "spaceLinks": html_obj.get("links").cloned().unwrap_or_else(|| json!([])),
          "spaceBaseUrl": html_obj.get("baseUrl").and_then(|v| v.as_str()).unwrap_or(&url_str),
          "spaceHtmlClass": html_obj.get("htmlClass").and_then(|v| v.as_str()).unwrap_or(""),
          "spaceHtmlTheme": html_obj.get("htmlTheme").and_then(|v| v.as_str()).unwrap_or(""),
          "spaceHtmlStyle": html_obj.get("htmlStyle").and_then(|v| v.as_str()).unwrap_or(""),
          "spaceIsFullDoc": html_obj.get("isFullDoc").and_then(|v| v.as_bool()).unwrap_or(false),
          "visibleTextLen": html_obj.get("visibleTextLen").and_then(|v| v.as_u64()).unwrap_or(0),
          "spaceBg": html_obj.get("bodyBg").and_then(|v| v.as_str()).unwrap_or(""),
          "spaceColor": html_obj.get("bodyColor").and_then(|v| v.as_str()).unwrap_or(""),
          "spaceSource": html_obj.get("sourceKind").and_then(|v| v.as_str()).unwrap_or("main"),
          "hasIframe": view_obj.get("hasIframe").and_then(|v| v.as_bool()).unwrap_or(false),
          "hasCrossOriginIframe": view_obj.get("hasCrossOriginIframe").and_then(|v| v.as_bool()).unwrap_or(false),
          "cropRect": view_obj.get("cropRect").cloned().unwrap_or(serde_json::Value::Null),
          "hasComposer": chat_obj.get("hasComposer").and_then(|v| v.as_bool()).unwrap_or(false),
          "isGenerating": chat_obj.get("isGenerating").and_then(|v| v.as_bool()).unwrap_or(false),
          "messages": chat_obj.get("messages").cloned().unwrap_or_else(|| json!([])),
        }))
      }

      "relay.selectThread" => {
        let acc_id = params.get("accountId").and_then(|v| v.as_str()).ok_or("缺少 accountId")?;
        let href = params.get("href").and_then(|v| v.as_str()).map(|s| s.trim()).filter(|s| !s.is_empty());
        let label_txt = params.get("label").and_then(|v| v.as_str()).map(|s| s.trim()).filter(|s| !s.is_empty());
        let wv_label = self.ensure_account_view(app, acc_id, false).await?;
        let wv = app.get_webview(&wv_label).ok_or("账号视图不可用")?;
        let click_js = muse_scripts::build_relay_click_item_js(href, label_txt);
        let mut ok_click = Self::eval_json(&wv, &click_js)
          .await
          .and_then(|v| v.get("ok").and_then(|b| b.as_bool()))
          .unwrap_or(false);
        if !ok_click {
          if let Some(op) = Self::eval_json(&wv, muse_scripts::RELAY_OPEN_SIDE_CHATS_JS).await {
            if op.get("clicked").and_then(|v| v.as_bool()) == Some(true) {
              tokio::time::sleep(Duration::from_millis(500)).await;
              ok_click = Self::eval_json(&wv, &click_js)
                .await
                .and_then(|v| v.get("ok").and_then(|b| b.as_bool()))
                .unwrap_or(false);
            }
          }
        }
        if !ok_click {
          if let Some(h) = href {
            if let Ok(u) = Url::parse(h) {
              if let Some(host) = u.host_str() {
                if host == "muse.ai" || host.ends_with(".muse.ai") {
                  let _ = wv.navigate(u);
                }
              }
            }
          }
        }
        tokio::time::sleep(Duration::from_millis(850)).await;
        let obj = Self::eval_json(&wv, muse_scripts::RELAY_READ_CHAT_JS)
          .await
          .unwrap_or_else(|| json!({}));
        let url_str = wv.url().ok().map(|u| u.to_string()).unwrap_or_else(|| "https://muse.ai/".into());
        let bot_state = self.inner.lock().await.account_bot_states.get(acc_id).cloned().unwrap_or_else(|| "idle".into());
        Ok(json!({
          "accountId": acc_id,
          "title": obj.get("title").and_then(|v| v.as_str()).unwrap_or("Muse"),
          "url": obj.get("url").and_then(|v| v.as_str()).unwrap_or(&url_str),
          "isGenerating": obj.get("isGenerating").and_then(|v| v.as_bool()).unwrap_or(bot_state == "working"),
          "hasPendingApproval": obj.get("hasPendingApproval").and_then(|v| v.as_bool()).unwrap_or(bot_state == "needs_auth"),
          "messages": obj.get("messages").cloned().unwrap_or_else(|| json!([])),
        }))
      }

      "relay.navigateSection" => {
        let acc_id = params.get("accountId").and_then(|v| v.as_str()).ok_or("缺少 accountId")?;
        let section = params.get("section").and_then(|v| v.as_str()).unwrap_or("spaces").to_lowercase();
        let custom_url = params.get("url").and_then(|v| v.as_str()).map(|s| s.trim()).filter(|s| !s.is_empty());
        let click_label = params.get("clickLabel").and_then(|v| v.as_str()).map(|s| s.trim()).filter(|s| !s.is_empty());

        if section == "focusdesktop" {
          {
            let mut st = self.inner.lock().await;
            st.active_account_id = Some(acc_id.to_string());
            st.store.last_active_account_id = Some(acc_id.to_string());
            st.active_section = "accounts".into();
          }
          let _ = self.ensure_account_view(app, acc_id, true).await;
          let _ = self.persist_and_emit(app).await;
          return Ok(json!({ "ok": true, "section": section }));
        }

        let wv_label = self.ensure_account_view(app, acc_id, false).await?;
        let wv = app.get_webview(&wv_label).ok_or("账号视图不可用")?;
        let cur_url = wv.url().ok().map(|u| u.to_string()).unwrap_or_default();
        match section.as_str() {
          "reload" => {
            let _ = Self::guarded_eval(&wv, "location.reload();");
            tokio::time::sleep(Duration::from_millis(900)).await;
          }
          "chat" => {
            let _ = Self::eval_json(&wv, muse_scripts::RELAY_CLOSE_OVERLAY_JS).await;
            if cur_url.contains("/spaces") || cur_url.contains("/settings") {
              let _ = wv.navigate(Url::parse("https://muse.ai/").unwrap());
              tokio::time::sleep(Duration::from_millis(850)).await;
            }
          }
          "spaces" => {
            let _ = Self::eval_json(&wv, muse_scripts::RELAY_CLOSE_OVERLAY_JS).await;
            if !cur_url.contains("/spaces") {
              let js = muse_scripts::build_relay_click_item_js(Some("https://muse.ai/spaces"), Some("Spaces"));
              let _ = Self::eval_json(&wv, &js).await;
              tokio::time::sleep(Duration::from_millis(900)).await;
            }
          }
          "settings" => {
            if let Some(op) = Self::eval_json(&wv, muse_scripts::RELAY_OPEN_MUSE_SETTINGS_JS).await {
              if op.get("needsSecondClick").and_then(|v| v.as_bool()) == Some(true) {
                tokio::time::sleep(Duration::from_millis(420)).await;
                let ok1 = Self::eval_json(&wv, &muse_scripts::build_relay_click_item_js(None, Some("设置")))
                  .await
                  .and_then(|v| v.get("ok").and_then(|b| b.as_bool()))
                  .unwrap_or(false);
                if !ok1 {
                  let _ = Self::eval_json(&wv, &muse_scripts::build_relay_click_item_js(None, Some("Settings"))).await;
                }
              }
            }
            tokio::time::sleep(Duration::from_millis(750)).await;
          }
          "openitem" => {
            let js = muse_scripts::build_relay_click_item_js(custom_url, click_label);
            let _ = Self::eval_json(&wv, &js).await;
            tokio::time::sleep(Duration::from_millis(700)).await;
          }
          _ => {
            if let Some(u_str) = custom_url {
              if let Ok(u) = Url::parse(u_str) {
                if let Some(host) = u.host_str() {
                  if host == "muse.ai" || host.ends_with(".muse.ai") {
                    let _ = wv.navigate(u);
                    tokio::time::sleep(Duration::from_millis(850)).await;
                  }
                }
              }
            }
          }
        }
        let view_obj = Self::eval_json(&wv, muse_scripts::RELAY_READ_SECTION_VIEW_JS)
          .await
          .unwrap_or_else(|| json!({}));
        let url_str = wv.url().ok().map(|u| u.to_string()).unwrap_or_else(|| "https://muse.ai/".into());
        Ok(json!({
          "accountId": acc_id,
          "section": section,
          "isDialog": view_obj.get("isDialog").and_then(|v| v.as_bool()).unwrap_or(false),
          "title": view_obj.get("title").and_then(|v| v.as_str()).unwrap_or("Muse"),
          "url": view_obj.get("url").and_then(|v| v.as_str()).unwrap_or(&url_str),
          "tabs": view_obj.get("tabs").cloned().unwrap_or_else(|| json!([])),
          "items": view_obj.get("items").cloned().unwrap_or_else(|| json!([])),
          "actions": view_obj.get("actions").cloned().unwrap_or_else(|| json!([])),
          "navTabs": view_obj.get("navTabs").cloned().unwrap_or_else(|| json!([])),
          "summaryText": view_obj.get("summaryText").and_then(|v| v.as_str()).unwrap_or(""),
        }))
      }

      "relay.approvePending" => {
        let acc_id = params.get("accountId").and_then(|v| v.as_str()).ok_or("缺少 accountId")?;
        let label = self
          .inner
          .lock()
          .await
          .warm_pool
          .get(acc_id)
          .map(|e| e.webview_label.clone())
          .ok_or("该账号尚未预热")?;
        let wv = app.get_webview(&label).ok_or("账号视图不可用")?;
        let obj = Self::eval_json(&wv, muse_scripts::RELAY_APPROVE_PENDING_JS)
          .await
          .unwrap_or_else(|| json!({ "ok": true, "approved": false }));
        if obj.get("approved").and_then(|v| v.as_bool()) == Some(true) {
          self.inner.lock().await.account_bot_states.insert(acc_id.to_string(), "working".into());
          self.emit_snapshot(app).await;
        }
        Ok(obj)
      }

      "relay.switchBest" => {
        let current_id = params.get("currentAccountId").and_then(|v| v.as_str()).map(String::from);
        let handoff = params.get("handoff").and_then(|v| v.as_bool()).unwrap_or(false);
        let best = {
          let st = self.inner.lock().await;
          let mut cands: Vec<MuseAccountRecord> = st
            .store
            .accounts
            .iter()
            .filter(|a| a.auth_state != "logged_out" && (!handoff || Some(a.id.as_str()) != current_id.as_deref()))
            .cloned()
            .collect();
          cands.sort_by(|a, b| {
            let qa = evaluate_account_quota(a);
            let qb = evaluate_account_quota(b);
            qa.depleted
              .cmp(&qb.depleted)
              .then(qa.tier.cmp(&qb.tier))
              .then(qa.effective_used_percent.cmp(&qb.effective_used_percent))
          });
          cands.into_iter().next().or_else(|| st.store.accounts.first().cloned())
        }
        .ok_or("暂无可用账号")?;

        if handoff {
          if let Some(src_id) = current_id {
            let src_label = self.inner.lock().await.warm_pool.get(&src_id).map(|e| e.webview_label.clone());
            if let Some(lbl) = src_label {
              if let Some(src_wv) = app.get_webview(&lbl) {
                if let Some(obj) = Self::eval_json(&src_wv, muse_scripts::RELAY_READ_CHAT_JS).await {
                  if let Some(arr) = obj.get("messages").and_then(|v| v.as_array()) {
                    let start = arr.len().saturating_sub(6);
                    let tail: Vec<String> = arr[start..]
                      .iter()
                      .map(|m| {
                        let role = if m.get("role").and_then(|v| v.as_str()) == Some("user") { "用户" } else { "Muse" };
                        let txt: String = m.get("content").and_then(|v| v.as_str()).unwrap_or("").chars().take(600).collect();
                        format!("[{role}] {txt}")
                      })
                      .collect();
                    if !tail.is_empty() {
                      let prompt = format!(
                        "以下是我在上一个账号刚聊到一半的对话背景，请直接衔接继续：\n\n{}\n\n请先确认已理解上下文，准备继续下一步。",
                        tail.join("\n")
                      );
                      if let Ok(dest_lbl) = self.ensure_account_view(app, &best.id, false).await {
                        if let Some(dest_wv) = app.get_webview(&dest_lbl) {
                          let js = muse_scripts::build_inject_composer_js(&prompt, false);
                          let _ = Self::eval_json(&dest_wv, &js).await;
                        }
                      }
                    }
                  }
                }
              }
            }
          }
        } else {
          let _ = self.ensure_account_view(app, &best.id, false).await;
        }
        Ok(json!({ "accountId": best.id, "alias": best.alias }))
      }

      "relay.getGroup" => {
        let gid = params.get("groupId").and_then(|v| v.as_str()).ok_or("缺少 groupId")?;
        let st = self.inner.lock().await;
        let g = st.store.group_chats.iter().find(|x| x.id == gid).ok_or("群聊不存在")?;
        let members: Vec<Value> = g
          .members
          .iter()
          .map(|m| {
            let name = if m.kind == "muse" {
              st.store.accounts.iter().find(|a| a.id == m.id).map(|a| a.alias.clone()).unwrap_or_else(|| "Muse".into())
            } else {
              st.store.external_agents.iter().find(|e| e.id == m.id).map(|e| e.name.clone()).unwrap_or_else(|| m.id.clone())
            };
            json!({ "kind": m.kind, "id": m.id, "name": name })
          })
          .collect();
        let start = g.messages.len().saturating_sub(80);
        let msgs: Vec<Value> = g.messages[start..]
          .iter()
          .map(|m| {
            json!({
              "id": m.id,
              "role": m.role,
              "senderName": m.sender_name,
              "content": m.content,
              "status": m.status,
              "error": m.error,
              "createdAtMs": m.created_at_ms,
            })
          })
          .collect();
        Ok(json!({
          "id": g.id,
          "name": g.name,
          "workflowMode": g.workflow_mode,
          "members": members,
          "messageCount": g.messages.len(),
          "lastPreview": "",
          "messages": msgs,
        }))
      }

      "relay.sendGroup" => {
        let gid = params.get("groupId").and_then(|v| v.as_str()).ok_or("缺少 groupId")?;
        let text = params.get("text").and_then(|v| v.as_str()).unwrap_or("").trim();
        if text.is_empty() {
          return Err("消息内容不能为空".into());
        }
        let payload = json!({ "groupId": gid, "content": text });
        let _ = Box::pin(self.dispatch(app, "sendGroupMessage", vec![payload])).await?;
        Ok(json!({ "ok": true }))
      }

      "relay.refreshQuota" => {
        let ids: Vec<String> = self.inner.lock().await.warm_pool.keys().cloned().collect();
        for id in ids {
          self.probe_account_view(app, &id).await;
        }
        Ok(json!({ "ok": true }))
      }

      _ => Err(format!("未知 Relay 指令：{method}")),
    }
  }
}

fn cookie_spec_from_native(cookie: &tauri::webview::Cookie<'_>) -> CookieSpec {
  use tauri::webview::cookie::{Expiration, SameSite};
  let domain = cookie.domain().unwrap_or("").to_string();
  let (expiration_date, session) = match cookie.expires() {
    Some(Expiration::DateTime(dt)) => (Some(dt.unix_timestamp() as f64), false),
    _ => (None, true),
  };
  CookieSpec {
    name: cookie.name().to_string(),
    value: cookie.value().to_string(),
    host_only: Some(!domain.starts_with('.')),
    domain,
    path: cookie.path().unwrap_or("/").to_string(),
    secure: cookie.secure().unwrap_or(false),
    http_only: cookie.http_only().unwrap_or(false),
    same_site: Some(
      match cookie.same_site() {
        Some(SameSite::Strict) => "strict",
        Some(SameSite::None) => "none",
        _ => "lax",
      }
      .into(),
    ),
    expiration_date,
    session: Some(session),
  }
}

fn native_cookie_from_spec(spec: &CookieSpec) -> tauri::webview::Cookie<'static> {
  use tauri::webview::cookie::{Cookie, SameSite};
  let mut builder = Cookie::build((spec.name.clone(), spec.value.clone()))
    .domain(spec.domain.clone())
    .path(if spec.path.is_empty() { "/".into() } else { spec.path.clone() })
    .secure(spec.secure)
    .http_only(spec.http_only);
  builder = match spec.same_site.as_deref() {
    Some("strict") => builder.same_site(SameSite::Strict),
    Some("none") => builder.same_site(SameSite::None),
    Some("lax") => builder.same_site(SameSite::Lax),
    _ => builder,
  };
  if spec.session != Some(true) {
    if let Some(exp) = spec.expiration_date {
      if let Ok(dt) =
        tauri::webview::cookie::time::OffsetDateTime::from_unix_timestamp(exp as i64)
      {
        builder = builder.expires(dt);
      }
    }
  }
  builder.build()
}

fn write_private_file(path: &std::path::Path, body: &[u8]) -> std::io::Result<()> {
  use std::io::Write;
  let mut options = fs::OpenOptions::new();
  options.write(true).create(true).truncate(true);
  #[cfg(unix)]
  {
    use std::os::unix::fs::OpenOptionsExt;
    options.mode(0o600);
  }
  let mut file = options.open(path)?;
  #[cfg(unix)]
  {
    // An existing file keeps its old permissions; tighten them too.
    use std::os::unix::fs::PermissionsExt;
    let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
  }
  file.write_all(body)
}

fn legacy_import_notice(lang: &str, added: usize, cookies: usize, skipped: usize) -> String {
  match (lang, skipped) {
    ("zh-CN", 0) => format!("已从旧版 Chrome 扩展迁移 {added} 个账号（{cookies} 条 Cookie）"),
    ("zh-CN", _) => {
      format!("已从旧版 Chrome 扩展迁移 {added} 个账号（{cookies} 条 Cookie），跳过 {skipped} 个重复账号")
    }
    ("id-ID", 0) => {
      format!("Memindahkan {added} akun dari ekstensi Chrome lama ({cookies} cookie)")
    }
    ("id-ID", _) => format!(
      "Memindahkan {added} akun dari ekstensi Chrome lama ({cookies} cookie), melewati {skipped} duplikat"
    ),
    (_, 0) => {
      format!("Migrated {added} account(s) from the legacy Chrome extension ({cookies} cookies)")
    }
    _ => format!(
      "Migrated {added} account(s) from the legacy Chrome extension ({cookies} cookies), skipped {skipped} duplicate(s)"
    ),
  }
}

/// Plain-text upstream error pages get at most this many automatic
/// reloads per account before the card error asks for a manual refresh.
const UPSTREAM_RETRY_MAX: u32 = 3;

/// Backoff gate for upstream-error reloads: first retry is immediate
/// (the probe already waited for the page), then 8s and 20s gaps.
/// The 5s probe loop re-checks, so no timer needs to be armed.
fn upstream_retry_due(attempts: u32, last_attempt_ms: i64, now_ms: i64) -> bool {
  let gap_ms: i64 = match attempts {
    0 => 0,
    1 => 8_000,
    2 => 20_000,
    _ => return false,
  };
  now_ms - last_attempt_ms >= gap_ms
}

#[cfg(test)]
mod tests {
  use super::{
    dispatch_allowed_for_store_health, legacy_import_notice, upstream_retry_due,
  };
  use crate::models::StoreHealth;

  #[test]
  fn legacy_notice_covers_three_languages() {
    assert!(legacy_import_notice("en-US", 2, 5, 0).contains("Migrated 2"));
    assert!(legacy_import_notice("", 2, 5, 1).contains("skipped 1"));
    assert!(legacy_import_notice("id-ID", 2, 5, 0).contains("Memindahkan 2"));
    assert!(legacy_import_notice("id-ID", 2, 5, 1).contains("melewati 1"));
    assert!(legacy_import_notice("zh-CN", 2, 5, 0).contains("迁移 2"));
    assert!(legacy_import_notice("zh-CN", 2, 5, 1).contains("跳过 1"));
  }

  #[test]
  fn upstream_retry_backoff_is_bounded() {
    assert!(upstream_retry_due(0, 0, 1_000));
    assert!(!upstream_retry_due(1, 1_000, 5_000));
    assert!(upstream_retry_due(1, 1_000, 9_000));
    assert!(!upstream_retry_due(2, 9_000, 20_000));
    assert!(upstream_retry_due(2, 9_000, 29_000));
    assert!(!upstream_retry_due(3, 29_000, 999_000));
  }
  // ---- Batch 1 revision item 3: recovery read-only dispatch gate ----

  #[test]
  fn read_only_gate_rejects_mutations_and_allows_reads() {
    let health = StoreHealth::recovery_read_only();
    for method in [
      "getSnapshot",
      "scanScheduledTasks",
      "readActiveMuseLatestReply",
      "readAccountLatestReply",
      "setSection",
      "setModalOpen",
      "setSidebarCollapsed",
      "startWindowDrag",
      "toggleWindowZoom",
      "setMiniMode",
      "setSplitView",
      "setActiveMuseZoom",
      "selectGroupChat",
      "selectTeam",
      "reloadActiveMuse",
      "navigateActiveMuse",
      "copyActiveMuseUrl",
      "openExternalUrl",
      "openBlockedNavigation",
      "revealDownload",
      "checkForUpdates",
      "testProxy",
      "testRelayEndpoint",
      "relay.snapshot",
      "relay.getChat",
      "relay.listThreads",
      "relay.listSpaces",
      "relay.getGroup",
    ] {
      assert!(
        dispatch_allowed_for_store_health(&health, method),
        "read method {method} must pass in recovery read-only"
      );
    }
    for method in [
      // Store mutations / persistence.
      "createAccount",
      "selectAccount",
      "updateAccount",
      "deleteAccount",
      "setUiLanguage",
      "updateSettings",
      "createTeam",
      "updateTeam",
      "deleteTeam",
      "sendTeamMessage",
      "deleteTeamMessage",
      "toggleTeamReaction",
      "retryTeamMessage",
      "createGroupChat",
      "deleteGroupChat",
      "sendGroupMessage",
      "upsertSkill",
      "scanLocalSkillsFolder",
      "togglePlugin",
      "installCustomPlugin",
      "updateRelayConfig",
      "resetRelaySecrets",
      // Sends / injects / network writes.
      "injectTextToActiveMuse",
      "injectTextToAccount",
      "runPluginWebhook",
      "pushWebDav",
      "pullWebDav",
      // Look-alikes that secretly write or destroy state.
      "refreshAccountQuota",
      "freeBackgroundMemory",
      "copyAccountCookies",
      "cancelDownload",
      "clearFinishedDownloads",
      "testWebDav",
      // File writes / secret reads / installs / imports.
      "exportEncryptedBackup",
      "importEncryptedBackup",
      "exportAllCookies",
      "importPlainBackup",
      "exportActiveConversation",
      "exportSkillMarkdown",
      "installUpdate",
      // Relay mutations must not bypass the gate.
      "relay.sendChat",
      "relay.newChat",
      "relay.approvePending",
      "relay.switchBest",
      "relay.sendGroup",
      "relay.refreshQuota",
      "relay.navigateSection",
      // Unknown methods fail closed.
      "noSuchMethod",
      "",
    ] {
      assert!(
        !dispatch_allowed_for_store_health(&health, method),
        "mutating method {method} must be rejected in recovery read-only"
      );
    }
  }

  #[test]
  fn read_only_gate_allows_everything_when_store_is_healthy() {
    for health in [
      StoreHealth::ok(),
      StoreHealth::recovered_from_backup(),
      // save_error keeps can_persist=true so a retry can persist.
      StoreHealth::save_error(),
    ] {
      for method in [
        "getSnapshot",
        "createTeam",
        "sendTeamMessage",
        "deleteTeam",
        "importEncryptedBackup",
        "installUpdate",
        "relay.sendChat",
        // Unknown methods pass the gate and fail as unknown later.
        "noSuchMethod",
      ] {
        assert!(
          dispatch_allowed_for_store_health(&health, method),
          "{method} must pass when status={}",
          health.status
        );
      }
    }
  }

  #[test]
  fn read_only_gate_fails_closed_on_inconsistent_health() {
    // can_persist=false alone gates, even with a non-recovery status.
    let mut health = StoreHealth::ok();
    health.can_persist = false;
    assert!(!dispatch_allowed_for_store_health(&health, "createTeam"));
    assert!(dispatch_allowed_for_store_health(&health, "getSnapshot"));
    // recovery_read_only status alone gates, even if can_persist lies.
    let mut health = StoreHealth::recovery_read_only();
    health.can_persist = true;
    assert!(!dispatch_allowed_for_store_health(&health, "createTeam"));
    assert!(dispatch_allowed_for_store_health(&health, "getSnapshot"));
  }

}
