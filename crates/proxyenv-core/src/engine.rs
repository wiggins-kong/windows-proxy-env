//! Port of `src/ProxyEnv.App/Core/ProxyEngine.cs` (1:1 semantics, byte-compatible config.json / state.json).
//! Owner: Task T2 (engine). Public types & signatures are FROZEN.

mod json;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0};
use windows::Win32::Security::Cryptography::{BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG};
use windows::Win32::Storage::FileSystem::GetFullPathNameW;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};

use crate::config::{EnvValue, EnvValueKind, ProxyConfig, SecretMask};
use crate::platform::{
    upper_invariant, AppRuntimeOptions, DpapiProtector, EnvironmentBroadcaster, EnvironmentStore,
    FileStore, LockedEnvironmentStore, LockedFileStore, NullEnvironmentBroadcaster,
    PhysicalFileStore, Protector, RegistryEnvironmentStore, WindowsEnvironmentBroadcaster,
};

use json::{
    parse_config_dto, parse_credentials_dto, parse_journal_dto, parse_journal_revision_quiet,
    serialize_config, serialize_credentials, serialize_journal, ConfigDto, CredentialsDto,
    JournalDto, PendingDto, RawMap, StoredValueDto,
};

pub const PROXY_NAMES: [&str; 4] = ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictMode {
    Fail,
    Overwrite,
    KeepExternal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyStatus {
    Success,
    InvalidConfig,
    Conflict,
    ConcurrentModified,
    Busy,
    CorruptedConfig,
    CorruptedState,
    RecoveryRequired,
    UnsupportedType,
    Failed,
    RollbackFailed,
}

#[derive(Clone, PartialEq, Eq)]
pub struct ConflictItem {
    pub name: String,
    pub expected_current: EnvValue,
}

pub struct ConflictToken {
    pub items: Vec<ConflictItem>,
}

impl Clone for ConflictToken {
    fn clone(&self) -> Self { Self { items: self.items.clone() } }
}

impl std::fmt::Debug for ConflictToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ConflictToken(items={})", self.items.len())
    }
}

#[derive(Debug, Clone)]
pub struct ApplyResult {
    pub status: ApplyStatus,
    pub message: String,
    pub variables: Vec<String>,
    pub env_mutations: i32,
    pub rolled_back: bool,
    pub token: Option<ConflictToken>,
}

impl ApplyResult {
    pub fn is_success(&self) -> bool { self.status == ApplyStatus::Success }
}

#[derive(Debug, Clone)]
pub struct VariableView {
    pub name: String,
    pub current_display: String,
    pub kind_label: String,
    pub managed_by_us: bool,
    pub externally_changed: bool,
    pub target_display: String,
    pub would_write: bool,
}

#[derive(Debug, Clone)]
pub struct EngineView {
    pub saved_config: ProxyConfig,
    pub has_saved_config: bool,
    pub config_corrupted: bool,
    pub config_warning: Option<String>,
    pub state_corrupted: bool,
    pub state_warning: Option<String>,
    pub needs_recovery: bool,
    pub owned: bool,
    pub has_external_changes: bool,
    pub proxy_active_in_env: bool,
    pub revision: i64,
    pub variables: Vec<VariableView>,
    pub actionable_conflicts: Vec<String>,
    pub unsupported_type_vars: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct EngineOptions {
    pub lock_timeout_ms: Option<u64>,
}

pub struct ProxyEngine {
    // `gate` guards `expected_revision` and serializes in-process operations (C# reentrant `gate` Monitor).
    // `mutex_handle` stores the Win32 HANDLE as isize so ProxyEngine is Send + Sync.
    pub(crate) inner: ReentrantGate,
    pub(crate) mutex_handle: isize,
    pub(crate) mutex_name: String,
    pub(crate) lock_timeout_ms: u64,
    pub(crate) data_dir: PathBuf,
    pub(crate) config_path: PathBuf,
    pub(crate) state_path: PathBuf,
    #[allow(dead_code)]
    pub(crate) env_sub_key: String,
    pub(crate) env: Box<dyn EnvironmentStore>,
    pub(crate) broadcaster: Box<dyn EnvironmentBroadcaster>,
    pub(crate) protector: Box<dyn Protector>,
    pub(crate) files: Box<dyn FileStore>,
    pub(crate) expected_revision: Mutex<i64>,
}

/// Factory matching `MainWindow` construction (lines 65-69): locked stores when `configuration_error`
/// is set; `NullEnvironmentBroadcaster` when locked or isolated; otherwise physical HKCU/file/DPAPI/broadcast.
pub fn build_engine_for_runtime(options: &AppRuntimeOptions) -> ProxyEngine {
    if options.configuration_error.is_some() {
        ProxyEngine::new(
            Box::new(LockedEnvironmentStore),
            Box::new(NullEnvironmentBroadcaster),
            Box::new(DpapiProtector::new()),
            Box::new(LockedFileStore),
            options.data_dir.clone(),
            &options.env_sub_key,
            EngineOptions::default(),
        )
    } else {
        ProxyEngine::new(
            Box::new(RegistryEnvironmentStore::new(&options.env_sub_key).expect("validated subkey")),
            if options.is_isolated { Box::new(NullEnvironmentBroadcaster) } else { Box::new(WindowsEnvironmentBroadcaster) },
            Box::new(DpapiProtector::new()),
            Box::new(PhysicalFileStore::new()),
            options.data_dir.clone(),
            &options.env_sub_key,
            EngineOptions::default(),
        )
    }
}

impl ProxyEngine {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        env: Box<dyn EnvironmentStore>,
        broadcaster: Box<dyn EnvironmentBroadcaster>,
        protector: Box<dyn Protector>,
        files: Box<dyn FileStore>,
        data_dir: PathBuf,
        env_sub_key: &str,
        options: EngineOptions,
    ) -> Self {
        let data_dir = full_path(&data_dir);
        let config_path = data_dir.join("config.json");
        let state_path = data_dir.join("state.json");
        // C# string.ToUpperInvariant() is simple per-scalar uppercase ('ß' and 'ı' unchanged),
        // NOT Rust str::to_uppercase ('ß' -> "SS"). Using mismatched casing breaks cross-process mutex sharing.
        let dir_cow = data_dir.to_string_lossy();
        let dir_upper = upper_invariant(dir_cow.trim_end_matches('\\'));
        let key_upper = upper_invariant(env_sub_key);
        let hash_input = format!("{dir_upper}|{key_upper}");
        let digest = Sha256::digest(hash_input.as_bytes());
        let mut hex = String::with_capacity(24);
        for b in &digest[..12] {
            hex.push_str(&format!("{b:02X}"));
        }
        let mutex_name = format!("Local\\ProxyEnv2_{hex}");
        let wide: Vec<u16> = mutex_name.encode_utf16().chain(std::iter::once(0)).collect();
        let handle = unsafe { CreateMutexW(None, false, PCWSTR(wide.as_ptr())) }
            .expect("failed to create/open named engine mutex");

        let engine = Self {
            inner: ReentrantGate::new(),
            mutex_handle: handle.0 as isize,
            mutex_name,
            lock_timeout_ms: options.lock_timeout_ms.unwrap_or(5000),
            data_dir,
            config_path,
            state_path,
            env_sub_key: env_sub_key.to_string(),
            env,
            broadcaster,
            protector,
            files,
            expected_revision: Mutex::new(0),
        };

        {
            let _gate = engine.lock_inner();
            if let Some(_guard) = engine.acquire_named() {
                let rev = engine.load_journal().map(|j| j.revision).unwrap_or(0);
                engine.set_expected_revision(rev);
            } else {
                let rev = engine.try_read_journal_revision_quietly();
                engine.set_expected_revision(rev);
            }
        }
        engine
    }

    pub fn mutex_name(&self) -> &str { &self.mutex_name }
    pub fn get_saved_or_default(&self) -> ProxyConfig { self.refresh(None).saved_config }

    pub fn refresh(&self, draft_override: Option<&ProxyConfig>) -> EngineView {
        self.view_under_lock(draft_override, false)
    }

    pub fn reload_saved(&self, draft_override: Option<&ProxyConfig>) -> EngineView {
        self.view_under_lock(draft_override, true)
    }

    pub fn apply(
        &self,
        draft: &ProxyConfig,
        conflict_mode: ConflictMode,
        confirm_config_backup: bool,
        allow_concurrent_overwrite: bool,
        confirmed_conflict: Option<&ConflictToken>,
    ) -> ApplyResult {
        if !draft.is_valid() {
            return simple_result(
                ApplyStatus::InvalidConfig,
                "草稿配置无效，请检查代理地址、端口、直连清单或认证用户名。",
            );
        }

        let _gate = self.lock_inner();
        let Some(_mutex_guard) = self.acquire_named() else {
            return busy_result();
        };

        let journal = match self.load_journal() {
            Ok(j) => j,
            Err(_) => {
                return simple_result(
                    ApplyStatus::CorruptedState,
                    "状态/快照文件损坏，已拒绝修改环境变量。请先备份损坏的状态文件并确认当前环境。",
                );
            }
        };
        if journal.pending.is_some() {
            return simple_result(
                ApplyStatus::RecoveryRequired,
                "存在上次未完成的环境更改，请先点击「立即恢复」完成回滚，再应用新配置。",
            );
        }
        if !allow_concurrent_overwrite && journal.revision != self.get_expected_revision() {
            return simple_result(
                ApplyStatus::ConcurrentModified,
                "检测到另一个应用实例已修改状态或配置。请点「放弃更改」或重新加载后再应用。",
            );
        }

        let cfg = self.load_config();
        if cfg.corrupted && !confirm_config_backup {
            return simple_result(
                ApplyStatus::CorruptedConfig,
                "配置文件已损坏，未执行覆盖。确认后应用会先将原文件备份为 .corrupt-时间.bak。",
            );
        }

        let mut cur: CurMap = BTreeMap::new();
        for name in PROXY_NAMES {
            match self.env.read(name) {
                Ok(v) => {
                    cur.insert(name.to_string(), v);
                }
                Err(_) => {
                    return simple_result(
                        ApplyStatus::Failed,
                        "读取当前用户环境变量失败，未做任何修改。请稍后重试。",
                    );
                }
            }
        }

        let plan = compute_plan(draft, &journal, &cur, conflict_mode);
        if !plan.unsupported_names.is_empty() {
            let items: Vec<String> = plan
                .unsupported_names
                .iter()
                .map(|n| format!("{}（{}）", n, cur[n].kind_label()))
                .collect();
            return ApplyResult {
                status: ApplyStatus::UnsupportedType,
                message: format!(
                    "以下变量不是字符串类型（仅支持 REG_SZ / REG_EXPAND_SZ），无法安全备份恢复，已拒绝启用/更新：{}。如需清理本应用接管的其余变量，可切换总开关为关闭后点「应用停用」（非字符串外部值会被保留）。",
                    items.join("、")
                ),
                variables: plan.unsupported_names.clone(),
                env_mutations: 0,
                rolled_back: false,
                token: None,
            };
        }

        let current_conflicts = build_conflict_items(&plan, &cur);
        if draft.enabled && conflict_mode == ConflictMode::Fail && !current_conflicts.is_empty() {
            let names: Vec<String> = current_conflicts.iter().map(|i| i.name.clone()).collect();
            return ApplyResult {
                status: ApplyStatus::Conflict,
                message: format!(
                    "以下变量在本应用接管后被外部修改：{}。请选择保留外部值、覆盖外部修改或取消。",
                    names.join("、")
                ),
                variables: names,
                env_mutations: 0,
                rolled_back: false,
                token: Some(ConflictToken { items: current_conflicts }),
            };
        }

        if draft.enabled && conflict_mode != ConflictMode::Fail {
            if confirmed_conflict.is_none() && !current_conflicts.is_empty() {
                let names: Vec<String> = current_conflicts.iter().map(|i| i.name.clone()).collect();
                return ApplyResult {
                    status: ApplyStatus::Conflict,
                    message: format!(
                        "覆盖或保留外部值必须基于当前冲突快照确认。请确认以下变量：{}",
                        names.join("、")
                    ),
                    variables: names,
                    env_mutations: 0,
                    rolled_back: false,
                    token: Some(ConflictToken { items: current_conflicts }),
                };
            }

            if let Some(token) = confirmed_conflict {
                if !conflict_token_matches(token, &current_conflicts) {
                    let names: Vec<String> = current_conflicts.iter().map(|i| i.name.clone()).collect();
                    let names_text = if names.is_empty() {
                        "（冲突已变化）".to_string()
                    } else {
                        names.join("、")
                    };
                    return ApplyResult {
                        status: ApplyStatus::Conflict,
                        message: format!(
                            "等待确认期间外部冲突的变量集合或数值已变化，未执行写入、未覆盖任何未确认值。最新涉及变量：{names_text}。"
                        ),
                        variables: names,
                        env_mutations: 0,
                        rolled_back: false,
                        token: Some(ConflictToken { items: current_conflicts }),
                    };
                }
            }
        }

        let env_work = !plan.planned.is_empty();
        let ownership_change = journal.owned != plan.next_owned
            || journal.last_written != plan.next_last_written
            || journal.snapshot != plan.next_snapshot;
        let config_dirty = !cfg.exists || cfg.corrupted || cfg.config.as_ref() != Some(draft);

        if !env_work && !ownership_change && !config_dirty {
            self.set_expected_revision(journal.revision);
            return simple_result(ApplyStatus::Success, "配置与环境变量均已一致，无需写入。");
        }

        // Reserve headroom for pending transaction revision before writing Phase A journal:
        // starting revision must satisfy checked_add(2) (<= i64::MAX - 2). Prevents creating a
        // Pending at i64::MAX whose later recovery would need MAX+1.
        if journal.revision.checked_add(2).is_none() {
            return simple_result(
                ApplyStatus::Failed,
                "修订号已达安全上限，无法开启新的更改事务，未修改环境变量。",
            );
        }
        let next_revision = journal.revision + 1;
        let backup_full_path: Option<PathBuf> = if cfg.corrupted {
            // Never pick a backup name that already exists on disk; if all 100 candidates collide,
            // fail cleanly BEFORE writing any Phase A pending journal or touching config.json/env.
            let mut chosen: Option<PathBuf> = None;
            for _ in 0..100 {
                let candidate = self.data_dir.join(format!(
                    "config.json.corrupt-{}-{}.bak",
                    local_timestamp(),
                    random_hex6()
                ));
                if !self.files.exists(&candidate) {
                    chosen = Some(candidate);
                    break;
                }
            }
            let Some(chosen_path) = chosen else {
                return simple_result(
                    ApplyStatus::Failed,
                    "无法分配唯一的配置备份文件名（候选名称均被占用），未写入恢复日志或修改任何文件与环境变量。",
                );
            };
            Some(chosen_path)
        } else {
            None
        };

        let mut pending = PendingData {
            pre_batch: plan.pre_batch.clone(),
            planned: plan.planned.clone(),
            attempted_items: BTreeSet::new(),
            had_previous_config: cfg.exists && !cfg.corrupted && cfg.config.is_some(),
            previous_config: cfg.raw_dto.clone(),
            backup_name: backup_full_path.as_ref().and_then(|p| {
                p.file_name().map(|s| s.to_string_lossy().into_owned())
            }),
        };

        let mut phase_a_journal = journal.clone();
        phase_a_journal.revision = next_revision;
        phase_a_journal.pending = Some(pending.clone());
        if let Err(ex) = self.save_journal(&phase_a_journal) {
            return ApplyResult {
                status: ApplyStatus::Failed,
                message: format!(
                    "写入前保存恢复快照失败，未修改任何环境变量（{}）。请检查磁盘空间与目录权限后重试。",
                    ex.type_name()
                ),
                variables: Vec::new(),
                env_mutations: 0,
                rolled_back: false,
                token: None,
            };
        }

        let mut mutations: i32 = 0;
        let mut config_replaced = false;
        // Only true once THIS batch successfully moved config.json into our fresh backup path.
        let mut config_moved_to_backup = false;
        let mut written_names: BTreeSet<String> = BTreeSet::new();

        let run_result: EngResult<()> = (|| {
            for name in PROXY_NAMES {
                let Some(target) = plan.planned.get(name) else { continue };
                let current_now = self.env.read(name).map_err(io_eng_err)?;
                let pre = plan.pre_batch.get(name).cloned().unwrap_or_else(EnvValue::missing);
                if current_now != pre {
                    return Err(EngineError::ExternalAbort(name.to_string()));
                }

                pending.attempted_items.insert(name.to_string());
                phase_a_journal.pending = Some(pending.clone());
                if let Err(ex) = self.save_journal(&phase_a_journal) {
                    pending.attempted_items.remove(name);
                    return Err(ex);
                }

                self.apply_env_value(name, target)?;
                written_names.insert(name.to_string());
                mutations += 1;
            }

            if let Some(bak) = &backup_full_path {
                let bak_preexisting = self.files.exists(bak);
                match self.files.move_file(&self.config_path, bak) {
                    Ok(()) => {
                        config_moved_to_backup = true;
                    }
                    Err(move_err) => {
                        // Move failed leaving original config.json in place -> flag stays false so
                        // rollback never touches config.json nor any pre-existing .bak.
                        // Only a move that physically completed on disk and threw afterwards
                        // (fault-injection wrapper AfterMove on a fresh non-existing backup name
                        // where config.json is now absent and only our .bak holds it) restores.
                        if !bak_preexisting
                            && !self.files.exists(&self.config_path)
                            && self.files.exists(bak)
                        {
                            config_moved_to_backup = true;
                        }
                        return Err(io_eng_err(move_err));
                    }
                }
            }
            self.write_config(draft)?;
            config_replaced = true;

            let final_journal = LoadedJournal {
                revision: next_revision,
                owned: plan.next_owned,
                snapshot: plan.next_snapshot.clone(),
                last_written: plan.next_last_written.clone(),
                pending: None,
            };
            self.save_journal(&final_journal)?;
            Ok(())
        })();

        match run_result {
            Ok(()) => {
                self.set_expected_revision(next_revision);
                if mutations > 0 {
                    self.safe_broadcast();
                }

                let mut notes: Vec<String> = Vec::new();
                if !draft.enabled {
                    notes.push("已停用并恢复仍由本应用控制的变量原值，通道配置已保留".to_string());
                    if !plan.preserved_external.is_empty() {
                        notes.push(format!("外部修改已保留（{}）", plan.preserved_external.join("、")));
                    }
                } else {
                    notes.push(
                        if env_work {
                            "已写入环境变量并广播一次"
                        } else {
                            "已更新接管记录（无差异变量未重写）"
                        }
                        .to_string(),
                    );
                    if !plan.preserved_external.is_empty() {
                        notes.push(format!("已跳过保留外部值（{}）", plan.preserved_external.join("、")));
                    }
                    if draft.auth {
                        notes.push("含认证的 URL 已写入用户环境，同用户进程仍可读取".to_string());
                    }
                }
                if let Some(bak) = &backup_full_path {
                    if let Some(fname) = bak.file_name() {
                        notes.push(format!("损坏的原配置已备份为 {}", fname.to_string_lossy()));
                    }
                }
                let success_note = if !env_work && !ownership_change {
                    "已保存配置；当前环境变量无需改动".to_string()
                } else {
                    notes.join("；")
                };
                return ApplyResult {
                    status: ApplyStatus::Success,
                    message: format!("{success_note}。"),
                    variables: plan.preserved_external.clone(),
                    env_mutations: mutations,
                    rolled_back: false,
                    token: None,
                };
            }
            Err(ex) => {
                let mut failed_rollback: Vec<String> = Vec::new();
                let mut preserved_external: Vec<String> = Vec::new();
                let env_ok = self.try_restore_pre_batch(
                    &plan.pre_batch,
                    &plan.planned,
                    Some(&written_names),
                    &mut mutations,
                    &mut failed_rollback,
                    &mut preserved_external,
                );
                let config_ok = self.restore_previous_config(
                    backup_full_path.as_deref(),
                    config_moved_to_backup,
                    config_replaced,
                    &pending,
                );
                let mut clean_saved = false;
                if env_ok && config_ok {
                    let mut clean_journal = journal.clone();
                    clean_journal.revision = next_revision;
                    clean_journal.pending = None;
                    if self.save_journal(&clean_journal).is_ok() {
                        clean_saved = true;
                        self.set_expected_revision(next_revision);
                    }
                }

                if mutations > 0 {
                    self.safe_broadcast();
                }
                self.set_expected_revision(self.try_read_journal_revision_quietly());

                if let EngineError::ExternalAbort(race_var) = &ex {
                    let mut var_list_vec: Vec<String> = Vec::new();
                    for v in std::iter::once(race_var).chain(failed_rollback.iter()) {
                        if !var_list_vec.contains(v) {
                            var_list_vec.push(v.clone());
                        }
                    }
                    let var_list = if !var_list_vec.is_empty() {
                        var_list_vec.join("、")
                    } else {
                        race_var.clone()
                    };
                    if env_ok && config_ok {
                        let suffix = if clean_saved {
                            ""
                        } else {
                            "恢复记录仍保留，可点击「立即恢复」收尾。"
                        };
                        return ApplyResult {
                            status: ApplyStatus::Failed,
                            message: format!(
                                "检测到外部并发修改（变量：{race_var}），已终止本批次、保留外部改动并回滚本进程已写入的项。{suffix}"
                            ),
                            variables: vec![race_var.clone()],
                            env_mutations: mutations,
                            rolled_back: true,
                            token: None,
                        };
                    }
                    return ApplyResult {
                        status: ApplyStatus::RollbackFailed,
                        message: format!(
                            "检测到外部并发修改（变量：{race_var}）后回滚未完成（涉及变量：{var_list}）。恢复信息已保留，请点击「立即恢复」。"
                        ),
                        variables: if !failed_rollback.is_empty() {
                            failed_rollback.clone()
                        } else {
                            vec![race_var.clone()]
                        },
                        env_mutations: mutations,
                        rolled_back: false,
                        token: None,
                    };
                }

                if env_ok && config_ok {
                    let suffix = if clean_saved {
                        ""
                    } else {
                        "恢复记录仍保留，可点击「立即恢复」完成收尾。"
                    };
                    return ApplyResult {
                        status: ApplyStatus::Failed,
                        message: format!(
                            "更改未完成，已回滚环境变量与配置（{}）。{suffix}",
                            ex.type_name()
                        ),
                        variables: failed_rollback,
                        env_mutations: mutations,
                        rolled_back: true,
                        token: None,
                    };
                }

                let vars_part = if !failed_rollback.is_empty() {
                    format!("（涉及变量：{}）", failed_rollback.join("、"))
                } else {
                    String::new()
                };
                ApplyResult {
                    status: ApplyStatus::RollbackFailed,
                    message: format!(
                        "更改失败且部分回滚未完成{vars_part}。恢复信息已完整保留，请点击「立即恢复」重试。"
                    ),
                    variables: failed_rollback,
                    env_mutations: mutations,
                    rolled_back: false,
                    token: None,
                }
            }
        }
    }

    pub fn recover_pending(&self) -> ApplyResult {
        let _gate = self.lock_inner();
        let Some(_mutex_guard) = self.acquire_named() else {
            return busy_result();
        };

        let journal = match self.load_journal() {
            Ok(j) => j,
            Err(_) => {
                return simple_result(
                    ApplyStatus::CorruptedState,
                    "状态文件损坏，无法执行恢复；请先备份损坏的状态文件。",
                );
            }
        };
        let Some(pending) = journal.pending.clone() else {
            self.set_expected_revision(journal.revision);
            return simple_result(ApplyStatus::Success, "当前没有需要恢复的环境更改。");
        };

        // Revision commit uses saturating_add(1) (monotonic non-decreasing, never wraps negative) so
        // even a valid Pending already persisted at i64::MAX can be recovered to completion.
        let next_rev = journal.revision.saturating_add(1);

        let mut mutations: i32 = 0;
        let mut failed: Vec<String> = Vec::new();
        let mut preserved: Vec<String> = Vec::new();
        let env_ok = self.try_restore_pre_batch(
            &pending.pre_batch,
            &pending.planned,
            Some(&pending.attempted_items),
            &mut mutations,
            &mut failed,
            &mut preserved,
        );

        let config_ok: bool = (|| -> EngResult<()> {
            if let Some(backup_name) = &pending.backup_name {
                let bak = self.resolve_backup_path(Some(backup_name)).ok_or(EngineError::Format)?;
                // Pure read-only parse of current config.json with LoadConfig rules (never renames/writes).
                let cur_cfg = self.load_config_at(&self.config_path);
                if let Some(prev) = &pending.previous_config {
                    // ConfigMatchesDto(current, previousConfig) uses the already-decrypted credentials on
                    // previous_config (populated during LoadJournal) and current ProxyConfig fields.
                    if !cur_cfg.corrupted && config_matches_dto(cur_cfg.config.as_ref(), prev) {
                        // 1a: Original config is still untouched at configPath (Move never happened or was
                        // already undone). Do NOT delete/rewrite config.json and do NOT move .bak.
                    } else {
                        // 1b: Only use .bak if it exists AND parses to ConfigMatchesDto(bak_cfg, previousConfig).
                        let bak_matches = self.files.exists(&bak) && {
                            let bak_cfg = self.load_config_at(&bak);
                            !bak_cfg.corrupted && config_matches_dto(bak_cfg.config.as_ref(), prev)
                        };
                        if bak_matches {
                            // Atomic write-back of .bak content: never Delete(config.json) before a fallible Move.
                            self.restore_config_from_backup(&bak)?;
                        } else {
                            // .bak missing or foreign/not matching previousConfig: atomically write previousConfig DTO.
                            // Never touch or move a foreign .bak into config.json.
                            self.write_config_dto(prev)?;
                        }
                    }
                } else if pending.had_previous_config {
                    // LoadJournal guarantees HadPreviousConfig => PreviousConfig != null (defensive fallback).
                    return Err(EngineError::Format);
                } else {
                    // !HadPreviousConfig && previous_config == None: original config.json was corrupted JSON,
                    // so raw original bytes live only on disk (cannot be represented as previousConfig DTO).
                    let cur_exists = self.files.exists(&self.config_path);
                    if cur_exists && cur_cfg.corrupted {
                        // Original config.json still sits at configPath un-moved (crash BEFORE Move):
                        // never delete/overwrite original bytes, leave external same-name .bak untouched.
                    } else if self.files.exists(&bak) {
                        // Crash AFTER Move: restore raw .bak bytes via atomic write, never Delete+Move on config.json.
                        self.restore_config_from_backup(&bak)?;
                    }
                    // If .bak does not exist: C# leaves files untouched (configOk stays true).
                }
            } else if pending.had_previous_config && pending.previous_config.is_some() {
                let prev = pending.previous_config.as_ref().unwrap();
                let existing = self.load_config();
                if existing.corrupted || !config_matches_dto(existing.config.as_ref(), prev) {
                    self.write_config_dto(prev)?;
                }
            } else if self.files.exists(&self.config_path) {
                self.files.delete(&self.config_path).map_err(io_eng_err)?;
            }
            Ok(())
        })()
        .is_ok();

        if mutations > 0 {
            self.safe_broadcast();
        }

        if env_ok && config_ok {
            let mut clean_journal = journal.clone();
            clean_journal.revision = next_rev;
            clean_journal.pending = None;
            return match self.save_journal(&clean_journal) {
                Ok(()) => {
                    self.set_expected_revision(next_rev);
                    let mut msg = if mutations > 0 {
                        "已完成恢复：环境变量已回滚到更改前状态并广播一次，原配置已恢复。".to_string()
                    } else {
                        "环境变量已处于更改前状态，恢复记录已清理。".to_string()
                    };
                    if !preserved.is_empty() {
                        msg.push_str(&format!("外部修改的变量已保留：{}。", preserved.join("、")));
                    }
                    ApplyResult {
                        status: ApplyStatus::Success,
                        message: msg,
                        variables: Vec::new(),
                        env_mutations: mutations,
                        rolled_back: false,
                        token: None,
                    }
                }
                Err(ex) => {
                    self.set_expected_revision(self.try_read_journal_revision_quietly());
                    ApplyResult {
                        status: ApplyStatus::Failed,
                        message: format!(
                            "环境已回滚，但清理恢复记录失败（{}），请再次点击「立即恢复」。",
                            ex.type_name()
                        ),
                        variables: Vec::new(),
                        env_mutations: mutations,
                        rolled_back: true,
                        token: None,
                    }
                }
            };
        }

        self.set_expected_revision(self.try_read_journal_revision_quietly());
        let failed_part = if !failed.is_empty() {
            format!("（变量：{}）", failed.join("、"))
        } else {
            String::new()
        };
        ApplyResult {
            status: ApplyStatus::RollbackFailed,
            message: format!(
                "恢复仍有部分未完成{failed_part}，恢复信息已保留，可稍后再次点击「立即恢复」。"
            ),
            variables: failed,
            env_mutations: mutations,
            rolled_back: false,
            token: None,
        }
    }

    pub fn backup_and_reset_corrupted_state(&self) -> ApplyResult {
        let _gate = self.lock_inner();
        let Some(_mutex_guard) = self.acquire_named() else {
            return busy_result();
        };

        if !self.files.exists(&self.state_path) {
            return simple_result(ApplyStatus::Success, "状态文件不存在，无需备份。");
        }
        let backup_name = format!(
            "state.json.corrupt-{}-{}.bak",
            local_timestamp(),
            random_hex6()
        );
        let dest = self.data_dir.join(&backup_name);
        match self.files.move_file(&self.state_path, &dest) {
            Ok(()) => {
                self.set_expected_revision(0);
                ApplyResult {
                    status: ApplyStatus::Success,
                    message: format!(
                        "损坏的状态文件已备份为 {backup_name}；Windows 环境变量未做任何修改。下次启用将按当前环境重新快照。"
                    ),
                    variables: Vec::new(),
                    env_mutations: 0,
                    rolled_back: false,
                    token: None,
                }
            }
            Err(e) => ApplyResult {
                status: ApplyStatus::Failed,
                message: format!(
                    "备份状态文件失败（{}），请关闭占用该文件的程序后重试。",
                    io_exception_type_name(&e)
                ),
                variables: Vec::new(),
                env_mutations: 0,
                rolled_back: false,
                token: None,
            },
        }
    }

    // ---------- Internal view / lock plumbing ----------

    fn lock_inner(&self) -> ReentrantGateGuard<'_> {
        self.inner.lock()
    }

    fn get_expected_revision(&self) -> i64 {
        *self.expected_revision.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set_expected_revision(&self, v: i64) {
        *self.expected_revision.lock().unwrap_or_else(|e| e.into_inner()) = v;
    }

    fn try_enter_mutex(&self) -> bool {
        if self.mutex_handle == 0 {
            return false;
        }
        // C# Mutex.WaitOne(TimeSpan) rejects timeout.TotalMilliseconds > Int32.MaxValue with
        // ArgumentOutOfRangeException, caught by TryEnterMutex -> false (Busy even on a free mutex).
        if self.lock_timeout_ms > i32::MAX as u64 {
            return false;
        }
        let timeout = self.lock_timeout_ms as u32;
        let r = unsafe { WaitForSingleObject(HANDLE(self.mutex_handle as *mut std::ffi::c_void), timeout) };
        r == WAIT_OBJECT_0 || r == WAIT_ABANDONED
    }

    fn exit_mutex(&self) {
        if self.mutex_handle != 0 {
            unsafe {
                let _ = ReleaseMutex(HANDLE(self.mutex_handle as *mut std::ffi::c_void));
            }
        }
    }

    fn acquire_named(&self) -> Option<NamedMutexGuard<'_>> {
        if self.try_enter_mutex() {
            Some(NamedMutexGuard { engine: self })
        } else {
            None
        }
    }

    fn safe_broadcast(&self) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.broadcaster.broadcast();
        }));
    }

    fn view_under_lock(&self, draft_override: Option<&ProxyConfig>, update_baseline: bool) -> EngineView {
        let _gate = self.lock_inner();
        let locked = self.acquire_named();
        let update = update_baseline && locked.is_some();
        let view = self.build_view(draft_override, update);
        drop(locked);
        view
    }

    fn build_view(&self, draft_override: Option<&ProxyConfig>, update_baseline: bool) -> EngineView {
        let cfg = self.load_config();
        let draft = draft_override
            .cloned()
            .or_else(|| cfg.config.clone())
            .unwrap_or_else(ProxyConfig::initial);

        let mut state_corrupted = false;
        let mut state_warning: Option<String> = None;
        let journal = match self.load_journal() {
            Ok(j) => j,
            Err(_) => {
                state_corrupted = true;
                state_warning = Some(
                    "状态/快照文件损坏或凭据校验失败，已停止环境写入以保护恢复信息。请先备份损坏的状态文件。"
                        .to_string(),
                );
                LoadedJournal::empty()
            }
        };

        if update_baseline && !state_corrupted {
            self.set_expected_revision(journal.revision);
        }

        let mut read_failed = false;
        let mut cur: CurMap = BTreeMap::new();
        for name in PROXY_NAMES {
            match self.env.read(name) {
                Ok(v) => {
                    cur.insert(name.to_string(), v);
                }
                Err(_) => {
                    read_failed = true;
                    cur.insert(
                        name.to_string(),
                        EnvValue::with_other_kind(true, "", EnvValueKind::Other, Some("READ_ERROR")),
                    );
                }
            }
        }
        if read_failed {
            state_warning = Some(
                "读取用户环境变量失败，已拒绝写入。请确认当前用户配置正常后重试。".to_string(),
            );
        }

        let mut variables = Vec::with_capacity(4);
        let mut plan: Option<PlanResult> = None;
        if state_corrupted || read_failed {
            for name in PROXY_NAMES {
                let target_text = if !draft.enabled {
                    "停用（状态不可用，需先处理提示）".to_string()
                } else if name == "HTTP_PROXY" || name == "HTTPS_PROXY" {
                    if draft.http {
                        SecretMask::mask(&draft.http_url())
                    } else {
                        "不改动".to_string()
                    }
                } else if name == "ALL_PROXY" {
                    if draft.socks {
                        SecretMask::mask(&draft.socks_url())
                    } else {
                        "不改动".to_string()
                    }
                } else if !draft.bypass.trim().is_empty() {
                    SecretMask::mask(draft.bypass.trim())
                } else {
                    "不改动".to_string()
                };
                variables.push(VariableView {
                    name: name.to_string(),
                    current_display: SecretMask::display_current(&cur[name]),
                    kind_label: cur[name].kind_label(),
                    managed_by_us: false,
                    externally_changed: false,
                    target_display: target_text,
                    would_write: false,
                });
            }
        } else {
            let p = compute_plan(&draft, &journal, &cur, ConflictMode::Fail);
            for name in PROXY_NAMES {
                let row = &p.rows[name];
                let managed = journal.last_written.get(name).is_some_and(|lw| &cur[name] == lw);
                let ext_changed = journal.last_written.contains_key(name) && !managed;
                variables.push(VariableView {
                    name: name.to_string(),
                    current_display: SecretMask::display_current(&cur[name]),
                    kind_label: cur[name].kind_label(),
                    managed_by_us: managed,
                    externally_changed: ext_changed,
                    target_display: row.target_display.clone(),
                    would_write: row.would_write,
                });
            }
            plan = Some(p);
        }

        let has_external = !state_corrupted
            && !read_failed
            && PROXY_NAMES
                .iter()
                .any(|n| journal.last_written.get(*n).is_some_and(|lw| &cur[*n] != lw));
        let proxy_active = ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"]
            .iter()
            .any(|n| cur[*n].exists && !cur[*n].value.is_empty());
        let needs_recovery = !state_corrupted && journal.pending.is_some();
        let owned = !state_corrupted && journal.owned;
        let revision = journal.revision;
        let actionable_conflicts = match &plan {
            Some(p) if draft.enabled => p.external_conflict_names.clone(),
            _ => Vec::new(),
        };
        let unsupported_type_vars = plan
            .map(|p| p.unsupported_names)
            .unwrap_or_default();
        let has_saved_config = cfg.config.is_some() && !cfg.corrupted;
        let config_corrupted = cfg.corrupted;
        let config_warning = if cfg.corrupted {
            Some("配置文件已损坏或凭据无法解密。当前显示默认草稿；不会自动覆盖原文件。点击「应用」时经确认会先备份原文件再保存。".to_string())
        } else {
            None
        };
        let saved_config = cfg.config.unwrap_or_else(ProxyConfig::initial);

        EngineView {
            saved_config,
            has_saved_config,
            config_corrupted,
            config_warning,
            state_corrupted: state_corrupted || read_failed,
            state_warning,
            needs_recovery,
            owned,
            has_external_changes: has_external,
            proxy_active_in_env: proxy_active,
            revision,
            variables,
            actionable_conflicts,
            unsupported_type_vars,
        }
    }

    // ---------- Persistence ----------

    fn load_config(&self) -> ConfigLoad {
        self.load_config_at(&self.config_path)
    }

    /// Pure read-only `LoadConfig` for any path (used for current config.json and candidate .bak
    /// verification; never renames, deletes, or writes files — zero side effects).
    fn load_config_at(&self, path: &Path) -> ConfigLoad {
        if !self.files.exists(path) {
            return ConfigLoad { config: None, raw_dto: None, exists: false, corrupted: false };
        }
        match self.load_config_inner_at(path) {
            Some(cfg_load) => cfg_load,
            None => ConfigLoad { config: None, raw_dto: None, exists: true, corrupted: true },
        }
    }

    fn load_config_inner_at(&self, path: &Path) -> Option<ConfigLoad> {
        let text = self.files.read_to_string(path).ok()?;
        // C# JsonSerializer.Deserialize(string) does NOT strip U+FEFF from the string; only the
        // file reader consumes a single leading file BOM. Never trim FEFF here.
        let mut dto: ConfigDto = parse_config_dto(&text).ok()?;

        let http_host = dto.http_host.clone()?;
        let http_port = dto.http_port.clone()?;
        let socks_host = dto.socks_host.clone()?;
        let socks_port = dto.socks_port.clone()?;
        let bypass = dto.bypass.clone()?;
        let theme = dto.theme.clone()?;
        let scheme = dto.scheme.clone()?;
        if dto.version != 2
            || (scheme != "socks5" && scheme != "socks5h")
            || (theme != "system" && theme != "light" && theme != "dark")
        {
            return None;
        }

        let mut user = String::new();
        let mut pass = String::new();
        if let Some(auth) = &dto.auth_protected {
            if !auth.is_empty() {
                let plain = self.protector.unprotect(auth).ok()?;
                let cred: CredentialsDto = parse_credentials_dto(&plain).ok()?;
                user = cred.u?;
                pass = cred.p?;
            }
        }
        dto.username_plain = user.clone();
        dto.password_plain = pass.clone();

        let cfg = ProxyConfig {
            enabled: dto.enabled,
            http: dto.http,
            http_address: crate::config::Endpoint::new(&http_host, &http_port),
            socks: dto.socks,
            scheme,
            reuse: dto.reuse,
            socks_address: crate::config::Endpoint::new(&socks_host, &socks_port),
            bypass,
            auth: dto.auth,
            username: user,
            password: pass,
            theme,
        };
        Some(ConfigLoad { config: Some(cfg), raw_dto: Some(dto), exists: true, corrupted: false })
    }

    fn build_config_dto(&self, c: &ProxyConfig) -> ConfigDto {
        ConfigDto {
            version: 2,
            enabled: c.enabled,
            http: c.http,
            http_host: Some(c.http_address.host.clone()),
            http_port: Some(c.http_address.port.clone()),
            socks: c.socks,
            scheme: Some(c.scheme_normalized().to_string()),
            reuse: c.reuse,
            socks_host: Some(c.socks_address.host.clone()),
            socks_port: Some(c.socks_address.port.clone()),
            bypass: Some(c.bypass.clone()),
            auth: c.auth,
            theme: Some(
                if c.theme == "light" || c.theme == "dark" {
                    c.theme.clone()
                } else {
                    "system".to_string()
                },
            ),
            auth_protected: None,
            username_plain: c.username.clone(),
            password_plain: c.password.clone(),
        }
    }

    fn write_config(&self, c: &ProxyConfig) -> EngResult<()> {
        let dto = self.build_config_dto(c);
        self.write_config_dto(&dto)
    }

    fn write_config_dto(&self, dto: &ConfigDto) -> EngResult<()> {
        let mut copy = ConfigDto {
            version: 2,
            enabled: dto.enabled,
            http: dto.http,
            http_host: dto.http_host.clone(),
            http_port: dto.http_port.clone(),
            socks: dto.socks,
            scheme: dto.scheme.clone(),
            reuse: dto.reuse,
            socks_host: dto.socks_host.clone(),
            socks_port: dto.socks_port.clone(),
            bypass: dto.bypass.clone(),
            auth: dto.auth,
            theme: dto.theme.clone(),
            auth_protected: None,
            username_plain: dto.username_plain.clone(),
            password_plain: dto.password_plain.clone(),
        };
        if copy.username_plain.chars().count() + copy.password_plain.chars().count() > 0 {
            let cred_json = serialize_credentials(&copy.username_plain, &copy.password_plain);
            copy.auth_protected = Some(
                self.protector.protect(&cred_json).map_err(|_| EngineError::Crypto)?,
            );
        }
        let content = serialize_config(&copy);
        self.files
            .write_atomic(&self.config_path, &content)
            .map_err(io_eng_err)
    }

    fn to_stored_dto(&self, v: &EnvValue) -> EngResult<StoredValueDto> {
        if v.kind == EnvValueKind::Other {
            return Err(EngineError::InvalidOp);
        }
        Ok(StoredValueDto {
            exists: v.exists,
            kind: if v.kind == EnvValueKind::ExpandString { 2 } else { 1 },
            protected_value: if v.exists {
                Some(self.protector.protect(&v.value).map_err(|_| EngineError::Crypto)?)
            } else {
                None
            },
        })
    }

    fn from_stored_dto(&self, dto: &StoredValueDto, allow_missing: bool) -> EngResult<EnvValue> {
        if dto.kind != 1 && dto.kind != 2 {
            return Err(EngineError::Format);
        }
        let kind = if dto.kind == 2 { EnvValueKind::ExpandString } else { EnvValueKind::String };
        if !dto.exists {
            if !allow_missing || dto.protected_value.is_some() {
                return Err(EngineError::Format);
            }
            return Ok(EnvValue::missing());
        }
        let cipher = dto.protected_value.as_ref().ok_or(EngineError::Format)?;
        let plain = self.protector.unprotect(cipher).map_err(io_eng_err)?;
        Ok(EnvValue { exists: true, value: plain, kind, other_kind: None })
    }

    fn read_stored_map(
        &self,
        map: &Option<RawMap>,
        allow_missing: bool,
        require_all_four: bool,
    ) -> EngResult<EnvMap> {
        let map = map.as_ref().ok_or(EngineError::Format)?;
        if require_all_four && map.0.len() != 4 {
            return Err(EngineError::Format);
        }
        let mut result: EnvMap = EnvMap::default();
        for (key, val) in &map.0 {
            let canonical = canonical_name(key).ok_or(EngineError::Format)?;
            // C# FromStoredDto(null) throws FormatException if a map entry remains null after dedupe.
            let dto = val.as_ref().ok_or(EngineError::Format)?;
            let v = self.from_stored_dto(dto, allow_missing)?;
            result.insert(canonical.to_string(), v);
        }
        if require_all_four && result.len() != 4 {
            return Err(EngineError::Format);
        }
        Ok(result)
    }

    fn load_journal(&self) -> EngResult<LoadedJournal> {
        if !self.files.exists(&self.state_path) {
            return Ok(LoadedJournal::empty());
        }
        let text = self.files.read_to_string(&self.state_path).map_err(io_eng_err)?;
        let dto: JournalDto = parse_journal_dto(&text).map_err(|_| EngineError::Format)?;
        if dto.version != 1 || dto.last_written.is_none() || dto.revision < 0 {
            return Err(EngineError::Format);
        }

        let last_written = self.read_stored_map(&dto.last_written, false, false)?;
        if !dto.owned && !last_written.is_empty() {
            return Err(EngineError::Format);
        }
        let snapshot = match &dto.snapshot {
            None => None,
            Some(_) => Some(self.read_stored_map(&dto.snapshot, true, true)?),
        };
        if dto.owned && snapshot.is_none() {
            return Err(EngineError::Format);
        }

        let mut pending: Option<PendingData> = None;
        if let Some(pd) = &dto.pending {
            let pre = self.read_stored_map(&pd.pre_batch, true, false)?;
            let planned = self.read_stored_map(&pd.planned, true, false)?;
            if pre.len() != planned.len() || pre.keys().any(|k| !planned.contains_key(k)) {
                return Err(EngineError::Format);
            }
            if pd.had_previous_config && pd.previous_config.is_none() {
                return Err(EngineError::Format);
            }
            if let Some(bn) = &pd.backup_name {
                if !is_valid_backup_name(bn) {
                    return Err(EngineError::Format);
                }
            }
            let raw_attempted = pd.attempted_items.as_ref().ok_or(EngineError::Format)?;
            let mut attempted = BTreeSet::new();
            for item in raw_attempted {
                let item_str = item.as_deref().ok_or(EngineError::Format)?;
                let canonical = canonical_name(item_str).ok_or(EngineError::Format)?;
                if !planned.contains_key(canonical) || !pre.contains_key(canonical) {
                    return Err(EngineError::Format);
                }
                attempted.insert(canonical.to_string());
            }

            let mut prev_config = pd.previous_config.clone();
            if let Some(pc) = prev_config.as_mut() {
                if pc.http_host.is_none()
                    || pc.http_port.is_none()
                    || pc.socks_host.is_none()
                    || pc.socks_port.is_none()
                    || pc.scheme.is_none()
                    || pc.bypass.is_none()
                    || pc.theme.is_none()
                {
                    return Err(EngineError::Format);
                }
                if let Some(auth) = &pc.auth_protected {
                    if !auth.is_empty() {
                        let plain = self.protector.unprotect(auth).map_err(io_eng_err)?;
                        let cred: CredentialsDto =
                            parse_credentials_dto(&plain).map_err(|_| EngineError::Format)?;
                        pc.username_plain = cred.u.ok_or(EngineError::Format)?;
                        pc.password_plain = cred.p.ok_or(EngineError::Format)?;
                    }
                }
            }

            pending = Some(PendingData {
                pre_batch: pre,
                planned,
                attempted_items: attempted,
                had_previous_config: pd.had_previous_config,
                previous_config: prev_config,
                backup_name: pd.backup_name.clone(),
            });
        }

        Ok(LoadedJournal {
            revision: dto.revision,
            owned: dto.owned,
            snapshot,
            last_written,
            pending,
        })
    }

    fn write_stored_map(&self, map: &EnvMap) -> EngResult<RawMap> {
        // C# WriteStoredMap preserves the source Dictionary enumeration order.
        let mut out = RawMap::default();
        for (k, v) in map.iter() {
            out.insert(k.to_string(), Some(self.to_stored_dto(v)?));
        }
        Ok(out)
    }

    fn save_journal(&self, j: &LoadedJournal) -> EngResult<()> {
        let snapshot = match &j.snapshot {
            Some(m) => Some(self.write_stored_map(m)?),
            None => None,
        };
        let last_written = self.write_stored_map(&j.last_written)?;
        let pending_dto = match &j.pending {
            None => None,
            Some(p) => {
                let attempted: Vec<Option<String>> = PROXY_NAMES
                    .iter()
                    .filter(|n| p.attempted_items.contains(**n))
                    .map(|n| Some((*n).to_string()))
                    .collect();
                Some(PendingDto {
                    pre_batch: Some(self.write_stored_map(&p.pre_batch)?),
                    planned: Some(self.write_stored_map(&p.planned)?),
                    attempted_items: Some(attempted),
                    had_previous_config: p.had_previous_config,
                    previous_config: p.previous_config.clone(),
                    backup_name: p.backup_name.clone(),
                })
            }
        };
        let dto = JournalDto {
            version: 1,
            revision: j.revision,
            owned: j.owned,
            snapshot,
            last_written: Some(last_written),
            pending: pending_dto,
        };
        let content = serialize_journal(&dto);
        self.files
            .write_atomic(&self.state_path, &content)
            .map_err(io_eng_err)
    }

    fn try_read_journal_revision_quietly(&self) -> i64 {
        if !self.files.exists(&self.state_path) {
            return 0;
        }
        let Ok(text) = self.files.read_to_string(&self.state_path) else { return 0 };
        parse_journal_revision_quiet(&text)
    }

    fn resolve_backup_path(&self, backup_name: Option<&str>) -> Option<PathBuf> {
        let name = backup_name?;
        if name.is_empty() || !is_valid_backup_name(name) {
            return None;
        }
        let full = full_path(&self.data_dir.join(name));
        let prefix_str = self.data_dir.to_string_lossy().trim_end_matches('\\').to_string() + "\\";
        let prefix = full_path(Path::new(&prefix_str)).to_string_lossy().to_string();
        if full
            .to_string_lossy()
            .to_lowercase()
            .starts_with(&prefix.to_lowercase())
        {
            Some(full)
        } else {
            None
        }
    }

    /// Single atomic rename+replace (`MoveFileExW` MOVEFILE_REPLACE_EXISTING on physical store):
    /// preserves exact `.bak` bytes, has no delete-first window and no intermediate staging path (so a
    /// crash can never leave an orphaned staging file while Pending still points to `.bak`), and on
    /// sharing-lock failure of either side leaves both `config.json` and `.bak` untouched.
    fn restore_config_from_backup(&self, bak: &Path) -> EngResult<()> {
        self.files.move_replace(bak, &self.config_path).map_err(io_eng_err)
    }

    fn restore_previous_config(
        &self,
        backup_full_path: Option<&Path>,
        config_moved_to_backup: bool,
        config_replaced: bool,
        pending: &PendingData,
    ) -> bool {
        let res: EngResult<()> = (|| {
            if let Some(bak) = backup_full_path {
                // Safety hardening (review item 3b): only move a backup back when THIS batch actually
                // moved config.json to that exact path. If Move failed (e.g. dest existed), original
                // config.json was never touched and a pre-existing .bak must never replace it.
                if !config_moved_to_backup {
                    return Ok(());
                }
                if self.files.exists(bak) {
                    self.restore_config_from_backup(bak)?;
                }
                return Ok(());
            }
            if !config_replaced {
                return Ok(());
            }
            if pending.had_previous_config {
                if let Some(prev) = &pending.previous_config {
                    let existing = self.load_config();
                    if existing.corrupted || !config_matches_dto(existing.config.as_ref(), prev) {
                        self.write_config_dto(prev)?;
                    }
                    return Ok(());
                }
            }
            if !pending.had_previous_config && self.files.exists(&self.config_path) {
                self.files.delete(&self.config_path).map_err(io_eng_err)?;
            }
            Ok(())
        })();
        res.is_ok()
    }

    fn try_restore_pre_batch(
        &self,
        pre_batch: &EnvMap,
        planned: &EnvMap,
        only_written: Option<&BTreeSet<String>>,
        mutations: &mut i32,
        failed_names: &mut Vec<String>,
        preserved_names: &mut Vec<String>,
    ) -> bool {
        let mut ok = true;
        for name in PROXY_NAMES {
            let Some(pre) = pre_batch.get(name) else { continue };
            if let Some(only) = only_written {
                if !only.contains(name) {
                    continue;
                }
            }
            let plan_target = planned.get(name);
            let now = match self.env.read(name) {
                Ok(v) => v,
                Err(_) => {
                    ok = false;
                    failed_names.push(name.to_string());
                    continue;
                }
            };
            if &now == pre {
                continue;
            }
            if let Some(target) = plan_target {
                if &now == target {
                    match self.apply_env_value(name, pre) {
                        Ok(()) => *mutations += 1,
                        Err(_) => {
                            ok = false;
                            failed_names.push(name.to_string());
                        }
                    }
                    continue;
                }
            }
            preserved_names.push(name.to_string());
        }
        ok
    }

    fn apply_env_value(&self, name: &str, v: &EnvValue) -> EngResult<()> {
        if v.exists {
            if v.kind == EnvValueKind::Other {
                return Err(EngineError::InvalidOp);
            }
            self.env
                .write(name, &v.value, v.kind)
                .map_err(io_eng_err)
        } else {
            self.env.delete(name).map_err(io_eng_err)
        }
    }
}

impl Drop for ProxyEngine {
    fn drop(&mut self) {
        if self.mutex_handle != 0 {
            unsafe {
                let _ = CloseHandle(HANDLE(self.mutex_handle as *mut std::ffi::c_void));
            }
            self.mutex_handle = 0;
        }
    }
}

struct NamedMutexGuard<'a> {
    engine: &'a ProxyEngine,
}

impl Drop for NamedMutexGuard<'_> {
    fn drop(&mut self) {
        self.engine.exit_mutex();
    }
}

// Reentrant in-process gate matching C# `lock (gate)` (System.Threading.Monitor is thread-reentrant).
// Callbacks from EnvironmentStore / FileStore / Protector into the same engine on the same thread
// must not deadlock. std::sync::Mutex for `expected_revision` is never held across adapter calls.
pub(crate) struct ReentrantGate {
    state: Mutex<GateState>,
    cv: Condvar,
}

struct GateState {
    owner: Option<std::thread::ThreadId>,
    depth: usize,
}

pub(crate) struct ReentrantGateGuard<'a> {
    gate: &'a ReentrantGate,
}

impl ReentrantGate {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(GateState { owner: None, depth: 0 }),
            cv: Condvar::new(),
        }
    }

    pub(crate) fn lock(&self) -> ReentrantGateGuard<'_> {
        let tid = std::thread::current().id();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            match st.owner {
                Some(owner) if owner == tid => {
                    st.depth = st.depth.saturating_add(1);
                    return ReentrantGateGuard { gate: self };
                }
                None => {
                    st.owner = Some(tid);
                    st.depth = 1;
                    return ReentrantGateGuard { gate: self };
                }
                Some(_) => {
                    st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner());
                }
            }
        }
    }
}

impl Drop for ReentrantGateGuard<'_> {
    fn drop(&mut self) {
        let mut st = self.gate.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.depth > 0 {
            st.depth -= 1;
        }
        if st.depth == 0 {
            st.owner = None;
            self.gate.cv.notify_one();
        }
    }
}

// ---------- Internal data types & pure helpers ----------

type CurMap = BTreeMap<String, EnvValue>;

/// Ordered map mirroring .NET `Dictionary<string, EnvValue>(StringComparer.OrdinalIgnoreCase)` slot
/// allocation & enumeration: indexer `dict[k] = v` overwrites value in place keeping original key and
/// position; `Remove` frees the slot onto a LIFO free-list reused by subsequent new-key insertions;
/// enumeration walks slots in index order skipping free slots (verified on .NET 10).
struct EnvMap {
    slots: Vec<Option<(String, EnvValue)>>,
    free_list: Vec<usize>,
}

impl Default for EnvMap {
    fn default() -> Self {
        Self { slots: Vec::new(), free_list: Vec::new() }
    }
}

impl Clone for EnvMap {
    fn clone(&self) -> Self {
        // Compacted copy (same key/value enumeration order; C# `new Dictionary(dict)` compacts too).
        self.iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect()
    }
}

impl std::fmt::Debug for EnvMap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

impl PartialEq for EnvMap {
    fn eq(&self, other: &Self) -> bool {
        // MapEquals semantics: order-independent key/value equality.
        self.len() == other.len()
            && self.iter().all(|(k, v)| other.get(k).is_some_and(|ov| ov == v))
    }
}
impl Eq for EnvMap {}

impl std::ops::Index<&str> for EnvMap {
    type Output = EnvValue;
    fn index(&self, key: &str) -> &Self::Output {
        self.get(key).expect("canonical env map key present")
    }
}

impl FromIterator<(String, EnvValue)> for EnvMap {
    fn from_iter<T: IntoIterator<Item = (String, EnvValue)>>(iter: T) -> Self {
        let mut m = Self::default();
        for (k, v) in iter {
            m.insert(k, v);
        }
        m
    }
}

impl EnvMap {
    fn copy_dict(&self) -> Self { self.clone() }

    fn len(&self) -> usize {
        self.slots.iter().filter(|s| s.is_some()).count()
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn get(&self, key: &str) -> Option<&EnvValue> {
        self.slots
            .iter()
            .filter_map(|s| s.as_ref())
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v)
    }

    fn contains_key(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    /// C# indexer `dict[key] = value`.
    fn insert(&mut self, key: String, value: EnvValue) {
        if let Some(slot) = self
            .slots
            .iter_mut()
            .flatten()
            .find(|(k, _)| k.eq_ignore_ascii_case(&key))
        {
            // Keep original key string and slot position, update value only.
            slot.1 = value;
            return;
        }
        if let Some(idx) = self.free_list.pop() {
            self.slots[idx] = Some((key, value));
        } else {
            self.slots.push(Some((key, value)));
        }
    }

    /// C# `dict.Remove(key)`.
    fn remove(&mut self, key: &str) -> bool {
        if let Some(i) = self.slots.iter().position(|s| {
            s.as_ref().is_some_and(|(k, _)| k.eq_ignore_ascii_case(key))
        }) {
            self.slots[i] = None;
            self.free_list.push(i);
            return true;
        }
        false
    }

    fn iter(&self) -> impl Iterator<Item = (&str, &EnvValue)> {
        self.slots
            .iter()
            .filter_map(|s| s.as_ref())
            .map(|(k, v)| (k.as_str(), v))
    }

    fn keys(&self) -> impl Iterator<Item = &str> {
        self.iter().map(|(k, _)| k)
    }
}

#[derive(Clone)]
struct PendingData {
    pre_batch: EnvMap,
    planned: EnvMap,
    attempted_items: BTreeSet<String>,
    had_previous_config: bool,
    previous_config: Option<ConfigDto>,
    backup_name: Option<String>,
}

#[derive(Clone)]
struct LoadedJournal {
    revision: i64,
    owned: bool,
    snapshot: Option<EnvMap>,
    last_written: EnvMap,
    pending: Option<PendingData>,
}

impl LoadedJournal {
    fn empty() -> Self {
        Self {
            revision: 0,
            owned: false,
            snapshot: None,
            last_written: EnvMap::default(),
            pending: None,
        }
    }
}

struct ConfigLoad {
    config: Option<ProxyConfig>,
    raw_dto: Option<ConfigDto>,
    exists: bool,
    corrupted: bool,
}

struct PlanRow {
    target_display: String,
    would_write: bool,
}

struct PlanResult {
    unsupported_names: Vec<String>,
    external_conflict_names: Vec<String>,
    preserved_external: Vec<String>,
    pre_batch: EnvMap,
    planned: EnvMap,
    next_last_written: EnvMap,
    next_owned: bool,
    next_snapshot: Option<EnvMap>,
    rows: BTreeMap<String, PlanRow>,
}

enum EngineError {
    Io(&'static str),
    Crypto,
    Format,
    InvalidOp,
    ExternalAbort(String),
}

impl EngineError {
    fn type_name(&self) -> &'static str {
        match self {
            Self::Io(name) => name,
            Self::Crypto => "CryptographicException",
            Self::Format => "FormatException",
            Self::InvalidOp => "InvalidOperationException",
            Self::ExternalAbort(_) => "ExternalChangeAbortException",
        }
    }
}

type EngResult<T> = Result<T, EngineError>;

/// Single mapping from Rust `io::Error` to C# exception category names used in engine messages:
/// PermissionDenied (or Win32 ERROR_ACCESS_DENIED = 5) -> UnauthorizedAccessException, else IOException.
fn io_exception_type_name(e: &std::io::Error) -> &'static str {
    if e.kind() == std::io::ErrorKind::PermissionDenied || e.raw_os_error() == Some(5) {
        "UnauthorizedAccessException"
    } else {
        "IOException"
    }
}

fn io_eng_err(e: std::io::Error) -> EngineError {
    EngineError::Io(io_exception_type_name(&e))
}

fn simple_result(status: ApplyStatus, message: &str) -> ApplyResult {
    ApplyResult {
        status,
        message: message.to_string(),
        variables: Vec::new(),
        env_mutations: 0,
        rolled_back: false,
        token: None,
    }
}

fn busy_result() -> ApplyResult {
    simple_result(
        ApplyStatus::Busy,
        "另一个应用实例正在修改环境变量或状态，本次未执行写入。请稍后重试。",
    )
}

fn canonical_name(name: &str) -> Option<&'static str> {
    PROXY_NAMES.iter().copied().find(|n| n.eq_ignore_ascii_case(name))
}

fn compute_plan(
    draft: &ProxyConfig,
    journal: &LoadedJournal,
    cur: &CurMap,
    conflict_mode: ConflictMode,
) -> PlanResult {
    let mut unsupported_names = Vec::new();
    let mut external_conflict_names = Vec::new();
    let mut preserved_external = Vec::new();
    let mut pre_batch: EnvMap = EnvMap::default();
    let mut planned: EnvMap = EnvMap::default();
    let mut rows: BTreeMap<String, PlanRow> = BTreeMap::new();

    if draft.enabled {
        for name in PROXY_NAMES {
            if cur[name].kind == EnvValueKind::Other {
                unsupported_names.push(name.to_string());
            }
        }
    }

    let base_snapshot: EnvMap = if journal.owned && journal.snapshot.is_some() {
        journal.snapshot.as_ref().unwrap().copy_dict()
    } else {
        PROXY_NAMES
            .iter()
            .map(|n| ((*n).to_string(), cur[*n].clone()))
            .collect()
    };
    let mut working_last: EnvMap = journal.last_written.copy_dict();

    for name in PROXY_NAMES {
        let c = &cur[name];
        let in_last = journal.last_written.contains_key(name);
        let ext_modified = if let Some(lw) = journal.last_written.get(name) {
            c != lw
        } else {
            journal.owned && c != &base_snapshot[name]
        };

        let want: Option<String> = if draft.enabled {
            if name == "HTTP_PROXY" || name == "HTTPS_PROXY" {
                if draft.http { Some(draft.http_url()) } else { None }
            } else if name == "ALL_PROXY" {
                if draft.socks { Some(draft.socks_url()) } else { None }
            } else if !draft.bypass.trim().is_empty() && draft.is_bypass_valid() {
                Some(draft.bypass.trim().to_string())
            } else {
                None
            }
        } else {
            None
        };

        if let Some(want) = want {
            let tv = EnvValue::of(&want, EnvValueKind::String);
            if ext_modified {
                external_conflict_names.push(name.to_string());
                match conflict_mode {
                    ConflictMode::Fail => {
                        rows.insert(
                            name.to_string(),
                            PlanRow {
                                target_display: "外部已修改 · 应用时需确认".to_string(),
                                would_write: false,
                            },
                        );
                    }
                    ConflictMode::KeepExternal => {
                        working_last.remove(name);
                        preserved_external.push(name.to_string());
                        rows.insert(
                            name.to_string(),
                            PlanRow {
                                target_display: "保留外部修改（不再接管）".to_string(),
                                would_write: false,
                            },
                        );
                    }
                    ConflictMode::Overwrite => {
                        working_last.insert(name.to_string(), tv.clone());
                        let need_write = c != &tv;
                        if need_write {
                            pre_batch.insert(name.to_string(), c.clone());
                            planned.insert(name.to_string(), tv);
                        }
                        rows.insert(
                            name.to_string(),
                            PlanRow {
                                target_display: SecretMask::mask(&want),
                                would_write: need_write,
                            },
                        );
                    }
                }
            } else {
                working_last.insert(name.to_string(), tv.clone());
                let need_write = c != &tv;
                if need_write {
                    pre_batch.insert(name.to_string(), c.clone());
                    planned.insert(name.to_string(), tv);
                }
                rows.insert(
                    name.to_string(),
                    PlanRow {
                        target_display: SecretMask::mask(&want),
                        would_write: need_write,
                    },
                );
            }
        } else if !in_last {
            rows.insert(
                name.to_string(),
                PlanRow { target_display: "不改动（未接管）".to_string(), would_write: false },
            );
        } else if ext_modified {
            if draft.enabled {
                external_conflict_names.push(name.to_string());
            }
            if draft.enabled && conflict_mode == ConflictMode::Overwrite {
                let orig = base_snapshot[name].clone();
                working_last.remove(name);
                let need_write = c != &orig;
                if need_write {
                    pre_batch.insert(name.to_string(), c.clone());
                    planned.insert(name.to_string(), orig.clone());
                }
                rows.insert(
                    name.to_string(),
                    PlanRow {
                        target_display: format!("覆盖外部修改并：{}", SecretMask::describe_original(&orig)),
                        would_write: need_write,
                    },
                );
            } else if !draft.enabled || conflict_mode == ConflictMode::KeepExternal {
                working_last.remove(name);
                preserved_external.push(name.to_string());
                rows.insert(
                    name.to_string(),
                    PlanRow { target_display: "保留外部修改".to_string(), would_write: false },
                );
            } else {
                rows.insert(
                    name.to_string(),
                    PlanRow {
                        target_display: "外部已修改 · 应用时需确认".to_string(),
                        would_write: false,
                    },
                );
            }
        } else {
            let orig = base_snapshot[name].clone();
            working_last.remove(name);
            let need_write = c != &orig;
            if need_write {
                pre_batch.insert(name.to_string(), c.clone());
                planned.insert(name.to_string(), orig.clone());
            }
            rows.insert(
                name.to_string(),
                PlanRow {
                    target_display: if need_write {
                        SecretMask::describe_original(&orig)
                    } else {
                        "已为接管前原值".to_string()
                    },
                    would_write: need_write,
                },
            );
        }
    }

    let next_owned = !working_last.is_empty();
    let next_snapshot = if next_owned { Some(base_snapshot) } else { None };
    PlanResult {
        unsupported_names,
        external_conflict_names,
        preserved_external,
        pre_batch,
        planned,
        next_last_written: working_last,
        next_owned,
        next_snapshot,
        rows,
    }
}

fn build_conflict_items(plan: &PlanResult, cur: &CurMap) -> Vec<ConflictItem> {
    PROXY_NAMES
        .iter()
        .filter(|n| plan.external_conflict_names.iter().any(|c| c == **n))
        .map(|n| ConflictItem {
            name: (*n).to_string(),
            expected_current: cur[*n].clone(),
        })
        .collect()
}

fn conflict_token_matches(token: &ConflictToken, current: &[ConflictItem]) -> bool {
    if token.items.len() != current.len() {
        return false;
    }
    token
        .items
        .iter()
        .zip(current.iter())
        .all(|(a, b)| a.name.eq_ignore_ascii_case(&b.name) && a.expected_current == b.expected_current)
}

fn config_matches_dto(cfg: Option<&ProxyConfig>, dto: &ConfigDto) -> bool {
    let Some(cfg) = cfg else { return false };
    Some(&cfg.http_address.host) == dto.http_host.as_ref()
        && Some(&cfg.http_address.port) == dto.http_port.as_ref()
        && Some(&cfg.socks_address.host) == dto.socks_host.as_ref()
        && Some(&cfg.socks_address.port) == dto.socks_port.as_ref()
        && Some(&cfg.bypass) == dto.bypass.as_ref()
        && Some(&cfg.theme) == dto.theme.as_ref()
        && Some(&cfg.scheme) == dto.scheme.as_ref()
        && cfg.enabled == dto.enabled
        && cfg.http == dto.http
        && cfg.socks == dto.socks
        && cfg.reuse == dto.reuse
        && cfg.auth == dto.auth
        && cfg.username == dto.username_plain
        && cfg.password == dto.password_plain
}

fn is_valid_backup_name(name: &str) -> bool {
    if name.len() > 80 || name.contains('/') || name.contains('\\') || name.contains(':') {
        return false;
    }
    let b = name.as_bytes();
    // "config.json.corrupt-" (20) + 14 digits + "-" (1) + 6 lowercase hex + ".bak" (4) = 45
    if b.len() != 45 {
        return false;
    }
    if !name.starts_with("config.json.corrupt-") || !name.ends_with(".bak") {
        return false;
    }
    b[20..34].iter().all(|c| c.is_ascii_digit())
        && b[34] == b'-'
        && b[35..41]
            .iter()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(c))
}

fn full_path(path: &Path) -> PathBuf {
    let s = path.as_os_str().to_string_lossy().replace('/', "\\");
    let wide: Vec<u16> = s.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let mut buf = vec![0u16; 1024];
        loop {
            let n = GetFullPathNameW(PCWSTR(wide.as_ptr()), Some(&mut buf), None);
            if n == 0 {
                return path.to_path_buf();
            }
            if (n as usize) < buf.len() {
                return PathBuf::from(String::from_utf16_lossy(&buf[..n as usize]));
            }
            buf.resize(n as usize + 1, 0);
        }
    }
}

fn local_timestamp() -> String {
    unsafe {
        let t = GetLocalTime();
        format!(
            "{:04}{:02}{:02}{:02}{:02}{:02}",
            t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
        )
    }
}

fn random_hex6() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut bytes = [0u8; 3];
    let ok = unsafe { BCryptGenRandom(None, &mut bytes, BCRYPT_USE_SYSTEM_PREFERRED_RNG).0 >= 0 };
    if !ok {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let mix = nanos ^ ((std::process::id() as u64) << 32) ^ COUNTER.fetch_add(1, Ordering::Relaxed);
        bytes = [mix as u8, (mix >> 8) as u8, (mix >> 16) as u8];
    }
    format!("{:02x}{:02x}{:02x}", bytes[0], bytes[1], bytes[2])
}
