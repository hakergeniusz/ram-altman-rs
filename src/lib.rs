//! Core logic for the Rust rewrite of ram-altman.
//!
//! The memory accounting deliberately mirrors the original bash script:
//! `used = MemTotal - MemAvailable`, and `MemAvailable` falls back to
//! free + reclaimable cache on kernels older than 3.14.

use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

const GIB: f64 = 1_048_576.0;
const MAX_LOG_BYTES: u64 = 10 * 1024 * 1024;
const LOG_LINES_TO_KEEP: usize = 50_000;
const LOG_HEADER: &str = "timestamp,total_kb,used_kb,available_kb,available_pct";

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Config {
    pub recipient: String,
    pub sender: String,
    pub sender_name: String,
    pub threshold_pct: u64,
    pub meminfo: PathBuf,
    pub state_dir: PathBuf,
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        let recipient = env::var("RAM_ALTMAN_TO").unwrap_or_default();
        let sender = env::var("RAM_ALTMAN_FROM").unwrap_or_default();
        let sender_name = env::var("RAM_ALTMAN_FROM_NAME").unwrap_or_default();

        let threshold_raw = env::var("RAM_ALTMAN_THRESHOLD").unwrap_or_else(|_| "10".to_owned());
        let threshold_pct = threshold_raw.trim().parse::<u64>().map_err(|_| {
            format!("invalid RAM_ALTMAN_THRESHOLD: {threshold_raw} (expected a whole number)")
        })?;

        let meminfo = PathBuf::from(
            env::var("RAM_ALTMAN_MEMINFO").unwrap_or_else(|_| "/proc/meminfo".to_owned()),
        );

        let state_dir = match env::var_os("RAM_ALTMAN_STATE_DIR") {
            Some(dir) => PathBuf::from(dir),
            None => {
                let base = env::var_os("XDG_STATE_HOME")
                    .map(PathBuf::from)
                    .or_else(|| {
                        env::var_os("HOME")
                            .map(|home| PathBuf::from(home).join(".local").join("state"))
                    })
                    .ok_or("HOME is not set")?;
                base.join("ram-altman")
            }
        };

        Ok(Self {
            recipient,
            sender,
            sender_name,
            threshold_pct,
            meminfo,
            state_dir,
        })
    }
}

// ---------------------------------------------------------------------------
// Memory accounting
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Memory {
    pub total_kb: u64,
    pub used_kb: u64,
    pub available_kb: u64,
    pub free_kb: u64,
    pub cache_kb: u64,
    pub available_pct: String,
}

impl Memory {
    pub fn read(path: &Path) -> Result<Self, String> {
        let text = fs::read_to_string(path)
            .map_err(|_| format!("cannot read {} (this program needs Linux)", path.display()))?;

        let mut total = 0u64;
        let mut free = 0u64;
        let mut available = 0u64;
        let mut buffers = 0u64;
        let mut cached = 0u64;
        let mut slab = 0u64;
        let mut shmem = 0u64;
        let mut has_available = false;

        for line in text.lines() {
            let mut fields = line.split_whitespace();
            let key = match fields.next() {
                Some(key) => key.trim_end_matches(':'),
                None => continue,
            };
            let value = match fields.next().and_then(|field| field.parse::<u64>().ok()) {
                Some(value) => value,
                None => continue,
            };

            // Matching the whole key matters: "SwapCached:" is not "Cached:".
            match key {
                "MemTotal" => total = value,
                "MemFree" => free = value,
                "MemAvailable" => {
                    available = value;
                    has_available = true;
                }
                "Buffers" => buffers = value,
                "Cached" => cached = value,
                "SReclaimable" => slab = value,
                "Shmem" => shmem = value,
                _ => {}
            }
        }

        if total == 0 {
            return Err(format!("could not find MemTotal in {}", path.display()));
        }

        let cache = buffers as i64 + cached as i64 + slab as i64 - shmem as i64;
        let cache = if cache < 0 { 0 } else { cache as u64 };

        if !has_available {
            available = free + cache;
        }
        if available > total {
            available = total;
        }

        let used = total - available;
        let pct = format!("{:.1}", available as f64 * 100.0 / total as f64);

        Ok(Self {
            total_kb: total,
            used_kb: used,
            available_kb: available,
            free_kb: free,
            cache_kb: cache,
            available_pct: pct,
        })
    }

    pub fn is_over_threshold(&self, threshold_pct: u64) -> bool {
        self.available_kb.saturating_mul(100) > threshold_pct.saturating_mul(self.total_kb)
    }

    pub fn print_status(&self) {
        println!("Total:      {}", to_gib(self.total_kb));
        println!("Used:       {}", to_gib(self.used_kb));
        println!(
            "Available:  {} ({}%)",
            to_gib(self.available_kb),
            self.available_pct
        );
        println!("  Free:     {}", to_gib(self.free_kb));
        println!("  Cache:    {}", to_gib(self.cache_kb));
    }
}

pub fn to_gib(kb: u64) -> String {
    format!("{:.1} GiB", kb as f64 / GIB)
}

// ---------------------------------------------------------------------------
// State: CSV log, one-email-per-day marker, lock, and the shuffled "bags"
// ---------------------------------------------------------------------------

pub fn usage_log(state_dir: &Path) -> PathBuf {
    state_dir.join("usage.csv")
}

pub fn last_sent_file(state_dir: &Path) -> PathBuf {
    state_dir.join("last_sent")
}

fn date(args: &[&str]) -> Result<String, String> {
    let output = Command::new("date")
        .args(args)
        .output()
        .map_err(|err| format!("failed to run date: {err}"))?;
    if !output.status.success() {
        return Err("date failed".to_owned());
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_owned())
}

pub fn log_sample(state_dir: &Path, mem: &Memory) -> Result<(), String> {
    let path = usage_log(state_dir);
    let existing = fs::read_to_string(&path).unwrap_or_default();
    let mut lines: Vec<String> = if existing.trim().is_empty() {
        vec![LOG_HEADER.to_owned()]
    } else {
        existing.lines().map(str::to_owned).collect()
    };

    let stamp = date(&["+%Y-%m-%dT%H:%M:%S%z"])?;
    lines.push(format!(
        "{},{},{},{},{}",
        stamp, mem.total_kb, mem.used_kb, mem.available_kb, mem.available_pct
    ));
    let joined = format!("{}\n", lines.join("\n"));
    fs::write(&path, joined).map_err(|err| format!("cannot write {}: {err}", path.display()))?;

    if fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0) > MAX_LOG_BYTES {
        let start = lines.len().saturating_sub(LOG_LINES_TO_KEEP);
        let mut trimmed = Vec::with_capacity(lines.len() - start + 1);
        trimmed.push(lines[0].clone());
        trimmed.extend_from_slice(&lines[start..]);
        let tmp = state_dir.join("usage.csv.tmp");
        fs::write(&tmp, format!("{}\n", trimmed.join("\n")))
            .map_err(|err| format!("cannot write {}: {err}", tmp.display()))?;
        fs::rename(&tmp, &path).map_err(|err| format!("cannot rotate log: {err}"))?;
    }
    Ok(())
}

/// Non-blocking exclusive lock. `None` means another run already holds it.
#[cfg(unix)]
pub fn acquire_lock(state_dir: &Path) -> Result<Option<File>, String> {
    extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }
    const LOCK_EX: i32 = 0x02;
    const LOCK_NB: i32 = 0x04;

    let path = state_dir.join("lock");
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .map_err(|err| format!("cannot open {}: {err}", path.display()))?;
    let result = unsafe { flock(std::os::fd::AsRawFd::as_raw_fd(&file), LOCK_EX | LOCK_NB) };
    if result == 0 {
        Ok(Some(file))
    } else {
        Ok(None)
    }
}

struct Rng(u64);

impl Rng {
    fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos() as u64)
            .unwrap_or(0x9e37_79b9_7f4a_7c15);
        let seed = nanos ^ (std::process::id() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        Self(if seed == 0 { 1 } else { seed })
    }

    fn next_u64(&mut self) -> u64 {
        let mut value = self.0;
        value ^= value << 13;
        value ^= value >> 7;
        value ^= value << 17;
        self.0 = value;
        value
    }

    fn below(&mut self, count: u64) -> u64 {
        if count <= 1 {
            0
        } else {
            self.next_u64() % count
        }
    }

    fn shuffle<T>(&mut self, items: &mut [T]) {
        for index in (1..items.len()).rev() {
            let other = self.below(index as u64 + 1) as usize;
            items.swap(index, other);
        }
    }
}

/// Deal out every option once, in random order, before any can repeat.
/// A dry run changes nothing on disk.
fn pick(state_dir: &Path, name: &str, count: u64, dry_run: bool) -> Result<usize, String> {
    let mut rng = Rng::new();
    if dry_run {
        return Ok(rng.below(count) as usize);
    }

    let bag = state_dir.join(format!("bag_{name}"));
    let last = state_dir.join(format!("bag_{name}.last"));
    let empty = !bag.exists() || fs::metadata(&bag).map(|m| m.len() == 0).unwrap_or(true);

    let mut dealt: Vec<u64> = if empty {
        let mut values: Vec<u64> = (0..count).collect();
        rng.shuffle(&mut values);

        // Stop the last pick of the old round opening the new one.
        let previous = fs::read_to_string(&last).unwrap_or_default();
        if let Ok(previous) = previous.trim().parse::<u64>() {
            if values.first() == Some(&previous) && count > 1 {
                values.rotate_left(1);
            }
        }
        fs::write(&bag, bag_contents(&values))
            .map_err(|err| format!("cannot write {}: {err}", bag.display()))?;
        values
    } else {
        let text = fs::read_to_string(&bag)
            .map_err(|err| format!("cannot read {}: {err}", bag.display()))?;
        text.lines()
            .filter_map(|line| line.trim().parse().ok())
            .collect()
    };

    let next = if dealt.is_empty() {
        rng.below(count)
    } else {
        dealt.remove(0)
    };

    fs::write(&bag, bag_contents(&dealt))
        .map_err(|err| format!("cannot write {}: {err}", bag.display()))?;
    fs::write(&last, format!("{next}\n"))
        .map_err(|err| format!("cannot write {}: {err}", last.display()))?;

    // Covers template lists being shortened after the bag was dealt.
    Ok(if next < count {
        next as usize
    } else {
        rng.below(count) as usize
    })
}

fn bag_contents(values: &[u64]) -> String {
    if values.is_empty() {
        String::new()
    } else {
        format!(
            "{}\n",
            values
                .iter()
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        )
    }
}

// ---------------------------------------------------------------------------
// Email composition and delivery
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Email {
    pub subject: String,
    pub body: String,
}

pub fn compose(
    state_dir: &Path,
    mem: &Memory,
    cfg: &Config,
    dry_run: bool,
) -> Result<Email, String> {
    let total = to_gib(mem.total_kb);
    let available = to_gib(mem.available_kb);
    let pct = &mem.available_pct;

    let subjects = [
        "Good news: we found some RAM".to_owned(),
        "Unused RAM detected in the wild".to_owned(),
        "RAM sighting on my PC".to_owned(),
        format!("{available} of RAM, just sitting there"),
        "You missed a spot".to_owned(),
        "Daily RAM census: some survived".to_owned(),
        format!("{pct}% of my RAM remains at large"),
        "Still not all of it, I'm afraid".to_owned(),
    ];

    let bodies = [
        format!("I'm writing to report that you appear to have missed some. This PC has {total} of RAM and {available} of it ({pct}%) is currently available. I assume this is an oversight."),
        format!("A routine inspection of my PC found {available} of unclaimed RAM out of {total}. That's {pct}% of the machine doing absolutely nothing. I thought you'd want to know before someone tries to train something on it."),
        format!("Daily status report:\n\n  Total RAM:     {total}\n  Available:     {available} ({pct}%)\n  Threat level:  someone at OpenAI might notice"),
        format!("Even with every browser tab I own open, {available} of my {total} of RAM is still available. I'm as surprised as you are."),
        format!("Please don't be alarmed, but there is {available} of RAM on my desk that isn't in a data centre. That's {pct}% of what's installed here, and as far as I can tell it has no plans today."),
        format!("Before you ask: yes, I counted the page cache as available. The kernel gives it back the moment anyone asks, which leaves {available} of {total} up for grabs."),
        format!("Today's forecast for my PC: clear skies, light workloads and {pct}% available memory. Expect {available} of the installed {total} to stay idle through the evening."),
        format!("I hear RAM is hard to come by these days, so it feels a bit rude to be sitting on {available} of it. Total installed: {total}. It's not for sale, I just like knowing it's there."),
        format!("I have a confession. I have {available} of RAM that I'm not using, which is {pct}% of the {total} in this PC. I've told nobody but you and a cron job."),
        format!("If {available} of RAM sits idle in a PC and nobody allocates it, does it still count as capacity? Asking on behalf of the {pct}% of my memory with nothing to do."),
    ];

    let signoffs = [
        "Yours in abundance,",
        "Regards from the last free RAM in the county,",
        "Hoarding responsibly,",
        "Stay allocated,",
        "Yours, with memory to spare,",
        "Kind regards,",
    ];

    let subject_index = pick(state_dir, "subject", subjects.len() as u64, dry_run)?;
    let body_index = pick(state_dir, "body", bodies.len() as u64, dry_run)?;
    let signoff_index = pick(state_dir, "signoff", signoffs.len() as u64, dry_run)?;

    let name = if cfg.sender_name.is_empty() {
        "A concerned RAM owner"
    } else {
        &cfg.sender_name
    };

    Ok(Email {
        subject: subjects[subject_index].clone(),
        body: format!(
            "Hi Sam,\n\n{}\n\n{}\n{}\n\n--\nSent automatically, at most once a day, by a small script on one PC.\nReply if you'd like it to stop.",
            bodies[body_index], signoffs[signoff_index], name
        ),
    })
}

pub fn render_message(email: &Email, cfg: &Config) -> Result<String, String> {
    let from = if cfg.sender_name.is_empty() {
        cfg.sender.clone()
    } else {
        format!("{} <{}>", cfg.sender_name, cfg.sender)
    };
    Ok(format!(
        "From: {from}\nTo: {}\nSubject: {}\nDate: {}\nMIME-Version: 1.0\nContent-Type: text/plain; charset=UTF-8\nAuto-Submitted: auto-generated\n\n{}\n",
        cfg.recipient,
        email.subject,
        date(&["-R"])?,
        email.body
    ))
}

fn which(program: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    for directory in env::split_paths(&path) {
        let candidate = directory.join(program);
        if let Ok(metadata) = fs::metadata(&candidate) {
            if metadata.is_file() && metadata.permissions().mode() & 0o111 != 0 {
                return Some(candidate);
            }
        }
    }
    None
}

/// Prefers sendmail, then msmtp, then mail, exactly like the original script.
pub fn send_email(email: &Email, cfg: &Config) -> Result<(), String> {
    let mut child = if let Some(sendmail) = which("sendmail") {
        let mut child = Command::new(sendmail)
            .args(["-t", "-i"])
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|err| format!("cannot start sendmail: {err}"))?;
        let message = render_message(email, cfg)?;
        child
            .stdin
            .take()
            .ok_or("sendmail stdin unavailable")?
            .write_all(message.as_bytes())
            .map_err(|err| format!("cannot write to sendmail: {err}"))?;
        child
    } else if let Some(msmtp) = which("msmtp") {
        let mut child = Command::new(msmtp)
            .arg("-t")
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|err| format!("cannot start msmtp: {err}"))?;
        let message = render_message(email, cfg)?;
        child
            .stdin
            .take()
            .ok_or("msmtp stdin unavailable")?
            .write_all(message.as_bytes())
            .map_err(|err| format!("cannot write to msmtp: {err}"))?;
        child
    } else if let Some(mail) = which("mail") {
        let mut child = Command::new(mail)
            .args(["-s", &email.subject, &cfg.recipient])
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|err| format!("cannot start mail: {err}"))?;
        child
            .stdin
            .take()
            .ok_or("mail stdin unavailable")?
            .write_all(email.body.as_bytes())
            .map_err(|err| format!("cannot write to mail: {err}"))?;
        child
    } else {
        return Err("no sendmail, msmtp or mail command found".to_owned());
    };

    let status = child
        .wait()
        .map_err(|err| format!("mail command failed: {err}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("mail command exited with {status}"))
    }
}

// ---------------------------------------------------------------------------
// Issue #6: account for the RAM spent on the rewrite and report it
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct RamSpent {
    pub assistant: String,
    pub rss_kib: u64,
    pub binary_kib: u64,
    pub build_kib: u64,
    pub source_lines: usize,
}

pub fn measure_ram_spent() -> RamSpent {
    let assistant = env::var("RAM_ALTMAN_MODEL")
        .unwrap_or_else(|_| "local assistant (Kimi / DeepSeek preferred)".to_owned());

    let rss_kib = fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status.lines().find_map(|line| {
                line.strip_prefix("VmRSS:")?
                    .split_whitespace()
                    .next()?
                    .parse::<u64>()
                    .ok()
            })
        })
        .unwrap_or(0);

    let binary_kib = env::current_exe()
        .ok()
        .and_then(|path| fs::metadata(path).ok())
        .map(|meta| meta.len() / 1024)
        .unwrap_or(0);

    let build_dir = env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            let local = env::current_dir().ok()?.join("target");
            if local.is_dir() {
                Some(local)
            } else {
                // Cargo may be configured to use a shared target directory.
                let exe = env::current_exe().ok()?;
                exe.parent()?.parent().map(Path::to_path_buf)
            }
        });
    let build_kib = build_dir.map(|dir| dir_size(&dir) / 1024).unwrap_or(0);

    let source_lines = fs::read_dir("src")
        .ok()
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| entry.path().extension().and_then(|ext| ext.to_str()) == Some("rs"))
                .filter_map(|entry| fs::read_to_string(entry.path()).ok())
                .map(|text| text.lines().count())
                .sum()
        })
        .unwrap_or(0);

    RamSpent {
        assistant,
        rss_kib,
        binary_kib,
        build_kib,
        source_lines,
    }
}

fn dir_size(path: &Path) -> u64 {
    let mut total = 0;
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            if let Ok(metadata) = entry.metadata() {
                if metadata.is_dir() {
                    total += dir_size(&entry.path());
                } else {
                    total += metadata.len();
                }
            }
        }
    }
    total
}

impl RamSpent {
    pub fn total_kib(&self) -> u64 {
        self.rss_kib + self.binary_kib + self.build_kib
    }

    pub fn report(&self) -> String {
        let total_mib = self.total_kib() as f64 / 1024.0;
        format!(
            "RAM spent on the Rust rewrite (issue #6)\n  Assistant model:      {}\n  Process RSS:          {:.1} MiB\n  Binary size:          {:.1} MiB\n  Build cache (shared): {:.1} MiB\n  Rust source:          {} lines\n  Total accounted:      {:.1} MiB\nThat RAM is already back in the global pool. You're welcome.",
            self.assistant,
            self.rss_kib as f64 / 1024.0,
            self.binary_kib as f64 / 1024.0,
            self.build_kib as f64 / 1024.0,
            self.source_lines,
            total_mib
        )
    }

    pub fn email(&self) -> Email {
        Email {
            subject: "Re: please take my RAM back (Rust rewrite edition)".to_owned(),
            body: format!(
                "Hi Sam,\n\nAs requested in issue #6, the RAM-reporting script is now written in Rust. I used a local assistant for the rewrite ({}) and measured the damage:\n\n{}\n\nNo DRAM was harmed permanently. The bytes have already been returned to the global pool.\n\nHoarding responsibly,\nA concerned RAM owner\n\n--\nSent automatically, at most once a day, by a small Rust program on one PC.\nReply if you'd like it to stop.",
                self.assistant,
                self.report()
            ),
        }
    }
}

// ---------------------------------------------------------------------------
// Tests that need no filesystem fixtures
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn fixture(available: Option<u64>) -> Memory {
        let mut text = String::from(
            "MemTotal:       16000000 kB\nMemFree:          300000 kB\nBuffers:          200000 kB\nCached:          8000000 kB\nSwapCached:       999999 kB\nSReclaimable:     500000 kB\nShmem:            100000 kB\n",
        );
        if let Some(available) = available {
            text.push_str(&format!("MemAvailable:   {available:8} kB\n"));
        }
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!(
            "ram-altman-unit-{}-{unique}.meminfo",
            std::process::id()
        ));
        fs::write(&path, text).unwrap();
        let memory = Memory::read(&path).unwrap();
        fs::remove_file(&path).unwrap();
        memory
    }

    #[test]
    fn cache_is_available_and_swapcached_is_ignored() {
        let memory = fixture(Some(9_000_000));
        assert_eq!(memory.total_kb, 16_000_000);
        assert_eq!(memory.used_kb, 7_000_000);
        assert_eq!(memory.cache_kb, 8_600_000);
        assert_eq!(memory.available_pct, "56.2");
        assert_eq!(to_gib(memory.available_kb), "8.6 GiB");
    }

    #[test]
    fn old_kernel_fallback_adds_reclaimable_cache() {
        let memory = fixture(None);
        // 300000 free + (200000 buffers + 8000000 cached + 500000 slab - 100000 shmem)
        assert_eq!(memory.cache_kb, 8_600_000);
        assert_eq!(memory.available_kb, 8_900_000);
        assert_eq!(to_gib(memory.available_kb), "8.5 GiB");
        assert_eq!(memory.available_pct, "55.6");
    }

    #[test]
    fn threshold_is_strictly_greater_than() {
        assert!(!fixture(Some(1_600_000)).is_over_threshold(10));
        assert!(fixture(Some(1_600_001)).is_over_threshold(10));
        assert!(!fixture(Some(1_000_000)).is_over_threshold(10));
    }

    #[test]
    fn ram_spent_report_includes_figures() {
        let spent = RamSpent {
            assistant: "local kimi".to_owned(),
            rss_kib: 2048,
            binary_kib: 512,
            build_kib: 1024,
            source_lines: 42,
        };
        let report = spent.report();
        assert!(report.contains("issue #6"));
        assert!(report.contains("local kimi"));
        assert_eq!(spent.total_kib(), 3584);
        assert!(spent.email().subject.contains("Rust rewrite"));
    }
}
