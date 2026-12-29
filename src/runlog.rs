//! dsh 持久运行日志：创建 runs/<runId>.log、尾部有界回填与只读跟随。
//!
//! 日志由 dsh 的 stdout/stderr 重定向写入，不轮转、不截断，增长没有上限。
//! 本模块只负责按字节边界读取：回填只取末尾最多 capacity 条完整行；
//! 尾部未换行的半行留给跟随器，从同一偏移继续读取并在换行到达时恰好交付一次。
//! 解码使用 String::from_utf8_lossy（非法 UTF-8 -> U+FFFD），不 panic、不丢行。

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::hosttoken::HostToken;

/// 单次顺序读取块大小；回填/断点探测的后向扫描块同样使用它有界内存。
const READ_CHUNK: usize = 64 * 1024;
const SCAN_CHUNK: u64 = 64 * 1024;
/// runId 最大长度。
pub const RUN_ID_MAX_LEN: usize = 128;

static FALLBACK_RUN_ID_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 校验 runId 可安全作为文件名并拼入 logs 目录（不含路径分隔符/点/空白）。
pub fn validate_run_id(run_id: &str) -> Result<(), String> {
    if run_id.is_empty() || run_id.len() > RUN_ID_MAX_LEN {
        return Err(format!("runId 长度必须为 1..={RUN_ID_MAX_LEN}"));
    }
    if !run_id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("runId 只能包含 ASCII 字母、数字、'-'、'_'".to_string());
    }
    Ok(())
}

fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn fallback_run_id() -> String {
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let seq = FALLBACK_RUN_ID_COUNTER.fetch_add(1, Ordering::Relaxed) as u128;
    let pid = std::process::id() as u128;
    let mut seed = (elapsed as u64)
        ^ ((elapsed >> 64) as u64).rotate_left(17)
        ^ ((pid as u64).rotate_left(32))
        ^ ((seq as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15))
        ^ ((seq >> 64) as u64);
    let high = splitmix64(&mut seed);
    let low = splitmix64(&mut seed);
    format!("{high:016x}{low:016x}")
}

/// 生成新的 32 位小写 hex runId（128 bit）。
/// 优先用 OS 密码学随机数（复用 HostToken 的随机源），失败时退回混合时间/PID/计数器的唯一值。
pub fn new_run_id() -> String {
    match HostToken::generate() {
        Ok(token) => token.as_str().to_string(),
        Err(_) => fallback_run_id(),
    }
}

/// 计算某次运行的日志绝对路径：<配置文件目录>/runs/<runId>.log。
pub fn log_path(config_path: &Path, run_id: &str) -> Result<PathBuf, String> {
    validate_run_id(run_id)?;
    Ok(crate::retention::config_dir(config_path)
        .join("runs")
        .join(format!("{run_id}.log")))
}

/// 新建的日志文件句柄；dsh 的 stdout/stderr 写入它的 clone，launcher 只读跟随同一路径。
#[derive(Debug)]
pub struct RunLogFile {
    run_id: String,
    path: PathBuf,
    file: File,
}

impl RunLogFile {
    /// 以 create_new 新建 runs 目录下的日志（0600 on Unix），绝不截断旧日志。
    pub fn create(config_path: &Path, run_id: &str) -> Result<Self, String> {
        let path = log_path(config_path, run_id)?;
        let parent = path
            .parent()
            .ok_or_else(|| format!("运行日志路径没有父目录：{}", path.display()))?;
        fs::create_dir_all(parent)
            .map_err(|err| format!("创建运行日志目录 {} 失败：{err}", parent.display()))?;

        let mut options = OpenOptions::new();
        options.write(true).append(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options
            .open(&path)
            .map_err(|err| format!("新建运行日志 {} 失败：{err}", path.display()))?;
        Ok(Self {
            run_id: run_id.to_string(),
            path,
            file,
        })
    }

    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 供 dsh stdout/stderr 重定向复制的独立可写句柄（共享同一文件）。
    pub fn writer(&self) -> io::Result<File> {
        self.file.try_clone()
    }

    /// 取出底层可写句柄。
    pub fn into_writer(self) -> File {
        self.file
    }
}

/// 删除某次运行的日志文件（不存在视为成功）。
pub fn remove_log_file(config_path: &Path, run_id: &str) -> Result<(), String> {
    let path = log_path(config_path, run_id)?;
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("删除运行日志 {} 失败：{err}", path.display())),
    }
}

// ---------------------------------------------------------------------------
// 跟随器与尾部回填
// ---------------------------------------------------------------------------

/// 一次 poll 新交付的完整行（旧→新）与可继续读取指示。警告不终止跟随。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FollowBatch {
    /// 本次新完成的完整行（已去掉行结束符；不含半行）。
    pub lines: Vec<String>,
    /// 文件缺失、截断、读取失败等非致命警告。
    pub warnings: Vec<String>,
    /// 本次读满一块且文件还有未读字节；调用方可立即继续 poll，避免积压。
    pub has_more: bool,
}

/// 只读日志跟随器：从固定偏移顺序读取，只在换行处交付完整行。
#[derive(Debug)]
pub struct LogFollower {
    path: PathBuf,
    file: Option<File>,
    /// 已读到的文件字节偏移（顺序读取游标）。
    pos: u64,
    /// 尚未以 '\n' 结束的尾部字节；跨 poll / 跨读块保留。
    pending: Vec<u8>,
    /// 初始缺失/无法打开只警告一次，避免轮询刷屏。
    missing_warned: bool,
}

impl LogFollower {
    fn waiting(path: &Path, missing_warned: bool) -> Self {
        Self {
            path: path.to_path_buf(),
            file: None,
            pos: 0,
            pending: Vec::new(),
            missing_warned,
        }
    }

    /// 从文件开头（偏移 0）跟随；首次 poll 才尝试打开。适用于新启动的 dsh 日志。
    pub fn from_start(path: &Path) -> Self {
        Self::waiting(path, false)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 下次顺序读取的绝对字节偏移。
    pub fn position(&self) -> u64 {
        self.pos
    }

    /// 已读入但尚未遇到换行的半行字节数。
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// 读取至多一块新字节并交付其中由换行完成的完整行。
    /// 半行留在 pending；下次追加字节后拼成整行，仅交付一次。
    pub fn poll(&mut self) -> FollowBatch {
        let mut batch = FollowBatch::default();

        if self.file.is_none() {
            match File::open(&self.path) {
                Ok(file) => {
                    self.file = Some(file);
                    self.pos = 0;
                    self.pending.clear();
                    self.missing_warned = false;
                }
                Err(err) => {
                    if !self.missing_warned {
                        self.missing_warned = true;
                        batch.warnings.push(format!(
                            "运行日志缺失或无法打开（{}）：{err}",
                            self.path.display()
                        ));
                    }
                    return batch;
                }
            }
        }

        let file = self.file.as_mut().expect("file opened above");
        match file.metadata() {
            Ok(metadata) => {
                let len = metadata.len();
                if len < self.pos {
                    batch.warnings.push(format!(
                        "运行日志被截断（偏移 {} -> {} 字节），从文件开头重新跟随",
                        self.pos, len
                    ));
                    self.pos = 0;
                    self.pending.clear();
                    if let Err(err) = file.seek(SeekFrom::Start(0)) {
                        batch.warnings.push(format!(
                            "运行日志截断后无法定位到开头（{}）：{err}",
                            self.path.display()
                        ));
                        self.file = None;
                        return batch;
                    }
                }
            }
            Err(err) => {
                batch.warnings.push(format!(
                    "无法读取运行日志元数据（{}）：{err}",
                    self.path.display()
                ));
                return batch;
            }
        }

        if let Err(err) = file.seek(SeekFrom::Start(self.pos)) {
            batch.warnings.push(format!(
                "运行日志定位失败（{}，偏移 {}）：{err}",
                self.path.display(),
                self.pos
            ));
            self.file = None;
            return batch;
        }

        let mut buffer = [0u8; READ_CHUNK];
        let read = match file.read(&mut buffer) {
            Ok(0) => return batch,
            Ok(read) => read,
            Err(err) => {
                batch.warnings.push(format!(
                    "读取运行日志失败（{}，偏移 {}）：{err}",
                    self.path.display(),
                    self.pos
                ));
                return batch;
            }
        };
        self.pos = self.pos.saturating_add(read as u64);

        let chunk = &buffer[..read];
        let mut segment_start = 0usize;
        for (index, &byte) in chunk.iter().enumerate() {
            if byte == b'\n' {
                self.pending.extend_from_slice(&chunk[segment_start..index]);
                batch.lines.push(decode_line(&self.pending));
                self.pending.clear();
                segment_start = index + 1;
            }
        }
        if segment_start < read {
            self.pending.extend_from_slice(&chunk[segment_start..read]);
        }

        batch.has_more = read == READ_CHUNK
            && file
                .metadata()
                .map(|metadata| self.pos < metadata.len())
                .unwrap_or(false);
        batch
    }
}

fn decode_line(raw: &[u8]) -> String {
    let raw = match raw.last() {
        Some(b'\r') => &raw[..raw.len() - 1],
        _ => raw,
    };
    String::from_utf8_lossy(raw).into_owned()
}

/// 尾部回填 + 打开跟随器的初始化结果。
#[derive(Debug)]
pub struct FollowStart {
    /// 已定位到回填边界/半行开头的只读跟随器。
    pub follower: LogFollower,
    /// 回填的完整行（旧→新），数量保证不超过请求容量。
    pub lines: Vec<String>,
    /// 初始化期间的非致命警告（例如文件缺失）。
    pub warnings: Vec<String>,
    /// 跟随器起始偏移：通常等于最后一个完整行之后的边界（尾部半行开头）。
    pub follow_offset: u64,
}

/// 从末尾向前分块扫描，返回 (回填范围起点, complete_end/follow_offset)。
/// 文件结尾的最后一个换行之后的字节是半行；它不属于完整行，follow_offset 指向它的开头。
fn find_tail_range(file: &mut File, len: u64, capacity: usize) -> io::Result<(u64, u64)> {
    if len == 0 {
        return Ok((0, 0));
    }
    file.seek(SeekFrom::Start(len - 1))?;
    let mut last = [0u8; 1];
    file.read_exact(&mut last)?;

    let complete_end = if last[0] == b'\n' {
        len
    } else {
        match find_prev_newline(file, len - 1)? {
            Some(position) => position + 1,
            // 整个文件都没有换行：全是半行，无完整行可回填。
            None => return Ok((0, 0)),
        }
    };

    // 需要从后向前数到 capacity+1 个换行，才能确定最早包含行的起点；
    // 不足 capacity+1 个换行说明全部完整行都不超过容量，起点为 0。
    let mut remaining = (capacity as u64).saturating_add(1);
    let mut cursor = complete_end;
    let mut start = 0u64;
    'scan: while cursor > 0 {
        let chunk_start = cursor.saturating_sub(SCAN_CHUNK);
        let chunk_len = (cursor - chunk_start) as usize;
        let mut buffer = vec![0u8; chunk_len];
        file.seek(SeekFrom::Start(chunk_start))?;
        file.read_exact(&mut buffer)?;
        for index in (0..chunk_len).rev() {
            if buffer[index] == b'\n' {
                remaining -= 1;
                if remaining == 0 {
                    start = chunk_start + index as u64 + 1;
                    break 'scan;
                }
            }
        }
        cursor = chunk_start;
    }
    Ok((start, complete_end))
}

/// 在 [0, limit) 字节范围内从后向前寻找最后一个 '\n' 的绝对偏移。
fn find_prev_newline(file: &mut File, limit: u64) -> io::Result<Option<u64>> {
    let mut cursor = limit;
    while cursor > 0 {
        let chunk_start = cursor.saturating_sub(SCAN_CHUNK);
        let chunk_len = (cursor - chunk_start) as usize;
        let mut buffer = vec![0u8; chunk_len];
        file.seek(SeekFrom::Start(chunk_start))?;
        file.read_exact(&mut buffer)?;
        if let Some(index) = buffer.iter().rposition(|&byte| byte == b'\n') {
            return Ok(Some(chunk_start + index as u64));
        }
        cursor = chunk_start;
    }
    Ok(None)
}

/// 读取 [start, end) 并解码为完整行；调用方保证 end 恰好位于换行之后（或 start==end）。
fn decode_range(file: &mut File, start: u64, end: u64) -> io::Result<Vec<String>> {
    if end <= start {
        return Ok(Vec::new());
    }
    file.seek(SeekFrom::Start(start))?;
    let mut lines = Vec::new();
    let mut pending = Vec::new();
    let mut position = start;
    while position < end {
        let want = ((end - position) as usize).min(READ_CHUNK);
        let mut buffer = vec![0u8; want];
        file.read_exact(&mut buffer)?;
        position += want as u64;
        let mut segment_start = 0usize;
        for (index, &byte) in buffer.iter().enumerate() {
            if byte == b'\n' {
                pending.extend_from_slice(&buffer[segment_start..index]);
                lines.push(decode_line(&pending));
                pending.clear();
                segment_start = index + 1;
            }
        }
        if segment_start < want {
            pending.extend_from_slice(&buffer[segment_start..want]);
        }
    }
    if !pending.is_empty() {
        // 正常不会发生（范围总在换行后结束）；防御性交付，避免静默丢字节。
        lines.push(decode_line(&pending));
    }
    Ok(lines)
}

/// 接管时初始化跟随器：回填文件末尾最多 capacity 条完整行，半行留给后续 poll 拼成一次。
///
/// 文件缺失/无法打开只产生警告并返回等待中的跟随器；文件之后出现时会从 0 开始可读。
/// 回填从尾部按块扫描，不把无上限增长的大文件整体读入内存。
pub fn backfill_and_follow(path: &Path, capacity: usize) -> FollowStart {
    let capacity = capacity.max(1);
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(err) => {
            return FollowStart {
                follower: LogFollower::waiting(path, true),
                lines: Vec::new(),
                warnings: vec![format!(
                    "运行日志缺失或无法打开（{}）：{err}",
                    path.display()
                )],
                follow_offset: 0,
            };
        }
    };
    let len = match file.metadata() {
        Ok(metadata) => metadata.len(),
        Err(err) => {
            return FollowStart {
                follower: LogFollower::waiting(path, true),
                lines: Vec::new(),
                warnings: vec![format!(
                    "无法读取运行日志元数据（{}）：{err}",
                    path.display()
                )],
                follow_offset: 0,
            };
        }
    };

    let initialized =
        find_tail_range(&mut file, len, capacity).and_then(|(start, complete_end)| {
            let lines = decode_range(&mut file, start, complete_end)?;
            file.seek(SeekFrom::Start(complete_end))?;
            Ok((lines, complete_end))
        });
    match initialized {
        Ok((lines, follow_offset)) => FollowStart {
            follower: LogFollower {
                path: path.to_path_buf(),
                file: Some(file),
                pos: follow_offset,
                pending: Vec::new(),
                missing_warned: false,
            },
            lines,
            warnings: Vec::new(),
            follow_offset,
        },
        Err(err) => FollowStart {
            // 回填失败不交付半截结果，避免重复；退回从 0 重新跟随（环自身有上限）。
            follower: LogFollower::waiting(path, false),
            lines: Vec::new(),
            warnings: vec![format!(
                "回填运行日志失败（{}）：{err}；将从文件开头重新跟随",
                path.display()
            )],
            follow_offset: 0,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "dsh-launcher-runlog-{}-{}-{}",
                std::process::id(),
                tag,
                NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create test temp dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }

        fn config(&self) -> PathBuf {
            self.path.join("config").join("config.json")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn append(path: &Path, bytes: &[u8]) {
        let mut file = OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(bytes).unwrap();
        file.flush().unwrap();
    }

    #[test]
    fn new_run_id_is_32_lower_hex_and_unique() {
        let mut ids = HashSet::new();
        for _ in 0..64 {
            let id = new_run_id();
            assert_eq!(id.len(), 32, "{id}");
            assert!(
                id.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                "{id}"
            );
            assert!(validate_run_id(&id).is_ok());
            assert!(ids.insert(id), "runId collision");
        }
        for _ in 0..4 {
            let id = fallback_run_id();
            assert_eq!(id.len(), 32, "{id}");
            assert!(
                id.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            );
            assert!(validate_run_id(&id).is_ok());
        }
    }

    #[test]
    fn log_path_is_absolute_under_runs_and_rejects_unsafe_run_ids() {
        let temp = TempDir::new("paths");
        let config = temp.config();
        let path = log_path(&config, "Run_01-abcDEF").unwrap();
        assert!(path.is_absolute());
        assert_eq!(
            path,
            crate::retention::config_dir(&config)
                .join("runs")
                .join("Run_01-abcDEF.log")
        );
        let relative_config = Path::new("relative-dir").join("config.json");
        assert!(log_path(&relative_config, "abc").unwrap().is_absolute());

        let too_long = "a".repeat(RUN_ID_MAX_LEN + 1);
        for bad in [
            "",
            "../escape",
            "a/b",
            "a\\b",
            ".",
            "..",
            "name.log",
            "white space",
            "中文",
            too_long.as_str(),
        ] {
            assert!(validate_run_id(bad).is_err(), "accepted runId {bad:?}");
            assert!(log_path(&config, bad).is_err(), "accepted runId {bad:?}");
        }
        assert!(validate_run_id(&"a".repeat(RUN_ID_MAX_LEN)).is_ok());
    }

    #[test]
    fn run_log_file_creates_appends_clones_and_removes_without_truncating() {
        let temp = TempDir::new("create");
        let config = temp.config();
        let run_id = "0123456789abcdef0123456789abcdef";
        let log = RunLogFile::create(&config, run_id).unwrap();
        assert_eq!(log.run_id(), run_id);
        let expected_path = log_path(&config, run_id).unwrap();
        assert_eq!(log.path(), expected_path.as_path());
        assert!(expected_path.is_absolute());
        assert_eq!(expected_path.parent().unwrap().file_name().unwrap(), "runs");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&expected_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "run log should not be group/world readable");
        }

        let mut cloned = log.writer().unwrap();
        cloned.write_all(b"first\n").unwrap();
        cloned.flush().unwrap();
        drop(cloned);

        let mut writer = log.into_writer();
        writer.write_all(b"second\n").unwrap();
        writer.flush().unwrap();
        drop(writer);
        assert_eq!(fs::read(&expected_path).unwrap(), b"first\nsecond\n");

        let err = RunLogFile::create(&config, run_id).unwrap_err();
        assert!(err.contains("新建运行日志"), "unexpected error: {err}");
        assert_eq!(fs::read(&expected_path).unwrap(), b"first\nsecond\n");

        remove_log_file(&config, run_id).unwrap();
        assert!(!expected_path.exists());
        remove_log_file(&config, run_id).unwrap();
        assert!(log_path(&config, "../bad").is_err());
    }

    #[test]
    fn backfill_keeps_last_capacity_lines_and_leaves_partial_to_follow_once() {
        let temp = TempDir::new("backfill-partial");
        let path = temp.path().join("runs").join("run.log");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"l1\nl2\nl3\nl4\npartial").unwrap();

        let start = backfill_and_follow(&path, 2);
        assert!(start.warnings.is_empty(), "{:?}", start.warnings);
        assert_eq!(start.lines, vec!["l3".to_string(), "l4".to_string()]);
        let partial_offset = "l1\nl2\nl3\nl4\n".len() as u64;
        assert_eq!(start.follow_offset, partial_offset);
        assert_eq!(start.follower.position(), partial_offset);

        let mut follower = start.follower;
        let batch = follower.poll();
        assert!(
            batch.lines.is_empty(),
            "partial line must not be emitted yet"
        );
        assert!(batch.warnings.is_empty());
        assert!(!batch.has_more);
        assert_eq!(follower.pending_len(), "partial".len());

        append(&path, b"-rest\nr5\n");
        let batch = follower.poll();
        assert_eq!(
            batch.lines,
            vec!["partial-rest".to_string(), "r5".to_string()]
        );
        assert!(batch.warnings.is_empty());
        assert_eq!(follower.pending_len(), 0);

        let batch = follower.poll();
        assert!(batch.lines.is_empty());
        assert!(batch.warnings.is_empty());
    }

    #[test]
    fn backfill_takes_all_when_fewer_lines_than_capacity_and_decodes_crlf_and_blanks() {
        let temp = TempDir::new("backfill-all");
        let path = temp.path().join("run.log");
        let raw = b"a\r\nb\n\nc\r\n";
        fs::write(&path, raw).unwrap();

        let all = backfill_and_follow(&path, 10);
        assert!(all.warnings.is_empty());
        assert_eq!(
            all.lines,
            vec![
                "a".to_string(),
                "b".to_string(),
                String::new(),
                "c".to_string()
            ]
        );
        assert_eq!(all.follow_offset, raw.len() as u64);
        let mut follower = all.follower;
        let batch = follower.poll();
        assert!(batch.lines.is_empty());
        assert!(batch.warnings.is_empty());

        let two = backfill_and_follow(&path, 2);
        assert_eq!(two.lines, vec![String::new(), "c".to_string()]);
        assert_eq!(two.follow_offset, raw.len() as u64);

        // 只有半行、没有换行的文件：无完整行可回填，全部留给跟随器。
        let partial_path = temp.path().join("partial-only.log");
        fs::write(&partial_path, b"only partial").unwrap();
        let start = backfill_and_follow(&partial_path, 3);
        assert!(start.lines.is_empty());
        assert_eq!(start.follow_offset, 0);
        assert!(start.warnings.is_empty());
        let mut follower = start.follower;
        let batch = follower.poll();
        assert!(batch.lines.is_empty());
        assert_eq!(follower.pending_len(), "only partial".len());
        append(&partial_path, b" done\n");
        let batch = follower.poll();
        assert_eq!(batch.lines, vec!["only partial done".to_string()]);

        // 空文件：从 0 跟随，后续追加完整行正常交付。
        let empty_path = temp.path().join("empty.log");
        fs::write(&empty_path, b"").unwrap();
        let start = backfill_and_follow(&empty_path, 3);
        assert!(start.lines.is_empty());
        assert_eq!(start.follow_offset, 0);
        let mut follower = start.follower;
        assert!(follower.poll().lines.is_empty());
        append(&empty_path, b"first\n");
        assert_eq!(follower.poll().lines, vec!["first".to_string()]);
    }

    #[test]
    fn backfill_and_live_follow_never_exceed_log_buffer_capacity() {
        let temp = TempDir::new("ring-capacity");
        let path = temp.path().join("run.log");
        let mut initial = String::new();
        for index in 1..=5 {
            initial.push_str(&format!("line{index}\n"));
        }
        fs::write(&path, initial.as_bytes()).unwrap();

        let capacity = 3;
        let mut ring = crate::logbuf::LogBuffer::new(capacity);
        let start = backfill_and_follow(&path, capacity);
        assert_eq!(start.lines, vec!["line3", "line4", "line5"]);
        for line in &start.lines {
            ring.push("2026-12-24T09:00:00Z".to_string(), "stdout", line.clone());
        }
        assert_eq!(ring.len(), capacity);
        let mut follower = start.follower;

        let mut appended = String::new();
        for index in 6..=9 {
            appended.push_str(&format!("line{index}\n"));
        }
        append(&path, appended.as_bytes());

        let mut delivered = Vec::new();
        loop {
            let batch = follower.poll();
            assert!(batch.warnings.is_empty(), "{:?}", batch.warnings);
            for line in &batch.lines {
                ring.push("2026-12-24T09:00:01Z".to_string(), "stdout", line.clone());
                assert!(
                    ring.len() <= capacity,
                    "ring exceeded capacity: {}",
                    ring.len()
                );
                assert_eq!(ring.capacity(), capacity);
            }
            delivered.extend(batch.lines);
            if !batch.has_more {
                break;
            }
        }
        assert_eq!(
            delivered,
            vec!["line6", "line7", "line8", "line9"]
                .into_iter()
                .map(String::from)
                .collect::<Vec<_>>()
        );
        assert_eq!(ring.len(), capacity);
    }

    #[test]
    fn follow_assembles_small_partial_lines_across_polls_exactly_once() {
        let temp = TempDir::new("follow-small");
        let path = temp.path().join("runs").join("follow.log");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"").unwrap();

        let mut follower = LogFollower::from_start(&path);
        append(&path, b"first part ");
        let batch = follower.poll();
        assert!(batch.lines.is_empty());
        assert_eq!(follower.pending_len(), "first part ".len());

        append(&path, b"second part\nnext");
        let batch = follower.poll();
        assert_eq!(batch.lines, vec!["first part second part".to_string()]);
        assert_eq!(follower.pending_len(), "next".len());
        assert!(batch.warnings.is_empty());

        // EOF 重复 poll 不重复交付，也不丢 pending。
        let batch = follower.poll();
        assert!(batch.lines.is_empty());
        assert_eq!(follower.pending_len(), "next".len());

        append(&path, b" done\n");
        let batch = follower.poll();
        assert_eq!(batch.lines, vec!["next done".to_string()]);
        assert_eq!(follower.pending_len(), 0);

        for index in 0..20 {
            append(&path, format!("line-{index}\n").as_bytes());
            let batch = follower.poll();
            assert_eq!(batch.lines, vec![format!("line-{index}")]);
            assert!(batch.warnings.is_empty());
        }
        assert!(follower.poll().lines.is_empty());
    }

    #[test]
    fn invalid_utf8_is_replaced_and_crlf_blank_lines_are_preserved() {
        let temp = TempDir::new("utf8");
        let path = temp.path().join("follow.log");
        fs::write(&path, b"ok \xff\xfe bad\r\ncrlf\r\nwith \r inside\n\n").unwrap();
        let mut follower = LogFollower::from_start(&path);
        let batch = follower.poll();
        assert!(batch.warnings.is_empty(), "{:?}", batch.warnings);
        let expected_first = String::from_utf8_lossy(b"ok \xff\xfe bad").into_owned();
        assert!(expected_first.contains('\u{FFFD}'));
        assert_eq!(batch.lines.len(), 4, "{:?}", batch.lines);
        assert_eq!(batch.lines[0], expected_first);
        assert_eq!(batch.lines[1], "crlf");
        assert_eq!(batch.lines[2], "with \r inside");
        assert_eq!(batch.lines[3], "");
        assert_eq!(follower.pending_len(), 0);

        append(&path, b"tail\x80\n");
        let batch = follower.poll();
        assert_eq!(
            batch.lines,
            vec![String::from_utf8_lossy(b"tail\x80").into_owned()]
        );

        let backfill_path = temp.path().join("backfill.log");
        fs::write(&backfill_path, b"ok \xff\xfe bad\r\ncrlf\r\n").unwrap();
        let start = backfill_and_follow(&backfill_path, 10);
        assert!(start.warnings.is_empty());
        assert_eq!(start.lines.len(), 2);
        assert_eq!(start.lines[0], expected_first);
        assert_eq!(start.lines[1], "crlf");
    }

    #[test]
    fn missing_file_warns_once_then_resumes_when_it_appears() {
        let temp = TempDir::new("missing");
        let path = temp.path().join("runs").join("missing.log");
        let mut follower = LogFollower::from_start(&path);

        let first = follower.poll();
        assert!(first.lines.is_empty());
        assert_eq!(first.warnings.len(), 1, "{:?}", first.warnings);
        assert!(first.warnings[0].contains("缺失") || first.warnings[0].contains("无法打开"));
        let second = follower.poll();
        assert!(second.lines.is_empty());
        assert!(
            second.warnings.is_empty(),
            "missing warning must not repeat: {:?}",
            second.warnings
        );

        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"appeared\n").unwrap();
        let batch = follower.poll();
        assert_eq!(batch.lines, vec!["appeared".to_string()]);
        assert!(batch.warnings.is_empty());
        assert_eq!(follower.position(), "appeared\n".len() as u64);

        let missing_backfill = temp.path().join("runs").join("missing2.log");
        let start = backfill_and_follow(&missing_backfill, 5);
        assert!(start.lines.is_empty());
        assert_eq!(start.follow_offset, 0);
        assert_eq!(start.warnings.len(), 1);
        let mut follower = start.follower;
        assert!(follower.poll().warnings.is_empty(), "warn once only");
        fs::write(&missing_backfill, b"late\n").unwrap();
        let batch = follower.poll();
        assert_eq!(batch.lines, vec!["late".to_string()]);
        assert!(batch.warnings.is_empty());
    }

    #[test]
    fn truncation_warns_clears_pending_and_continues_from_valid_position() {
        let temp = TempDir::new("truncate");
        let path = temp.path().join("run.log");
        fs::write(&path, b"one\ntwo\n").unwrap();
        let start = backfill_and_follow(&path, 10);
        assert_eq!(start.lines, vec!["one", "two"]);
        let mut follower = start.follower;
        assert_eq!(follower.position(), 8);

        OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        let batch = follower.poll();
        assert!(batch.lines.is_empty());
        assert_eq!(batch.warnings.len(), 1, "{:?}", batch.warnings);
        assert!(batch.warnings[0].contains("截断"), "{:?}", batch.warnings);
        assert!(!batch.warnings[0].contains("panicked"));
        assert_eq!(follower.position(), 0);
        assert_eq!(follower.pending_len(), 0);

        fs::write(&path, b"new\n").unwrap();
        let batch = follower.poll();
        assert_eq!(batch.lines, vec!["new".to_string()]);
        assert!(batch.warnings.is_empty());
        assert_eq!(follower.position(), 4);

        // 带半行的跟随器被截断：pending 清空，不得把旧半行拼到新内容里。
        let path2 = temp.path().join("run2.log");
        fs::write(&path2, b"abc\ndef").unwrap();
        let mut follower = LogFollower::from_start(&path2);
        let batch = follower.poll();
        assert_eq!(batch.lines, vec!["abc".to_string()]);
        assert_eq!(follower.pending_len(), 3);
        assert_eq!(follower.position(), 7);
        OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&path2)
            .unwrap();
        let batch = follower.poll();
        assert!(batch.lines.is_empty());
        assert_eq!(batch.warnings.len(), 1, "{:?}", batch.warnings);
        assert!(batch.warnings[0].contains("截断"));
        assert_eq!(follower.pending_len(), 0);
        fs::write(&path2, b"xyz\n").unwrap();
        let batch = follower.poll();
        assert_eq!(batch.lines, vec!["xyz".to_string()]);
        assert!(batch.warnings.is_empty());
    }

    #[test]
    fn follow_carries_utf8_across_read_chunks_without_corruption() {
        let temp = TempDir::new("chunk-utf8");
        let path = temp.path().join("large.log");
        let prefix = "a".repeat(READ_CHUNK - 1);
        let mut content = Vec::new();
        content.extend_from_slice(prefix.as_bytes());
        content.extend_from_slice("é".as_bytes()); // 2 字节：首字节落在第一块末尾
        content.extend_from_slice(b"\nsecond\n");
        fs::write(&path, &content).unwrap();

        let mut follower = LogFollower::from_start(&path);
        let first = follower.poll();
        assert!(first.warnings.is_empty());
        assert!(first.lines.is_empty(), "no complete line in first chunk");
        assert!(first.has_more);
        assert_eq!(follower.pending_len(), READ_CHUNK);

        let second = follower.poll();
        assert!(second.warnings.is_empty());
        assert_eq!(
            second.lines,
            vec![format!("{prefix}é"), "second".to_string()]
        );
        assert!(!second.has_more);
        assert_eq!(follower.pending_len(), 0);
        assert!(follower.poll().lines.is_empty());
    }

    #[test]
    fn backfill_scans_multiple_blocks_and_large_partial_is_completed_once() {
        let temp = TempDir::new("large-tail");
        let path = temp.path().join("large-tail.log");
        let line_a = "a".repeat(70_000);
        let line_b = "b".repeat(70_000);
        let partial = "p".repeat(70_000);
        let mut content = Vec::new();
        content.extend_from_slice(line_a.as_bytes());
        content.push(b'\n');
        content.extend_from_slice(line_b.as_bytes());
        content.push(b'\n');
        content.extend_from_slice(partial.as_bytes());
        fs::write(&path, &content).unwrap();

        let last_offset = (line_a.len() + 1 + line_b.len() + 1) as u64;
        let one = backfill_and_follow(&path, 1);
        assert!(one.warnings.is_empty());
        assert_eq!(one.lines, vec![line_b.clone()]);
        assert_eq!(one.follow_offset, last_offset);
        assert_eq!(one.follower.position(), last_offset);

        let two = backfill_and_follow(&path, 2);
        assert!(two.warnings.is_empty());
        assert_eq!(two.lines, vec![line_a.clone(), line_b.clone()]);
        assert_eq!(two.follow_offset, last_offset);

        let mut follower = one.follower;
        // partial 长 70_000 字节，分两块读入 pending，未遇换行前不交付。
        let batch = follower.poll();
        assert!(batch.lines.is_empty());
        assert!(batch.warnings.is_empty());
        assert!(batch.has_more);
        assert_eq!(follower.pending_len(), READ_CHUNK);
        let batch = follower.poll();
        assert!(batch.lines.is_empty());
        assert!(batch.warnings.is_empty());
        assert!(!batch.has_more);
        assert_eq!(follower.pending_len(), partial.len());

        append(&path, b"end\n");
        let batch = follower.poll();
        assert!(batch.warnings.is_empty());
        assert_eq!(batch.lines.len(), 1);
        assert_eq!(batch.lines[0], format!("{partial}end"));
        assert_eq!(follower.pending_len(), 0);
    }

    #[test]
    fn created_run_log_can_be_followed_live_without_duplicates() {
        let temp = TempDir::new("live");
        let config = temp.config();
        let run_id = new_run_id();
        let log = RunLogFile::create(&config, &run_id).unwrap();
        let path = log.path().to_path_buf();
        let mut writer = log.writer().unwrap();
        writer.write_all(b"first\npartial").unwrap();
        writer.flush().unwrap();

        let start = backfill_and_follow(&path, 10);
        assert!(start.warnings.is_empty());
        assert_eq!(start.lines, vec!["first".to_string()]);
        assert_eq!(start.follow_offset, "first\n".len() as u64);
        let mut follower = start.follower;
        let batch = follower.poll();
        assert!(batch.lines.is_empty());
        assert_eq!(follower.pending_len(), "partial".len());

        writer.write_all(b"-rest\nsecond\n").unwrap();
        writer.flush().unwrap();
        drop(writer);

        let batch = follower.poll();
        assert!(batch.warnings.is_empty());
        assert_eq!(
            batch.lines,
            vec!["partial-rest".to_string(), "second".to_string()]
        );
        assert!(follower.poll().lines.is_empty());
        drop(follower);

        remove_log_file(&config, &run_id).unwrap();
        assert!(!path.exists());
    }
}
