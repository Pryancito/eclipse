//! `kprobe_events`' language, and probes that fire, count and are written
//! to the trace.

use super::command::{lines, parse, Command};
use super::*;

use super::TEST_SERIAL as SERIAL;

fn add(group: &str, event: &str, symbol: &str) -> Command {
    Command::Add {
        group: group.into(),
        event: event.into(),
        symbol: symbol.into(),
    }
}

#[test]
fn the_line_ltp_writes_is_a_probe_on_the_oom_killer() {
    assert_eq!(
        parse("p:ltp_oom_kill_process_0 oom_kill_process"),
        Ok(add("kprobes", "ltp_oom_kill_process_0", "oom_kill_process"))
    );
    assert_eq!(
        parse("-:ltp_oom_kill_process_0"),
        Ok(Command::Remove {
            group: None,
            event: "ltp_oom_kill_process_0".into()
        })
    );
}

#[test]
fn group_event_and_offset_spellings() {
    assert_eq!(
        parse("p:mygrp/ev kernel_clone+0"),
        Ok(add("mygrp", "ev", "kernel_clone"))
    );
    assert_eq!(
        parse("p kernel_clone"),
        Ok(add("kprobes", "p_kernel_clone_0", "kernel_clone"))
    );
    assert_eq!(
        parse("p: kernel_clone+0x0"),
        Ok(add("kprobes", "p_kernel_clone_0", "kernel_clone"))
    );
    assert_eq!(
        parse("-:mygrp/ev"),
        Ok(Command::Remove {
            group: Some("mygrp".into()),
            event: "ev".into()
        })
    );
}

#[test]
fn what_is_refused() {
    for (line, e) in [
        // Inside a function: no probe point is there.
        ("p:a kernel_clone+4", LxError::EINVAL),
        // Fetch arguments would show kernel registers and memory.
        ("p:a kernel_clone %di", LxError::EINVAL),
        // Return probes are not offered.
        ("r:a kernel_clone", LxError::EINVAL),
        ("r16:a kernel_clone", LxError::EINVAL),
        // A module, and this kernel has none.
        ("p:a ext4:ext4_sync_fs", LxError::ENOENT),
        ("p:9bad kernel_clone", LxError::EINVAL),
        ("p:grp/ kernel_clone", LxError::EINVAL),
        ("p:a-b kernel_clone", LxError::EINVAL),
        ("p:a 0xffffffff81000000", LxError::EINVAL),
        ("p:a", LxError::EINVAL),
        ("-:", LxError::EINVAL),
        ("-:a extra", LxError::EINVAL),
        ("x:a kernel_clone", LxError::EINVAL),
    ] {
        assert_eq!(parse(line), Err(e), "{line}");
    }
    let long = "e".repeat(MAX_EVENT_NAME_LEN);
    assert_eq!(
        parse(&format!("p:{long} kernel_clone")),
        Err(LxError::EINVAL)
    );
}

use super::command::MAX_EVENT_NAME_LEN;

#[test]
fn a_write_is_one_command_per_line_and_hashes_are_comments() {
    let got: Vec<&str> = lines("# all of it\np:a x\n\n  -:a  # gone\n").collect();
    assert_eq!(got, ["p:a x", "-:a"]);
}

#[test]
fn an_unknown_function_is_enoent_and_a_name_twice_is_eexist() {
    let _g = SERIAL.lock();
    assert_eq!(
        write_events("p:t1_nope do_not_exist"),
        Err(LxError::ENOENT)
    );
    write_events("p:t1_ev kernel_clone").unwrap();
    assert_eq!(write_events("p:t1_ev kernel_clone"), Err(LxError::EEXIST));
    // The same name in another group is another event.
    write_events("p:other/t1_ev kernel_clone").unwrap();
    write_events("-:other/t1_ev\n-:t1_ev").unwrap();
    assert_eq!(write_events("-:t1_ev"), Err(LxError::ENOENT));
}

#[test]
fn an_enabled_probe_fires_and_counts_and_a_disabled_one_costs_nothing() {
    let _g = SERIAL.lock();
    write_events("p:t2_oom oom_kill_process").unwrap();
    assert!(events_text().contains("p:kprobes/t2_oom oom_kill_process\n"));
    let id = id_of("kprobes", "t2_oom").unwrap();
    assert!(id >= FIRST_ID);
    assert_eq!(enabled_text(Scope::Event("kprobes", "t2_oom")), "0\n");

    // Defined but not enabled: the site is not even armed.
    assert!(!OOM_KILL_PROCESS.is_armed());
    OOM_KILL_PROCESS.hit();
    assert!(!trace_text(|_| None, 1).contains("t2_oom:"));

    set_enabled(Scope::Event("kprobes", "t2_oom"), "1\n").unwrap();
    assert!(OOM_KILL_PROCESS.is_armed());
    assert_eq!(enabled_text(Scope::Event("kprobes", "t2_oom")), "1\n");
    // An enabled probe cannot be taken away.
    assert_eq!(write_events("-:t2_oom"), Err(LxError::EBUSY));
    assert_eq!(remove_all(), Err(LxError::EBUSY));

    OOM_KILL_PROCESS.hit();
    OOM_KILL_PROCESS.hit();
    let trace = trace_text(|_| None, 1);
    assert_eq!(
        trace.matches("t2_oom: (oom_kill_process+0x0)").count(),
        2,
        "{trace}"
    );
    assert!(profile_text().contains("t2_oom"));
    let hits = STATE
        .lock()
        .probes
        .iter()
        .find(|p| p.event == "t2_oom")
        .unwrap()
        .hits;
    assert_eq!(hits, 2);

    // tracing_on 0: counted, not written.
    set_tracing_on("0").unwrap();
    OOM_KILL_PROCESS.hit();
    set_tracing_on("1").unwrap();
    assert_eq!(
        trace_text(|_| None, 1)
            .matches("t2_oom: (oom_kill_process+0x0)")
            .count(),
        2
    );

    set_enabled(Scope::Event("kprobes", "t2_oom"), "0").unwrap();
    assert!(!OOM_KILL_PROCESS.is_armed());
    assert_eq!(set_enabled(Scope::All, "2"), Err(LxError::EINVAL));
    write_events("-:t2_oom").unwrap();
    clear_trace();
    assert!(!trace_text(|_| None, 1).contains("t2_oom"));
}

#[test]
fn a_busy_trace_is_a_miss_and_not_a_wait() {
    let _g = SERIAL.lock();
    write_events("p:t3_clone kernel_clone").unwrap();
    set_enabled(Scope::Event("kprobes", "t3_clone"), "1").unwrap();
    let before = KERNEL_CLONE.missed.load(Ordering::Relaxed);
    {
        let _held = STATE.lock();
        KERNEL_CLONE.hit();
    }
    assert_eq!(KERNEL_CLONE.missed.load(Ordering::Relaxed), before + 1);
    set_enabled(Scope::Event("kprobes", "t3_clone"), "0").unwrap();
    write_events("-:t3_clone").unwrap();
}

#[test]
fn group_enable_reads_x_for_a_mix() {
    let _g = SERIAL.lock();
    write_events("p:t4/a kernel_clone\np:t4/b kernel_clone").unwrap();
    assert_eq!(groups().iter().filter(|g| *g == "t4").count(), 1);
    assert_eq!(events_of("t4"), ["a", "b"]);
    set_enabled(Scope::Event("t4", "a"), "1").unwrap();
    assert_eq!(enabled_text(Scope::Group("t4")), "X\n");
    set_enabled(Scope::Group("t4"), "1").unwrap();
    assert_eq!(enabled_text(Scope::Group("t4")), "1\n");
    assert_eq!(KERNEL_CLONE.armed.load(Ordering::Relaxed), 2);
    set_enabled(Scope::Group("t4"), "0").unwrap();
    assert!(!KERNEL_CLONE.is_armed());
    write_events("-:t4/a\n-:t4/b").unwrap();
    assert!(!groups().iter().any(|g| g == "t4"));
}

#[test]
fn the_ring_keeps_the_newest() {
    let mut r = Ring {
        entries: Vec::with_capacity(3),
        head: 0,
        written: 0,
    };
    let e = |id| Entry {
        nanos: 0,
        tid: 0,
        tgid: 0,
        cpu: 0,
        id,
    };
    for id in 1..=5 {
        r.push(e(id));
    }
    let ids: Vec<u32> = r.in_order().map(|e| e.id).collect();
    assert_eq!(ids, [3, 4, 5]);
    assert_eq!(r.written, 5);
}
