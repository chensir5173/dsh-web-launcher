use std::time::Duration;

use dsh_web_launcher::update::schedule::{
    AUTO_CHECK_INTERVAL, CheckScheduler, CheckTrigger, ManualAdmission,
};

fn d(n: u64) -> Duration {
    Duration::from_secs(n)
}
const H: u64 = 60 * 60;

#[test]
fn startup_with_auto_enabled_starts_once_and_next_due_is_one_day_after_completion() {
    let mut s = CheckScheduler::new(true);
    assert_eq!(s.next_automatic_due(), Some(Duration::ZERO));
    let first = s.poll(Duration::ZERO).expect("startup check");
    assert_eq!(first.trigger, CheckTrigger::Automatic);
    assert_eq!(s.active_job(), Some(first));
    assert!(s.poll(d(1)).is_none());
    assert!(s.complete(first.id, d(10)));
    assert_eq!(s.next_automatic_due(), Some(d(10) + AUTO_CHECK_INTERVAL));
    assert!(
        s.poll(d(10) + AUTO_CHECK_INTERVAL - Duration::from_secs(1))
            .is_none()
    );
    let second = s.poll(d(10) + AUTO_CHECK_INTERVAL).expect("interval check");
    assert_eq!(second.trigger, CheckTrigger::Automatic);
    assert_ne!(second.id, first.id);
}

#[test]
fn repeated_failed_and_successful_completions_advance_each_day_without_a_tight_loop() {
    let mut s = CheckScheduler::new(true);
    let mut now = Duration::ZERO;
    let mut previous = 0;
    for generation in 0..4 {
        let job = s.poll(now).expect("one request per day");
        assert_eq!(job.trigger, CheckTrigger::Automatic);
        assert_ne!(job.id, previous);
        previous = job.id;
        // 自动失败和成功走同一个完成入口；失败不会在当前时刻再次启动。
        assert!(s.complete(job.id, now + d(3)));
        assert!(
            s.poll(now + d(3)).is_none(),
            "no immediate retry, generation {generation}"
        );
        now += AUTO_CHECK_INTERVAL + d(3);
    }
    assert_eq!(
        s.poll(now).map(|job| job.trigger),
        Some(CheckTrigger::Automatic)
    );
}

#[test]
fn disabled_auto_never_starts_tasks_but_manual_still_works_and_does_not_rearm() {
    let mut s = CheckScheduler::new(false);
    assert!(s.poll(d(0)).is_none());
    assert!(s.poll(d(48 * H)).is_none());
    let manual = match s.request_manual(d(5)) {
        ManualAdmission::Started(job) => job,
        ManualAdmission::Joined(id) => panic!("unexpected joined {id}"),
    };
    assert_eq!(manual.trigger, CheckTrigger::Manual);
    assert!(
        s.poll(d(48 * H)).is_none(),
        "manual work does not enable automatic checks"
    );
    assert!(s.complete(manual.id, d(6)));
    assert_eq!(s.next_automatic_due(), None);
    assert!(s.poll(d(72 * H)).is_none());
    let next = match s.request_manual(d(7)) {
        ManualAdmission::Started(job) => job,
        ManualAdmission::Joined(id) => panic!("unexpected joined {id}"),
    };
    assert_ne!(next.id, manual.id);
}

#[test]
fn manual_checks_join_the_inflight_automatic_check_instead_of_starting_a_second() {
    let mut s = CheckScheduler::new(true);
    let auto = s.poll(Duration::ZERO).unwrap();
    assert_eq!(s.request_manual(d(1)), ManualAdmission::Joined(auto.id));
    assert_eq!(s.request_manual(d(2)), ManualAdmission::Joined(auto.id));
    assert_eq!(s.active_job().map(|job| job.id), Some(auto.id));
    assert!(s.complete(auto.id, d(3)));
    assert!(
        !s.complete(auto.id, d(4)),
        "duplicate completion is ignored"
    );
    assert_eq!(s.next_automatic_due(), Some(d(3) + AUTO_CHECK_INTERVAL));
}

#[test]
fn manual_check_while_enabled_resets_the_due_time_from_completion() {
    let mut s = CheckScheduler::new(true);
    let first = s.poll(Duration::ZERO).unwrap();
    s.complete(first.id, d(0));
    let manual = match s.request_manual(d(10 * H)) {
        ManualAdmission::Started(job) => job,
        ManualAdmission::Joined(_) => panic!("completed job must not be joined"),
    };
    assert_eq!(manual.trigger, CheckTrigger::Manual);
    assert!(s.poll(d(20 * H)).is_none());
    assert!(s.complete(manual.id, d(11 * H)));
    assert_eq!(
        s.next_automatic_due(),
        Some(d(11 * H) + AUTO_CHECK_INTERVAL)
    );
    assert!(s.poll(d(35 * H)).is_some());
}

#[test]
fn configure_enabled_triggers_immediately_when_idle_and_joins_when_inflight() {
    let mut s = CheckScheduler::new(false);
    let manual = s.poll(Duration::ZERO);
    assert!(manual.is_none());
    let job = s
        .configure_auto(true, d(3))
        .expect("enabled stays idle -> immediate auto");
    assert_eq!(job.trigger, CheckTrigger::Automatic);
    s.configure_auto(false, d(4));
    assert_eq!(
        s.active_job(),
        Some(job),
        "disabling does not cancel a running check"
    );
    assert!(s.poll(d(48 * H)).is_none());
    assert!(s.complete(job.id, d(5)));
    assert_eq!(s.next_automatic_due(), None);
    let manual = match s.request_manual(d(6)) {
        ManualAdmission::Started(j) => j,
        _ => panic!(),
    };
    assert!(
        s.configure_auto(true, d(7)).is_none(),
        "manual in-flight is reused, not duplicated"
    );
    assert_eq!(s.active_job(), Some(manual));
    assert_eq!(s.request_manual(d(8)), ManualAdmission::Joined(manual.id));
    assert!(s.poll(d(9)).is_none());
    assert!(s.complete(manual.id, d(10)));
    assert_eq!(s.next_automatic_due(), Some(d(10) + AUTO_CHECK_INTERVAL));
    assert_eq!(s.poll(d(10)).map(|j| j.trigger), None);
}

#[test]
fn stale_completion_cannot_clear_the_current_job_and_job_ids_are_monotonic() {
    let mut s = CheckScheduler::new(true);
    let first = s.poll(Duration::ZERO).unwrap();
    assert!(s.complete(first.id, d(1)));
    let second = s.poll(AUTO_CHECK_INTERVAL + d(1)).unwrap();
    assert!(second.id > first.id);
    assert!(!s.complete(first.id, d(2)));
    assert_eq!(s.active_job(), Some(second));
    assert!(s.request_manual(d(3)) == ManualAdmission::Joined(second.id));
}

#[test]
fn changing_enabled_back_on_during_an_inflight_check_schedules_only_after_it_completes() {
    let mut s = CheckScheduler::new(false);
    let manual = match s.request_manual(Duration::ZERO) {
        ManualAdmission::Started(j) => j,
        _ => unreachable!(),
    };
    assert_eq!(s.configure_auto(true, d(2)), None);
    assert_eq!(s.active_job(), Some(manual));
    assert!(s.poll(d(3)).is_none());
    assert!(s.complete(manual.id, d(4)));
    assert_eq!(s.next_automatic_due(), Some(d(4) + AUTO_CHECK_INTERVAL));
    let auto = s
        .poll(d(4) + AUTO_CHECK_INTERVAL)
        .expect("ignited after interval");
    assert_eq!(auto.trigger, CheckTrigger::Automatic);
    assert!(
        s.configure_auto(false, d(4) + AUTO_CHECK_INTERVAL + d(1))
            .is_none()
    );
    assert!(s.complete(auto.id, d(4) + AUTO_CHECK_INTERVAL + d(2)));
    assert_eq!(s.next_automatic_due(), None);
    assert!(s.poll(d(100 * H)).is_none());
}

#[test]
fn automatic_schedule_does_not_depend_on_wall_clock_or_sleeping() {
    let began = std::time::Instant::now();
    let mut s = CheckScheduler::new(true);
    let mut now = Duration::ZERO;
    let first = s.poll(now).unwrap();
    assert!(s.complete(first.id, now));
    now += AUTO_CHECK_INTERVAL;
    let second = s.poll(now).unwrap();
    assert!(s.complete(second.id, now));
    assert!(
        began.elapsed() < Duration::from_secs(2),
        "the state machine must not sleep for 24 hours"
    );
}
