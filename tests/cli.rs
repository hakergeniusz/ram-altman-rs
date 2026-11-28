//! End-to-end tests: the original 14 checks, ported to the Rust binary.
//! All mail goes to a fake `sendmail` in a temporary directory.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct Fixture {
    root: PathBuf,
    state: PathBuf,
    meminfo: PathBuf,
    outbox: PathBuf,
    fail: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("ram-altman-it-{}-{unique}", std::process::id()));
        let bin = root.join("bin");
        let state = root.join("state");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&state).unwrap();

        let outbox = root.join("outbox");
        let fail = root.join("fail");
        let sendmail = bin.join("sendmail");
        fs::write(
            &sendmail,
            format!(
                "#!/bin/sh\nif [ -e '{}' ]; then exit 75; fi\ncat >> '{}'\necho '=====END=====' >> '{}'\n",
                fail.display(),
                outbox.display(),
                outbox.display()
            ),
        )
        .unwrap();
        let mut permissions = fs::metadata(&sendmail).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&sendmail, permissions).unwrap();

        let meminfo = root.join("meminfo");
        Self {
            root,
            state,
            meminfo,
            outbox,
            fail,
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ram-altman"));
        command.env_clear();
        command.env(
            "PATH",
            format!("{}:{}", self.root.join("bin").display(), system_path()),
        );
        command.env("HOME", &self.root);
        command.env("RAM_ALTMAN_TO", "to@example.com");
        command.env("RAM_ALTMAN_FROM", "from@example.com");
        command.env("RAM_ALTMAN_STATE_DIR", &self.state);
        command.env("RAM_ALTMAN_MEMINFO", &self.meminfo);
        command
    }

    fn run(&self) -> Output {
        let output = self.command().output().unwrap();
        assert!(
            output.status.success(),
            "binary failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    #[allow(clippy::too_many_arguments)] // one argument per meminfo field
    fn mem(
        &self,
        total: u64,
        free: u64,
        available: Option<u64>,
        buffers: u64,
        cached: u64,
        slab: u64,
        shmem: u64,
    ) {
        let mut text = format!(
            "MemTotal:       {total} kB\nMemFree:        {free} kB\nBuffers:        {buffers} kB\nCached:         {cached} kB\nSwapCached:     999999 kB\nSReclaimable:   {slab} kB\nShmem:          {shmem} kB\n"
        );
        if let Some(available) = available {
            text.push_str(&format!("MemAvailable:   {available} kB\n"));
        }
        fs::write(&self.meminfo, text).unwrap();
    }

    fn force_new_day(&self) {
        fs::write(self.state.join("last_sent"), "2000-01-01\n").unwrap();
    }

    fn sent(&self) -> usize {
        fs::read_to_string(&self.outbox)
            .unwrap_or_default()
            .lines()
            .filter(|line| *line == "=====END=====")
            .count()
    }

    fn sample_count(&self) -> usize {
        fs::read_to_string(self.state.join("usage.csv"))
            .unwrap_or_default()
            .lines()
            .count()
            .saturating_sub(1)
    }

    fn last_used_kb(&self) -> String {
        let csv = fs::read_to_string(self.state.join("usage.csv")).unwrap();
        csv.lines()
            .last()
            .unwrap()
            .split(',')
            .nth(2)
            .unwrap()
            .to_owned()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn system_path() -> String {
    std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_owned())
}

#[test]
fn cache_counts_as_available_and_logs_samples() {
    let fixture = Fixture::new();
    fixture.mem(
        16_000_000,
        300_000,
        Some(9_000_000),
        200_000,
        8_000_000,
        500_000,
        100_000,
    );

    fixture.run();
    assert_eq!(fixture.sent(), 1, "cache should count as available");
    assert_eq!(
        fixture.last_used_kb(),
        "7000000",
        "used = total - available"
    );

    fixture.run();
    fixture.run();
    assert_eq!(fixture.sent(), 1, "one email per day");
    assert_eq!(fixture.sample_count(), 3, "every run logs a sample");
}

#[test]
fn threshold_is_strictly_above() {
    let fixture = Fixture::new();

    fixture.mem(
        16_000_000,
        300_000,
        Some(1_000_000),
        100_000,
        800_000,
        100_000,
        100_000,
    );
    fixture.force_new_day();
    fixture.run();
    assert_eq!(fixture.sent(), 0, "6.2% should not send");

    fixture.mem(
        16_000_000,
        300_000,
        Some(1_600_000),
        100_000,
        800_000,
        100_000,
        100_000,
    );
    fixture.force_new_day();
    fixture.run();
    assert_eq!(fixture.sent(), 0, "exactly 10% should not send");

    fixture.mem(
        16_000_000,
        300_000,
        Some(1_600_001),
        100_000,
        800_000,
        100_000,
        100_000,
    );
    fixture.force_new_day();
    fixture.run();
    assert_eq!(fixture.sent(), 1, "just over 10% should send");
}

#[test]
fn failed_send_is_retried() {
    let fixture = Fixture::new();
    fixture.mem(
        16_000_000,
        300_000,
        Some(9_000_000),
        200_000,
        8_000_000,
        500_000,
        100_000,
    );
    fixture.force_new_day();
    fs::write(&fixture.fail, "").unwrap();

    assert!(!fixture.command().output().unwrap().status.success());
    assert_eq!(fixture.sent(), 0);
    assert_eq!(
        fs::read_to_string(fixture.state.join("last_sent"))
            .unwrap()
            .trim(),
        "2000-01-01",
        "failed send must not be recorded"
    );

    fs::remove_file(&fixture.fail).unwrap();
    fixture.run();
    assert_eq!(fixture.sent(), 1, "retry should succeed");
}

#[test]
fn old_kernel_without_memavailable() {
    let fixture = Fixture::new();
    fixture.mem(
        16_000_000, 1_000_000, None, 200_000, 3_000_000, 500_000, 700_000,
    );
    let output = fixture.command().arg("--status").output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Available:  3.8 GiB (25.0%)"),
        "unexpected status output: {stdout}"
    );
}

#[test]
fn dry_run_changes_nothing() {
    let fixture = Fixture::new();
    fixture.mem(
        16_000_000,
        300_000,
        Some(9_000_000),
        200_000,
        8_000_000,
        500_000,
        100_000,
    );
    let output = fixture.command().arg("--dry-run").output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Hi Sam,"));
    assert!(stdout.contains("Subject:"));
    assert!(!fixture.state.join("usage.csv").exists());
    assert_eq!(fixture.sent(), 0);
}

#[test]
fn missing_recipient_is_refused() {
    let fixture = Fixture::new();
    fixture.mem(
        16_000_000,
        300_000,
        Some(9_000_000),
        200_000,
        8_000_000,
        500_000,
        100_000,
    );
    let output = fixture.command().env("RAM_ALTMAN_TO", "").output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("RECIPIENT is not set"));
}

#[test]
fn variety_of_bodies_without_back_to_back_repeats() {
    let fixture = Fixture::new();
    fixture.mem(
        16_000_000,
        300_000,
        Some(9_000_000),
        200_000,
        8_000_000,
        500_000,
        100_000,
    );
    let _ = fs::remove_file(&fixture.outbox);
    for entry in fs::read_dir(&fixture.state).unwrap() {
        let path = entry.unwrap().path();
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("")
            .starts_with("bag_")
        {
            let _ = fs::remove_file(path);
        }
    }

    for _ in 0..40 {
        fixture.force_new_day();
        fixture.run();
    }

    let outbox = fs::read_to_string(&fixture.outbox).unwrap_or_default();
    let bodies: Vec<&str> = outbox
        .split("=====END=====\n")
        .filter_map(|message| {
            let lines: Vec<&str> = message.lines().collect();
            lines
                .iter()
                .position(|line| *line == "Hi Sam,")
                .and_then(|index| lines.get(index + 2).copied())
        })
        .collect();
    assert_eq!(bodies.len(), 40);

    let mut first_ten = bodies[..10].to_vec();
    first_ten.sort_unstable();
    first_ten.dedup();
    assert_eq!(
        first_ten.len(),
        10,
        "all ten openings should appear in a round"
    );

    for pair in bodies.windows(2) {
        assert_ne!(pair[0], pair[1], "no back-to-back repeat");
    }
}

#[test]
fn ram_spent_reports_the_rewrite_for_issue_6() {
    let fixture = Fixture::new();
    let output = fixture.command().arg("--ram-spent").output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("issue #6"), "{stdout}");
    assert!(stdout.contains("Rust rewrite"), "{stdout}");
    assert!(stdout.contains("Total accounted"), "{stdout}");
    assert!(stdout.contains("Re: please take my RAM back"), "{stdout}");
}

#[test]
fn help_lists_the_new_option() {
    let fixture = Fixture::new();
    let output = fixture.command().arg("--help").output().unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("--ram-spent"));
}
