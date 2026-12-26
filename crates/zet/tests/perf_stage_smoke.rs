use std::fs;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

// This test needs the native desktop/GPU surface and is run explicitly during
// S2C9 verification. It launches the real binary and checks its ZET_PERF output.
#[test]
#[ignore = "requires native desktop/wgpu"]
fn zet_perf_reports_redraw_stage_timings_without_terminal_contents() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before epoch")
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "zet_perf_stage_smoke_{}_{}",
        std::process::id(),
        nonce
    ));
    fs::create_dir_all(&root).expect("create isolated smoke root");

    let shell = root.join("fixed-shell.sh");
    fs::write(
        &shell,
        "#!/bin/sh\nprintf 'S2C9_PRIVATE_SENTINEL\\n'\nsleep 10\n",
    )
    .expect("write fixed shell workload");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(&shell).unwrap().permissions();
        permissions.set_mode(0o700);
        fs::set_permissions(&shell, permissions).unwrap();
    }

    let config = root.join("config");
    let data = root.join("data");
    let state = root.join("state");
    fs::create_dir_all(&config).unwrap();
    fs::create_dir_all(&data).unwrap();
    fs::create_dir_all(&state).unwrap();
    let output = Command::new("timeout")
        .args(["--signal=INT", "15s", env!("CARGO_BIN_EXE_zet")])
        .env("SHELL", &shell)
        .env("ZET_PERF", "1")
        .env("ZET_TERMINAL_ENGINE", "zet-term")
        .env("XDG_CONFIG_HOME", config)
        .env("XDG_DATA_HOME", data)
        .env("XDG_STATE_HOME", state)
        .env("HOME", &root)
        .output()
        .expect("launch timeout and ZET binary");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let records = stderr
        .lines()
        .filter(|line| line.starts_with("perf: redraw="))
        .collect::<Vec<_>>();
    assert!(
        !records.is_empty(),
        "no redraw stage record in stderr:\n{stderr}"
    );
    let record = records[0];
    let field = |name: &str| {
        record
            .split_whitespace()
            .find_map(|part| part.strip_prefix(&format!("{name}=")))
            .unwrap_or_else(|| panic!("missing {name} in {record}"))
    };
    assert!(field("redraw").parse::<u64>().is_ok(), "{record}");
    assert_eq!(field("engine"), "zet-term", "{record}");
    assert_eq!(field("outcome"), "ok", "{record}");
    let terminal_us = field("terminal_stage_us").parse::<u128>().unwrap();
    let total_us = field("total_stage_us").parse::<u128>().unwrap();
    assert!(
        terminal_us <= total_us,
        "terminal stage exceeds total: {record}"
    );
    let combined_output = format!("{}{}", String::from_utf8_lossy(&output.stdout), stderr);
    assert!(
        !combined_output.contains("S2C9_PRIVATE_SENTINEL"),
        "performance output leaked terminal contents:\n{combined_output}"
    );

    let _ = fs::remove_dir_all(root);
}

#[cfg(feature = "ghostty-vt")]
#[test]
#[ignore = "requires native desktop/wgpu and pinned Ghostty library"]
fn zet_perf_reports_ghostty_frame_extraction() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before epoch")
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "zet_perf_ghostty_extract_smoke_{}_{}",
        std::process::id(),
        nonce
    ));
    fs::create_dir_all(&root).expect("create isolated smoke root");
    let shell = root.join("fixed-shell.sh");
    fs::write(
        &shell,
        "#!/bin/sh\nprintf 'S2C9_GHOSTTY_PRIVATE_SENTINEL\\n'\nsleep 10\n",
    )
    .expect("write fixed shell workload");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(&shell).unwrap().permissions();
        permissions.set_mode(0o700);
        fs::set_permissions(&shell, permissions).unwrap();
    }

    let config = root.join("config");
    let data = root.join("data");
    let state = root.join("state");
    fs::create_dir_all(&config).unwrap();
    fs::create_dir_all(&data).unwrap();
    fs::create_dir_all(&state).unwrap();
    let output = Command::new("timeout")
        .args(["--signal=INT", "15s", env!("CARGO_BIN_EXE_zet")])
        .env("SHELL", &shell)
        .env("ZET_PERF", "1")
        .env("ZET_TERMINAL_ENGINE", "ghostty")
        .env("XDG_CONFIG_HOME", config)
        .env("XDG_DATA_HOME", data)
        .env("XDG_STATE_HOME", state)
        .env("HOME", &root)
        .output()
        .expect("launch timeout and ZET binary");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let record = stderr
        .lines()
        .find(|line| line.starts_with("perf: extract "))
        .unwrap_or_else(|| panic!("no Ghostty extraction record in stderr:\n{stderr}"));
    assert!(record.contains("tab_index=0"), "{record}");
    assert!(record.contains("engine=ghostty"), "{record}");
    assert!(record.contains("outcome=ok"), "{record}");
    let _elapsed = record
        .split_whitespace()
        .find_map(|part| part.strip_prefix("elapsed_us="))
        .expect("elapsed_us field")
        .parse::<u128>()
        .expect("numeric elapsed_us");
    let combined_output = format!("{}{}", String::from_utf8_lossy(&output.stdout), stderr);
    assert!(
        !combined_output.contains("S2C9_GHOSTTY_PRIVATE_SENTINEL"),
        "performance output leaked terminal contents:\n{combined_output}"
    );
    let _ = fs::remove_dir_all(root);
}
