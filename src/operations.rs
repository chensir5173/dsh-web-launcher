//! 受保护操作登记表（升级任务、插件写处理器）与 RAII 句柄。
//!
//! 锁顺序约定：协调器状态锁 → 登记表锁。`OperationHandle::drop` 只取登记表锁，
//! 不反向获取协调器锁；是否允许开始新操作由 `LifecycleCoordinator::begin_operation`
//! 在持有协调器状态锁时调用本表完成，因此登记与退出准入共用同一临界区。

use serde::{Deserialize, Serialize};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};

/// 受保护操作类别（序列化为 `upgrade` / `plugin-write` / `launcher-update`）。
/// 启动器更新是独立的宿主操作，不是 DSH 升级；`is_upgrading` 永不因它变为 true。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OperationKind {
    Upgrade,
    PluginWrite,
    LauncherUpdate,
}

impl OperationKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Upgrade => "upgrade",
            Self::PluginWrite => "plugin-write",
            Self::LauncherUpdate => "launcher-update",
        }
    }
}

/// 操作状态。终态即从登记表移除，所以进行中的条目只有 `running`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OperationStatus {
    Running,
}

/// 操作元数据快照：守卫弹框逐项渲染的数据来源，不含命令输出或日志。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OperationInfo {
    pub id: String,
    pub kind: OperationKind,
    pub title: String,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    /// 仅启动器更新登记项携带的事务与进度；普通升级/插件写保持原协议形状。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transaction_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancellable: Option<bool>,
    pub status: OperationStatus,
}

/// 登记新操作的入参（由协调器在准入通过后分配稳定 id）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewOperation {
    pub kind: OperationKind,
    pub title: String,
    pub detail: String,
    pub completed: Option<u64>,
    pub total: Option<u64>,
    pub transaction_id: Option<String>,
    pub version: Option<String>,
    pub phase: Option<String>,
    pub cancellable: Option<bool>,
}

impl NewOperation {
    pub fn new(kind: OperationKind, title: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            kind,
            title: title.into(),
            detail: detail.into(),
            completed: None,
            total: None,
            transaction_id: None,
            version: None,
            phase: None,
            cancellable: None,
        }
    }

    /// 升级任务。
    pub fn upgrade(title: impl Into<String>, detail: impl Into<String>) -> Self {
        Self::new(OperationKind::Upgrade, title, detail)
    }

    /// 插件写处理器（单个或批量只登记一条）。
    pub fn plugin_write(title: impl Into<String>, detail: impl Into<String>) -> Self {
        Self::new(OperationKind::PluginWrite, title, detail)
    }

    /// 独立的启动器更新活动项：包含事务、候选版本、阶段、进度和可取消标记。
    pub fn launcher_update(
        transaction_id: impl Into<String>,
        version: impl Into<String>,
        phase: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        let mut spec = Self::new(OperationKind::LauncherUpdate, "更新启动器", detail);
        spec.transaction_id = Some(transaction_id.into());
        spec.version = Some(version.into());
        spec.phase = Some(phase.into());
        spec.cancellable = Some(true);
        spec
    }

    pub fn with_progress(mut self, completed: u64, total: u64) -> Self {
        self.completed = Some(completed);
        self.total = Some(total);
        self
    }
}

#[derive(Default)]
struct RegistryInner {
    next_id: u64,
    entries: Vec<OperationInfo>,
}

/// 活动操作登记表。只由协调器写入；查询与 RAII 清理可独立加锁。
#[derive(Default)]
pub struct OperationRegistry {
    inner: Mutex<RegistryInner>,
}

impl OperationRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, RegistryInner> {
        // 登记表临界区不做可能 panic 的工作；即便外部发生 panic，Drop 清理也必须能拿到锁。
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 当前活动操作快照（按登记顺序）。
    pub fn snapshot(&self) -> Vec<OperationInfo> {
        self.lock().entries.clone()
    }

    pub fn len(&self) -> usize {
        self.lock().entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn get(&self, id: &str) -> Option<OperationInfo> {
        self.lock().entries.iter().find(|e| e.id == id).cloned()
    }

    pub fn has_kind(&self, kind: OperationKind) -> bool {
        self.lock().entries.iter().any(|e| e.kind == kind)
    }

    /// 由登记表派生的「升级进行中」，供对外状态与请求门禁使用。
    pub fn is_upgrading(&self) -> bool {
        self.has_kind(OperationKind::Upgrade)
    }

    /// 由登记表派生的「插件写进行中」；只读管理操作不登记。
    pub fn is_plugin_write_active(&self) -> bool {
        self.has_kind(OperationKind::PluginWrite)
    }

    /// 按给定 id 顺序取仍在进行的条目（守卫弹框的实时视图：进度更新可见，已完成条目自然消失）。
    pub(crate) fn filter_ids(&self, ids: &[String]) -> Vec<OperationInfo> {
        let inner = self.lock();
        ids.iter()
            .filter_map(|id| inner.entries.iter().find(|e| &e.id == id).cloned())
            .collect()
    }

    /// 插入新登记项并返回唯一持有它生命周期的句柄。
    /// 仅由协调器在确认允许登记（Normal / ClosePrompt）后、仍持状态锁时调用。
    pub(crate) fn insert(self: &Arc<Self>, spec: NewOperation) -> OperationHandle {
        let mut inner = self.lock();
        inner.next_id += 1;
        let id = format!("op-{}", inner.next_id);
        inner.entries.push(OperationInfo {
            id: id.clone(),
            kind: spec.kind,
            title: spec.title,
            detail: spec.detail,
            completed: spec.completed,
            total: spec.total,
            transaction_id: spec.transaction_id,
            version: spec.version,
            phase: spec.phase,
            cancellable: spec.cancellable,
            status: OperationStatus::Running,
        });
        OperationHandle {
            registry: Arc::clone(self),
            id,
        }
    }

    fn remove(&self, id: &str) -> bool {
        let mut inner = self.lock();
        let before = inner.entries.len();
        inner.entries.retain(|e| e.id != id);
        inner.entries.len() != before
    }

    fn update(&self, id: &str, detail: Option<String>, progress: Option<(u64, u64)>) -> bool {
        let mut inner = self.lock();
        match inner.entries.iter_mut().find(|e| e.id == id) {
            Some(entry) => {
                if let Some(detail) = detail {
                    entry.detail = detail;
                }
                if let Some((completed, total)) = progress {
                    entry.completed = Some(completed);
                    entry.total = Some(total);
                }
                true
            }
            None => false,
        }
    }

    /// 更新启动器更新项的阶段与进度；不能把普通操作升级成启动器更新项。
    fn update_launcher_update(
        &self,
        id: &str,
        phase: &str,
        detail: String,
        completed: Option<u64>,
        total: Option<u64>,
        cancellable: bool,
    ) -> bool {
        let mut inner = self.lock();
        match inner.entries.iter_mut().find(|entry| entry.id == id) {
            Some(entry) if entry.kind == OperationKind::LauncherUpdate => {
                entry.phase = Some(phase.to_string());
                entry.detail = detail;
                entry.completed = completed;
                entry.total = total;
                entry.cancellable = Some(cancellable);
                true
            }
            _ => false,
        }
    }
}

/// 活动操作的 RAII 句柄：持有期间登记项存在；Drop 时只移除自己这一项。
/// 不 Clone，避免重复释放；任务成功、错误返回、取消/丢弃与 panic 展开都走同一清理路径。
pub struct OperationHandle {
    registry: Arc<OperationRegistry>,
    id: String,
}

impl OperationHandle {
    pub fn id(&self) -> &str {
        &self.id
    }

    /// 读取当前登记项（已释放则为 None）。
    pub fn snapshot(&self) -> Option<OperationInfo> {
        self.registry.get(&self.id)
    }

    /// 更新面向用户的阶段说明。返回是否仍处于活动状态。
    pub fn update_detail(&self, detail: impl Into<String>) -> bool {
        self.registry.update(&self.id, Some(detail.into()), None)
    }

    /// 更新批量进度（已完成 / 总数）。返回是否仍处于活动状态。
    pub fn set_progress(&self, completed: u64, total: u64) -> bool {
        self.registry
            .update(&self.id, None, Some((completed, total)))
    }

    /// 同时更新阶段说明与进度。
    pub fn update(&self, detail: impl Into<String>, completed: u64, total: u64) -> bool {
        self.registry
            .update(&self.id, Some(detail.into()), Some((completed, total)))
    }

    /// 同步启动器更新登记的阶段、进度和取消可用性；返回是否仍活动。
    pub fn update_launcher_update(
        &self,
        phase: impl AsRef<str>,
        detail: impl Into<String>,
        completed: Option<u64>,
        total: Option<u64>,
        cancellable: bool,
    ) -> bool {
        self.registry.update_launcher_update(
            &self.id,
            phase.as_ref(),
            detail.into(),
            completed,
            total,
            cancellable,
        )
    }
}

impl Drop for OperationHandle {
    fn drop(&mut self) {
        self.registry.remove(&self.id);
    }
}

impl fmt::Debug for OperationHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OperationHandle")
            .field("id", &self.id)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn upgrade() -> NewOperation {
        NewOperation::upgrade("升级 dsh", "正在准备升级")
    }

    fn batch() -> NewOperation {
        NewOperation::plugin_write("批量升级插件", "准备升级 3 个插件").with_progress(0, 3)
    }

    #[test]
    fn insert_assigns_stable_ids_and_lists_in_registration_order() {
        let registry = Arc::new(OperationRegistry::new());
        assert!(registry.is_empty());
        let a = registry.insert(upgrade());
        let b = registry.insert(batch());
        assert_eq!(a.id(), "op-1");
        assert_eq!(b.id(), "op-2");
        let snap = registry.snapshot();
        assert_eq!(snap.len(), 2);
        assert_eq!(snap[0].id, "op-1");
        assert_eq!(snap[0].kind, OperationKind::Upgrade);
        assert_eq!(snap[0].status, OperationStatus::Running);
        assert_eq!(snap[1].id, "op-2");
        assert_eq!(snap[1].kind, OperationKind::PluginWrite);
        assert_eq!(snap[1].completed, Some(0));
        assert_eq!(snap[1].total, Some(3));
        assert!(registry.is_upgrading());
        assert!(registry.is_plugin_write_active());
        drop(a);
        assert!(!registry.is_upgrading());
        assert_eq!(registry.len(), 1);
        assert_eq!(registry.snapshot()[0].id, "op-2");
        drop(b);
        assert!(registry.is_empty());
        // id 不复用：释放后新登记继续递增。
        let c = registry.insert(upgrade());
        assert_eq!(c.id(), "op-3");
    }

    #[test]
    fn handle_updates_detail_and_progress_while_alive() {
        let registry = Arc::new(OperationRegistry::new());
        let handle = registry.insert(batch());
        assert!(handle.update_detail("正在升级第 2 个插件"));
        assert_eq!(
            registry.get(handle.id()).unwrap().detail,
            "正在升级第 2 个插件"
        );
        assert_eq!(registry.get(handle.id()).unwrap().completed, Some(0));
        assert!(handle.set_progress(2, 3));
        let info = registry.get(handle.id()).unwrap();
        assert_eq!(info.completed, Some(2));
        assert_eq!(info.total, Some(3));
        assert_eq!(info.detail, "正在升级第 2 个插件");
        assert!(handle.update("正在升级第 3 个插件", 3, 4));
        let info = handle.snapshot().unwrap();
        assert_eq!(info.detail, "正在升级第 3 个插件");
        assert_eq!((info.completed, info.total), (Some(3), Some(4)));
    }

    #[test]
    fn drop_after_manual_removal_or_update_is_harmless() {
        let registry = Arc::new(OperationRegistry::new());
        let handle = registry.insert(upgrade());
        assert!(registry.remove(handle.id()));
        assert!(handle.snapshot().is_none());
        assert!(!handle.update_detail("已结束"));
        assert!(!handle.set_progress(1, 1));
        drop(handle);
        assert!(registry.is_empty());
    }

    #[test]
    fn only_own_handle_is_removed_on_drop() {
        let registry = Arc::new(OperationRegistry::new());
        let keep = registry.insert(upgrade());
        {
            let _temporary = registry.insert(batch());
            assert_eq!(registry.len(), 2);
        }
        assert_eq!(registry.len(), 1);
        assert_eq!(registry.snapshot()[0].id, keep.id());
        drop(keep);
        assert!(registry.is_empty());
    }

    #[test]
    fn raii_cleans_up_on_success_early_return_and_error() {
        let registry = Arc::new(OperationRegistry::new());

        fn success(registry: &Arc<OperationRegistry>) {
            let handle = registry.insert(upgrade());
            assert_eq!(registry.len(), 1);
            handle.update_detail("正在安装升级包");
            assert_eq!(registry.len(), 1);
        }

        fn early_return(
            registry: &Arc<OperationRegistry>,
            stop: bool,
        ) -> Result<&'static str, &'static str> {
            let _guard = registry.insert(batch());
            if stop {
                return Err("前置检查失败");
            }
            Ok("完成")
        }

        success(&registry);
        assert!(registry.is_empty());
        assert_eq!(early_return(&registry, true), Err("前置检查失败"));
        assert!(registry.is_empty());
        assert_eq!(early_return(&registry, false), Ok("完成"));
        assert!(registry.is_empty());
    }

    #[test]
    fn raii_cleans_up_when_task_panics() {
        let registry = Arc::new(OperationRegistry::new());
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = registry.insert(upgrade());
            assert_eq!(registry.len(), 1);
            panic!("模拟任务 panic");
        }));
        assert!(result.is_err());
        assert!(registry.is_empty());
        // 清理后登记表仍可用。
        let again = registry.insert(upgrade());
        assert_eq!(again.id(), "op-2");
    }

    #[test]
    fn raii_cleans_up_in_nested_threads_and_with_shared_handles() {
        let registry = Arc::new(OperationRegistry::new());
        let mut handles = Vec::new();
        for i in 0..4 {
            let reg = Arc::clone(&registry);
            handles.push(std::thread::spawn(move || {
                let h = reg.insert(NewOperation::plugin_write(format!("插件写 {i}"), "执行中"));
                std::thread::sleep(std::time::Duration::from_millis(5));
                h.id().to_string()
            }));
        }
        for h in handles {
            assert!(h.join().unwrap().starts_with("op-"));
        }
        assert!(registry.is_empty());
    }

    #[test]
    fn snapshot_serializes_contract_fields() {
        let registry = Arc::new(OperationRegistry::new());
        let plain = registry.insert(upgrade());
        let progressed = registry.insert(batch());
        let value = serde_json::to_value(registry.snapshot()).unwrap();
        assert_eq!(
            value[0],
            serde_json::json!({
                "id": "op-1",
                "kind": "upgrade",
                "title": "升级 dsh",
                "detail": "正在准备升级",
                "status": "running"
            })
        );
        assert!(value[0].get("completed").is_none());
        assert!(value[0].get("total").is_none());
        assert_eq!(value[1]["kind"], "plugin-write");
        assert_eq!(value[1]["completed"], 0);
        assert_eq!(value[1]["total"], 3);
        drop(plain);
        drop(progressed);
    }
}
