//! 面向文件替换/恢复的 Windows 瞬时冲突有界重试。
//!
//! 刚被终止的受监看实例可能尚未完全释放可执行文件映射，杀毒/索引器也可能短暂打开
//! 刚写入的文件，导致紧随其后的 rename/copy 返回 ERROR_ACCESS_DENIED(5) 或共享冲突
//! (32/33)。这里只在明确的瞬时 Win32 错误码上重试；持续占用重试耗尽后仍如实失败，
//! 不改变失败分类。非 Windows 平台直接执行一次，不做重试。

use std::io;

/// 执行文件系统替换类操作；Windows 上对瞬时访问/共享冲突做有界重试。
///
/// 总等待约 1.2 秒（25+50+100+200+400+400ms）。其他错误立即返回，不重试。
pub(crate) fn with_transient_fs_retry(mut op: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    #[cfg(not(windows))]
    {
        op()
    }
    #[cfg(windows)]
    {
        fn is_transient(err: &io::Error) -> bool {
            matches!(err.raw_os_error(), Some(5) | Some(32) | Some(33))
        }
        const RETRY_DELAYS_MS: &[u64] = &[25, 50, 100, 200, 400, 400];
        let mut last = match op() {
            Ok(()) => return Ok(()),
            Err(err) => err,
        };
        for delay in RETRY_DELAYS_MS {
            if !is_transient(&last) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(*delay));
            last = match op() {
                Ok(()) => return Ok(()),
                Err(err) => err,
            };
        }
        Err(last)
    }
}
