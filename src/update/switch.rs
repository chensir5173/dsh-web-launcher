//! 受管安装的全有或全无文件切换（CR-20）。
//!
//! 职责边界：
//! - 调用方（CR-21 监督者）必须已经持有事务 OS 独占锁，并在旧启动器退出后调用本模块；
//!   本模块不获取/释放事务锁，不启动进程，不执行健康检查，也不轮换 CR-23 的上一版备份。
//! - 只处理白名单受管文件：macOS 的独立应用包根（DSH Web Launcher.app）整体同父目录重命名；
//!   Windows 的共享安装根只对白名单受管文件（dsh-web-launcher.exe、README.md、
//!   launcher-install.json）逐个「同目录临时文件 + 原子重命名」替换，保留 config、日志、
//!   dsh 数据与任何无关用户文件。
//! - 切换前先把完整可启动旧版快照保存到事务备份区 backup/（backup/ 本身即旧版安装根镜像，
//!   含规范入口），并逐项写切换日志；随后才修改安装位置。每步写 switch.log（append + fsync）。
//! - 任一步失败立即依据切换日志（并结合本次已完成动作）逆序回滚到完整旧版，清理失败新件；
//!   回滚本身失败时绝不谎报已回滚：持久记录 rollback-failed 与诊断信息，并保留备份与日志。
//! - 成功只推进事务阶段到 switched（不写成功结果、不写 committed），健康提交与成功结果由
//!   CR-21 负责；切换失败则推进 rolling-back 并落终态 rolled-back-switch-failed 或
//!   rollback-failed。
//! - 所有写安装位置的文件系统操作经 SwitchFs 抽象，可注入 rename/create/copy/remove/sync
//!   失败；StdSwitchFs 为生产实现。本模块不宣称跨进程 SIGKILL 或断电时的硬原子性，也不替代
//!   CR-35/CI 对 Windows 运行中可执行文件占用与 macOS 签名/ACL 的真机验收。
//!
//! 事务契约（CR-18）：
//! - 进入前阶段为 commit-pending 或 switching（commit-pending 会先推进到 switching）；
//! - 成功从 switching 推进到 switched；失败从 switching 推进到 rolling-back，再按回滚结果推进到
//!   rolled-back-switch-failed（result = replacement-failed-rolled-back，reason = switch-failed）
//!   或 rollback-failed（result = rollback-failed，reason = switch-failed）。
//! - managedPaths 对共享根（Windows）必须覆盖该平台全部必需白名单文件且每项 source 指向
//!   unpacked/<相对目标>、backup 指向 backup/<相对目标>；对独立包装根（macOS）使用
//!   unpacked/DSH Web Launcher.app 与 state.installRoot，managedPaths 不参与逐文件替换。

use crate::timefmt;
use crate::update::delivery::{self, InstallExpectation};
use crate::update::layout;
use crate::update::transaction as tx;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// 独立包装根在安装位置同父目录的隐藏暂存目录前缀。
pub const SWITCH_BUNDLE_STAGE_PREFIX: &str = ".dsh-web-launcher-stage-";
/// 独立包装根旧版隔离目录前缀（同父目录）。
pub const SWITCH_BUNDLE_QUARANTINE_PREFIX: &str = ".dsh-web-launcher-previous-";
/// 回滚时隔离/清理失败新版的目录前缀（同父目录）。
pub const SWITCH_BUNDLE_FAILED_PREFIX: &str = ".dsh-web-launcher-failed-";
/// 共享根原子替换与回滚恢复使用的同目录临时文件前缀。
pub const SWITCH_TEMP_FILE_PREFIX: &str = ".dsh-web-launcher-tmp-";

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

// ---------------------------------------------------------------------------
// 文件系统抽象与生产实现
// ---------------------------------------------------------------------------

/// 目录条目类型（不跟随符号链接）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwitchEntryKind {
    File,
    Directory,
    Symlink,
    Other,
}

/// 可注入的文件系统操作集合。所有路径操作都假定在调用前已经过词法校验与边界检查。
pub trait SwitchFs: Send + Sync {
    /// 读取路径类型（不跟随符号链接）；不存在返回 ErrorKind::NotFound。
    fn kind(&self, path: &Path) -> io::Result<SwitchEntryKind>;
    /// 列出目录条目名（不含 . 与 ..）。
    fn read_dir_names(&self, path: &Path) -> io::Result<Vec<String>>;
    /// 读取文件全部字节。
    fn read_file(&self, path: &Path) -> io::Result<Vec<u8>>;
    /// 读取符号链接目标。
    fn read_link(&self, path: &Path) -> io::Result<PathBuf>;
    /// 新建目录（已存在则失败）。
    fn create_dir(&self, path: &Path) -> io::Result<()>;
    /// 复制普通文件（目标必须不存在），保留权限位。
    fn copy_file(&self, src: &Path, dst: &Path) -> io::Result<()>;
    /// 创建符号链接。
    fn copy_symlink(&self, target: &Path, link: &Path) -> io::Result<()>;
    /// 重命名（同卷）；Unix 上目标为普通文件时原子替换，Windows 使用 MoveFileEx 替换已有文件。
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
    /// 删除普通文件。
    fn remove_file(&self, path: &Path) -> io::Result<()>;
    /// 递归删除目录树。
    fn remove_dir_all(&self, path: &Path) -> io::Result<()>;
    /// 同步目录元数据（Unix 为 fsync 目录；其他平台空操作）。
    fn sync_dir(&self, dir: &Path) -> io::Result<()>;
}

/// 生产文件系统实现。
#[derive(Clone, Copy, Debug, Default)]
pub struct StdSwitchFs;

impl StdSwitchFs {
    pub fn new() -> Self {
        Self
    }
}

impl SwitchFs for StdSwitchFs {
    fn kind(&self, path: &Path) -> io::Result<SwitchEntryKind> {
        let meta = fs::symlink_metadata(path)?;
        let file_type = meta.file_type();
        if file_type.is_symlink() {
            Ok(SwitchEntryKind::Symlink)
        } else if file_type.is_dir() {
            Ok(SwitchEntryKind::Directory)
        } else if file_type.is_file() {
            Ok(SwitchEntryKind::File)
        } else {
            Ok(SwitchEntryKind::Other)
        }
    }

    fn read_dir_names(&self, path: &Path) -> io::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let name = entry.file_name().into_string().map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("目录 {} 含非 UTF-8 条目名", path.display()),
                )
            })?;
            names.push(name);
        }
        Ok(names)
    }

    fn read_file(&self, path: &Path) -> io::Result<Vec<u8>> {
        fs::read(path)
    }

    fn read_link(&self, path: &Path) -> io::Result<PathBuf> {
        fs::read_link(path)
    }

    fn create_dir(&self, path: &Path) -> io::Result<()> {
        fs::create_dir(path)
    }

    fn copy_file(&self, src: &Path, dst: &Path) -> io::Result<()> {
        fs::copy(src, dst).map(|_| ())
    }

    fn copy_symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link)
        }
        #[cfg(not(unix))]
        {
            let _ = (target, link);
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "当前平台不支持创建符号链接",
            ))
        }
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        fs::remove_file(path)
    }

    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        fs::remove_dir_all(path)
    }

    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        #[cfg(unix)]
        {
            File::open(dir)?.sync_all()
        }
        #[cfg(not(unix))]
        {
            let _ = dir;
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// 结果与错误
// ---------------------------------------------------------------------------

/// 受管安装的切换布局。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwitchLayout {
    /// 独立包装根（macOS .app）：同父目录完整重命名旧根与新根。
    BundleRoot,
    /// 共享安装根（Windows）：只原子替换白名单受管文件。
    SharedRoot,
}

impl SwitchLayout {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BundleRoot => "bundle-root",
            Self::SharedRoot => "shared-root",
        }
    }
}

/// 切换失败发生的阶段（回滚本身是否失败另见 SwitchError.rollback_failed）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwitchFailureStage {
    /// 校验事务/布局/受管目标/备份保护失败，未改动安装位置与事务阶段。
    Validation,
    /// 备份旧版快照或写日志阶段失败，已按需回滚/收敛事务阶段。
    Backup,
    /// 替换、验证或切换后收尾失败，已按需回滚/收敛事务阶段。
    Replace,
}

impl SwitchFailureStage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Validation => "validation",
            Self::Backup => "backup",
            Self::Replace => "replace",
        }
    }
}

/// 切换成功结果；phase 恒为 switched，不含成功结果（健康提交由 CR-21 负责）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SwitchOutcome {
    pub layout: SwitchLayout,
    pub transaction_id: String,
    pub phase: tx::TransactionPhase,
    /// 已替换的受管目标（绝对路径文本；独立包装根为安装根路径文本）。
    pub replaced_targets: Vec<String>,
    /// 事务备份区（旧版完整镜像，保留不删）。
    pub backup_dir: PathBuf,
    /// 切换日志步骤（按 seq 升序）。
    pub steps: Vec<tx::SwitchStep>,
    /// 不阻断结果但需披露的收尾警告（例如隔离旧版目录清理失败）。
    pub warnings: Vec<String>,
}

/// 切换失败错误。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SwitchError {
    /// 失败发生的阶段；回滚失败时仍保持原始失败阶段，另由 rollback_failed 标识。
    pub stage: SwitchFailureStage,
    /// 面向用户的失败说明（不含控制字符）。
    pub message: String,
    /// 失败收敛后已持久化的事务阶段；校验失败时为校验前阶段。
    pub phase: Option<tx::TransactionPhase>,
    /// 回滚本身失败（未完整恢复旧版或清理/持久化出现诊断）；此时绝不宣称已回滚。
    pub rollback_failed: bool,
    /// 回滚与收尾的诊断/警告信息。
    pub diagnostics: Vec<String>,
}

impl SwitchError {
    fn validation(message: impl Into<String>, phase: Option<tx::TransactionPhase>) -> Self {
        Self {
            stage: SwitchFailureStage::Validation,
            message: message.into(),
            phase,
            rollback_failed: false,
            diagnostics: Vec::new(),
        }
    }

    /// 是否已完整回滚并持久化为 rolled-back-switch-failed。
    pub fn rolled_back(&self) -> bool {
        !self.rollback_failed && self.phase == Some(tx::TransactionPhase::RolledBackSwitchFailed)
    }
}

impl std::fmt::Display for SwitchError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}（阶段 {}）", self.message, self.stage.as_str())?;
        if self.rollback_failed {
            write!(formatter, "；回滚失败")?;
        }
        if !self.diagnostics.is_empty() {
            write!(formatter, "；诊断：{}", self.diagnostics.join("；"))?;
        }
        Ok(())
    }
}

impl std::error::Error for SwitchError {}

// ---------------------------------------------------------------------------
// 公共入口
// ---------------------------------------------------------------------------

/// 用生产文件系统执行受管安装切换。调用方必须已持有事务 OS 独占锁。
pub fn switch_managed_install(
    config_path: &Path,
    transaction_dir: &Path,
) -> Result<SwitchOutcome, SwitchError> {
    switch_managed_install_with(config_path, transaction_dir, &StdSwitchFs)
}

/// 用可注入文件系统执行受管安装切换。
pub fn switch_managed_install_with(
    config_path: &Path,
    transaction_dir: &Path,
    fs: &dyn SwitchFs,
) -> Result<SwitchOutcome, SwitchError> {
    let phase_before = tx::load_transaction(transaction_dir)
        .ok()
        .and_then(|view| view.state.map(|state| state.phase));
    let prepared = prepare(config_path, transaction_dir, fs)
        .map_err(|message| SwitchError::validation(message, phase_before))?;
    let initial_phase = prepared.state.phase;
    let tx_dir = prepared.tx_dir.clone();
    let mut current_phase = initial_phase;

    if initial_phase == tx::TransactionPhase::CommitPending {
        match tx::advance_transaction_phase(
            &tx_dir,
            tx::TransactionPhase::Switching,
            None,
            None,
            None,
        ) {
            Ok(state) => current_phase = state.phase,
            Err(err) => {
                let mut error = SwitchError::validation(
                    format!("进入 switching 阶段失败：{err}"),
                    Some(initial_phase),
                );
                error.diagnostics.push(err);
                return Err(error);
            }
        }
    }

    execute(&prepared, fs, current_phase)
}

// ---------------------------------------------------------------------------
// 校验与准备
// ---------------------------------------------------------------------------

struct PreparedSharedItem {
    target: PathBuf,
    source: PathBuf,
    backup: PathBuf,
}

struct Prepared {
    layout: SwitchLayout,
    transaction_id: String,
    tx_dir: PathBuf,
    install_root: PathBuf,
    unpacked_root: PathBuf,
    backup_dir: PathBuf,
    state: tx::TransactionState,
    old_expectation: InstallExpectation,
    new_expectation: InstallExpectation,
    shared_items: Vec<PreparedSharedItem>,
}

fn prepare(
    config_path: &Path,
    transaction_dir: &Path,
    fs: &dyn SwitchFs,
) -> Result<Prepared, String> {
    let (tx_dir, transaction_id) = validate_transaction_dir(config_path, transaction_dir)?;
    let view = tx::load_transaction(&tx_dir).map_err(|err| format!("读取事务状态失败：{err}"))?;
    if view.is_unknown()
        || view.state.is_none()
        || view.state_problem.is_some()
        || view.log_problem.is_some()
    {
        let mut details = Vec::new();
        if let Some(problem) = &view.state_problem {
            details.push(format!("状态文件问题：{problem}"));
        }
        if let Some(problem) = &view.log_problem {
            details.push(format!("变化日志问题：{problem}"));
        }
        return Err(format!(
            "事务 {} 状态未知或损坏，拒绝切换{}",
            transaction_id,
            if details.is_empty() {
                String::new()
            } else {
                format!("（{}）", details.join("；"))
            }
        ));
    }
    let state = view.state.clone().expect("已检查事务状态存在");
    state.validate()?;
    if state.transaction_id != transaction_id {
        return Err(format!(
            "事务目录 {} 的状态归属为 {}，拒绝切换",
            transaction_id, state.transaction_id
        ));
    }
    if !matches!(
        state.phase,
        tx::TransactionPhase::CommitPending | tx::TransactionPhase::Switching
    ) {
        return Err(format!(
            "事务 {} 当前阶段为 {}，只有 commit-pending 或 switching 允许切换",
            transaction_id,
            state.phase.as_str()
        ));
    }

    let platform = state.launch_context.platform.clone();
    let layout_kind = match platform.as_str() {
        "macos-x64" | "macos-arm64" => SwitchLayout::BundleRoot,
        "windows-x64" => SwitchLayout::SharedRoot,
        other => return Err(format!("不支持的更新平台标识：{other}")),
    };
    if state.launch_context.current_version == state.version {
        return Err(format!(
            "新旧版本相同（{}），拒绝切换",
            state.version
        ));
    }
    let old_expectation = InstallExpectation::for_platform(
        &platform,
        &state.launch_context.current_version,
    )
    .map_err(|err| format!("旧版安装期望无效：{err}"))?;
    old_expectation.validate()?;
    let new_expectation =
        InstallExpectation::for_platform(&platform, &state.version)
            .map_err(|err| format!("新版安装期望无效：{err}"))?;
    new_expectation.validate()?;

    let install_root = absolute_path(Path::new(&state.install_root))?;
    let unpacked_dir = tx::unpacked_dir(&tx_dir);
    let backup_dir = tx::backup_dir(&tx_dir);
    match fs.kind(&backup_dir).map_err(|err| format!("读取事务备份区失败：{err}"))? {
        SwitchEntryKind::Directory => {}
        _ => return Err(format!("事务备份区 {} 不是目录", backup_dir.display())),
    }

    // 旧版安装根必须是当前平台可识别的受管安装。
    match layout_kind {
        SwitchLayout::BundleRoot => {
            let name_ok = install_root.file_name().and_then(|name| name.to_str())
                == Some(layout::MACOS_APP_BUNDLE_DIR_ENTRY);
            if !name_ok {
                return Err(format!(
                    "安装根 {} 不是标准 {} 应用包",
                    install_root.display(),
                    layout::MACOS_APP_BUNDLE_DIR_ENTRY
                ));
            }
        }
        SwitchLayout::SharedRoot => {
            // 共享根要求安装根目录存在且其下受管条目可识别（下面统一做受管校验）。
        }
    }
    let old_classification = delivery::classify_install_root(&install_root, &old_expectation);
    if !old_classification.is_managed() {
        return Err(format!(
            "旧版安装根 {} 不是可识别的受管安装：{}",
            install_root.display(),
            old_classification
                .reason()
                .unwrap_or("未知原因")
        ));
    }

    let (unpacked_root, shared_items) = match layout_kind {
        SwitchLayout::BundleRoot => {
            let new_root = unpacked_dir.join(layout::MACOS_APP_BUNDLE_DIR_ENTRY);
            match kind_optional(fs, &new_root)? {
                Some(SwitchEntryKind::Directory) => {}
                _ => {
                    return Err(format!(
                        "事务解包区缺少新版应用包目录：{}",
                        new_root.display()
                    ));
                }
            }
            let new_classification =
                delivery::classify_install_root(&new_root, &new_expectation);
            if !new_classification.is_managed() {
                return Err(format!(
                    "新版应用包 {} 未通过受管校验：{}",
                    new_root.display(),
                    new_classification.reason().unwrap_or("未知原因")
                ));
            }
            let existing = fs.read_dir_names(&backup_dir)
                .map_err(|err| format!("读取事务备份区条目失败：{err}"))?;
            if !existing.is_empty() {
                return Err(format!(
                    "事务备份区 {} 非空，拒绝覆盖已有备份内容",
                    backup_dir.display()
                ));
            }
            (new_root, Vec::new())
        }
        SwitchLayout::SharedRoot => {
            match kind_optional(fs, &unpacked_dir)? {
                Some(SwitchEntryKind::Directory) => {}
                _ => {
                    return Err(format!(
                        "事务解包区 {} 不存在或不是目录",
                        unpacked_dir.display()
                    ));
                }
            }
            let new_classification =
                delivery::classify_install_root(&unpacked_dir, &new_expectation);
            if !new_classification.is_managed() {
                return Err(format!(
                    "新版安装根 {} 未通过受管校验：{}",
                    unpacked_dir.display(),
                    new_classification.reason().unwrap_or("未知原因")
                ));
            }
            let items = prepare_shared_items(&state, &tx_dir, &install_root, &backup_dir, fs)?;
            (unpacked_dir.clone(), items)
        }
    };

    Ok(Prepared {
        layout: layout_kind,
        transaction_id,
        tx_dir,
        install_root,
        unpacked_root,
        backup_dir,
        state,
        old_expectation,
        new_expectation,
        shared_items,
    })
}

fn prepare_shared_items(
    state: &tx::TransactionState,
    tx_dir: &Path,
    install_root: &Path,
    backup_dir: &Path,
    fs: &dyn SwitchFs,
) -> Result<Vec<PreparedSharedItem>, String> {
    let allowed = layout::allowed_files_for_platform("windows-x64")
        .ok_or_else(|| "windows-x64 缺少白名单".to_string())?;
    let required = layout::required_files_for_platform("windows-x64")
        .ok_or_else(|| "windows-x64 缺少必需文件清单".to_string())?;
    let mut by_rel: BTreeMap<String, tx::TransactionPath> = BTreeMap::new();
    for path in &state.managed_paths {
        let (rel, _candidate) = resolve_managed_target(install_root, &path.target)?;
        if !allowed.contains(&rel.as_str()) {
            return Err(format!(
                "受管目标 {} 不在 windows-x64 白名单 {:?} 内，拒绝切换",
                rel, allowed
            ));
        }
        if by_rel.insert(rel.clone(), path.clone()).is_some() {
            return Err(format!("受管路径目标重复：{rel}"));
        }
    }
    for required_rel in required {
        if !by_rel.contains_key(*required_rel) {
            return Err(format!(
                "受管路径缺少必需文件 {required_rel}；共享安装根必须整体替换全部白名单文件，避免混合安装"
            ));
        }
    }

    let mut items = Vec::new();
    for (rel, path) in by_rel {
        let target = lexical_normalize(&install_root.join(&rel));
        let source_expected = format!("unpacked/{rel}");
        let backup_expected = format!("backup/{rel}");
        let source = resolve_transaction_member(tx_dir, &path.source, &source_expected)?;
        let backup = resolve_transaction_member(tx_dir, &path.backup, &backup_expected)?;
        match kind_optional(fs, &source)? {
            Some(SwitchEntryKind::File) => {}
            Some(_) => {
                return Err(format!(
                    "新版来源 {} 不是普通文件，拒绝切换",
                    source.display()
                ));
            }
            None => {
                return Err(format!(
                    "新版来源 {} 不存在，拒绝切换",
                    source.display()
                ));
            }
        }
        match kind_optional(fs, &backup)? {
            None => {}
            Some(SwitchEntryKind::File) => {
                let old_bytes = fs
                    .read_file(&target)
                    .map_err(|err| format!("读取旧版受管文件 {} 失败：{err}", target.display()))?;
                let backup_bytes = fs
                    .read_file(&backup)
                    .map_err(|err| format!("读取已有备份 {} 失败：{err}", backup.display()))?;
                if old_bytes != backup_bytes {
                    return Err(format!(
                        "备份目标 {} 已存在且与旧版受管文件不一致，拒绝覆盖",
                        backup.display()
                    ));
                }
            }
            Some(_) => {
                return Err(format!(
                    "备份目标 {} 已存在且不是普通文件，拒绝覆盖",
                    backup.display()
                ));
            }
        }
        if backup.parent().map(Path::to_path_buf) != Some(backup_dir.to_path_buf()) {
            return Err(format!(
                "备份目标 {} 不在事务备份区 {}",
                backup.display(),
                backup_dir.display()
            ));
        }
        items.push(PreparedSharedItem {
            target,
            source,
            backup,
        });
    }
    Ok(items)
}

fn validate_transaction_dir(
    config_path: &Path,
    transaction_dir: &Path,
) -> Result<(PathBuf, String), String> {
    if !transaction_dir.is_dir() {
        return Err(format!(
            "事务目录不存在：{}",
            transaction_dir.display()
        ));
    }
    let tx_root = absolute_path(&tx::transactions_root(config_path))?;
    let dir = absolute_path(transaction_dir)?;
    if dir.parent() != Some(tx_root.as_path()) {
        return Err(format!(
            "事务目录 {} 不属于当前配置的事务根 {}",
            transaction_dir.display(),
            tx_root.display()
        ));
    }
    let transaction_id = dir
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("事务目录缺少合法目录名：{}", transaction_dir.display()))?
        .to_string();
    tx::validate_transaction_id(&transaction_id)?;
    Ok((dir, transaction_id))
}

pub(crate) fn resolve_managed_target(
    install_root: &Path,
    target_text: &str,
) -> Result<(String, PathBuf), String> {
    let raw = Path::new(target_text);
    let candidate = if raw.is_absolute() {
        lexical_normalize(raw)
    } else {
        lexical_normalize(&install_root.join(raw))
    };
    let rel_path = candidate
        .strip_prefix(install_root)
        .map_err(|_| format!("受管目标 {target_text} 越出安装根 {}", install_root.display()))?;
    let mut parts = Vec::new();
    for component in rel_path.components() {
        match component {
            Component::Normal(name) => {
                let text = name
                    .to_str()
                    .ok_or_else(|| format!("受管目标 {target_text} 含非 UTF-8 路径段"))?;
                parts.push(text.to_string());
            }
            _ => {
                return Err(format!(
                    "受管目标 {target_text} 只能指向安装根内的普通相对路径"
                ));
            }
        }
    }
    if parts.is_empty() {
        return Err(format!("受管目标 {target_text} 不能指向安装根本身"));
    }
    Ok((parts.join("/"), candidate))
}

pub(crate) fn resolve_transaction_member(
    tx_dir: &Path,
    text: &str,
    expected_rel: &str,
) -> Result<PathBuf, String> {
    let raw = Path::new(text);
    let candidate = if raw.is_absolute() {
        lexical_normalize(raw)
    } else {
        lexical_normalize(&tx_dir.join(raw))
    };
    let rel = candidate
        .strip_prefix(tx_dir)
        .map_err(|_| format!("事务路径 {text} 越出事务目录"))?;
    let mut parts = Vec::new();
    for component in rel.components() {
        match component {
            Component::Normal(name) => {
                let segment = name
                    .to_str()
                    .ok_or_else(|| format!("事务路径 {text} 含非 UTF-8 路径段"))?;
                parts.push(segment.to_string());
            }
            _ => return Err(format!("事务路径 {text} 含非常规路径段")),
        }
    }
    let rel_text = parts.join("/");
    if rel_text != expected_rel {
        return Err(format!(
            "事务路径 {text} 必须指向 {expected_rel}（实际为 {rel_text}）"
        ));
    }
    Ok(candidate)
}

// ---------------------------------------------------------------------------
// 执行与成功收尾
// ---------------------------------------------------------------------------

#[derive(Default)]
struct BundleState {
    staging: Option<PathBuf>,
    quarantine: Option<PathBuf>,
    old_moved: bool,
    new_installed: bool,
}

struct CompletedShared {
    target: PathBuf,
    backup: PathBuf,
}

fn execute(
    prepared: &Prepared,
    fs: &dyn SwitchFs,
    _phase: tx::TransactionPhase,
) -> Result<SwitchOutcome, SwitchError> {
    let mut bundle_state = BundleState::default();
    let mut completed_shared: Vec<CompletedShared> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    let forward = match prepared.layout {
        SwitchLayout::BundleRoot => forward_bundle(prepared, fs, &mut bundle_state, &mut warnings),
        SwitchLayout::SharedRoot => {
            forward_shared(prepared, fs, &mut completed_shared, &mut warnings)
        }
    };
    if let Err((stage, message)) = forward {
        return Err(finalize_failure(
            prepared,
            fs,
            stage,
            message,
            &mut bundle_state,
            &completed_shared,
            warnings,
        ));
    }

    // 所有受管修改已完成；最后再按目标版本核对受管安装。
    let verified = delivery::classify_install_root(&prepared.install_root, &prepared.new_expectation);
    if !verified.is_managed() {
        let message = format!(
            "切换后的安装根 {} 未通过目标版本受管校验：{}",
            prepared.install_root.display(),
            verified.reason().unwrap_or("未知原因")
        );
        return Err(finalize_failure(
            prepared,
            fs,
            SwitchFailureStage::Replace,
            message,
            &mut bundle_state,
            &completed_shared,
            warnings,
        ));
    }

    match tx::advance_transaction_phase(
        &prepared.tx_dir,
        tx::TransactionPhase::Switched,
        None,
        None,
        None,
    ) {
        Ok(state) => {
            // 成功切换后隔离的旧根可清理；事务备份区备份必须保留。
            if prepared.layout == SwitchLayout::BundleRoot {
                if let Some(quarantine) = bundle_state.quarantine.clone() {
                    if matches!(kind_optional(fs, &quarantine), Ok(Some(_))) {
                        if let Err(err) = fs.remove_dir_all(&quarantine) {
                            warnings.push(format!(
                                "清理隔离旧版目录 {} 失败（备份仍保留）：{err}",
                                quarantine.display()
                            ));
                        } else if let Some(parent) = quarantine.parent() {
                            if let Err(err) = fs.sync_dir(parent) {
                                warnings.push(format!(
                                    "同步安装父目录 {} 失败：{err}",
                                    parent.display()
                                ));
                            }
                        }
                    }
                    bundle_state.quarantine = None;
                    bundle_state.old_moved = false;
                }
            }
            let steps = match tx::read_switch_log(&prepared.tx_dir) {
                Ok(steps) => steps,
                Err(err) => {
                    warnings.push(format!("读取切换日志失败：{err}"));
                    Vec::new()
                }
            };
            let replaced_targets = match prepared.layout {
                SwitchLayout::BundleRoot => {
                    vec![prepared.install_root.to_string_lossy().into_owned()]
                }
                SwitchLayout::SharedRoot => prepared
                    .shared_items
                    .iter()
                    .map(|item| item.target.to_string_lossy().into_owned())
                    .collect(),
            };
            Ok(SwitchOutcome {
                layout: prepared.layout,
                transaction_id: prepared.transaction_id.clone(),
                phase: state.phase,
                replaced_targets,
                backup_dir: prepared.backup_dir.clone(),
                steps,
                warnings,
            })
        }
        Err(err) => finalize_failure(
            prepared,
            fs,
            SwitchFailureStage::Replace,
            format!("推进 switched 阶段失败：{err}"),
            &mut bundle_state,
            &completed_shared,
            warnings,
        )
        .into_err(),
    }
}

// execute 内层把 finalize_failure（返回 SwitchError）统一转成 Result。
trait IntoErr {
    fn into_err(self) -> Result<SwitchOutcome, SwitchError>;
}
impl IntoErr for SwitchError {
    fn into_err(self) -> Result<SwitchOutcome, SwitchError> {
        Err(self)
    }
}

fn forward_bundle(
    prepared: &Prepared,
    fs: &dyn SwitchFs,
    state: &mut BundleState,
    warnings: &mut Vec<String>,
) -> Result<(), (SwitchFailureStage, String)> {
    let install_root = &prepared.install_root;
    let parent = install_root.parent().ok_or_else(|| {
        (
            SwitchFailureStage::Replace,
            format!("安装根 {} 没有父目录", install_root.display()),
        )
    })?;

    // 1. 完整旧版快照先复制到事务备份区 backup/（作为旧版安装根镜像），并写 Backup 日志。
    // 旧版安装根是 `DSH Web Launcher.app` 应用包，备份区里保留同名子目录，使 CR-23
    // locate_snapshot_root 在 backup/ 下找到唯一可启动应用包，且命名与标准布局一致。
    let backup_app = prepared
        .backup_dir
        .join(layout::MACOS_APP_BUNDLE_DIR_ENTRY);
    fs.create_dir(&backup_app).map_err(|err| {
        (
            SwitchFailureStage::Backup,
            format!("创建旧版快照目录 {} 失败：{err}", backup_app.display()),
        )
    })?;
    copy_dir_contents(fs, install_root, &backup_app).map_err(|message| {
        (
            SwitchFailureStage::Backup,
            format!("保存旧版完整快照到 {} 失败：{message}", prepared.backup_dir.display()),
        )
    })?;
    if let Err(err) = fs.sync_dir(&prepared.backup_dir) {
        return Err((
            SwitchFailureStage::Backup,
            format!("同步事务备份区 {} 失败：{err}", prepared.backup_dir.display()),
        ));
    }
    append_step(
        prepared,
        fs,
        tx::SwitchStepKind::Backup,
        install_root.to_string_lossy().into_owned(),
        Some(install_root.to_string_lossy().into_owned()),
        Some(backup_app.to_string_lossy().into_owned()),
        "完整旧版应用包快照已保存",
        SwitchFailureStage::Backup,
    )?;

    // 2. 先把新版应用包复制到安装位置同父目录的临时暂存目录（为同卷 rename 做准备）。
    let staging = unique_sibling_path(fs, parent, SWITCH_BUNDLE_STAGE_PREFIX, &prepared.transaction_id)
        .map_err(|message| (SwitchFailureStage::Replace, message))?;
    fs.create_dir(&staging).map_err(|err| {
        (
            SwitchFailureStage::Replace,
            format!("创建新版暂存目录 {} 失败：{err}", staging.display()),
        )
    })?;
    state.staging = Some(staging.clone());
    copy_dir_contents(fs, &prepared.unpacked_root, &staging).map_err(|message| {
        cleanup_staging(fs, state, warnings);
        (
            SwitchFailureStage::Replace,
            format!("暂存新版应用包到 {} 失败：{message}", staging.display()),
        )
    })?;
    if let Err(err) = fs.sync_dir(&staging) {
        cleanup_staging(fs, state, warnings);
        return Err((
            SwitchFailureStage::Replace,
            format!("同步新版暂存目录 {} 失败：{err}", staging.display()),
        ));
    }
    if let Err(err) = fs.sync_dir(parent) {
        cleanup_staging(fs, state, warnings);
        return Err((
            SwitchFailureStage::Replace,
            format!("同步安装父目录 {} 失败：{err}", parent.display()),
        ));
    }
    append_step(
        prepared,
        fs,
        tx::SwitchStepKind::Note,
        install_root.to_string_lossy().into_owned(),
        Some(staging.to_string_lossy().into_owned()),
        None,
        "新版应用包已暂存到安装位置同父目录",
        SwitchFailureStage::Replace,
    )
    .map_err(|failure| {
        cleanup_staging(fs, state, warnings);
        failure
    })?;

    // 3. 同父目录重命名：旧根移入隔离路径，再把暂存的新根换入安装位置。
    let quarantine = unique_sibling_path(
        fs,
        parent,
        SWITCH_BUNDLE_QUARANTINE_PREFIX,
        &prepared.transaction_id,
    )
    .map_err(|message| {
        cleanup_staging(fs, state, warnings);
        (SwitchFailureStage::Replace, message)
    })?;
    fs.rename(install_root, &quarantine).map_err(|err| {
        cleanup_staging(fs, state, warnings);
        (
            SwitchFailureStage::Replace,
            format!(
                "移出旧版应用包 {} 到隔离路径 {} 失败：{err}",
                install_root.display(),
                quarantine.display()
            ),
        )
    })?;
    state.old_moved = true;
    state.quarantine = Some(quarantine.clone());

    append_step(
        prepared,
        fs,
        tx::SwitchStepKind::Note,
        install_root.to_string_lossy().into_owned(),
        Some(quarantine.to_string_lossy().into_owned()),
        None,
        "旧版应用包已移入隔离路径等待换入新版",
        SwitchFailureStage::Replace,
    )?;

    fs.rename(&staging, install_root).map_err(|err| {
        (
            SwitchFailureStage::Replace,
            format!(
                "把新版应用包暂存目录 {} 换入安装位置 {} 失败：{err}",
                staging.display(),
                install_root.display()
            ),
        )
    })?;
    state.staging = None;
    state.new_installed = true;

    append_step(
        prepared,
        fs,
        tx::SwitchStepKind::Replace,
        install_root.to_string_lossy().into_owned(),
        Some(prepared.unpacked_root.to_string_lossy().into_owned()),
        Some(prepared.backup_dir.to_string_lossy().into_owned()),
        "新版应用包已完整替换到安装位置",
        SwitchFailureStage::Replace,
    )?;

    if let Err(err) = fs.sync_dir(parent) {
        return Err((
            SwitchFailureStage::Replace,
            format!("同步安装父目录 {} 失败：{err}", parent.display()),
        ));
    }
    Ok(())
}

fn forward_shared(
    prepared: &Prepared,
    fs: &dyn SwitchFs,
    completed: &mut Vec<CompletedShared>,
    _warnings: &mut Vec<String>,
) -> Result<(), (SwitchFailureStage, String)> {
    // 1. 先保存全部白名单受管文件的旧版快照到 backup/ 并写 Backup 日志；不覆盖已有备份。
    for item in &prepared.shared_items {
        let existing = kind_optional(fs, &item.backup)
            .map_err(|message| (SwitchFailureStage::Backup, message))?;
        match existing {
            Some(SwitchEntryKind::File) => {
                let old_bytes = fs.read_file(&item.target).map_err(|err| {
                    (
                        SwitchFailureStage::Backup,
                        format!("读取旧版受管文件 {} 失败：{err}", item.target.display()),
                    )
                })?;
                let backup_bytes = fs.read_file(&item.backup).map_err(|err| {
                    (
                        SwitchFailureStage::Backup,
                        format!("读取已有备份 {} 失败：{err}", item.backup.display()),
                    )
                })?;
                if old_bytes != backup_bytes {
                    return Err((
                        SwitchFailureStage::Backup,
                        format!(
                            "备份目标 {} 已存在且与旧版受管文件不一致，拒绝覆盖",
                            item.backup.display()
                        ),
                    ));
                }
            }
            Some(_) => {
                return Err((
                    SwitchFailureStage::Backup,
                    format!(
                        "备份目标 {} 已存在且不是普通文件，拒绝覆盖",
                        item.backup.display()
                    ),
                ));
            }
            None => {
                fs.copy_file(&item.target, &item.backup).map_err(|err| {
                    (
                        SwitchFailureStage::Backup,
                        format!(
                            "复制旧版受管文件 {} 到备份 {} 失败：{err}",
                            item.target.display(),
                            item.backup.display()
                        ),
                    )
                })?;
                if let Some(parent) = item.backup.parent() {
                    fs.sync_dir(parent).map_err(|err| {
                        (
                            SwitchFailureStage::Backup,
                            format!("同步备份目录 {} 失败：{err}", parent.display()),
                        )
                    })?;
                }
                append_step(
                    prepared,
                    fs,
                    tx::SwitchStepKind::Backup,
                    item.backup.to_string_lossy().into_owned(),
                    Some(item.target.to_string_lossy().into_owned()),
                    Some(item.backup.to_string_lossy().into_owned()),
                    "旧版受管文件已保存到事务备份区",
                    SwitchFailureStage::Backup,
                )?;
            }
        }
    }

    // 2. 逐项同目录临时文件 + 原子重命名替换受管文件；每项完成后记录 Replace。
    for item in &prepared.shared_items {
        let parent = item.target.parent().ok_or_else(|| {
            (
                SwitchFailureStage::Replace,
                format!("受管目标 {} 没有父目录", item.target.display()),
            )
        })?;
        let temp = unique_sibling_path(
            fs,
            parent,
            SWITCH_TEMP_FILE_PREFIX,
            &prepared.transaction_id,
        )
        .map_err(|message| (SwitchFailureStage::Replace, message))?;
        if let Err(err) = fs.copy_file(&item.source, &temp) {
            let _ = fs.remove_file(&temp);
            return Err((
                SwitchFailureStage::Replace,
                format!(
                    "复制新版受管文件 {} 到临时文件 {} 失败：{err}",
                    item.source.display(),
                    temp.display()
                ),
            ));
        }
        if let Err(err) = fs.rename(&temp, &item.target) {
            let _ = fs.remove_file(&temp);
            return Err((
                SwitchFailureStage::Replace,
                format!(
                    "原子替换受管目标 {} 失败：{err}",
                    item.target.display()
                ),
            ));
        }
        completed.push(CompletedShared {
            target: item.target.clone(),
            backup: item.backup.clone(),
        });
        if let Err(err) = fs.sync_dir(parent) {
            return Err((
                SwitchFailureStage::Replace,
                format!("同步受管目标目录 {} 失败：{err}", parent.display()),
            ));
        }
        append_step(
            prepared,
            fs,
            tx::SwitchStepKind::Replace,
            item.target.to_string_lossy().into_owned(),
            Some(item.source.to_string_lossy().into_owned()),
            Some(item.backup.to_string_lossy().into_owned()),
            "受管文件已由新版原子替换",
            SwitchFailureStage::Replace,
        )?;
    }
    Ok(())
}

fn cleanup_staging(fs: &dyn SwitchFs, state: &mut BundleState, warnings: &mut Vec<String>) {
    if let Some(staging) = state.staging.take() {
        if matches!(kind_optional(fs, &staging), Ok(Some(_))) {
            if let Err(err) = fs.remove_dir_all(&staging) {
                warnings.push(format!(
                    "清理新版暂存目录 {} 失败：{err}",
                    staging.display()
                ));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 失败收敛与逆序回滚
// ---------------------------------------------------------------------------

#[derive(Default)]
struct RollbackReport {
    problems: Vec<String>,
    warnings: Vec<String>,
}

fn finalize_failure(
    prepared: &Prepared,
    fs: &dyn SwitchFs,
    stage: SwitchFailureStage,
    message: String,
    bundle_state: &mut BundleState,
    completed_shared: &[CompletedShared],
    forward_warnings: Vec<String>,
) -> SwitchError {
    let mut diagnostics: Vec<String> = Vec::new();
    diagnostics.extend(forward_warnings);
    let mut persisted_phase = Some(tx::TransactionPhase::Switching);

    match tx::advance_transaction_phase(
        &prepared.tx_dir,
        tx::TransactionPhase::RollingBack,
        Some(tx::RollbackReason::SwitchFailed),
        None,
        None,
    ) {
        Ok(state) => persisted_phase = Some(state.phase),
        Err(err) => diagnostics.push(format!("进入 rolling-back 阶段失败：{err}")),
    }
    let _ = tx::append_switch_step(
        &prepared.tx_dir,
        tx::SwitchStepKind::Note,
        prepared.install_root.to_string_lossy().into_owned(),
        None,
        None,
        sanitize_log_text(&format!("切换失败，开始按切换日志逆序回滚：{message}")),
    );

    let report = match prepared.layout {
        SwitchLayout::BundleRoot => rollback_bundle(prepared, fs, bundle_state),
        SwitchLayout::SharedRoot => rollback_shared(prepared, fs, completed_shared),
    };
    let rollback_failed = !report.problems.is_empty();
    diagnostics.extend(report.problems.iter().cloned());
    diagnostics.extend(report.warnings.iter().cloned());

    let now = timefmt::now_rfc3339();
    let (target_phase, result) = if rollback_failed {
        let detail = if report.problems.is_empty() {
            message.clone()
        } else {
            format!("{message}；{}", report.problems.join("；"))
        };
        (
            tx::TransactionPhase::RollbackFailed,
            tx::TransactionResult {
                outcome: tx::TransactionOutcome::RollbackFailed,
                message: sanitize_result_message(&format!(
                    "替换失败且回滚未完成：{detail}"
                )),
                at: now,
            },
        )
    } else {
        (
            tx::TransactionPhase::RolledBackSwitchFailed,
            tx::TransactionResult {
                outcome: tx::TransactionOutcome::ReplacementFailedRolledBack,
                message: sanitize_result_message(&format!("替换失败已回滚：{message}")),
                at: now,
            },
        )
    };

    match tx::advance_transaction_phase(
        &prepared.tx_dir,
        target_phase,
        Some(tx::RollbackReason::SwitchFailed),
        Some(result),
        None,
    ) {
        Ok(state) => persisted_phase = Some(state.phase),
        Err(err) => diagnostics.push(format!(
            "持久化回滚终态 {} 失败：{err}",
            target_phase.as_str()
        )),
    }

    SwitchError {
        stage,
        message: sanitize_log_text(&message),
        phase: persisted_phase,
        rollback_failed,
        diagnostics,
    }
}

fn rollback_bundle(
    prepared: &Prepared,
    fs: &dyn SwitchFs,
    state: &mut BundleState,
) -> RollbackReport {
    let mut report = RollbackReport::default();
    let install_root = &prepared.install_root;
    let parent = match install_root.parent() {
        Some(parent) => parent,
        None => {
            report.problems.push(format!(
                "安装根 {} 没有父目录，无法恢复旧版",
                install_root.display()
            ));
            return report;
        }
    };

    // 若新版已占据安装位置，先隔离/清理它，为恢复旧根腾出位置。
    if state.new_installed {
        let failed_new = match unique_sibling_path(
            fs,
            parent,
            SWITCH_BUNDLE_FAILED_PREFIX,
            &prepared.transaction_id,
        ) {
            Ok(path) => path,
            Err(message) => {
                report.problems.push(message);
                PathBuf::new()
            }
        };
        if !failed_new.as_os_str().is_empty() {
            match fs.rename(install_root, &failed_new) {
                Ok(()) => {
                    if let Err(err) = fs.remove_dir_all(&failed_new) {
                        report.warnings.push(format!(
                            "失败的新版应用包已隔离到 {}，但清理失败：{err}",
                            failed_new.display()
                        ));
                    }
                }
                Err(rename_err) => match fs.remove_dir_all(install_root) {
                    Ok(()) => {}
                    Err(remove_err) => {
                        report.problems.push(format!(
                            "移走或清理新版安装根 {} 失败：{rename_err}；{remove_err}",
                            install_root.display()
                        ));
                    }
                },
            }
        }
        state.new_installed = match kind_optional(fs, install_root) {
            Ok(None) => false,
            _ => true,
        };
        let _ = fs.sync_dir(parent);
    }

    // 旧根已移入隔离路径时重命名回安装位置。
    if state.old_moved {
        match state.quarantine.clone() {
            Some(quarantine) => {
                let target_free = matches!(kind_optional(fs, install_root), Ok(None));
                if target_free {
                    match fs.rename(&quarantine, install_root) {
                        Ok(()) => {
                            state.old_moved = false;
                            state.quarantine = None;
                            if let Err(err) = fs.sync_dir(parent) {
                                report.warnings.push(format!(
                                    "同步安装父目录 {} 失败：{err}",
                                    parent.display()
                                ));
                            }
                        }
                        Err(err) => report.problems.push(format!(
                            "恢复旧版应用包失败：无法将隔离目录 {} 重命名回 {}：{err}",
                            quarantine.display(),
                            install_root.display()
                        )),
                    }
                } else if state.new_installed {
                    report.problems.push(format!(
                        "无法恢复旧版应用包：安装位置 {} 仍被新版占用",
                        install_root.display()
                    ));
                } else {
                    // 安装位置存在且不是新版：旧根可能尚未移走（不应出现在 old_moved 状态）；
                    // 保守判定为无法确定，不谎报恢复成功。
                    report.problems.push(format!(
                        "无法恢复旧版应用包：安装位置 {} 已被其它内容占用",
                        install_root.display()
                    ));
                }
            }
            None => report
                .problems
                .push("旧版隔离路径缺失，无法恢复旧版应用包".to_string()),
        }
    }

    // 清理尚未换入的暂存目录（失败的新版本文件）。
    cleanup_staging(fs, state, &mut report.warnings);

    if report.problems.is_empty() {
        if !state.old_moved {
            let classification =
                delivery::classify_install_root(install_root, &prepared.old_expectation);
            if !classification.is_managed() {
                report.problems.push(format!(
                    "回滚后安装根 {} 未通过旧版受管校验：{}",
                    install_root.display(),
                    classification.reason().unwrap_or("未知原因")
                ));
            }
        } else {
            report
                .problems
                .push("回滚后旧版应用包仍未恢复到安装位置".to_string());
        }
    }
    report
}

fn rollback_shared(
    prepared: &Prepared,
    fs: &dyn SwitchFs,
    completed: &[CompletedShared],
) -> RollbackReport {
    let mut report = RollbackReport::default();
    let mut restore: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();

    match tx::read_switch_log(&prepared.tx_dir) {
        Ok(steps) => {
            for step in steps.iter().rev() {
                if step.kind != tx::SwitchStepKind::Replace {
                    continue;
                }
                if !seen.insert(step.target.clone()) {
                    continue;
                }
                let target = PathBuf::from(&step.target);
                match &step.backup {
                    Some(backup_text) if !backup_text.is_empty() => {
                        restore.push((target, PathBuf::from(backup_text)));
                    }
                    _ => report.problems.push(format!(
                        "切换日志的 Replace 步骤缺少备份路径，无法恢复 {}",
                        step.target
                    )),
                }
            }
        }
        Err(err) => {
            report
                .warnings
                .push(format!("读取切换日志失败，改用本次已完成动作回滚：{err}"));
        }
    }
    // 日志写入失败时最后的替换可能尚未入日志；用已完成列表补齐（更新更近者优先）。
    for entry in completed.iter().rev() {
        let target_text = entry.target.to_string_lossy().into_owned();
        if seen.insert(target_text) {
            restore.push((entry.target.clone(), entry.backup.clone()));
        }
    }

    for (target, backup) in restore {
        match restore_shared_file(fs, &target, &backup, &prepared.transaction_id) {
            Ok(()) => {}
            Err(message) => report.problems.push(format!(
                "恢复受管目标 {} 失败：{message}",
                target.display()
            )),
        }
    }

    if report.problems.is_empty() {
        let classification =
            delivery::classify_install_root(&prepared.install_root, &prepared.old_expectation);
        if !classification.is_managed() {
            report.problems.push(format!(
                "回滚后安装根 {} 未通过旧版受管校验：{}",
                prepared.install_root.display(),
                classification.reason().unwrap_or("未知原因")
            ));
        }
    }
    report
}

fn restore_shared_file(
    fs: &dyn SwitchFs,
    target: &Path,
    backup: &Path,
    transaction_id: &str,
) -> Result<(), String> {
    match kind_optional(fs, backup)? {
        Some(SwitchEntryKind::File) => {}
        Some(_) => return Err(format!("备份 {} 不是普通文件", backup.display())),
        None => return Err(format!("备份文件 {} 不存在", backup.display())),
    }
    let parent = target
        .parent()
        .ok_or_else(|| format!("目标 {} 没有父目录", target.display()))?;
    let temp = unique_sibling_path(fs, parent, SWITCH_TEMP_FILE_PREFIX, transaction_id)?;
    if let Err(err) = fs.copy_file(backup, &temp) {
        let _ = fs.remove_file(&temp);
        return Err(format!(
            "复制备份 {} 到临时文件 {} 失败：{err}",
            backup.display(),
            temp.display()
        ));
    }
    if let Err(err) = fs.rename(&temp, target) {
        let _ = fs.remove_file(&temp);
        return Err(format!(
            "将临时文件 {} 原子恢复为 {} 失败：{err}",
            temp.display(),
            target.display()
        ));
    }
    if let Err(err) = fs.sync_dir(parent) {
        return Err(format!("同步目标目录 {} 失败：{err}", parent.display()));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 通用辅助
// ---------------------------------------------------------------------------

fn append_step(
    prepared: &Prepared,
    _fs: &dyn SwitchFs,
    kind: tx::SwitchStepKind,
    target: String,
    source: Option<String>,
    backup: Option<String>,
    detail: &str,
    stage: SwitchFailureStage,
) -> Result<(), (SwitchFailureStage, String)> {
    tx::append_switch_step(
        &prepared.tx_dir,
        kind,
        sanitize_log_text(&target),
        source.map(|text| sanitize_log_text(&text)),
        backup.map(|text| sanitize_log_text(&text)),
        sanitize_log_text(detail),
    )
    .map(|_| ())
    .map_err(|err| (stage, format!("写入切换日志失败：{err}")))
}

pub(crate) fn copy_dir_contents(fs: &dyn SwitchFs, src: &Path, dst: &Path) -> Result<(), String> {
    let mut names = fs
        .read_dir_names(src)
        .map_err(|err| format!("读取源目录 {} 失败：{err}", src.display()))?;
    names.sort();
    for name in names {
        let child_src = src.join(&name);
        let child_dst = dst.join(&name);
        let kind = fs
            .kind(&child_src)
            .map_err(|err| format!("读取源条目 {} 失败：{err}", child_src.display()))?;
        match kind {
            SwitchEntryKind::File => {
                fs.copy_file(&child_src, &child_dst).map_err(|err| {
                    format!(
                        "复制 {} 到 {} 失败：{err}",
                        child_src.display(),
                        child_dst.display()
                    )
                })?;
            }
            SwitchEntryKind::Directory => {
                fs.create_dir(&child_dst).map_err(|err| {
                    format!("创建目录 {} 失败：{err}", child_dst.display())
                })?;
                copy_dir_contents(fs, &child_src, &child_dst)?;
            }
            SwitchEntryKind::Symlink => {
                let link_target = fs.read_link(&child_src).map_err(|err| {
                    format!("读取符号链接 {} 失败：{err}", child_src.display())
                })?;
                fs.copy_symlink(&link_target, &child_dst).map_err(|err| {
                    format!(
                        "复制符号链接 {} 到 {} 失败：{err}",
                        child_src.display(),
                        child_dst.display()
                    )
                })?;
            }
            SwitchEntryKind::Other => {
                return Err(format!(
                    "不支持复制特殊文件类型：{}",
                    child_src.display()
                ));
            }
        }
    }
    Ok(())
}

fn kind_optional(fs: &dyn SwitchFs, path: &Path) -> Result<Option<SwitchEntryKind>, String> {
    match fs.kind(path) {
        Ok(kind) => Ok(Some(kind)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("读取路径 {} 类型失败：{err}", path.display())),
    }
}

pub(crate) fn unique_sibling_path(
    fs: &dyn SwitchFs,
    parent: &Path,
    prefix: &str,
    transaction_id: &str,
) -> Result<PathBuf, String> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    for _ in 0..64 {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
        let name = format!("{prefix}{transaction_id}-{nanos}-{counter}");
        let path = parent.join(name);
        match fs.kind(&path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(path),
            Ok(_) => continue,
            Err(err) => {
                return Err(format!("检查临时路径 {} 失败：{err}", path.display()));
            }
        }
    }
    Err(format!(
        "无法在 {} 下生成唯一临时路径（前缀 {prefix}）",
        parent.display()
    ))
}

fn absolute_path(path: &Path) -> Result<PathBuf, String> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|err| format!("读取当前目录失败：{err}"))?
            .join(path)
    };
    Ok(lexical_normalize(&joined))
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                result.pop();
            }
            other => result.push(other.as_os_str()),
        }
    }
    result
}

fn sanitize_log_text(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "（空）".to_string()
    } else {
        trimmed.to_string()
    }
}

fn sanitize_result_message(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "替换失败已回滚".to_string()
    } else {
        trimmed.to_string()
    }
}
