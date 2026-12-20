//! 日志环形缓冲 + ANSI 清理。

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// 单行日志。`stream` 取值：stdout / stderr / system / upgrade。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct LogLine {
    pub seq: u64,
    pub ts: String,
    pub stream: String,
    pub text: String,
}

/// 固定容量环形缓冲，seq 从 1 开始单调递增（清空后不复位）。
#[derive(Debug)]
pub struct LogBuffer {
    lines: VecDeque<LogLine>,
    capacity: usize,
    next_seq: u64,
    total_ever: u64,
}

impl LogBuffer {
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            lines: VecDeque::new(),
            capacity,
            next_seq: 1,
            total_ever: 0,
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// 当前保留的日志条数。
    pub fn len(&self) -> usize {
        self.lines.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    /// 历史上写入过的总条数（清空不清零）。
    pub fn total_ever(&self) -> u64 {
        self.total_ever
    }

    pub fn next_seq(&self) -> u64 {
        self.next_seq
    }

    /// 调整容量（立即裁剪最旧的行）。
    pub fn set_capacity(&mut self, capacity: usize) {
        self.capacity = capacity.max(1);
        while self.lines.len() > self.capacity {
            self.lines.pop_front();
        }
    }

    /// 追加一行日志，返回带 seq/ts 的完整行。
    pub fn push(&mut self, ts: String, stream: &str, text: String) -> LogLine {
        let line = LogLine {
            seq: self.next_seq,
            ts,
            stream: stream.to_string(),
            text,
        };
        self.next_seq += 1;
        self.total_ever += 1;
        self.lines.push_back(line.clone());
        while self.lines.len() > self.capacity {
            self.lines.pop_front();
        }
        line
    }

    /// 清空日志（seq / total_ever 继续递增，避免客户端重复拉取旧行）。
    pub fn clear(&mut self) {
        self.lines.clear();
    }

    /// 查询 seq > after 的日志，最多 limit 条。
    /// 返回 (lines, next_seq, total)：
    /// - next_seq：最后一条返回行的 seq；没有返回行时等于 after（after 缺省为 0）。
    /// - total：当前缓冲中保留的日志条数。
    pub fn query(&self, after: Option<u64>, limit: Option<usize>) -> (Vec<LogLine>, u64, usize) {
        let after = after.unwrap_or(0);
        let limit = limit.unwrap_or(usize::MAX);
        let mut out = Vec::new();
        for line in self.lines.iter().filter(|l| l.seq > after) {
            if out.len() >= limit {
                break;
            }
            out.push(line.clone());
        }
        // 没有新行时也保持游标单调：至少返回已发出的最大 seq（clear 后不会回退到 0）。
        let next_seq = out
            .last()
            .map(|l| l.seq)
            .unwrap_or_else(|| after.max(self.next_seq.saturating_sub(1)));
        (out, next_seq, self.lines.len())
    }
}

/// 去掉 ANSI 转义序列（CSI / OSC / 其它 ESC 序列）。
pub fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    // CSI: ESC [ ... final byte 0x40..=0x7E
                    chars.next();
                    for ch in chars.by_ref() {
                        if ('@'..='~').contains(&ch) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    // OSC: ESC ] ... BEL 或 ESC \
                    chars.next();
                    while let Some(ch) = chars.next() {
                        if ch == '\x07' {
                            break;
                        }
                        if ch == '\x1b' {
                            if chars.peek() == Some(&'\\') {
                                chars.next();
                            }
                            break;
                        }
                    }
                }
                Some(_) => {
                    // 其它两字节 ESC 序列
                    chars.next();
                }
                None => {}
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(ts: &str, text: &str) -> LogLine {
        LogLine {
            seq: 0,
            ts: ts.into(),
            stream: "system".into(),
            text: text.into(),
        }
    }

    #[test]
    fn push_increments_seq_and_ts() {
        let mut buf = LogBuffer::new(10);
        let a = buf.push("t1".into(), "stdout", "hello".into());
        let b = buf.push("t2".into(), "stderr", "oops".into());
        assert_eq!(a.seq, 1);
        assert_eq!(b.seq, 2);
        assert_eq!(a.stream, "stdout");
        assert_eq!(buf.len(), 2);
        assert_eq!(buf.total_ever(), 2);
    }

    #[test]
    fn ring_evicts_oldest_and_keeps_seq() {
        let mut buf = LogBuffer::new(3);
        for i in 0..5 {
            buf.push("t".into(), "stdout", format!("line-{i}"));
        }
        assert_eq!(buf.len(), 3);
        let (lines, next, total) = buf.query(None, None);
        assert_eq!(total, 3);
        assert_eq!(next, 5);
        let seqs: Vec<u64> = lines.iter().map(|l| l.seq).collect();
        assert_eq!(seqs, vec![3, 4, 5]);
        assert_eq!(lines[0].text, "line-2");
        assert_eq!(lines[2].text, "line-4");
        // 不存在的旧 seq 不会被伪造
        let (lines, next, _) = buf.query(Some(2), None);
        assert_eq!(lines.len(), 3);
        assert_eq!(next, 5);
    }

    #[test]
    fn query_after_and_limit() {
        let mut buf = LogBuffer::new(10);
        for i in 0..6 {
            buf.push("t".into(), "stdout", format!("l{i}"));
        }
        let (lines, next, total) = buf.query(Some(2), Some(2));
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].seq, 3);
        assert_eq!(lines[1].seq, 4);
        assert_eq!(next, 4);
        assert_eq!(total, 6);
        // 没有新行时 nextSeq == after
        let (lines, next, _) = buf.query(Some(6), Some(10));
        assert!(lines.is_empty());
        assert_eq!(next, 6);
        // limit=0 时不返回行，nextSeq 仍返回已发出的最大 seq（6 条日志 → 6）
        let (lines, next, _) = buf.query(Some(0), Some(0));
        assert!(lines.is_empty());
        assert_eq!(next, 6);
        // after 大于所有 seq
        let (lines, next, _) = buf.query(Some(99), None);
        assert!(lines.is_empty());
        assert_eq!(next, 99);
    }

    #[test]
    fn clear_keeps_seq_monotonic() {
        let mut buf = LogBuffer::new(10);
        buf.push("t".into(), "stdout", "a".into());
        buf.push("t".into(), "stdout", "b".into());
        buf.clear();
        assert!(buf.is_empty());
        // clear 后空缓冲查询 nextSeq 不应回退到 0（保持已发最大 seq=2）
        let (lines, next, total) = buf.query(Some(0), None);
        assert!(lines.is_empty());
        assert_eq!(next, 2);
        assert_eq!(total, 0);
        let c = buf.push("t".into(), "stdout", "c".into());
        assert_eq!(c.seq, 3);
        assert_eq!(buf.total_ever(), 3);
        let (lines, next, total) = buf.query(Some(2), None);
        assert_eq!(lines.len(), 1);
        assert_eq!(next, 3);
        assert_eq!(total, 1);
    }

    #[test]
    fn set_capacity_trims() {
        let mut buf = LogBuffer::new(10);
        for i in 0..8 {
            buf.push("t".into(), "stdout", format!("{i}"));
        }
        buf.set_capacity(3);
        assert_eq!(buf.len(), 3);
        let (lines, _, _) = buf.query(None, None);
        assert_eq!(lines[0].seq, 6);
        assert_eq!(lines[2].seq, 8);
    }

    #[test]
    fn strip_ansi_removes_csi_and_osc() {
        assert_eq!(strip_ansi("\x1b[31mred\x1b[0m"), "red");
        assert_eq!(strip_ansi("\x1b[1;32mOK\x1b[0m done"), "OK done");
        assert_eq!(strip_ansi("\x1b]0;title\x07text"), "text");
        assert_eq!(strip_ansi("a\x1b[2Kb"), "ab");
        assert_eq!(strip_ansi("plain"), "plain");
        assert_eq!(strip_ansi("\x1b[38;5;208mhttp://x\x1b[0m"), "http://x");
    }

    #[test]
    fn logline_serializes_contract_fields() {
        let mut buf = LogBuffer::new(2);
        let l = buf.push("2026-01-01T00:00:00Z".into(), "stdout", "hi".into());
        let v = serde_json::to_value(&l).unwrap();
        assert_eq!(v["seq"], 1);
        assert_eq!(v["ts"], "2026-01-01T00:00:00Z");
        assert_eq!(v["stream"], "stdout");
        assert_eq!(v["text"], "hi");
    }

    #[test]
    fn unused_helper_compiles() {
        let _ = line("x", "y");
    }
}
