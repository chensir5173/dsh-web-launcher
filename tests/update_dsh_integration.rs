#![cfg(windows)]
#![allow(dead_code)]
//! CR-26 Windows 真实旧/新版 + fake-dsh 持续输出子进程集成测试。
//! 仅 Windows 编译；Unix 不执行、不计通过。
//! Windows 上 fake-dsh.cmd (cmd.exe) 是 launcher 记录的根进程，node fake-dsh.mjs 是
//! 它的子进程；两者分别核对存活/稳定，避免把 PID 口径混为一个。

#[path = "support/mod.rs"]
mod support;

mod update_self;

use std::fs;
use std::time::Duration;
use update_self::Sandbox;

const WAIT: Duration = Duration::from_secs(20);

fn assert_signal_events_empty(sb: &Sandbox) {
    let signal_events: Vec<_> = support::read_jsonl(&sb.fake_log)
        .into_iter()
        .filter(|v| {
            matches!(
                v.get("event").and_then(|e| e.as_str()),
                Some("signal" | "signal-ignored")
            )
        })
        .collect();
    assert!(
        signal_events.is_empty(),
        "不得向 dsh 发终止信号: {signal_events:?}"
    );
}

#[test]
fn ordinary_stop_kills_dsh_and_clears_retained_record() {
    let mut sb = Sandbox::new("cr26-ordinary-stop");
    // 真实保留一次 dsh：keepDshOnExit 的优雅退出写记录，再由下一进程接管；普通 stop 必须终止并清记录。
    let mut cfg = dsh_web_launcher::config::load_config(&sb.config).unwrap();
    cfg.keep_dsh_on_exit = true;
    dsh_web_launcher::config::save_config_atomic(&sb.config, &cfg).unwrap();
    sb.spawn_served();
    let root = sb.start();
    let node = sb.fake_pid();
    assert_ne!(
        root, node,
        "Windows 真实分支应有 cmd 根进程与 node 子进程两个 PID"
    );
    assert!(sb.record().is_none(), "普通运行中不应伪造保留记录");
    sb.send_ctrl_c();
    let exit = sb.wait_launcher_exit(Duration::from_secs(15));
    assert!(
        exit.is_some(),
        "真实 Ctrl+C 应触达 launcher 的优雅退出监听: {}",
        sb.debug_text()
    );
    assert!(
        exit.unwrap().success(),
        "Ctrl+C 优雅退出应以成功码结束: {}",
        sb.debug_text()
    );
    assert!(
        support::wait_until(WAIT, || sb.record().is_some()),
        "keepDshOnExit 退出后应有保留记录: {}",
        sb.debug_text()
    );
    let rec = sb.record().unwrap();
    assert_eq!(rec.pid, root, "保留记录应指向真实 dsh 根进程");
    assert!(
        support::pid_alive(root) && support::pid_alive(node),
        "保留的 dsh 进程树必须继续存活"
    );
    assert_signal_events_empty(&sb);
    sb.launcher = None;
    sb.spawn_served();
    assert!(
        sb.wait_state("running", WAIT),
        "新启动器应接管保留 dsh: {}",
        sb.debug_text()
    );
    assert_eq!(
        sb.status().get("pid").and_then(|v| v.as_u64()),
        Some(root as u64),
        "新启动器应接管同一个 dsh 根 PID: {}",
        sb.debug_text()
    );
    assert_eq!(sb.fake_pid(), node, "接管后 fake-dsh node PID 不得变化");
    assert_eq!(
        support::events_named(&sb.fake_log, "start").len(),
        1,
        "接管不得再起第二个 dsh"
    );
    assert!(sb.record().is_some(), "接管后的记录应继续保留直至显式 stop");
    sb.stop();
    assert!(
        support::wait_until(WAIT, || sb.state() == "stopped"),
        "stop 后应为 stopped: {}",
        sb.debug_text()
    );
    assert!(
        support::wait_until(WAIT, || !support::pid_alive(root)
            && !support::pid_alive(node)),
        "普通 stop 必须终止 dsh 整棵进程树 root={root} node={node}: {}",
        sb.debug_text()
    );
    assert!(
        sb.record().is_none(),
        "普通 stop 必须清 retained 记录: {}",
        sb.debug_text()
    );
    assert!(
        !sb.retained_path().exists(),
        "retained-dsh.json 应被删除: {}",
        sb.debug_text()
    );
}

#[test]
fn ordinary_restart_starts_new_dsh_and_clears_retained_record() {
    let mut sb = Sandbox::new("cr26-ordinary-restart");
    let mut cfg = dsh_web_launcher::config::load_config(&sb.config).unwrap();
    cfg.keep_dsh_on_exit = true;
    dsh_web_launcher::config::save_config_atomic(&sb.config, &cfg).unwrap();
    sb.spawn_served();
    let first_root = sb.start();
    let first_node = sb.fake_pid();
    sb.send_ctrl_c();
    assert!(
        sb.wait_launcher_exit(Duration::from_secs(15)).is_some(),
        "真实 Ctrl+C 应触发优雅退出: {}",
        sb.debug_text()
    );
    assert!(
        support::wait_until(WAIT, || sb.record().is_some()),
        "keepDshOnExit 退出后应有保留记录: {}",
        sb.debug_text()
    );
    assert!(support::pid_alive(first_root) && support::pid_alive(first_node));
    sb.launcher = None;
    sb.spawn_served();
    assert!(
        sb.wait_state("running", WAIT),
        "新启动器应接管保留 dsh: {}",
        sb.debug_text()
    );
    assert_eq!(
        sb.status().get("pid").and_then(|v| v.as_u64()),
        Some(first_root as u64)
    );
    assert_eq!(sb.fake_pid(), first_node);
    assert!(
        sb.record().is_some(),
        "接管后记录仍在，下一步 restart 必须清"
    );
    sb.restart();
    assert!(
        support::wait_until(WAIT, || sb.fake_pid() != 0 && sb.fake_pid() != first_node),
        "restart 必须产生新 fake-dsh node PID: {}",
        sb.debug_text()
    );
    assert!(
        support::wait_until(WAIT, || sb.state() == "running"
            && sb
                .status()
                .get("pid")
                .and_then(|v| v.as_u64())
                .map(|p| p != first_root as u64)
                .unwrap_or(false)),
        "restart 后状态应回到 running 且根 PID 更新: {}",
        sb.debug_text()
    );
    let second_root = sb.status().get("pid").and_then(|v| v.as_u64()).unwrap() as u32;
    let second_node = sb.fake_pid();
    for pid in [second_root, second_node] {
        if !sb.owned_pids.contains(&pid) {
            sb.owned_pids.push(pid);
        }
    }
    assert_ne!(second_root, first_root);
    assert_ne!(second_node, first_node);
    assert!(
        support::pid_alive(second_root) && support::pid_alive(second_node),
        "restart 后新 dsh 进程树应存活"
    );
    assert!(
        support::wait_until(WAIT, || !support::pid_alive(first_root)
            && !support::pid_alive(first_node)),
        "restart 后旧 dsh 进程树应退出 root={first_root} node={first_node}: {}",
        sb.debug_text()
    );
    assert_eq!(
        support::events_named(&sb.fake_log, "start").len(),
        2,
        "restart 应恰好再起一个 dsh，而不是接管旧 pid 或起多个"
    );
    assert!(
        sb.record().is_none(),
        "普通 restart 必须清 retained 记录: {}",
        sb.debug_text()
    );
    sb.stop();
    assert!(support::wait_until(WAIT, || sb.state() == "stopped"));
    assert!(support::wait_until(WAIT, || !support::pid_alive(
        second_root
    ) && !support::pid_alive(
        second_node
    )));
}

#[test]
fn keep_dsh_on_exit_retains_record_and_next_start_adopts_same_pid() {
    let mut sb = Sandbox::new("cr26-keep-then-adopt");
    let mut cfg = dsh_web_launcher::config::load_config(&sb.config).unwrap();
    cfg.keep_dsh_on_exit = true;
    dsh_web_launcher::config::save_config_atomic(&sb.config, &cfg).unwrap();
    sb.spawn_served();
    let root = sb.start();
    let node = sb.fake_pid();
    let before_len = fs::read_to_string(&sb.append_log).unwrap_or_default().len();
    sb.send_ctrl_c();
    let exit = sb.wait_launcher_exit(Duration::from_secs(15));
    assert!(
        exit.is_some(),
        "真实 Ctrl+C 应触发优雅退出: {}",
        sb.debug_text()
    );
    assert!(
        exit.unwrap().success(),
        "优雅退出应成功: {}",
        sb.debug_text()
    );
    assert!(
        support::wait_until(WAIT, || sb.record().is_some()),
        "launcher 退出后应保留记录: {}",
        sb.debug_text()
    );
    let rec_after = sb.record().unwrap();
    assert_eq!(rec_after.pid, root, "保留记录应仍指向原 dsh 根进程");
    assert!(
        support::pid_alive(root) && support::pid_alive(node),
        "keepDshOnExit 退出不得终止 dsh 进程树"
    );
    assert!(
        support::wait_until(Duration::from_secs(10), || fs::read_to_string(
            &sb.append_log
        )
        .unwrap_or_default()
        .len()
            > before_len + 20),
        "launcher 退出后 dsh 日志应继续追加: {}",
        sb.debug_text()
    );
    sb.launcher = None;
    sb.spawn_served();
    assert!(
        sb.wait_state("running", WAIT),
        "再启动应接管保留的 dsh: {}",
        sb.debug_text()
    );
    assert_eq!(
        sb.status().get("pid").and_then(|v| v.as_u64()),
        Some(root as u64),
        "接管后必须仍是同一个真实 dsh 根 PID，不得起第二个: {}",
        sb.debug_text()
    );
    assert_eq!(sb.fake_pid(), node, "fake-dsh node PID 不得变化");
    assert_eq!(
        support::events_named(&sb.fake_log, "start").len(),
        1,
        "fake-dsh 只能启动一次"
    );
    assert_signal_events_empty(&sb);
    let url = sb
        .status()
        .get("url")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    assert!(
        url.contains(&format!(":{}", sb.dsh_port)),
        "URL 应为配置端口 {}: {url}",
        sb.dsh_port
    );
    let reply = support::http_get("127.0.0.1", sb.dsh_port, "/health");
    assert!(
        reply.map(|r| r.status == 200).unwrap_or(false),
        "dsh 端口应持续可服务"
    );
    let mid_len = fs::read_to_string(&sb.append_log).unwrap_or_default().len();
    assert!(
        support::wait_until(Duration::from_secs(10), || fs::read_to_string(
            &sb.append_log
        )
        .unwrap_or_default()
        .len()
            > mid_len + 20),
        "接管后日志应继续追加: {}",
        sb.debug_text()
    );
    sb.stop();
    assert!(support::wait_until(WAIT, || sb.state() == "stopped"));
    assert!(
        support::wait_until(WAIT, || !support::pid_alive(root)
            && !support::pid_alive(node)),
        "接管后的 dsh 应能被普通 stop 停止"
    );
    assert!(sb.record().is_none(), "普通 stop 应清记录");
}

#[test]
fn dsh_self_exit_is_observed_not_auto_restarted_and_record_is_cleared() {
    let mut sb = Sandbox::new("cr26-dsh-self-exit");
    sb.set_env("FAKE_DSH_EXIT_AFTER_MS", "900");
    // fake-dsh 以 `Number(env || 7) || 7` 解析，0 会被回退为 7；这里显式用 23
    // 验证真实退出码被观察并原样报告（生产 finish_process：非用户停止→Error+exitCode）。
    sb.set_env("FAKE_DSH_FAIL_CODE", "23");
    sb.spawn_served();
    let root = sb.start();
    let node = sb.fake_pid();
    assert!(
        support::wait_until(Duration::from_secs(15), || !support::pid_alive(node)
            && !support::pid_alive(root)),
        "fake-dsh 应按配置自行退出: {}",
        sb.debug_text()
    );
    assert!(
        sb.wait_state("error", WAIT),
        "dsh 自退后 launcher 应观察并进入 error: {}",
        sb.debug_text()
    );
    let st = sb.status();
    assert_eq!(
        st.get("exitCode").and_then(|v| v.as_i64()),
        Some(23),
        "应原样观察到 fake-dsh 自退码 23: {st}"
    );
    assert!(
        st.get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .contains("23"),
        "错误信息应说明退出码: {st}"
    );
    assert_eq!(
        st.get("pid"),
        Some(&serde_json::Value::Null),
        "退出后 status.pid 应清空: {st}"
    );
    let exits = support::events_named(&sb.fake_log, "exit");
    assert_eq!(exits.len(), 1, "fake-dsh 应自行退出一次: {exits:?}");
    assert_eq!(
        exits[0].get("source").and_then(|v| v.as_str()),
        Some("exit-after")
    );
    assert!(
        exits
            .iter()
            .all(|v| v.get("event").and_then(|e| e.as_str()) != Some("signal")),
        "自退不得由 launcher 信号造成"
    );
    std::thread::sleep(Duration::from_millis(1200));
    assert_eq!(
        support::events_named(&sb.fake_log, "start").len(),
        1,
        "dsh 自退后不得被后台偷偷重启: {}",
        sb.debug_text()
    );
    assert!(!support::pid_alive(node));
    assert!(
        sb.record().is_none(),
        "dsh 自退后不得保留失效的接管记录: {}",
        sb.debug_text()
    );
    let again = sb.start();
    let again_node = sb.fake_pid();
    assert_ne!(again_node, node);
    assert_eq!(support::events_named(&sb.fake_log, "start").len(), 2);
    sb.stop();
    assert!(support::wait_until(WAIT, || sb.state() == "stopped"));
    assert!(support::wait_until(WAIT, || !support::pid_alive(again)
        && !support::pid_alive(again_node)));
}
