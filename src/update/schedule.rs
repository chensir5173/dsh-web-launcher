//! 启动后、24 小时间隔与手动检查的调度状态机。
//!
//! 本模块只做确定性的调度决策，不启动网络、不写状态文件。调用方把检查结果
//! 写入存储后必须调用 `complete(job_id, now)`。无论成功或失败，下一次自动
//! 检查都排在完成时刻之后 24 小时，避免失败后立即循环。

use std::time::Duration;

/// 自动周期检查的固定间隔。
pub const AUTO_CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// 一个检查任务是由自动周期（含启动/启用后的补查）还是手动触发。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CheckTrigger {
    Automatic,
    Manual,
}

/// 当前在途检查任务的稳定标识。只有 `complete` 能用它结束任务。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CheckJob {
    pub id: u64,
    pub trigger: CheckTrigger,
}

/// 手动检查的准入结果：复用在途任务或由本次请求新建任务。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ManualAdmission {
    Started(CheckJob),
    Joined(u64),
}

/// 只由显式时间驱动的检查调度器。
#[derive(Debug)]
pub struct CheckScheduler {
    enabled: bool,
    next_due: Option<Duration>,
    active: Option<CheckJob>,
    next_id: u64,
}

impl CheckScheduler {
    /// 启动时创建。启用自动检查时，首次 `poll` 会立即开始一次自动检查。
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            next_due: if enabled { Some(Duration::ZERO) } else { None },
            active: None,
            next_id: 1,
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn active_job(&self) -> Option<CheckJob> {
        self.active
    }

    pub fn next_automatic_due(&self) -> Option<Duration> {
        self.next_due
    }

    /// 保存设置后调用：关闭只停后续自动调度，已经开始的检查不取消；
    /// 启用立即重排，若没有在途任务则返回一次应由调用方启动的自动检查。
    pub fn configure_auto(&mut self, enabled: bool, now: Duration) -> Option<CheckJob> {
        self.enabled = enabled;
        self.next_due = if enabled { Some(now) } else { None };
        self.poll(now)
    }

    /// 返回已到期且应开始的自动检查。有在途任务时不会重复创建。
    pub fn poll(&mut self, now: Duration) -> Option<CheckJob> {
        let due = self.next_due.is_some_and(|due| now >= due);
        if !self.enabled || !due || self.active.is_some() {
            return None;
        }
        Some(self.start(CheckTrigger::Automatic))
    }

    /// 手动检查不受 `autoCheckLauncherUpdates` 限制；同一次在途检查只执行一次。
    pub fn request_manual(&mut self, _now: Duration) -> ManualAdmission {
        if let Some(job) = self.active {
            ManualAdmission::Joined(job.id)
        } else {
            ManualAdmission::Started(self.start(CheckTrigger::Manual))
        }
    }

    /// 标记在途检查结束。仅当前 `job_id` 能清除任务；旧任务重复完成不会
    /// 清掉后来开始的任务。成功与失败都从完成时刻重排下个 24 小时周期。
    pub fn complete(&mut self, job_id: u64, now: Duration) -> bool {
        if self.active.is_none_or(|job| job.id != job_id) {
            return false;
        }
        self.active = None;
        self.next_due = if self.enabled {
            Some(now + AUTO_CHECK_INTERVAL)
        } else {
            None
        };
        true
    }

    fn start(&mut self, trigger: CheckTrigger) -> CheckJob {
        let job = CheckJob {
            id: self.next_id,
            trigger,
        };
        self.next_id = self.next_id.saturating_add(1);
        self.active = Some(job);
        job
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_startup_is_scheduled_once_and_manual_joins() {
        let mut s = CheckScheduler::new(true);
        let first = s.poll(Duration::ZERO).expect("startup check");
        assert_eq!(first.trigger, CheckTrigger::Automatic);
        assert!(s.poll(Duration::ZERO).is_none());
        assert_eq!(
            s.request_manual(Duration::from_secs(5)),
            ManualAdmission::Joined(first.id)
        );
        assert!(s.complete(first.id, Duration::from_secs(10)));
        assert_eq!(
            s.next_automatic_due(),
            Some(Duration::from_secs(10) + AUTO_CHECK_INTERVAL)
        );
    }
}
